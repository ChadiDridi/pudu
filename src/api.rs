//! The HTTP API: the parts of the Elasticsearch REST API that shippers, clients, Grafana and the
//! built-in UI use.

use std::collections::{BTreeMap, HashMap};
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::{Body, HttpBody as _};
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, Request as HttpRequest, Response as HttpResponse};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tantivy::DocAddress;

use crate::auth::Users;
use crate::config::Role;
use crate::error::EsError;
use crate::filters::url_decode;
use crate::search::{self, Request, Snapshot, SourceFilter};
use crate::storage::{self, glob, setting, Engine, Idx, Op, Outcome};
use crate::{ingest, pipeline, ui};

/// The Elasticsearch version whose API this follows. Clients refuse to talk to unknown ones.
const ES_VERSION: &str = "8.17.0";
const MAX_SCROLL: usize = 2_000_000;
const MAX_CURSORS: usize = 50;

struct Scroll {
    snap: Snapshot,
    addrs: Vec<(usize, DocAddress)>,
    pos: usize,
    size: usize,
}

struct Cursor<T> {
    expires: Instant,
    ttl: Duration,
    state: T,
}

pub struct App {
    pub engine: Arc<Engine>,
    pub users: Users,
    pub pipelines: Mutex<Vec<pipeline::Running>>,
    scrolls: Mutex<HashMap<String, Cursor<Scroll>>>,
    pits: Mutex<HashMap<String, Cursor<Arc<Snapshot>>>>,
    /// Large bodies being processed at once are what could exhaust memory.
    slots: tokio::sync::Semaphore,
    /// Kilobytes of request bodies that may be in memory at once.
    bodies: tokio::sync::Semaphore,
    bodies_kb: u32,
}

impl App {
    pub fn new(engine: Arc<Engine>) -> App {
        let bodies_kb = (crate::config::available_memory() / 32).clamp(4 << 20, 256 << 20) as u32 >> 10;
        App {
            users: Users::new(engine.cfg.auth.clone()),
            engine,
            pipelines: Mutex::new(vec![]),
            scrolls: Mutex::new(HashMap::new()),
            pits: Mutex::new(HashMap::new()),
            slots: tokio::sync::Semaphore::new(16),
            bodies: tokio::sync::Semaphore::new(bodies_kb as usize),
            bodies_kb,
        }
    }

    pub fn expire_cursors(&self) {
        let now = Instant::now();
        self.scrolls.lock().retain(|_, c| c.expires > now);
        self.pits.lock().retain(|_, c| c.expires > now);
    }
}

pub fn router(app: Arc<App>) -> axum::Router {
    axum::Router::new().fallback(handle).with_state(app)
}

/// A response body with its status and type.
struct Reply {
    status: u16,
    ctype: &'static str,
    body: Vec<u8>,
    csp: bool,
}

fn ok(v: Value) -> Result<Reply> {
    with(200, v)
}

fn with(status: u16, v: Value) -> Result<Reply> {
    raw(status, v.to_string())
}

fn raw(status: u16, s: String) -> Result<Reply> {
    Ok(Reply { status, ctype: "application/json", body: s.into_bytes(), csp: false })
}

fn error_json(e: &EsError) -> Value {
    json!({"type": e.kind, "reason": e.reason})
}

fn to_es(e: &anyhow::Error) -> EsError {
    if let Some(e) = e.downcast_ref::<EsError>() {
        return e.clone();
    }
    if let Some(tantivy::TantivyError::InvalidArgument(m)) = e.downcast_ref() {
        return EsError::bad("illegal_argument_exception", m.clone());
    }
    eprintln!("error: {e:#}");
    EsError::new(500, "internal_error", format!("{e:#}"))
}

fn failure(e: &anyhow::Error) -> Reply {
    let e = to_es(e);
    let j = error_json(&e);
    let mut err = j.clone();
    err["root_cause"] = json!([j]);
    with(e.status, json!({"error": err, "status": e.status})).unwrap()
}

/// Reads a body of about `len` bytes; `None` when it is longer than `limit` or broken off.
async fn read_body(mut body: Body, len: usize, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(len.min(limit));
    while let Some(f) = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        if let Ok(data) = f.ok()?.into_data() {
            if out.len() + data.len() > limit {
                return None;
            }
            out.extend_from_slice(&data);
        }
    }
    Some(out)
}

fn known_host(host: &str, allowed: &[String]) -> bool {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let name = name.trim_matches(['[', ']']);
    !name.contains('.')
        || name.parse::<std::net::IpAddr>().is_ok()
        || allowed.iter().any(|a| a.eq_ignore_ascii_case(name))
}

async fn handle(State(app): State<Arc<App>>, req: HttpRequest<Body>) -> HttpResponse<Body> {
    let (parts, body) = req.into_parts();
    let head = parts.method == Method::HEAD;
    let limit = app.engine.cfg.storage.max_body_mb << 20;
    let reply = 'r: {
        let auth = parts.headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok()).map(str::to_string);
        let a = app.clone();
        // Hashing a password takes a while and must not hold up other requests.
        let role = tokio::task::spawn_blocking(move || a.users.check(auth.as_deref())).await.unwrap_or(None);
        let Some(role) = role else {
            let e = EsError::new(401, "security_exception", "missing or wrong user name and password");
            break 'r failure(&e.into());
        };
        let host = parts.headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
        if app.engine.cfg.auth.users.is_empty() && !known_host(host, &app.engine.cfg.auth.allowed_hosts) {
            let m =
                format!("unknown host name {host:?}: add it to auth.allowed_hosts, or configure auth.users");
            break 'r failure(&EsError::new(403, "security_exception", m).into());
        }
        // A page of another site may send requests from the browser of a user, but cannot set
        // these headers right.
        if let Some(o) = parts.headers.get(header::ORIGIN).and_then(|o| o.to_str().ok()) {
            if parts.method != Method::GET && o.split("://").nth(1) != Some(host) {
                let e = EsError::new(403, "security_exception", "cross-origin requests are not allowed");
                break 'r failure(&e.into());
            }
        }
        let _slot = app.slots.acquire().await;
        let get = |h| parts.headers.get(h).and_then(|v: &header::HeaderValue| v.to_str().ok());
        let len = get(header::CONTENT_LENGTH).and_then(|l| l.parse().ok()).unwrap_or(1 << 20);
        // Logs shrink to a tenth when compressed.
        let factor = if get(header::CONTENT_ENCODING).is_some() { 10 } else { 1 };
        let kb = ((len.min(limit) * factor) >> 10).min(app.bodies_kb as usize) as u32;
        let _room = app.bodies.acquire_many(kb).await;
        let body = match read_body(body, len, limit).await {
            Some(b) => b,
            None => {
                let m = format!("the request body is larger than {} MB (storage.max_body_mb)", limit >> 20);
                break 'r failure(&EsError::new(413, "content_too_long_exception", m).into());
            }
        };
        let a = app.clone();
        tokio::task::spawn_blocking(move || {
            let call = || {
                Call::new(&parts.method, parts.uri.path(), parts.uri.query(), &parts.headers, &body, limit)?
                    .route(&a, role)
            };
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(call)) {
                Ok(r) => r.unwrap_or_else(|e| failure(&e)),
                Err(_) => failure(&anyhow::anyhow!("a bug made this request fail, see the server log")),
            }
        })
        .await
        .unwrap_or_else(|_| failure(&anyhow::anyhow!("server is shutting down")))
    };
    let mut r = HttpResponse::builder()
        .status(reply.status)
        .header(header::CONTENT_TYPE, reply.ctype)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // Official clients check this before anything else.
        .header("X-Elastic-Product", "Elasticsearch");
    if reply.csp {
        r = r
            .header(header::CONTENT_SECURITY_POLICY, "default-src 'self'; frame-ancestors 'none'")
            .header(header::CACHE_CONTROL, "no-cache");
    }
    if reply.status == 401 {
        r = r.header(header::WWW_AUTHENTICATE, "Basic realm=\"pudu\", charset=\"UTF-8\"");
    }
    r.body(if head { Body::empty() } else { reply.body.into() }).unwrap()
}

struct Call<'a> {
    method: Method,
    path: Vec<String>,
    params: BTreeMap<String, String>,
    body: std::borrow::Cow<'a, [u8]>,
}

impl<'a> Call<'a> {
    fn new(
        m: &Method,
        path: &str,
        query: Option<&str>,
        h: &HeaderMap,
        body: &'a [u8],
        limit: usize,
    ) -> Result<Call<'a>> {
        let dec = |s: &str, plus| {
            url_decode(s, plus)
                .ok_or_else(|| EsError::bad("illegal_argument_exception", format!("bad escape in [{s}]")))
        };
        let path =
            path.split('/').filter(|s| !s.is_empty()).map(|s| dec(s, false)).collect::<Result<_, _>>()?;
        let mut params = BTreeMap::new();
        for p in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            params.insert(dec(k, true)?, dec(v, true)?);
        }
        let mut out = std::borrow::Cow::Borrowed(body);
        if h.get(header::CONTENT_ENCODING).is_some_and(|e| e == "gzip") {
            use std::io::Read;
            let mut v = Vec::new();
            flate2::read::MultiGzDecoder::new(body).take(limit as u64 * 4 + 1).read_to_end(&mut v)?;
            if v.len() > limit * 4 {
                return Err(EsError::new(
                    413,
                    "content_too_long_exception",
                    "the unpacked body is too large",
                )
                .into());
            }
            out = v.into();
        }
        Ok(Call { method: m.clone(), path, params, body: out })
    }

    fn param(&self, k: &str) -> Option<&str> {
        self.params.get(k).map(String::as_str)
    }

    fn flag(&self, k: &str) -> bool {
        self.param(k).is_some_and(|v| v != "false")
    }

    fn json(&self) -> Result<Value> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.body)
            .map_err(|e| EsError::parsing(format!("request body is not valid JSON: {e}")).into())
    }

    fn text(&self) -> Result<&str> {
        std::str::from_utf8(&self.body)
            .map_err(|_| EsError::parsing("request body is not valid UTF-8").into())
    }

    fn indices(&self, app: &App, expr: &str) -> Result<Vec<Arc<Idx>>> {
        app.engine.resolve(expr, self.flag("ignore_unavailable"))
    }

    /// The search body, with the URL parameters that can replace parts of it.
    fn search_body(&self) -> Result<Value> {
        let mut b = self.json()?;
        if b.is_null() {
            b = json!({});
        }
        let Some(o) = b.as_object_mut() else {
            return Err(EsError::parsing("search body must be an object").into());
        };
        if let Some(q) = self.param("q") {
            let op = self.param("default_operator").unwrap_or("or");
            let mut qs = json!({"query": q, "default_operator": op});
            if let Some(f) = self.param("df") {
                qs["default_field"] = json!(f);
            }
            o.insert("query".into(), json!({ "query_string": qs }));
        }
        for k in ["size", "from"] {
            if let Some(v) = self.param(k) {
                o.insert(k.into(), json!(v));
            }
        }
        if let Some(s) = self.param("sort") {
            o.insert("sort".into(), s.split(',').map(|s| json!(s)).collect());
        }
        if let Some(f) = self.source_param() {
            o.insert("_source".into(), f);
        }
        Ok(b)
    }

    fn source_param(&self) -> Option<Value> {
        let l = |k: &str| self.param(k).map(|v| json!(v.split(',').collect::<Vec<_>>()));
        match (l("_source_includes"), l("_source_excludes")) {
            (None, None) => self.param("_source").map(|v| json!(v)),
            (i, e) => Some(json!({"includes": i.unwrap_or(json!([])), "excludes": e.unwrap_or(json!([]))})),
        }
    }

    fn route(&self, app: &App, role: Role) -> Result<Reply> {
        let p: Vec<&str> = self.path.iter().map(String::as_str).collect();
        // HEAD is answered like GET, the body is dropped later.
        let m = if self.method == Method::HEAD { "GET" } else { self.method.as_str() };
        self.authorize(role, m, &p)?;
        let e = &app.engine;
        match (m, &p[..]) {
            ("GET", []) => ok(json!({
                "name": "pudu", "cluster_name": "pudu", "cluster_uuid": e.cluster_uuid,
                "version": {
                    "number": ES_VERSION, "build_flavor": "default", "build_type": "tar", "build_hash": "pudu",
                    "build_date": "2024-01-01T00:00:00.000Z", "build_snapshot": false, "lucene_version": "9.12.0",
                    "minimum_wire_compatibility_version": "7.17.0", "minimum_index_compatibility_version": "7.0.0",
                    "pudu": env!("CARGO_PKG_VERSION")
                },
                "tagline": "You Know, for Search"
            })),
            ("GET", ["_ui", rest @ ..]) => {
                let (ctype, body) = ui::file(&rest.join("/")).ok_or_else(not_found)?;
                Ok(Reply { status: 200, ctype, body: body.to_vec(), csp: true })
            }
            ("GET", ["favicon.ico"]) => {
                Ok(Reply { status: 204, ctype: "image/x-icon", body: vec![], csp: false })
            }

            ("POST" | "PUT", ["_bulk"]) => self.bulk(app, None),
            ("POST" | "PUT", [i, "_bulk"]) => self.bulk(app, Some(i)),
            ("GET" | "POST", ["_search"]) => self.search(app, "*"),
            ("GET" | "POST", [i, "_search"]) => self.search(app, i),
            ("GET" | "POST", ["_msearch"]) => self.msearch(app, "*"),
            ("GET" | "POST", [i, "_msearch"]) => self.msearch(app, i),
            ("GET" | "POST", ["_search", "scroll"]) => self.scroll_next(app, None),
            ("GET" | "POST", ["_search", "scroll", id]) => self.scroll_next(app, Some(id)),
            ("DELETE", ["_search", "scroll", rest @ ..]) => {
                let b = self.json()?;
                let ids: Vec<String> = match (rest.first(), &b["scroll_id"]) {
                    (Some(i), _) => vec![i.to_string()],
                    (_, Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
                    (_, v) => v.as_str().map(Into::into).into_iter().collect(),
                };
                let mut s = app.scrolls.lock();
                let n = ids.iter().filter(|i| s.remove(*i).is_some()).count();
                ok(json!({"succeeded": true, "num_freed": n}))
            }
            ("POST", [i, "_pit"]) => {
                let ttl = self.ttl("keep_alive")?;
                let snap = Arc::new(search::snapshot(self.indices(app, i)?)?);
                let id = storage::new_id();
                let mut p = app.pits.lock();
                if p.len() >= MAX_CURSORS {
                    return Err(
                        EsError::new(429, "too_many_pits_exception", "too many open points in time").into()
                    );
                }
                p.insert(id.clone(), Cursor { expires: Instant::now() + ttl, ttl, state: snap });
                ok(json!({"id": id}))
            }
            ("DELETE", ["_pit"]) => {
                let n = app.pits.lock().remove(self.json()?["id"].as_str().unwrap_or("")).is_some();
                ok(json!({"succeeded": true, "num_freed": u8::from(n)}))
            }
            ("GET" | "POST", ["_count"]) => self.count(app, "*"),
            ("GET" | "POST", [i, "_count"]) => self.count(app, i),
            ("POST", [i, "_delete_by_query"]) => {
                let q = self.search_body()?;
                let Some(q) = q.get("query") else {
                    return Err(
                        EsError::bad("action_request_validation_exception", "query is missing").into()
                    );
                };
                let t = Instant::now();
                let mut n = 0;
                for idx in self.indices(app, i)? {
                    n += idx.delete_by_query(|i| search::query_for(i, q))?;
                }
                ok(
                    json!({"took": t.elapsed().as_millis() as u64, "timed_out": false, "total": n, "deleted": n, "version_conflicts": 0, "failures": []}),
                )
            }

            ("PUT" | "POST", [i, "_doc", id]) => {
                self.write_doc(app, i, Some(id), self.param("op_type") == Some("create"))
            }
            ("POST", [i, "_doc"]) => self.write_doc(app, i, None, false),
            ("PUT" | "POST", [i, "_create", id]) => self.write_doc(app, i, Some(id), true),
            ("POST", [i, "_update", id]) => {
                let op = Op::Update { id: id.to_string(), body: self.json()? };
                self.one(app, i, op)
            }
            ("DELETE", [i, "_doc", id]) => {
                if e.resolve(i, true)?.is_empty() {
                    return Err(EsError::index_not_found(i).into());
                }
                self.one(app, i, Op::Delete { id: id.to_string() })
            }
            ("GET", [i, "_doc", id]) => {
                let idx = self.single(app, i)?;
                let d = self.get_doc(&idx, id, &self.source_param())?;
                with(if d["found"] == true { 200 } else { 404 }, d)
            }
            ("GET", [i, "_source", id]) => match self.single(app, i)?.get(id)? {
                Some(s) => raw(200, s),
                None => Err(EsError::new(
                    404,
                    "resource_not_found_exception",
                    format!("Document not found [{i}]/[{id}]"),
                )
                .into()),
            },
            ("GET" | "POST", ["_mget"]) => self.mget(app, None),
            ("GET" | "POST", [i, "_mget"]) => self.mget(app, Some(i)),

            ("GET", ["_cat", rest @ ..]) => self.cat(app, rest),
            ("GET", ["_cluster", "health", ..]) => {
                let n = e.all().len();
                ok(json!({
                    "cluster_name": "pudu", "status": "green", "timed_out": false, "number_of_nodes": 1,
                    "number_of_data_nodes": 1, "active_primary_shards": n, "active_shards": n, "relocating_shards": 0,
                    "initializing_shards": 0, "unassigned_shards": 0, "active_shards_percent_as_number": 100.0
                }))
            }
            ("GET", ["_cluster", "settings"]) => ok(json!({"persistent": {}, "transient": {}})),
            ("GET", ["_nodes", ..]) => self.nodes(app),
            ("GET", ["_license"]) => ok(
                json!({"license": {"status": "active", "type": "basic", "mode": "basic", "uid": e.cluster_uuid}}),
            ),
            ("GET", ["_xpack"]) => ok(
                json!({"license": {"type": "basic", "mode": "basic", "status": "active"}, "features": {"ilm": {"available": false, "enabled": false}}}),
            ),
            ("GET", ["_pudu", "status"]) => self.status(app),
            ("GET", ["_pudu", "saved", kind]) => ok(json!(e.state_list(&format!("saved_{kind}")))),
            ("PUT", ["_pudu", "saved", kind @ ("dashboard" | "search"), id]) => {
                e.state_put(&format!("saved_{kind}"), id, Some(self.json()?))?;
                ok(json!({"acknowledged": true}))
            }
            ("DELETE", ["_pudu", "saved", kind @ ("dashboard" | "search"), id]) => {
                if e.state_put(&format!("saved_{kind}"), id, None)? {
                    acknowledged()
                } else {
                    Err(not_found().into())
                }
            }

            ("POST" | "GET", ["_refresh"]) => self.each_index(app, "*", Idx::refresh),
            ("POST" | "GET", [i, "_refresh"]) => self.each_index(app, i, Idx::refresh),
            ("POST" | "GET", ["_flush"]) => self.each_index(app, "*", Idx::refresh),
            ("POST" | "GET", [i, "_flush"]) => self.each_index(app, i, Idx::refresh),
            ("POST", ["_forcemerge"]) => self.each_index(app, "*", Idx::force_merge),
            ("POST", [i, "_forcemerge"]) => self.each_index(app, i, Idx::force_merge),
            ("GET", ["_stats", ..]) => self.stats(app, "*"),
            ("GET", [i, "_stats", ..]) => self.stats(app, i),

            ("GET", ["_mapping" | "_mappings"]) => self.mappings(app, "*"),
            ("GET", [i, "_mapping" | "_mappings"]) => self.mappings(app, i),
            ("PUT" | "POST", [i, "_mapping" | "_mappings"]) => {
                let b = self.json()?;
                self.indices(app, i)?.iter().try_for_each(|x| x.put_mapping(&b))?;
                acknowledged()
            }
            ("GET", ["_settings"]) => self.settings(app, "*"),
            ("GET", [i, "_settings", ..]) => self.settings(app, i),
            ("GET" | "POST", ["_field_caps"]) => self.field_caps(app, "*"),
            ("GET" | "POST", [i, "_field_caps"]) => self.field_caps(app, i),
            ("GET" | "POST", ["_analyze"] | [_, "_analyze"]) => {
                let b = self.json()?;
                let mut a = storage::analyzer();
                let mut out = Vec::new();
                a.token_stream(b["text"].as_str().unwrap_or("")).process(&mut |t| {
                    out.push(json!({"token": t.text, "start_offset": t.offset_from, "end_offset": t.offset_to, "position": t.position}));
                });
                ok(json!({"tokens": out}))
            }

            ("GET", ["_alias" | "_aliases"]) => self.aliases(app, "*"),
            ("GET", ["_alias", a]) => {
                let l = e.state_list("aliases");
                let hits: Vec<_> = l.iter().filter(|(n, _)| glob(a, n)).collect();
                if hits.is_empty() && !a.contains('*') {
                    return Err(EsError::new(
                        404,
                        "aliases_not_found_exception",
                        format!("alias [{a}] missing"),
                    )
                    .into());
                }
                let mut o = Map::new();
                for (n, t) in hits {
                    for i in t.as_array().into_iter().flatten().filter_map(Value::as_str) {
                        o.entry(i).or_insert_with(|| json!({"aliases": {}}))["aliases"][n.as_str()] =
                            json!({});
                    }
                }
                ok(Value::Object(o))
            }
            ("GET", [i, "_alias" | "_aliases"]) => self.aliases(app, i),
            ("PUT" | "POST", [i, "_alias" | "_aliases", a]) => {
                self.indices(app, i)?.iter().try_for_each(|x| e.alias(a, &x.name, true))?;
                acknowledged()
            }
            ("DELETE", [i, "_alias" | "_aliases", a]) => {
                self.indices(app, i)?.iter().try_for_each(|x| e.alias(a, &x.name, false))?;
                acknowledged()
            }
            ("POST", ["_aliases"]) => {
                let b = self.json()?;
                for act in b["actions"].as_array().into_iter().flatten() {
                    let Some((k, v)) = act.as_object().and_then(|o| o.iter().next()) else {
                        continue;
                    };
                    let names = |one: &str, many: &str| -> Vec<String> {
                        let x = v.get(one).or_else(|| v.get(many));
                        match x {
                            Some(Value::Array(a)) => {
                                a.iter().filter_map(Value::as_str).map(Into::into).collect()
                            }
                            Some(Value::String(s)) => vec![s.clone()],
                            _ => vec![],
                        }
                    };
                    for i in names("index", "indices") {
                        for x in e.resolve(&i, false)? {
                            for a in names("alias", "aliases") {
                                match k.as_str() {
                                    "add" => e.alias(&a, &x.name, true)?,
                                    "remove" => e.alias(&a, &x.name, false)?,
                                    _ => {
                                        return Err(EsError::parsing(format!(
                                            "alias action [{k}] is not supported"
                                        ))
                                        .into())
                                    }
                                }
                            }
                        }
                    }
                }
                acknowledged()
            }

            (_, ["_index_template", rest @ ..]) => {
                self.stored(app, m, "index_template", "index_templates", rest)
            }
            (_, ["_component_template", rest @ ..]) => {
                self.stored(app, m, "component_template", "component_templates", rest)
            }
            (_, ["_template", rest @ ..]) => self.stored(app, m, "template", "", rest),
            ("POST", ["_ingest", "pipeline", "_simulate"]) => self.simulate(app, None),
            ("POST" | "GET", ["_ingest", "pipeline", id, "_simulate"]) => self.simulate(app, Some(id)),
            (_, ["_ingest", "pipeline", rest @ ..]) => self.stored(app, m, "ingest_pipeline", "", rest),
            // Filebeat and others refuse to start without this.
            (_, ["_ilm", "policy", rest @ ..]) => {
                if m == "PUT" {
                    eprintln!(
                        "warning: lifecycle policy [{}] is stored but not applied, use [[retention]] in pudu.toml",
                        rest.join("/")
                    );
                }
                self.stored(app, m, "ilm_policy", "", rest)
            }
            // A data stream is an ordinary index here.
            ("GET", ["_data_stream", name]) => {
                let l = e.resolve(name, true)?;
                if l.is_empty() && !name.contains('*') {
                    return Err(EsError::index_not_found(name).into());
                }
                let l: Vec<Value> = l
                    .iter()
                    .map(|i| json!({"name": i.name, "timestamp_field": {"name": "@timestamp"}, "generation": 1, "status": "GREEN", "indices": [{"index_name": i.name, "index_uuid": i.uuid}]}))
                    .collect();
                ok(json!({ "data_streams": l }))
            }
            ("PUT", ["_data_stream", name]) => {
                e.create(name, &json!({}))?;
                acknowledged()
            }
            ("POST", ["_reindex"]) => self.reindex(app),

            ("PUT", [i]) if !i.starts_with('_') => {
                let b = self.json()?;
                e.create(i, &b)?;
                ok(json!({"acknowledged": true, "shards_acknowledged": true, "index": i}))
            }
            ("DELETE", [i]) if !i.starts_with('_') || *i == "_all" => {
                // Like `action.destructive_requires_name` in Elasticsearch 8.
                if i.contains('*') || *i == "_all" {
                    let m = "Wildcard expressions or all indices are not allowed";
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                for n in i.split(',') {
                    if e.state_get("aliases", n).is_some() {
                        let m = format!("The provided expression [{n}] matches an alias, specify the corresponding concrete indices instead.");
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                    match e.delete(n) {
                        Err(_) if self.flag("ignore_unavailable") => {}
                        r => r?,
                    }
                }
                acknowledged()
            }
            ("GET", [i]) if !i.starts_with('_') => {
                let list = self.indices(app, i)?;
                if list.is_empty() && !i.contains('*') {
                    return Err(EsError::index_not_found(i).into());
                }
                let mut o = Map::new();
                for x in list {
                    let mappings = x.mapping.read().to_json();
                    o.insert(x.name.clone(), json!({"aliases": aliases_of(app, &x.name), "mappings": mappings, "settings": settings_of(&x)}));
                }
                ok(Value::Object(o))
            }
            _ => Err(EsError::bad(
                "illegal_argument_exception",
                format!("no handler found for uri [/{}] and method [{}]", self.path.join("/"), self.method),
            )
            .into()),
        }
    }

    fn authorize(&self, role: Role, m: &str, p: &[&str]) -> Result<()> {
        // `/_api/...` or `/index/_api/...`. Anything further may be a name chosen by the user.
        let api = match p {
            [i, api, ..] if !i.starts_with('_') || *i == "_all" => api,
            [api, ..] => api,
            [] => "",
        };
        let reads = match m {
            "GET" => true,
            "POST" => {
                matches!(
                    api,
                    "_search" | "_msearch" | "_count" | "_mget" | "_field_caps" | "_analyze" | "_pit"
                ) || (api == "_ingest" && p.last() == Some(&"_simulate"))
            }
            "DELETE" => matches!(p, ["_search", "scroll", ..] | ["_pit"]),
            _ => false,
        };
        // Shippers only add data, and check that the server and their templates are there.
        let writes = matches!(m, "POST" | "PUT") && matches!(api, "_bulk" | "_doc" | "_create");
        let probes = m == "GET"
            && (p.is_empty()
                || matches!(
                    p[0],
                    "_license"
                        | "_xpack"
                        | "_index_template"
                        | "_template"
                        | "_cluster"
                        | "_ilm"
                        | "_data_stream"
                ));
        let allowed = match role {
            Role::Admin => true,
            Role::Read => reads,
            Role::Write => writes || probes,
        };
        if allowed {
            return Ok(());
        }
        let m = format!("this user is not allowed to {} /{}", self.method, p.join("/"));
        Err(EsError::new(403, "security_exception", m).into())
    }

    fn single(&self, app: &App, name: &str) -> Result<Arc<Idx>> {
        let mut l = app.engine.resolve(name, false)?;
        match l.len() {
            1 => Ok(l.pop().unwrap()),
            0 => Err(EsError::index_not_found(name).into()),
            _ => {
                Err(EsError::bad("illegal_argument_exception", format!("[{name}] is more than one index"))
                    .into())
            }
        }
    }

    /// Copies documents to another index: to change the mapping, or to run a pipeline on them.
    fn reindex(&self, app: &App) -> Result<Reply> {
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let b = self.json()?;
        let known = [
            ("", &["source", "dest", "max_docs", "conflicts"][..]),
            ("source", &["index", "query", "size"]),
            ("dest", &["index", "op_type", "pipeline"]),
        ];
        for (part, keys) in known {
            let o = if part.is_empty() { &b } else { &b[part] };
            let Some(o) = o.as_object() else {
                return Err(bad(format!("[_reindex] needs [{part}]")).into());
            };
            if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
                return Err(bad(format!("[_reindex] does not support [{part}.{k}]")).into());
            }
        }
        let Some(dest) = b["dest"]["index"].as_str() else {
            return Err(bad("[_reindex] needs [dest.index]".into()).into());
        };
        let from = match &b["source"]["index"] {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
            _ => return Err(bad("[_reindex] needs [source.index]".into()).into()),
        };
        let t = Instant::now();
        let all = json!({"match_all": {}});
        let query = b["source"].get("query").unwrap_or(&all);
        let create = b["dest"]["op_type"] == "create";
        let mut left = b["max_docs"].as_u64().unwrap_or(u64::MAX) as usize;
        let (mut created, mut updated, mut conflicts, mut failures) = (0, 0, 0, vec![]);
        let sources = self.indices(app, &from)?;
        if let Some(x) = sources.iter().find(|x| x.name == dest) {
            return Err(
                bad(format!("reindex cannot write into an index its reading from [{}]", x.name)).into()
            );
        }
        for idx in sources {
            idx.refresh()?;
            let s = idx.searcher()?;
            let found = s.search(&search::query_for(&idx, query)?, &tantivy::collector::DocSetCollector)?;
            let mut found: Vec<DocAddress> = found.into_iter().collect();
            found.sort_unstable();
            found.truncate(left);
            left -= found.len();
            for part in found.chunks(1000) {
                let mut ops = Vec::with_capacity(part.len());
                for a in part {
                    let (id, source) = storage::stored(&s, &idx.fields, *a)?;
                    ops.push(Op::Index { id: Some(id), source, create });
                }
                for r in ingest::write(&app.engine, dest, b["dest"]["pipeline"].as_str(), ops)? {
                    match r {
                        Ok((_, Outcome::Created)) => created += 1,
                        Ok((_, Outcome::Updated)) => updated += 1,
                        Ok(_) => {}
                        Err(e) => match to_es(&e) {
                            e if e.status == 409 => conflicts += 1,
                            e => failures.push(error_json(&e)),
                        },
                    }
                }
                if !failures.is_empty() {
                    break;
                }
            }
        }
        if created + updated > 0 {
            self.after_write(&*app.engine.write_target(dest)?)?;
        }
        failures.truncate(100);
        ok(json!({
            "took": t.elapsed().as_millis() as u64, "timed_out": false, "total": created + updated + conflicts + failures.len(),
            "created": created, "updated": updated, "version_conflicts": conflicts, "failures": failures
        }))
    }

    fn after_write(&self, idx: &Idx) -> Result<()> {
        match self.param("refresh") {
            Some("" | "true" | "wait_for") => idx.refresh(),
            _ => Ok(()),
        }
    }

    fn write_doc(&self, app: &App, index: &str, id: Option<&str>, create: bool) -> Result<Reply> {
        let source = self.text()?.trim().to_string();
        self.one(app, index, Op::Index { id: id.map(str::to_string), source, create })
    }

    fn one(&self, app: &App, index: &str, op: Op) -> Result<Reply> {
        if self.param("if_seq_no").is_some() || self.param("version").is_some() {
            return Err(EsError::bad(
                "illegal_argument_exception",
                "optimistic concurrency control is not supported",
            )
            .into());
        }
        let r = ingest::write(&app.engine, index, self.param("pipeline"), vec![op])?.pop().unwrap()?;
        let idx = app.engine.write_target(index)?;
        self.after_write(&idx)?;
        let status = match r.1 {
            Outcome::Created => 201,
            Outcome::NotFound => 404,
            _ => 200,
        };
        with(status, result_json(&idx.name, &r.0, r.1))
    }

    fn bulk(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let t = Instant::now();
        let mut lines = self.text()?.split('\n').map(str::trim).filter(|l| !l.is_empty());
        /// Position in the request, action name, operation.
        type Items = Vec<(usize, &'static str, Op)>;
        let mut groups: Vec<((String, Option<String>), Items)> = Vec::new();
        let mut index_of: HashMap<(String, Option<String>), usize> = HashMap::new();
        let mut n = 0;
        while let Some(l) = lines.next() {
            let bad = |m: String| EsError::bad("illegal_argument_exception", m);
            let a: Map<String, Value> = serde_json::from_str(l)
                .map_err(|e| bad(format!("Malformed action/metadata line [{}]: {e}", n + 1)))?;
            let Some((name, meta)) = a.iter().next() else {
                return Err(bad("empty action line".into()).into());
            };
            let s = |k: &str| match meta.get(k) {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                _ => None,
            };
            let Some(index) = s("_index").or_else(|| default.map(str::to_string)) else {
                return Err(EsError::bad("action_request_validation_exception", "index is missing").into());
            };
            let id = s("_id");
            let name = match name.as_str() {
                "index" => "index",
                "create" => "create",
                "update" => "update",
                "delete" => "delete",
                o => {
                    return Err(bad(format!(
                        "Unknown action [{o}], expected index, create, update or delete"
                    ))
                    .into())
                }
            };
            let mut body = || {
                lines
                    .next()
                    .ok_or_else(|| bad("The bulk request must be terminated by a newline [\\n]".into()))
            };
            let need = |id: Option<String>| {
                id.ok_or_else(|| EsError::bad("action_request_validation_exception", "id is missing"))
            };
            let op = match name {
                "delete" => Op::Delete { id: need(id)? },
                "update" => {
                    let b = body()?;
                    Op::Update {
                        id: need(id)?,
                        body: serde_json::from_str(b).map_err(|e| bad(e.to_string()))?,
                    }
                }
                _ => Op::Index { id, source: body()?.to_string(), create: name == "create" },
            };
            let key = (index, s("pipeline").or_else(|| self.param("pipeline").map(str::to_string)));
            let g = *index_of.entry(key).or_insert_with_key(|k| {
                groups.push((k.clone(), vec![]));
                groups.len() - 1
            });
            groups[g].1.push((n, name, op));
            n += 1;
        }
        if n == 0 {
            return Err(EsError::bad("action_request_validation_exception", "no requests added").into());
        }
        let mut items: Vec<Value> = vec![Value::Null; n];
        let mut errors = false;
        for ((index, pipe), ops) in groups {
            let (mut pos, mut list) = (Vec::new(), Vec::new());
            for (i, name, op) in ops {
                pos.push((
                    i,
                    name,
                    match &op {
                        Op::Index { id, .. } => id.clone(),
                        Op::Update { id, .. } | Op::Delete { id } => Some(id.clone()),
                    },
                ));
                list.push(op);
            }
            let fail = |id: &Option<String>, e: &anyhow::Error| {
                let e = to_es(e);
                json!({"_index": index, "_id": id, "status": e.status, "error": error_json(&e)})
            };
            match ingest::write(&app.engine, &index, pipe.as_deref(), list) {
                Ok(res) => {
                    for ((i, name, id), r) in pos.into_iter().zip(res) {
                        let v = match r {
                            Ok((id, o)) => {
                                let mut v = result_json(&index, &id, o);
                                v["status"] = json!(match o {
                                    Outcome::Created => 201,
                                    Outcome::NotFound => 404,
                                    _ => 200,
                                });
                                v
                            }
                            Err(e) => {
                                errors = true;
                                fail(&id, &e)
                            }
                        };
                        items[i] = json!({ name: v });
                    }
                    self.after_write(&*app.engine.write_target(&index)?)?;
                }
                Err(e) => {
                    errors = true;
                    pos.into_iter().for_each(|(i, name, id)| items[i] = json!({ name: fail(&id, &e) }));
                }
            }
        }
        ok(json!({"took": t.elapsed().as_millis() as u64, "errors": errors, "items": items}))
    }

    fn ttl(&self, k: &str) -> Result<Duration> {
        let v = self.param(k).map(str::to_string).or(self.json()?[k].as_str().map(str::to_string));
        match v.as_deref().and_then(crate::dates::parse_duration) {
            Some(ms) => Ok(Duration::from_millis(ms.clamp(1, 86_400_000) as u64)),
            None => Err(EsError::bad(
                "illegal_argument_exception",
                format!("[{k}] must be a duration such as 1m"),
            )
            .into()),
        }
    }

    fn search(&self, app: &App, index: &str) -> Result<Reply> {
        let b = self.search_body()?;
        if self.param("scroll").is_some() {
            return self.scroll_start(app, index, b);
        }
        raw(200, self.run_search(app, index, &b)?)
    }

    fn run_search(&self, app: &App, index: &str, b: &Value) -> Result<String> {
        let req = Request::parse(b)?;
        if let Some(id) = b["pit"]["id"].as_str() {
            let snap = {
                let mut p = app.pits.lock();
                let Some(c) = p.get_mut(id) else {
                    return Err(EsError::new(
                        404,
                        "search_context_missing_exception",
                        format!("No search context found for id [{id}]"),
                    )
                    .into());
                };
                c.expires = Instant::now() + c.ttl;
                c.state.clone()
            };
            return Ok(search::run(&snap, &req)?.to_json(&format!("\"pit_id\":{},", json!(id))));
        }
        let snap = search::snapshot(self.indices(app, index)?)?;
        let r = search::run(&snap, &req)?;
        let mut s = r.to_json("");
        if self.flag("rest_total_hits_as_int") {
            s = s.replacen(
                &format!("\"total\":{{\"value\":{},\"relation\":\"eq\"}}", r.total),
                &format!("\"total\":{}", r.total),
                1,
            );
        }
        Ok(s)
    }

    fn msearch(&self, app: &App, default: &str) -> Result<Reply> {
        let t = Instant::now();
        // An empty header line is allowed, so lines cannot simply be filtered.
        let lines: Vec<&str> = self.text()?.trim_end().split('\n').collect();
        let mut out = Vec::new();
        for c in lines.chunks(2) {
            let run = || -> Result<String> {
                let head: Value =
                    if c[0].trim().is_empty() { json!({}) } else { serde_json::from_str(c[0])? };
                let index = match &head["index"] {
                    Value::String(s) if !s.is_empty() => s.clone(),
                    Value::Array(a) if !a.is_empty() => {
                        a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
                    }
                    _ => default.to_string(),
                };
                let body: Value = serde_json::from_str(c.get(1).unwrap_or(&"{}"))
                    .map_err(|e| EsError::parsing(format!("bad search body: {e}")))?;
                self.run_search(app, &index, &body)
            };
            out.push(match run() {
                Ok(s) => format!("{},\"status\":200}}", &s[..s.len() - 1]),
                Err(e) => String::from_utf8(failure(&e).body)?,
            });
        }
        raw(200, format!("{{\"took\":{},\"responses\":[{}]}}", t.elapsed().as_millis(), out.join(",")))
    }

    fn scroll_start(&self, app: &App, index: &str, mut b: Value) -> Result<Reply> {
        let ttl = self.ttl("scroll")?;
        if b.get("sort").is_none() {
            b["sort"] = json!(["_doc"]);
        }
        let aggs = b.get("aggs").or_else(|| b.get("aggregations")).is_some();
        if aggs {
            return Err(EsError::bad(
                "illegal_argument_exception",
                "aggregations are not supported with scroll",
            )
            .into());
        }
        let req = Request::parse(&b)?;
        let snap = search::snapshot(self.indices(app, index)?)?;
        let addrs = search::all_matches(&snap, &req, MAX_SCROLL)?;
        let id = storage::new_id();
        let mut s = app.scrolls.lock();
        if s.len() >= MAX_CURSORS {
            return Err(
                EsError::new(429, "too_many_scroll_contexts_exception", "too many open scrolls").into()
            );
        }
        s.insert(
            id.clone(),
            Cursor {
                expires: Instant::now() + ttl,
                ttl,
                state: Scroll { snap, addrs, pos: 0, size: req.size.max(1) },
            },
        );
        self.scroll_page(&mut s, &id)
    }

    fn scroll_next(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let id = id.or(self.param("scroll_id")).or(b["scroll_id"].as_str()).unwrap_or("").to_string();
        self.scroll_page(&mut app.scrolls.lock(), &id)
    }

    fn scroll_page(&self, s: &mut HashMap<String, Cursor<Scroll>>, id: &str) -> Result<Reply> {
        let Some(c) = s.get_mut(id) else {
            return Err(EsError::new(
                404,
                "search_context_missing_exception",
                format!("No search context found for id [{id}]"),
            )
            .into());
        };
        c.expires = Instant::now() + c.ttl;
        let st = &mut c.state;
        let end = (st.pos + st.size).min(st.addrs.len());
        let r = search::fetch(&st.snap, &st.addrs[st.pos..end], st.addrs.len() as u64)?;
        st.pos = end;
        raw(200, r.to_json(&format!("\"_scroll_id\":{},", json!(id))))
    }

    fn count(&self, app: &App, index: &str) -> Result<Reply> {
        let b = self.search_body()?;
        let q = b.get("query").cloned().unwrap_or_else(|| json!({"match_all": {}}));
        let snap = search::snapshot(self.indices(app, index)?)?;
        let n = search::count(&snap, &q)?;
        ok(
            json!({"count": n, "_shards": {"total": snap.len(), "successful": snap.len(), "skipped": 0, "failed": 0}}),
        )
    }

    fn get_doc(&self, idx: &Idx, id: &str, source: &Option<Value>) -> Result<Value> {
        let Some(s) = idx.get(id)? else {
            return Ok(json!({"_index": idx.name, "_id": id, "found": false}));
        };
        let mut d = json!({"_index": idx.name, "_id": id, "_version": 1, "_seq_no": 0, "_primary_term": 1, "found": true});
        let f = SourceFilter::parse(source.as_ref());
        if f != SourceFilter::None {
            d["_source"] = f.apply(&serde_json::from_str(&s)?);
        }
        Ok(d)
    }

    fn mget(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let mut out = Vec::new();
        let docs = b["docs"].as_array().cloned().unwrap_or_default();
        let ids = b["ids"].as_array().into_iter().flatten().map(|i| json!({"_id": i}));
        for d in docs.into_iter().chain(ids) {
            let (index, id) =
                (d["_index"].as_str().or(default).unwrap_or(""), crate::event::display(&d["_id"]));
            let source = d.get("_source").cloned().or_else(|| self.source_param());
            out.push(match self.single(app, index).and_then(|i| self.get_doc(&i, &id, &source)) {
                Ok(v) => v,
                Err(e) => json!({"_index": index, "_id": id, "error": error_json(&to_es(&e))}),
            });
        }
        ok(json!({"docs": out}))
    }

    fn each_index(&self, app: &App, expr: &str, f: fn(&Idx) -> Result<()>) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        l.iter().try_for_each(|i| f(i))?;
        ok(json!({"_shards": {"total": l.len(), "successful": l.len(), "failed": 0}}))
    }

    fn mappings(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"mappings": i.mapping.read().to_json()})))
            .collect::<Map<_, _>>()
            .into())
    }

    fn settings(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"settings": settings_of(i)})))
            .collect::<Map<_, _>>()
            .into())
    }

    fn aliases(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"aliases": aliases_of(app, &i.name)})))
            .collect::<Map<_, _>>()
            .into())
    }

    fn field_caps(&self, app: &App, expr: &str) -> Result<Reply> {
        let b = self.json()?;
        let pats: Vec<String> = match (self.param("fields"), &b["fields"]) {
            (Some(f), _) => f.split(',').map(Into::into).collect(),
            (_, Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            (_, Value::String(s)) => vec![s.clone()],
            _ => vec!["*".into()],
        };
        let l = self.indices(app, expr)?;
        let mut out: BTreeMap<String, Value> = BTreeMap::new();
        let mut add = |f: &str, t: &str| {
            if pats.iter().any(|p| glob(p, f)) {
                out.entry(f.to_string()).or_insert_with(|| json!({}))[t] = json!({"type": t, "metadata_field": false, "searchable": true, "aggregatable": t != "text"});
            }
        };
        for i in &l {
            for (f, t) in &i.mapping.read().fields {
                add(f, t.es_name());
                if let crate::mapping::FieldType::Text { keyword: Some(_) } = t {
                    add(&format!("{f}.keyword"), "keyword");
                }
            }
        }
        ok(json!({"indices": l.iter().map(|i| &i.name).collect::<Vec<_>>(), "fields": out}))
    }

    fn stats(&self, app: &App, expr: &str) -> Result<Reply> {
        let mut o = Map::new();
        let (mut docs, mut bytes) = (0, 0);
        for i in self.indices(app, expr)? {
            let s = i.stats();
            docs += s.docs;
            bytes += s.bytes;
            let t = json!({"docs": {"count": s.docs, "deleted": s.deleted}, "store": {"size_in_bytes": s.bytes}, "segments": {"count": s.segments}});
            o.insert(
                i.name.clone(),
                json!({"uuid": i.uuid, "health": "green", "status": "open", "primaries": t, "total": t}),
            );
        }
        let t = json!({"docs": {"count": docs}, "store": {"size_in_bytes": bytes}});
        ok(json!({"_all": {"primaries": t, "total": t}, "indices": o}))
    }

    fn nodes(&self, app: &App) -> Result<Reply> {
        let e = &app.engine;
        ok(
            json!({"_nodes": {"total": 1, "successful": 1, "failed": 0}, "cluster_name": "pudu", "nodes": {e.cluster_uuid.as_str(): {
                "name": "pudu", "version": ES_VERSION, "roles": ["master", "data", "ingest"],
                "http": {"publish_address": e.cfg.listen},
                "process": {"mem": {"resident_in_bytes": memory().0}}
            }}}),
        )
    }

    fn status(&self, app: &App) -> Result<Reply> {
        use std::sync::atomic::Ordering::Relaxed;
        let e = &app.engine;
        let all = e.all();
        let (mut docs, mut bytes) = (0, 0);
        for i in &all {
            let s = i.stats();
            docs += s.docs;
            bytes += s.bytes;
        }
        let pipes: Vec<Value> = app.pipelines.lock().iter().map(|p| json!({
            "name": p.name, "path": p.path.to_string_lossy(), "received": p.stats.received.load(Relaxed),
            "stored": p.stats.stored.load(Relaxed), "rejected": p.stats.rejected.load(Relaxed),
        })).collect();
        let (rss, private) = memory();
        ok(json!({
            "version": env!("CARGO_PKG_VERSION"), "uptime_seconds": e.started.elapsed().as_secs(),
            "memory": {"resident_bytes": rss, "private_bytes": private},
            "indices": all.len(), "docs": docs, "disk_bytes": bytes, "pipelines": pipes,
            "auth": !e.cfg.auth.users.is_empty(),
            "retention": e.cfg.retention.iter().map(|r| json!({"pattern": r.pattern, "max_age": r.max_age, "max_size_mb": r.max_size_mb})).collect::<Vec<_>>(),
        }))
    }

    fn cat(&self, app: &App, rest: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        let rows: Vec<Vec<(&str, String)>> = match rest {
            ["indices", x @ ..] => {
                let mut v = Vec::new();
                for i in self.indices(app, x.first().unwrap_or(&"*"))? {
                    let s = i.stats();
                    let size = match self.param("bytes") {
                        Some("b") => s.bytes.to_string(),
                        _ => human(s.bytes),
                    };
                    v.push(vec![
                        ("health", "green".into()),
                        ("status", "open".into()),
                        ("index", i.name.clone()),
                        ("uuid", i.uuid.clone()),
                        ("pri", "1".into()),
                        ("rep", "0".into()),
                        ("docs.count", s.docs.to_string()),
                        ("docs.deleted", s.deleted.to_string()),
                        ("store.size", size.clone()),
                        ("pri.store.size", size),
                    ]);
                }
                v
            }
            ["health"] => vec![vec![
                ("cluster", "pudu".into()),
                ("status", "green".into()),
                ("node.total", "1".into()),
                ("shards", e.all().len().to_string()),
            ]],
            ["count", x @ ..] => {
                let s = search::snapshot(self.indices(app, x.first().unwrap_or(&"*"))?)?;
                vec![vec![("count", search::count(&s, &json!({"match_all": {}}))?.to_string())]]
            }
            ["aliases", ..] => e
                .state_list("aliases")
                .iter()
                .flat_map(|(a, l)| {
                    l.as_array()
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|i| vec![("alias", a.clone()), ("index", crate::event::display(&i))])
                })
                .collect(),
            ["nodes"] => vec![vec![
                ("name", "pudu".into()),
                ("version", ES_VERSION.into()),
                ("ram.current", human(memory().0)),
            ]],
            [] => {
                return Ok(Reply {
                    status: 200,
                    ctype: "text/plain",
                    body: b"/_cat/aliases\n/_cat/count\n/_cat/health\n/_cat/indices\n/_cat/nodes\n".to_vec(),
                    csp: false,
                })
            }
            _ => return Err(not_found().into()),
        };
        if self.param("format") == Some("json") {
            return ok(rows
                .into_iter()
                .map(|r| r.into_iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<_, _>>().into())
                .collect::<Vec<Value>>()
                .into());
        }
        let mut table: Vec<Vec<String>> =
            rows.iter().map(|r| r.iter().map(|c| c.1.clone()).collect()).collect();
        if self.flag("v") {
            if let Some(r) = rows.first() {
                table.insert(0, r.iter().map(|c| c.0.to_string()).collect());
            }
        }
        let width: Vec<usize> = (0..table.first().map_or(0, Vec::len))
            .map(|c| table.iter().map(|r| r[c].len()).max().unwrap_or(0))
            .collect();
        let text: String = table
            .iter()
            .map(|r| {
                let l: Vec<String> = r.iter().zip(&width).map(|(c, w)| format!("{c:<w$}")).collect();
                l.join(" ").trim_end().to_string() + "\n"
            })
            .collect();
        Ok(Reply { status: 200, ctype: "text/plain; charset=UTF-8", body: text.into_bytes(), csp: false })
    }

    /// Templates and ingest pipelines: named JSON documents.
    fn stored(&self, app: &App, m: &str, section: &str, list_key: &str, rest: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        match (m, rest) {
            ("GET", _) => {
                let pat = rest.first().unwrap_or(&"*");
                let l: Vec<(String, Value)> =
                    e.state_list(section).into_iter().filter(|(n, _)| glob(pat, n)).collect();
                if l.is_empty() && !pat.contains('*') {
                    return Err(EsError::new(
                        404,
                        "resource_not_found_exception",
                        format!("[{pat}] not found"),
                    )
                    .into());
                }
                if list_key.is_empty() {
                    return ok(l.into_iter().collect::<Map<_, _>>().into());
                }
                let l: Vec<Value> = l.into_iter().map(|(n, v)| json!({"name": n, section: v})).collect();
                ok(json!({ list_key: l }))
            }
            ("PUT" | "POST", [name]) => {
                let b = self.json()?;
                if !b.is_object() {
                    return Err(EsError::parsing("request body is required").into());
                }
                if section == "ingest_pipeline" {
                    crate::filters::Ingest::new(&b)
                        .map_err(|e| EsError::bad("parse_exception", format!("{e:#}")))?;
                }
                e.state_put(section, name, Some(b))?;
                acknowledged()
            }
            ("DELETE", [name]) => {
                if e.state_put(section, name, None)? {
                    return acknowledged();
                }
                Err(EsError::new(404, "resource_not_found_exception", format!("[{name}] not found")).into())
            }
            _ => Err(EsError::new(405, "illegal_argument_exception", "method not allowed").into()),
        }
    }

    fn simulate(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let p = match id {
            Some(id) => ingest::pipeline(&app.engine, id)?,
            None => Arc::new(
                crate::filters::Ingest::new(&b["pipeline"])
                    .map_err(|e| EsError::bad("parse_exception", format!("{e:#}")))?,
            ),
        };
        let docs = b["docs"].as_array().into_iter().flatten().map(|d| {
            match p.run(d["_source"].as_object().cloned().unwrap_or_default()) {
                Ok(Some(s)) => json!({"doc": {"_index": d.get("_index").unwrap_or(&json!("_index")), "_id": d.get("_id").unwrap_or(&json!("_id")), "_source": s}}),
                Ok(None) => Value::Null,
                Err(m) => json!({"error": {"type": "illegal_argument_exception", "reason": m}}),
            }
        });
        ok(json!({"docs": docs.collect::<Vec<_>>()}))
    }
}

fn not_found() -> EsError {
    EsError::new(404, "resource_not_found_exception", "not found")
}

fn acknowledged() -> Result<Reply> {
    ok(json!({"acknowledged": true}))
}

fn result_json(index: &str, id: &str, o: Outcome) -> Value {
    json!({
        "_index": index, "_id": id, "_version": 1, "result": o.name(),
        "_shards": {"total": 1, "successful": 1, "failed": 0}, "_seq_no": 0, "_primary_term": 1
    })
}

fn aliases_of(app: &App, index: &str) -> Value {
    let l = app.engine.state_list("aliases");
    l.into_iter()
        .filter(|(_, t)| t.as_array().is_some_and(|t| t.iter().any(|i| i == index)))
        .map(|(a, _)| (a, json!({})))
        .collect::<Map<_, _>>()
        .into()
}

fn settings_of(i: &Idx) -> Value {
    let s = i.settings.read();
    let mut o = json!({
        "number_of_shards": "1", "number_of_replicas": "0", "uuid": i.uuid, "provided_name": i.name,
        "creation_date": i.created.to_string(), "version": {"created": "8170099"}
    });
    for k in ["default_pipeline", "mapping.ignore_malformed", "mapping.total_fields.limit"] {
        if let Some(v) = setting(&s, k) {
            o[k] = v.clone();
        }
    }
    json!({ "index": o })
}

fn human(b: u64) -> String {
    let mut v = b as f64;
    for u in ["b", "kb", "mb", "gb"] {
        if v < 1024.0 {
            return if u == "b" { format!("{b}b") } else { format!("{v:.1}{u}") };
        }
        v /= 1024.0;
    }
    format!("{v:.1}tb")
}

/// Resident memory, and the part of it that is not reclaimable file cache.
pub fn memory() -> (u64, u64) {
    let s = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let get = |k: &str| {
        let l = s.lines().find_map(|l| l.strip_prefix(k))?;
        l.split_whitespace().next()?.parse::<u64>().ok().map(|k| k << 10)
    };
    (get("VmRSS:").unwrap_or(0), get("RssAnon:").unwrap_or(0))
}
