//! The HTTP API: the parts of the Elasticsearch REST API that shippers, clients, Grafana and the
//! built-in UI use.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::body::{Body, HttpBody as _};
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, Request as HttpRequest, Response as HttpResponse};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::cluster::wire::{PartAnswer, Work};
use crate::docs::Runtime;
use crate::error::EsError;
use crate::event::Event;
use crate::filters::url_decode;
use crate::halt::Waits;
use crate::mapping;
use crate::outputs::url_encode;
use crate::query::slice::{slices, Slice};
use crate::room::Taken;
use crate::search::scroll::Scroll;
use crate::search::{self, Request, Snapshot, SourceFilter};
use crate::security::{self as access, audit, rights, Users, Who};
use crate::shards;
use crate::storage::{glob, AliasAction, Check, Done, Engine, Idx, Op, Outcome, Resolved};
use crate::{ingest, lifecycle, pipeline};

mod alert;
mod analyze;
mod cluster;
mod compat;
mod door;
mod enrich;
mod explain;
mod lookup;
mod security;
mod snapshot;
mod table;

use security::{limited, Gate};

/// The Elasticsearch version whose API this follows. Clients refuse to talk to unknown ones.
pub const ES_VERSION: &str = "8.17.0";
const MAX_CURSORS: usize = 50;

/// How long other nodes keep the parts of an index that a request changes or copies page by page.
const LONG: Duration = Duration::from_secs(300);

struct Scrolling {
    snap: Arc<Snapshot>,
    /// Pages come one after the other.
    scroll: Arc<Mutex<Scroll>>,
}

/// A point in time.
struct Pit {
    snap: Arc<Snapshot>,
    /// What may be seen in it.
    sights: Option<Value>,
}

struct Cursor<T> {
    expires: Instant,
    ttl: Duration,
    state: T,
    /// See `Who::mark`. For others it is not there.
    owner: String,
}

pub struct App {
    pub engine: Arc<Engine>,
    pub users: Users,
    pub audit: Option<audit::Audit>,
    pub pipelines: Mutex<Vec<pipeline::Running>>,
    scrolls: Mutex<HashMap<String, Cursor<Scrolling>>>,
    pits: Mutex<HashMap<String, Cursor<Pit>>>,
    /// Results of requests that did not want to wait for them: whose, what, and the result.
    tasks: Mutex<BTreeMap<u64, (String, String, Value)>>,
    /// Finished asynchronous searches.
    kept: Mutex<HashMap<String, compat::Kept>>,
    /// The rest of what SQL found, see `table::Rest`.
    tables: Mutex<HashMap<String, Cursor<table::Paged>>>,
    /// The last run of each alert rule.
    lasts: Mutex<crate::alerts::Lasts>,
    /// Held while the state of a rule is read, changed and stored.
    alerting: Mutex<()>,
    /// Large bodies being processed at once are what could exhaust memory.
    slots: tokio::sync::Semaphore,
    /// In a cluster, writes may have to wait for other nodes. Some slots are left for the rest.
    writes: tokio::sync::Semaphore,
    /// Kilobytes of request bodies that may be in memory at once.
    bodies: tokio::sync::Semaphore,
    bodies_kb: u32,
    /// The same for those who are not known yet.
    lobby: tokio::sync::Semaphore,
    pub jobs: Arc<crate::snapshots::jobs::Jobs>,
    /// The enrich policies that this node executes.
    enriching: Mutex<BTreeSet<String>>,
    /// For threads that go on after the request that started them.
    me: Weak<App>,
}

impl App {
    pub fn new(engine: Arc<Engine>) -> Result<Arc<App>> {
        let users = Users::new(engine.clone())?;
        let node = engine.cfg.cluster.as_ref().map_or("pudu", |c| &c.name).to_string();
        let audit = engine.cfg.auth.audit.clone();
        let audit = audit.map(|a| audit::Audit::new(a, &engine.cfg.data, node)).transpose()?;
        let bodies_kb = (crate::config::available_memory() / 32).clamp(4 << 20, 256 << 20) as u32 >> 10;
        Ok(Arc::new_cyclic(|me| App {
            users,
            audit,
            engine,
            pipelines: Mutex::new(vec![]),
            scrolls: Mutex::new(HashMap::new()),
            pits: Mutex::new(HashMap::new()),
            tasks: Mutex::default(),
            kept: Mutex::default(),
            tables: Mutex::default(),
            lasts: Mutex::default(),
            alerting: Mutex::default(),
            slots: tokio::sync::Semaphore::new(16),
            writes: tokio::sync::Semaphore::new(12),
            bodies: tokio::sync::Semaphore::new(bodies_kb as usize),
            bodies_kb,
            lobby: tokio::sync::Semaphore::new(4 << 10),
            jobs: Default::default(),
            enriching: Mutex::default(),
            me: me.clone(),
        }))
    }

    pub fn me(&self) -> Option<Arc<App>> {
        self.me.upgrade()
    }

    /// Puts the text of a stored script where a search only has its id.
    fn inline_all(&self, v: &mut Value) -> Result<()> {
        match v {
            Value::Object(_) => {
                self.inline(v)?;
                v.as_object_mut().unwrap().values_mut().try_for_each(|v| self.inline_all(v))
            }
            Value::Array(a) => a.iter_mut().try_for_each(|v| self.inline_all(v)),
            _ => Ok(()),
        }
    }

    /// The same for the script of a request.
    fn inline(&self, body: &mut Value) -> Result<()> {
        if let Some(s) = body.get_mut("script") {
            crate::script::event::inline(s, |id| self.engine.state_get("script", id))
                .map_err(|m| EsError::bad("illegal_argument_exception", m))?;
        }
        Ok(())
    }

    /// Handles a request of the server to itself. Fails unless the status is a good one.
    pub fn call(&self, method: &str, uri: &str, body: &Value) -> Result<Value> {
        let method = Method::from_bytes(method.as_bytes())?;
        let (path, query) = uri.split_once('?').map_or((uri, None), |(p, q)| (p, Some(q)));
        let body = if body.is_null() { vec![] } else { body.to_string().into_bytes() };
        let c = Call::new(&method, path, query, &HeaderMap::new(), &body, usize::MAX / 4, Who::system())?;
        let r = c.route(self)?;
        Ok(serde_json::from_slice(&r.body).unwrap_or(Value::Null))
    }

    /// Carries out what lifecycle policies and retention rules ask for.
    pub fn run_lifecycle(&self) {
        if !self.leads() {
            return;
        }
        self.tidy_copies();
        let jobs = match lifecycle::jobs(&self.engine, crate::dates::now_ms()) {
            Ok(j) => j,
            Err(e) => return eprintln!("error: lifecycle: {e:#}"),
        };
        for j in jobs {
            match self.call(j.method, &j.path, &j.body) {
                Ok(_) if j.why.is_empty() => {}
                Ok(_) => eprintln!("lifecycle: {} {} ({})", j.method, j.path, j.why),
                Err(e) => eprintln!("error: lifecycle: {} {}: {e:#}", j.method, j.path),
            }
        }
    }

    pub fn expire_cursors(&self) {
        let now = Instant::now();
        self.scrolls.lock().retain(|_, c| c.expires > now);
        self.pits.lock().retain(|_, c| c.expires > now);
        self.kept.lock().retain(|_, k| k.expires > now);
        self.tables.lock().retain(|_, c| c.expires > now);
        crate::query::slice::tidy();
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
    /// Other headers.
    more: Vec<(&'static str, String)>,
}

fn ok(v: Value) -> Result<Reply> {
    with(200, v)
}

fn with(status: u16, v: Value) -> Result<Reply> {
    raw(status, v.to_string())
}

fn raw(status: u16, s: String) -> Result<Reply> {
    Ok(Reply { status, ctype: "application/json", body: s.into_bytes(), csp: false, more: vec![] })
}

/// A query for one slice, if that is what is asked for.
fn sliced(query: &Value, slice: Option<&Value>) -> Result<Value> {
    slice.map_or(Ok(query.clone()), |s| Ok(Slice::parse(s)?.within(query)))
}

/// How long something is kept: the value of the option `k`.
fn alive(k: &str, v: &str) -> Result<Duration> {
    const DAY: i64 = 86_400_000;
    let m = match crate::dates::parse_duration(v) {
        Some(ms) if ms <= DAY => return Ok(Duration::from_millis(ms.max(1) as u64)),
        Some(_) => format!("Keep alive for request ({v}) is too large. It must be less than (1d)."),
        None => format!(
            "failed to parse setting [{k}] with value [{v}] as a time value: unit is missing or unrecognized"
        ),
    };
    Err(EsError::bad("illegal_argument_exception", m).into())
}

/// A scroll or point in time that is over, was closed, never was or belongs to somebody else.
fn gone(id: &str) -> EsError {
    EsError::new(404, "search_context_missing_exception", format!("No search context found for id [{id}]"))
}

fn error_json(e: &EsError) -> Value {
    let mut v = json!({"type": e.kind, "reason": e.reason});
    if e.kind == "index_not_found_exception" {
        let name = e.reason.split(['[', ']']).nth(1).unwrap_or_default();
        v["resource.type"] = json!("index_or_alias");
        v["resource.id"] = json!(name);
        v["index_uuid"] = json!("_na_");
        v["index"] = json!(name);
    }
    v
}

fn to_es(e: &anyhow::Error) -> EsError {
    EsError::of(e)
}

fn failure(e: &anyhow::Error) -> Reply {
    let e = to_es(e);
    let j = error_json(&e);
    let mut err = j.clone();
    err["root_cause"] = json!([j]);
    with(e.status, json!({"error": err, "status": e.status})).unwrap()
}

/// Reads a body of about `len` bytes; `None` when it is longer than `limit` or broken off.
pub async fn read_body(mut body: Body, len: usize, limit: usize) -> Option<Vec<u8>> {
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
    if parts.uri.path().starts_with(crate::cluster::http::PATH) {
        // Not held up by anything clients do, or nodes would wait for each other.
        if let Some(c) = app.engine.cluster() {
            return c.answer(parts, body).await;
        }
    }
    let head = parts.method == Method::HEAD;
    let get = |h| parts.headers.get(h).and_then(|v: &header::HeaderValue| v.to_str().ok());
    // The user interface has a page to log in, so browsers must not show their own.
    let quiet = parts.headers.contains_key(door::UI);
    let tries = parts.headers.contains_key(header::AUTHORIZATION) || parts.uri.path() == "/_pudu/login";
    let limit = app.engine.cfg.storage.max_body_mb << 20;
    let reply = 'r: {
        let host = get(header::HOST).unwrap_or("");
        if !app.users.is_on() && !known_host(host, &app.engine.cfg.auth.allowed_hosts) {
            let m =
                format!("unknown host name {host:?}: add it to auth.allowed_hosts, or configure auth.users");
            break 'r failure(&EsError::new(403, "security_exception", m).into());
        }
        // A page of another site may send requests from the browser of a user, but cannot set
        // these headers right.
        let changes = parts.method != Method::GET && !head;
        let origin = get(header::ORIGIN);
        if changes && origin.is_some_and(|o| o.split("://").nth(1) != Some(host)) {
            let e = EsError::new(403, "security_exception", "cross-origin requests are not allowed");
            break 'r failure(&e.into());
        }
        let at_the_door = door::is_open(&parts.method, parts.uri.path());
        let mut who = Who::system();
        if !at_the_door {
            let (auth, cookies) = (get(header::AUTHORIZATION), get(header::COOKIE));
            if changes && auth.is_none() && cookies.is_some() && origin.is_none() && app.users.is_on() {
                let m = "a request with a session cookie that changes something needs an Origin header";
                break 'r failure(&EsError::new(403, "security_exception", m).into());
            }
            let (a, auth, cookies) = (app.clone(), auth.map(str::to_string), cookies.map(str::to_string));
            // Hashing a password takes a while and must not hold up other requests.
            let r = tokio::task::spawn_blocking(move || a.users.check(auth.as_deref(), cookies.as_deref()));
            who = match r.await.unwrap_or_else(|_| Err(Default::default())) {
                Ok(w) => w,
                Err(r) => break 'r door::refused(&app, &parts, &r),
            };
        }
        let writes = changes && !only_reads(parts.uri.path());
        let _write = match app.engine.cfg.cluster {
            Some(_) if writes => Some(app.writes.acquire().await),
            _ => None,
        };
        // Those who are not known yet must not keep others from their work.
        let _slot = if at_the_door { None } else { Some(app.slots.acquire().await) };
        let len = get(header::CONTENT_LENGTH).and_then(|l| l.parse().ok()).unwrap_or(1 << 20);
        // Logs shrink to a tenth when compressed.
        let factor = if get(header::CONTENT_ENCODING).is_some() { 10 } else { 1 };
        // Whoever is not known yet has little to say.
        let limit = if at_the_door { limit.min(64 << 10) } else { limit };
        let _room;
        let read = if at_the_door {
            // They wait for each other, and only for those who say quickly what they want.
            _room = app.lobby.acquire_many((len.min(limit) >> 10).max(1) as u32).await;
            let Ok(r) = tokio::time::timeout(Duration::from_secs(5), read_body(body, len, limit)).await
            else {
                let m = "the request body did not come in time";
                break 'r failure(&EsError::new(408, "timeout_exception", m).into());
            };
            r
        } else {
            let kb = ((len.min(limit) * factor) >> 10).min(app.bodies_kb as usize) as u32;
            _room = app.bodies.acquire_many(kb).await;
            read_body(body, len, limit).await
        };
        let body = match read {
            Some(b) => b,
            None => {
                let m = format!("the request body is larger than {} MB (storage.max_body_mb)", limit >> 20);
                break 'r failure(&EsError::new(413, "content_too_long_exception", m).into());
            }
        };
        let a = app.clone();
        // If a client hangs up, this whole function ends at the next `await`. What a request changes is
        // done to the end nevertheless.
        let mut waits = Waits::new(&app.engine.server);
        let halt = if writes { Default::default() } else { waits.halt.clone() };
        let r = tokio::task::spawn_blocking(move || {
            let call = || {
                if at_the_door {
                    return door::answer(&a, &parts, &body);
                }
                let c = Call::new(
                    &parts.method,
                    parts.uri.path(),
                    parts.uri.query(),
                    &parts.headers,
                    &body,
                    limit,
                    who.clone(),
                )?;
                c.shaped(c.route(&a)?)
            };
            access::all_denied();
            let call = std::panic::AssertUnwindSafe(|| halt.work(call));
            let r = match std::panic::catch_unwind(call) {
                Ok(r) => r.unwrap_or_else(|e| failure(&e)),
                Err(_) => failure(&anyhow::anyhow!("a bug made this request fail, see the server log")),
            };
            if !at_the_door {
                door::note(&a, &parts, &who, writes, r.status);
            }
            r
        })
        .await;
        waits.done = true;
        r.unwrap_or_else(|_| failure(&anyhow::anyhow!("server is shutting down")))
    };
    if reply.status == 401 && tries {
        // Makes it slow to try many passwords, without keeping anything busy.
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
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
    if reply.status == 401 && !quiet {
        r = r.header(header::WWW_AUTHENTICATE, "Basic realm=\"pudu\", charset=\"UTF-8\"");
    }
    for (k, v) in reply.more {
        r = r.header(k, v);
    }
    r.body(if head { Body::empty() } else { reply.body.into() }).unwrap_or_default()
}

/// Whether something that is not a GET only looks, going by its path.
fn only_reads(path: &str) -> bool {
    path.starts_with("/_query")
        || path.starts_with("/_sql")
        || path.split('/').any(|p| {
            matches!(
                p,
                "_search"
                    | "_msearch"
                    | "_async_search"
                    | "_knn_search"
                    | "_count"
                    | "_mget"
                    | "_pit"
                    | "_field_caps"
                    | "_explain"
                    | "_validate"
                    | "_terms_enum"
            )
        })
}

struct Call<'a> {
    method: Method,
    path: Vec<String>,
    params: BTreeMap<String, String>,
    body: std::borrow::Cow<'a, [u8]>,
    who: Arc<Who>,
}

impl<'a> Call<'a> {
    fn new(
        m: &Method,
        path: &str,
        query: Option<&str>,
        h: &HeaderMap,
        body: &'a [u8],
        limit: usize,
        who: Arc<Who>,
    ) -> Result<Call<'a>> {
        let dec = |s: &str, plus| {
            url_decode(s, plus)
                .ok_or_else(|| EsError::bad("illegal_argument_exception", format!("bad escape in [{s}]")))
        };
        let path: Vec<String> =
            path.split('/').filter(|s| !s.is_empty()).map(|s| dec(s, false)).collect::<Result<_, _>>()?;
        let mut params = BTreeMap::new();
        for p in query.unwrap_or("").split('&').filter(|p| !p.is_empty()) {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            params.insert(dec(k, true)?, dec(v, true)?);
        }
        if path.first().is_some_and(|p: &String| matches!(p.as_str(), "_query" | "_sql")) {
            // Tables have several forms.
            let accept = h.get(header::ACCEPT).and_then(|v| v.to_str().ok()).unwrap_or("");
            let kinds = [("text/csv", "csv"), ("text/tab-separated-values", "tsv"), ("text/plain", "txt")];
            if let Some((_, f)) = kinds.iter().find(|k| accept.starts_with(k.0)) {
                params.entry("format".into()).or_insert_with(|| f.to_string());
            }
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
        Ok(Call { method: m.clone(), path, params, body: out, who })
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

    /// The indices that an expression stands for, for requests that are not about their documents.
    fn indices(&self, app: &App, expr: &str) -> Result<Vec<Arc<Idx>>> {
        Ok(self.look(app, expr)?.list)
    }

    /// The search body, with the URL parameters that can replace parts of it.
    /// The body of a request with a query, which can also be a parameter.
    fn query_body(&self, app: &App) -> Result<Value> {
        let mut b = self.json()?;
        app.inline_all(&mut b)?;
        let named = self.path.first().filter(|i| !i.starts_with('_') || *i == "_all");
        let pit = b["pit"]["id"].as_str().map(str::to_string);
        self.look_up(app, &mut b, || self.around(app, pit.as_deref(), named.map_or("*", |i| i)))?;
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
        Ok(b)
    }

    fn search_body(&self, app: &App) -> Result<Value> {
        let mut b = self.query_body(app)?;
        let Some(o) = b.as_object_mut() else { return Ok(b) };
        for k in ["size", "from", "timeout"] {
            if let Some(v) = self.param(k) {
                o.insert(k.into(), json!(v));
            }
        }
        if let Some(t) = self.param("track_total_hits") {
            o.insert("track_total_hits".into(), serde_json::from_str(t).unwrap_or(json!(true)));
        }
        if let Some(s) = self.param("sort") {
            o.insert("sort".into(), s.split(',').map(|s| json!(s)).collect());
        }
        if let Some(f) = self.source_param() {
            o.insert("_source".into(), f);
        }
        if self.flag("include_named_queries_score") {
            o.insert(search::NAMED_SCORES.into(), json!(true));
        }
        if let Some(s) = self.suggestion()? {
            o.insert("suggest".into(), s);
        }
        Ok(b)
    }

    /// One `term` suggester can be asked for with parameters.
    fn suggestion(&self) -> Result<Option<Value>> {
        let wrong = |m: String| EsError::bad("illegal_argument_exception", m);
        let Some(field) = self.param("suggest_field") else {
            return match ["suggest_text", "suggest_size", "suggest_mode"]
                .iter()
                .find(|k| self.param(k).is_some())
            {
                Some(k) => {
                    let m = format!(
                        "request [/{}] contains parameters [{k}] but missing 'suggest_field' parameter.",
                        self.path.join("/")
                    );
                    Err(wrong(m).into())
                }
                None => Ok(None),
            };
        };
        let Some(text) = self.param("suggest_text").or(self.param("q")) else {
            return Err(wrong("[suggest_field] needs [suggest_text] or [q]".into()).into());
        };
        let mut o = json!({"field": field, "suggest_mode": self.param("suggest_mode").unwrap_or("missing")});
        if let Some(n) = self.param("suggest_size") {
            o["size"] = json!(n);
        }
        Ok(Some(json!({ field: {"text": text, "term": o} })))
    }

    fn source_param(&self) -> Option<Value> {
        let l = |k: &str| self.param(k).map(|v| json!(v.split(',').collect::<Vec<_>>()));
        match (l("_source_includes"), l("_source_excludes")) {
            (None, None) => self.param("_source").map(|v| json!(v)),
            (i, e) => Some(json!({"includes": i.unwrap_or(json!([])), "excludes": e.unwrap_or(json!([]))})),
        }
    }

    fn route(&self, app: &App) -> Result<Reply> {
        let p: Vec<&str> = self.path.iter().map(String::as_str).collect();
        // HEAD is answered like GET, the body is dropped later.
        let m = if self.method == Method::HEAD { "GET" } else { self.method.as_str() };
        self.authorize(m, &p)?;
        let c = app.engine.cluster();
        if let Some(r) = c.as_ref().and_then(|c| self.elsewhere(c, m, &p)) {
            return r;
        }
        match self.gate(app, m, &p)? {
            Gate::Go => {}
            Gate::Nothing if m == "GET" => return ok(json!({"data_streams": []})),
            Gate::Nothing => return acknowledged(),
            Gate::Only(names) => {
                let mut path = self.path.clone();
                path.truncate(3);
                path.resize(path.len().max(2), String::new());
                path[1] = names;
                let (method, params) = (self.method.clone(), self.params.clone());
                let body = std::borrow::Cow::Borrowed(&*self.body);
                let c = Call { method, path, params, body, who: self.who.clone() };
                let p: Vec<&str> = c.path.iter().map(String::as_str).collect();
                return c.carry_out(app, m, &p);
            }
        }
        self.carry_out(app, m, &p)
    }

    /// Does what a request asks for, after it is clear that it may.
    fn carry_out(&self, app: &App, m: &str, p: &[&str]) -> Result<Reply> {
        self.may_enrich(app, m, p)?;
        if let Some(c) = app.engine.cluster() {
            if let Some(r) = self.everywhere(app, &c, m, p) {
                return r;
            }
        } else if let Some(r) = self.entry_only(app, m, p) {
            return r;
        }
        let r = self.compat(app, m, p).or_else(|| self.snapshots(app, m, p));
        let r = r.or_else(|| self.tables(app, m, p)).or_else(|| self.enrich(app, m, p));
        if let Some(r) = r.or_else(|| self.security(app, m, p)) {
            return r;
        }
        let e = &app.engine;
        match (m, p) {
            ("GET", []) => ok(json!({
                "name": "pudu", "cluster_name": "pudu", "cluster_uuid": e.cluster_uuid(),
                "version": {
                    "number": ES_VERSION, "build_flavor": "default", "build_type": "tar", "build_hash": "pudu",
                    "build_date": "2024-01-01T00:00:00.000Z", "build_snapshot": false, "lucene_version": "9.12.0",
                    "minimum_wire_compatibility_version": "7.17.0", "minimum_index_compatibility_version": "7.0.0",
                    "pudu": env!("CARGO_PKG_VERSION")
                },
                "tagline": "You Know, for Search"
            })),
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
                let mine = self.who.mark();
                let gone = ids.iter().filter(|i| s.get(*i).is_some_and(|c| c.owner == mine)).cloned();
                let gone: Vec<_> = gone.collect::<Vec<_>>().iter().filter_map(|i| s.remove(i)).collect();
                drop(s);
                gone.iter().for_each(|c| c.state.snap.close());
                ok(json!({"succeeded": true, "num_freed": gone.len()}))
            }
            ("POST", [i, "_pit"]) => {
                let ttl = self.ttl("keep_alive")?;
                let Resolved { list, sights } = self.look(app, i)?;
                let mut snap = search::snapshot(e, list)?;
                snap.keep(ttl)?;
                let (n, state) = (snap.len(), Pit { snap: Arc::new(snap), sights });
                let id = app.own_id();
                let mut p = app.pits.lock();
                if p.len() >= MAX_CURSORS {
                    return Err(
                        EsError::new(429, "too_many_pits_exception", "too many open points in time").into()
                    );
                }
                let owner = self.who.mark();
                p.insert(id.clone(), Cursor { expires: Instant::now() + ttl, ttl, state, owner });
                ok(json!({"id": id, "_shards": {"total": n, "successful": n, "skipped": 0, "failed": 0}}))
            }
            ("DELETE", ["_pit"]) => {
                let b = self.json()?;
                let id = b["id"].as_str().unwrap_or("");
                let mut p = app.pits.lock();
                let mine = p.get(id).is_some_and(|c| c.owner == self.who.mark());
                let old = if mine { p.remove(id) } else { None };
                drop(p);
                old.iter().for_each(|c| c.state.snap.close());
                ok(json!({"succeeded": true, "num_freed": old.iter().len()}))
            }
            ("GET" | "POST", ["_count"]) => self.count(app, "*"),
            ("GET" | "POST", [i, "_count"]) => self.count(app, i),
            ("GET" | "POST", [i, "_explain", id]) => self.explain(app, i, id),
            ("GET" | "POST", ["_validate", "query"]) => self.validate(app, "*"),
            ("GET" | "POST", [i, "_validate", "query"]) => self.validate(app, i),
            ("GET" | "POST", [i, "_terms_enum"]) => self.terms_enum(app, i),
            ("POST", [i, "_delete_by_query"]) => self.delete_by_query(app, i),
            ("POST", [i, "_update_by_query"]) => self.update_by_query(app, i),
            ("GET", ["_tasks", id]) => self.task(app, id),
            ("GET", ["_tasks"]) => ok(json!({"nodes": {}})),

            ("PUT" | "POST", [i, "_doc", id]) => {
                self.write_doc(app, i, Some(id), self.param("op_type") == Some("create"))
            }
            ("POST", [i, "_doc"]) => self.write_doc(app, i, None, false),
            ("PUT" | "POST", [i, "_create", id]) => self.write_doc(app, i, Some(id), true),
            ("POST", [i, "_update", id]) => {
                let mut body = self.json()?;
                app.inline(&mut body)?;
                let op = Op::Update { id: id.to_string(), body, check: self.check()? };
                self.one(app, i, op)
            }
            ("DELETE", [i, "_doc", id]) => {
                if e.resolve(i, true)?.is_empty() {
                    return Err(EsError::index_not_found(i).into());
                }
                self.one(app, i, Op::Delete { id: id.to_string(), check: self.check()? })
            }
            ("GET", [i, "_doc", id]) => {
                let (idx, sights) = self.single(app, i)?;
                self.check_routing(app, i, Some(id))?;
                let doc = self.docs(app, &[(idx.clone(), id, sights)])?.remove(0);
                let d = Self::show_doc(&idx, id, doc, &self.source_param())?;
                with(if d["found"] == true { 200 } else { 404 }, d)
            }
            ("GET", [i, "_source", id]) => {
                let (idx, sights) = self.single(app, i)?;
                self.check_routing(app, i, Some(id))?;
                let filter = SourceFilter::parse(self.source_param().as_ref());
                if filter == SourceFilter::None {
                    let m = "Validation Failed: 1: fetching source can not be disabled;";
                    return Err(EsError::bad("action_request_validation_exception", m).into());
                }
                match self.docs(app, &[(idx, id, sights)])?.remove(0) {
                    Some(d) if d.source.is_empty() => Err(EsError::new(
                        404,
                        "resource_not_found_exception",
                        format!("Source not found [{i}]/[{id}]"),
                    )
                    .into()),
                    Some(d) if filter.needs_parsing() => ok(filter.apply(&serde_json::from_str(&d.source)?)),
                    Some(d) => raw(200, d.source),
                    None => Err(EsError::new(
                        404,
                        "resource_not_found_exception",
                        format!("Document not found [{i}]/[{id}]"),
                    )
                    .into()),
                }
            }
            ("GET" | "POST", ["_mget"]) => self.mget(app, None),
            ("GET" | "POST", [i, "_mget"]) => self.mget(app, Some(i)),

            ("GET", ["_cat", rest @ ..]) => self.cat(app, rest),
            ("GET", ["_pudu", "status"]) => self.status(app),
            ("POST", ["_pudu", "lifecycle"]) => {
                app.run_lifecycle();
                acknowledged()
            }
            (_, ["_pudu", "alert", rest @ ..]) => self.alert(app, m, rest),
            ("GET", ["_pudu", "saved", kind]) => ok(json!(e.state_list(&format!("saved_{kind}")))),
            ("PUT", ["_pudu", "saved", kind @ ("dashboard" | "search"), id]) => {
                e.state_put(&format!("saved_{kind}"), id, Some(self.json()?))?;
                ok(json!({"acknowledged": true}))
            }
            ("POST", ["_pudu", "import", "kibana"]) => {
                let found = crate::kibana::import(self.text()?)?;
                for (id, d) in &found.dashboards {
                    e.state_put("saved_dashboard", id, Some(d.clone()))?;
                }
                let dashboards = found.dashboards.iter().map(|(id, d)| {
                    let panels = d["panels"].as_array().map_or(0, Vec::len);
                    json!({"id": id, "title": d["title"], "panels": panels})
                });
                let notes = found.notes.iter().map(|n| {
                    json!({"dashboard": n.dashboard, "panel": n.panel, "text": n.text, "skipped": n.skipped})
                });
                ok(json!({"dashboards": dashboards.collect::<Vec<_>>(), "notes": notes.collect::<Vec<_>>()}))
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
            ("POST", ["_forcemerge"]) => self.force_merge(app, "*"),
            ("POST", [i, "_forcemerge"]) => self.force_merge(app, i),
            ("GET", ["_stats", ..]) => self.stats(app, ""),
            ("GET", [i, "_stats", ..]) => self.stats(app, i),

            ("GET", ["_mapping" | "_mappings"]) => self.mappings(app, ""),
            ("GET", [i, "_mapping" | "_mappings"]) => self.mappings(app, i),
            ("GET", ["_mapping" | "_mappings", "field", f]) => self.field_mappings(app, "", f),
            ("GET", [i, "_mapping" | "_mappings", "field", f]) => self.field_mappings(app, i, f),
            ("PUT" | "POST", [i, "_mapping" | "_mappings"]) => {
                let b = self.json()?;
                self.indices(app, i)?.iter().try_for_each(|x| x.put_mapping(&b))?;
                acknowledged()
            }
            ("GET", ["_settings"]) => self.settings(app, ""),
            ("GET", [i, "_settings", ..]) => self.settings(app, i),
            ("PUT", ["_settings"]) => self.put_settings(app, "*"),
            ("PUT", [i, "_settings"]) => self.put_settings(app, i),
            ("PUT", [i, "_block", b @ ("write" | "read_only" | "metadata" | "read")]) => {
                let l = self.indices(app, i)?;
                let on = json!({format!("blocks.{b}"): true});
                l.iter().try_for_each(|x| x.put_settings(&on))?;
                let l: Vec<Value> = l.iter().map(|x| json!({"name": x.name, "blocked": true})).collect();
                ok(json!({"acknowledged": true, "shards_acknowledged": true, "indices": l}))
            }
            ("GET" | "POST", ["_field_caps"]) => self.field_caps(app, "*"),
            ("GET" | "POST", [i, "_field_caps"]) => self.field_caps(app, i),
            ("GET" | "POST", ["_analyze"]) => self.analyze(app, None),
            ("GET" | "POST", [i, "_analyze"]) => self.analyze(app, Some(i)),

            ("GET", ["_alias" | "_aliases"]) => self.aliases(app, ""),
            ("GET", ["_alias", a]) => self.alias_named(app, None, a),
            ("GET", [i, "_alias" | "_aliases"]) => self.aliases(app, i),
            ("GET", [i, "_alias" | "_aliases", a]) => self.alias_named(app, Some(i), a),
            ("PUT" | "POST", [i, "_alias" | "_aliases", a]) => {
                let o = self.json()?;
                let add = |x: &Arc<Idx>| AliasAction::Add(a.to_string(), x.name.clone(), o.clone());
                e.alias_all(&self.indices(app, i)?.iter().map(add).collect::<Vec<_>>())?;
                acknowledged()
            }
            ("DELETE", [i, "_alias" | "_aliases", a]) => {
                let remove = |x: &Arc<Idx>| AliasAction::Remove(a.to_string(), x.name.clone());
                e.alias_all(&self.indices(app, i)?.iter().map(remove).collect::<Vec<_>>())?;
                acknowledged()
            }
            ("POST", ["_aliases"]) => self.change_aliases(app),

            (_, ["_index_template", rest @ ..]) => {
                self.stored(app, m, "index_template", "index_templates", rest)
            }
            (_, ["_component_template", rest @ ..]) => {
                self.stored(app, m, "component_template", "component_templates", rest)
            }
            (_, ["_template", rest @ ..]) => self.stored(app, m, "template", "", rest),
            (m, ["_scripts", id, ..]) => self.script(app, m, id),
            ("POST", ["_ingest", "pipeline", "_simulate"]) => self.simulate(app, None),
            ("POST" | "GET", ["_ingest", "pipeline", id, "_simulate"]) => self.simulate(app, Some(id)),
            (_, ["_ingest", "pipeline", rest @ ..]) => self.stored(app, m, "ingest_pipeline", "", rest),
            ("GET", ["_ilm", "status"]) => {
                let on = e.state_get("setting", "ilm").is_none_or(|v| v != false);
                ok(json!({"operation_mode": if on { "RUNNING" } else { "STOPPED" }}))
            }
            ("POST", ["_ilm", op @ ("start" | "stop")]) => {
                e.state_put("setting", "ilm", Some(json!(*op == "start")))?;
                acknowledged()
            }
            (_, ["_ilm", "policy", rest @ ..]) => self.stored(app, m, "ilm_policy", "", rest),
            ("GET", [i, "_ilm", "explain"]) => {
                let l = self.indices(app, i)?;
                ok(
                    json!({"indices": l.iter().map(|i| (i.name.clone(), lifecycle::explain(e, i))).collect::<Map<_, _>>()}),
                )
            }
            ("POST", [i, "_ilm", "remove"]) => {
                let off = json!({"lifecycle.name": null, "lifecycle.rollover_alias": null, "pudu.ilm": null});
                self.indices(app, i)?.iter().try_for_each(|x| x.put_settings(&off))?;
                ok(json!({"has_failures": false, "failed_indexes": []}))
            }
            ("POST", [_, "_ilm", "retry"]) => acknowledged(),
            ("POST", [t, "_rollover"]) => self.rollover(app, t, None),
            ("POST", [t, "_rollover", new]) => self.rollover(app, t, Some(new)),
            ("GET", ["_data_stream"]) => self.streams(app, "*"),
            ("GET", ["_data_stream", name]) => self.streams(app, name),
            ("GET", ["_data_stream", name, "_lifecycle"]) => {
                let l = e.state_list("data_stream").into_iter().filter(|(n, _)| glob(name, n));
                let l = l.map(|(n, d)| json!({"name": n, "lifecycle": d["lifecycle"]}));
                ok(json!({"data_streams": l.collect::<Vec<_>>()}))
            }
            ("PUT" | "DELETE", ["_data_stream", name, "_lifecycle"]) => {
                let new = if m == "PUT" { self.json()? } else { Value::Null };
                lifecycle::check_retention(&new)?;
                for (n, mut d) in e.state_list("data_stream").into_iter().filter(|(n, _)| glob(name, n)) {
                    d["lifecycle"] = new.clone();
                    e.state_put("data_stream", &n, Some(d))?;
                }
                acknowledged()
            }
            ("PUT", ["_data_stream", name]) => {
                if e.template_for(name).is_none_or(|t| !t["data_stream"].is_object()) {
                    let m = format!(
                        "no matching index template with a [data_stream] found for data stream [{name}]"
                    );
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                e.create_stream(name)?;
                acknowledged()
            }
            ("DELETE", ["_data_stream", names]) => {
                for name in names.split(',') {
                    let l: Vec<String> =
                        e.state_list("data_stream").into_keys().filter(|n| glob(name, n)).collect();
                    if l.is_empty() && !name.contains('*') {
                        return Err(EsError::index_not_found(name).into());
                    }
                    l.iter().try_for_each(|n| e.delete_stream(n))?;
                }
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
                    if e.stream(n).is_some() {
                        let m = format!("The provided expression [{n}] matches a data stream, use the delete data stream API instead.");
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                    if e.aliases().contains_key(n) {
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
            ("GET", [i]) if !i.starts_with('_') || *i == "_all" => self.about(app, i),
            _ => Err(EsError::bad(
                "illegal_argument_exception",
                format!("no handler found for uri [/{}] and method [{}]", self.path.join("/"), self.method),
            )
            .into()),
        }
    }

    /// The one index that a name stands for, and what may be seen of it.
    fn single(&self, app: &App, name: &str) -> Result<(Arc<Idx>, Option<Value>)> {
        Self::the_one(app, name, &|n| self.may(n))
    }

    /// The same for something else than what the request is about.
    fn the_one(
        app: &App,
        name: &str,
        may: &dyn Fn(&str) -> Option<rights::Sight>,
    ) -> Result<(Arc<Idx>, Option<Value>)> {
        let Resolved { mut list, sights } = app.engine.look(name, false, false, may)?;
        match list.len() {
            1 => Ok((list.pop().unwrap(), sights)),
            0 => Err(EsError::index_not_found(name).into()),
            _ => {
                let m = "unable to return a single index as the index and options provided got resolved to \
                         multiple indices";
                Err(EsError::bad("illegal_argument_exception", m).into())
            }
        }
    }

    /// Reads documents by their ids. Those that may not be seen are not there.
    #[allow(clippy::type_complexity)]
    fn docs(
        &self,
        app: &App,
        l: &[(Arc<Idx>, &str, Option<Value>)],
    ) -> Result<Vec<Option<shards::read::Row>>> {
        let whole: Vec<(Arc<Idx>, &str)> =
            l.iter().filter(|x| x.2.is_none()).map(|(i, id, _)| (i.clone(), *id)).collect();
        let mut whole = shards::read::get(&app.engine, &whole)?.into_iter();
        let mut out = Vec::with_capacity(l.len());
        for (i, id, sights) in l {
            let Some(s) = sights else {
                out.push(whole.next().flatten());
                continue;
            };
            let q = crate::query::limited(json!({"ids": {"values": [id]}}), s);
            let snap = self.fixed(app, vec![i.clone()])?;
            let page = search::Pages::new(&snap, &q, 1).next(1);
            snap.close();
            out.push(page?.and_then(|(_, mut l)| l.pop()));
        }
        Ok(out)
    }

    /// Answers with the result, or with the number of a task that has it.
    fn finish(&self, app: &App, action: &str, r: Value) -> Result<Reply> {
        if self.param("wait_for_completion") != Some("false") {
            return ok(r);
        }
        // It is done already, but the client asked to look for the result later.
        let mut t = app.tasks.lock();
        let id = t.last_key_value().map_or(1, |(k, _)| k + 1);
        if t.len() >= 100 {
            t.pop_first();
        }
        t.insert(id, (self.who.mark(), action.to_string(), r));
        ok(json!({"task": format!("{}:{id}", app.node())}))
    }

    fn task(&self, app: &App, id: &str) -> Result<Reply> {
        let n = id.split_once(':').filter(|(n, _)| *n == app.node()).and_then(|(_, n)| n.parse::<u64>().ok());
        let t = app.tasks.lock();
        let mine = n.and_then(|n| t.get(&n)).filter(|t| t.0 == self.who.mark());
        let Some((_, action, r)) = mine else {
            let m = format!("task [{id}] isn't running and hasn't stored its results");
            return Err(EsError::new(404, "resource_not_found_exception", m).into());
        };
        let status = |k: &str| r.get(k).cloned().unwrap_or(json!(0));
        ok(json!({
            "completed": true,
            "task": {
                "node": app.node(), "id": n, "type": "transport", "action": action, "cancellable": false,
                "status": {
                    "total": status("total"), "updated": status("updated"), "created": status("created"),
                    "deleted": status("deleted"), "version_conflicts": status("version_conflicts"), "noops": status("noops")
                }
            },
            "response": r
        }))
    }

    /// All that was written to some indices until now, to be read page by page.
    fn fixed(&self, app: &App, l: Vec<Arc<Idx>>) -> Result<Snapshot> {
        for i in &l {
            if i.groups().is_none() {
                i.refresh()?;
            }
        }
        self.on_parts(app, &l, || Work::Refresh)?;
        let mut s = search::snapshot(&app.engine, l)?;
        s.keep(LONG)?;
        Ok(s)
    }

    /// Changes documents with a script, or writes them again as they are: for a new mapping.
    fn update_by_query(&self, app: &App, index: &str) -> Result<Reply> {
        slices(self.param("slices"))?;
        let mut b = self.search_body(app)?;
        app.inline(&mut b)?;
        self.change_by_query(app, index, b, false)
    }

    /// Whether only some of the documents that a query matches are to be deleted. Those are read first, by the node
    /// that was asked, and then deleted one by one.
    fn deletes_some(&self, b: &Value) -> Result<bool> {
        slices(self.param("slices"))?;
        if b.get("query").is_none() {
            return Err(EsError::bad("action_request_validation_exception", "query is missing").into());
        }
        let known = ["query", "slice", "conflicts", "max_docs"];
        if let Some(k) = b.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
            return Err(EsError::parsing(format!("[_delete_by_query] does not support [{k}]")).into());
        }
        Ok(self.param("max_docs").is_some() || ["max_docs", "slice"].iter().any(|k| b.get(*k).is_some()))
    }

    fn delete_by_query(&self, app: &App, index: &str) -> Result<Reply> {
        let b = self.search_body(app)?;
        // Only versions before 0.12 put into the log that it should be some, but then delete all of them. Every node
        // has to do the same.
        if crate::entry::index() == 0 && self.deletes_some(&b)? {
            return self.change_by_query(app, index, b, true);
        }
        let Some(q) = b.get("query") else {
            return Err(EsError::bad("action_request_validation_exception", "query is missing").into());
        };
        let t = Instant::now();
        let mut n = 0;
        let Resolved { list, sights } = self.look(app, index)?;
        let b = json!({ "query": q });
        let q = limited(&b, sights.as_ref());
        for idx in list {
            n += idx.delete_by_query(&q["query"])?;
        }
        let r = json!({"took": t.elapsed().as_millis() as u64, "timed_out": false, "total": n, "deleted": n,
            "batches": n.div_ceil(1000), "version_conflicts": 0, "noops": 0, "retries": {"bulk": 0, "search": 0},
            "throttled_millis": 0, "requests_per_second": -1.0, "throttled_until_millis": 0, "failures": []});
        self.finish(app, "indices:data/write/delete/byquery", r)
    }

    /// The same, or deletes them one by one.
    fn change_by_query(&self, app: &App, index: &str, b: Value, delete: bool) -> Result<Reply> {
        let mut known = vec!["query", "max_docs", "conflicts", "slice"];
        known.extend((!delete).then_some("script"));
        if let Some(k) = b.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
            let name = if delete { "_delete_by_query" } else { "_update_by_query" };
            return Err(EsError::parsing(format!("[{name}] does not support [{k}]")).into());
        }
        let t = Instant::now();
        let all = json!({"match_all": {}});
        let query = b.get("query").unwrap_or(&all);
        let go_on = b["conflicts"] == "proceed" || self.param("conflicts") == Some("proceed");
        let mut left = match b["max_docs"].as_u64().or(self.param("max_docs").and_then(|n| n.parse().ok())) {
            Some(0) => {
                let m = "[max_docs] parameter cannot be 0";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            Some(n) => n as usize,
            None if self.param("max_docs").is_some() || b.get("max_docs").is_some() => {
                let m = "[max_docs] must be a whole number that is not negative";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            None => usize::MAX,
        };
        let (mut total, mut updated, mut deleted, mut noops, mut conflicts) = (0, 0, 0, 0, 0);
        let mut failures = vec![];
        let Resolved { list, sights } = self.look(app, index)?;
        let seen = json!({ "query": sliced(query, b.get("slice"))? });
        let seen = limited(&seen, sights.as_ref());
        let query = &seen["query"];
        'all: for idx in list {
            let snap = self.fixed(app, vec![idx.clone()])?;
            let mut pages = search::Pages::new(&snap, query, left);
            while let Some((_, page)) = pages.next(1000)? {
                if !delete {
                    Self::has_sources(&idx.name, &page).inspect_err(|_| snap.close())?;
                }
                left -= page.len();
                total += page.len();
                let op = |d: shards::read::Row| {
                    let (id, check) = (d.id, Check { seq: Some(d.seq), external: None });
                    match b.get("script") {
                        _ if delete => Op::Delete { id, check },
                        Some(script) => Op::Update { id, body: json!({ "script": script }), check },
                        None => Op::Index { id: Some(id), source: d.source, create: false, check },
                    }
                };
                let ops = page.into_iter().map(op).collect();
                let b = ingest::Batch {
                    index: idx.name.clone(),
                    pipeline: self.param("pipeline").map(Into::into),
                    ops,
                    seen: true,
                };
                let (_, l) = ingest::write(&app.engine, &self.who, b, false)?;
                for r in l {
                    match r {
                        Ok(d) => match d.outcome {
                            Outcome::Deleted => deleted += 1,
                            Outcome::Noop => noops += 1,
                            _ => updated += 1,
                        },
                        Err(e) => match e {
                            e if e.status == 409 => {
                                conflicts += 1;
                                if !go_on {
                                    failures.push(error_json(&e));
                                }
                            }
                            e => failures.push(error_json(&e)),
                        },
                    }
                }
                if !failures.is_empty() {
                    snap.close();
                    break 'all;
                }
            }
            snap.close();
            self.after_write(app, &idx.name)?;
        }
        failures.truncate(100);
        let r = json!({
            "took": t.elapsed().as_millis() as u64, "timed_out": false, "total": total, "updated": updated,
            "deleted": deleted, "batches": total.div_ceil(1000), "version_conflicts": conflicts, "noops": noops,
            "retries": {"bulk": 0, "search": 0}, "throttled_millis": 0, "requests_per_second": -1.0,
            "throttled_until_millis": 0, "failures": failures
        });
        self.finish(
            app,
            &format!("indices:data/write/{}/byquery", if delete { "delete" } else { "update" }),
            r,
        )
    }

    /// Fails if documents that are to be written again are not there.
    fn has_sources(index: &str, l: &[shards::read::Row]) -> Result<()> {
        match l.iter().find(|d| d.source.is_empty()) {
            Some(d) => {
                let m = format!("[{index}][{}] didn't store _source", d.id);
                Err(EsError::bad("illegal_argument_exception", m).into())
            }
            None => Ok(()),
        }
    }

    /// Copies documents to another index: to change the mapping, or to run a pipeline on them.
    fn reindex(&self, app: &App) -> Result<Reply> {
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        slices(self.param("slices"))?;
        let mut b = self.json()?;
        app.inline(&mut b)?;
        let known = [
            ("", &["source", "dest", "max_docs", "conflicts", "script"][..]),
            ("source", &["index", "query", "size", "slice", "_source"]),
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
        let dest = dest.to_string();
        let dest = dest.as_str();
        let from = match &b["source"]["index"] {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
            _ => return Err(bad("[_reindex] needs [source.index]".into()).into()),
        };
        self.look_up(app, &mut b["source"], || self.around(app, None, &from))?;
        let t = Instant::now();
        let all = json!({"match_all": {}});
        let query = b["source"].get("query").unwrap_or(&all);
        let create = b["dest"]["op_type"] == "create";
        let max = b["max_docs"].as_u64().map_or(usize::MAX, |n| n as usize);
        let (mut created, mut updated, mut noops, mut conflicts, mut failures) = (0, 0, 0, 0, vec![]);
        let filter = SourceFilter::parse(b["source"].get("_source"));
        let Resolved { list: sources, sights } = self.look(app, &from)?;
        let seen = json!({ "query": sliced(query, b["source"].get("slice"))? });
        let seen = limited(&seen, sights.as_ref());
        let query = &seen["query"];
        if let Some(x) = sources.iter().find(|x| x.name == dest) {
            return Err(
                bad(format!("reindex cannot write into an index its reading from [{}]", x.name)).into()
            );
        }
        let any = Op::Index { id: Some("".into()), source: String::new(), create, check: Check::default() };
        ingest::authorize(&app.engine, &self.who, dest, &any)?;
        let snap = self.fixed(app, sources)?;
        let mut pages = search::Pages::new(&snap, query, max);
        while let Some((name, page)) = pages.next(1000)? {
            Self::has_sources(name, &page).inspect_err(|_| snap.close())?;
            let mut ops = Vec::with_capacity(page.len());
            for d in page {
                let (mut id, mut source) = (d.id, d.source);
                if filter != SourceFilter::All {
                    source = filter.apply(&serde_json::from_str(&source)?).to_string();
                }
                if let Some(script) = b.get("script") {
                    let meta =
                        json!({"_index": dest, "_id": id, "op": "index", "_now": crate::dates::now_ms()});
                    let meta = meta.as_object().cloned().unwrap_or_default();
                    let old: Value = serde_json::from_str(&source)?;
                    let c = crate::script::event::change(script, meta, &old)
                        .map_err(|m| bad(format!("failed to execute script: {m}")))?;
                    if c.op != "index" {
                        noops += 1;
                        continue;
                    }
                    source = c.source.to_string();
                    id = c.id.unwrap_or(id);
                }
                ops.push(Op::Index { id: Some(id), source, create, check: Check::default() });
            }
            let b = ingest::Batch {
                index: dest.into(),
                pipeline: b["dest"]["pipeline"].as_str().map(Into::into),
                ops,
                seen: false,
            };
            let (_, l) = ingest::write(&app.engine, &self.who, b, false)?;
            for r in l {
                match r {
                    Ok(Done { outcome: Outcome::Created, .. }) => created += 1,
                    Ok(Done { outcome: Outcome::Updated, .. }) => updated += 1,
                    Ok(_) => {}
                    Err(e) => match e {
                        e if e.status == 409 => conflicts += 1,
                        e => failures.push(error_json(&e)),
                    },
                }
            }
            if !failures.is_empty() {
                break;
            }
        }
        snap.close();
        if created + updated > 0 {
            self.after_write(app, dest)?;
        }
        failures.truncate(100);
        let total = created + updated + noops + conflicts + failures.len();
        let r = json!({
            "took": t.elapsed().as_millis() as u64, "timed_out": false, "total": total, "created": created,
            "updated": updated, "deleted": 0, "batches": total.div_ceil(1000), "version_conflicts": conflicts,
            "noops": noops, "failures": failures
        });
        self.finish(app, "indices:data/write/reindex", r)
    }

    /// Whether searches have to find what was written as soon as this is answered.
    fn refreshes(&self) -> bool {
        matches!(self.param("refresh"), Some("" | "true" | "wait_for"))
    }

    fn after_write(&self, app: &App, index: &str) -> Result<()> {
        if self.refreshes() {
            app.call("POST", &format!("/{}/_refresh", url_encode(index)), &Value::Null)?;
        }
        Ok(())
    }

    /// Whether documents of an index have to come with a `routing`. It says nothing here about
    /// where they are, but those who ask for it want to hear when it was forgotten.
    fn needs_routing(app: &App, index: &str) -> bool {
        let l = app.engine.resolve(index, true).unwrap_or_default();
        l.first().is_some_and(|i| i.mapping.read().needs_routing())
    }

    fn no_routing(index: &str, id: Option<&str>) -> EsError {
        let m = format!("routing is required for [{index}]/[{}]", id.unwrap_or("null"));
        EsError::bad("routing_missing_exception", m)
    }

    /// Fails if a document cannot be read or written without a `routing`, and there is none.
    fn check_routing(&self, app: &App, index: &str, id: Option<&str>) -> Result<()> {
        if self.param("routing").is_none() && Self::needs_routing(app, index) {
            return Err(Self::no_routing(index, id).into());
        }
        Ok(())
    }

    fn write_doc(&self, app: &App, index: &str, id: Option<&str>, create: bool) -> Result<Reply> {
        let source = self.text()?.trim().to_string();
        self.one(app, index, Op::Index { id: id.map(str::to_string), source, create, check: self.check()? })
    }

    fn check(&self) -> Result<Check> {
        Check::from(|k| self.param(k).map(str::to_string))
    }

    fn one(&self, app: &App, index: &str, op: Op) -> Result<Reply> {
        let shows =
            self.param("_source").is_some_and(|s| s != "false") || self.json()?.get("_source").is_some();
        if shows && self.who.on(index, rights::index::READ) != Some(None) {
            return Err(access::forbidden(index).into());
        }
        let id = match &op {
            Op::Index { id, .. } => id.as_deref(),
            Op::Update { id, .. } | Op::Delete { id, .. } => Some(id.as_str()),
        };
        self.check_routing(app, index, id)?;
        let pipeline = self.param("pipeline").map(Into::into);
        let b = ingest::Batch { index: index.into(), pipeline, ops: vec![op], seen: false };
        let (name, mut l) = ingest::write(&app.engine, &self.who, b, self.refreshes())?;
        let r = l.pop().ok_or_else(|| anyhow::anyhow!("no result"))??;
        let mut j = result_json(&name, &r);
        let place = r.place.as_deref().unwrap_or(&name);
        if shows && (place == name || self.who.on(place, rights::index::READ) == Some(None)) {
            let idx = app.engine.index(place).map(|i| (i, r.id.as_str()));
            if let Some(d) = shards::read::get(&app.engine, idx.as_slice())?.pop().flatten() {
                j["get"] = json!({"found": true, "_seq_no": d.seq, "_primary_term": 1, "_source": search::source_of(&d.source)?});
            }
        }
        with(status_of(r.outcome), j)
    }

    fn bulk(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let t = Instant::now();
        let mut lines = self.text()?.split('\n').map(str::trim).filter(|l| !l.is_empty());
        /// Position in the request, action name, operation.
        type Items = Vec<(usize, &'static str, Op)>;
        let mut groups: Vec<((String, Option<String>), Items)> = Vec::new();
        let mut index_of: HashMap<(String, Option<String>), usize> = HashMap::new();
        let mut routed: HashMap<String, bool> = HashMap::new();
        let mut lost: Vec<(usize, &'static str, String, Option<String>)> = Vec::new();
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
            let check = Check::from(s)?;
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
                "delete" => Op::Delete { id: need(id)?, check },
                "update" => {
                    let mut b = serde_json::from_str(body()?).map_err(|e| bad(e.to_string()))?;
                    app.inline(&mut b)?;
                    Op::Update { id: need(id)?, body: b, check }
                }
                _ => Op::Index { id, source: body()?.to_string(), create: name == "create", check },
            };
            if s("routing").is_none() && self.param("routing").is_none() {
                let needed = match routed.get(&index) {
                    Some(b) => *b,
                    None => {
                        let b = self.may(&index).is_some() && Self::needs_routing(app, &index);
                        routed.insert(index.clone(), b);
                        b
                    }
                };
                if needed {
                    let id = match &op {
                        Op::Index { id, .. } => id.clone(),
                        Op::Update { id, .. } | Op::Delete { id, .. } => Some(id.clone()),
                    };
                    lost.push((n, name, index, id));
                    n += 1;
                    continue;
                }
            }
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
        let mut errors = !lost.is_empty();
        for (i, action, index, id) in lost {
            let e = error_json(&Self::no_routing(&index, id.as_deref()));
            items[i] = json!({action: {"_index": index, "_id": id, "status": 400, "error": e}});
        }
        let mut batches = Vec::with_capacity(groups.len());
        let mut places = Vec::with_capacity(groups.len());
        for ((index, pipeline), ops) in groups {
            let (mut place, mut list) = (Vec::with_capacity(ops.len()), Vec::with_capacity(ops.len()));
            for (i, name, op) in ops {
                let id = match &op {
                    Op::Index { id, .. } => id.clone(),
                    Op::Update { id, .. } | Op::Delete { id, .. } => Some(id.clone()),
                };
                place.push((i, name, id));
                list.push(op);
            }
            places.push((index.clone(), place));
            batches.push(ingest::Batch { index, pipeline, ops: list, seen: false });
        }
        let written = ingest::write_all(&app.engine, &self.who, batches, self.refreshes())?;
        for ((index, place), w) in places.into_iter().zip(written) {
            let mut fail = |id: &Option<String>, e: &EsError| {
                errors = true;
                json!({"_index": index, "_id": id, "status": e.status, "error": error_json(e)})
            };
            match w {
                Ok((name, l)) => {
                    for ((i, action, id), r) in place.into_iter().zip(l) {
                        let v = match r {
                            Ok(d) => {
                                let mut v = result_json(&name, &d);
                                v["status"] = json!(status_of(d.outcome));
                                v
                            }
                            Err(e) => fail(&id, &e),
                        };
                        items[i] = json!({ action: v });
                    }
                }
                Err(e) => place.into_iter().for_each(|(i, a, id)| items[i] = json!({ a: fail(&id, &e) })),
            }
        }
        ok(json!({"took": t.elapsed().as_millis() as u64, "errors": errors, "items": items}))
    }

    fn ttl(&self, k: &str) -> Result<Duration> {
        let v = self.param(k).map(str::to_string).or(self.json()?[k].as_str().map(str::to_string));
        match v {
            Some(v) => alive(k, &v),
            None => {
                let m = format!("[{k}] must be a duration such as 1m");
                Err(EsError::bad("illegal_argument_exception", m).into())
            }
        }
    }

    fn search(&self, app: &App, index: &str) -> Result<Reply> {
        let mut b = self.search_body(app)?;
        for k in ["explain", "version", "seq_no_primary_term", "track_scores"] {
            if let Some(v) = self.param(k) {
                b[k] = json!(if v.is_empty() { "true" } else { v });
            }
        }
        for k in ["docvalue_fields", "stored_fields"] {
            if let Some(v) = self.param(k) {
                b[k] = v.split(',').map(|f| json!(f)).collect();
            }
        }
        if self.param("scroll").is_some() {
            self.valid(&b)?;
            return self.scroll_start(app, index, &b);
        }
        raw(200, self.run_search(app, index, &b)?.0)
    }

    /// The names in `indices_boost` can be patterns and aliases. For each index that is searched, the first one that
    /// stands for it counts.
    fn weighed<'b>(&self, app: &App, b: &'b Value, snap: &Snapshot) -> Result<Cow<'b, Value>> {
        let Some(l) = b.get("indices_boost").and_then(Value::as_array).filter(|l| !l.is_empty()) else {
            return Ok(Cow::Borrowed(b));
        };
        let mut out: Vec<(&str, &Value)> = Vec::new();
        for (name, much) in l.iter().filter_map(Value::as_object).flatten() {
            let found = self.around(app, None, name)?;
            if found.list.is_empty() && !name.contains('*') && !self.flag("ignore_unavailable") {
                return Err(EsError::index_not_found(name).into());
            }
            for i in snap.indices().filter(|i| found.list.iter().any(|f| f.name == **i)) {
                if !out.iter().any(|x| x.0 == i) {
                    out.push((i, much));
                }
            }
        }
        let l = out.into_iter().map(|(i, much)| json!({ i: much }));
        let mut b = b.clone();
        b["indices_boost"] = l.collect();
        Ok(Cow::Owned(b))
    }

    /// A search with the limits of what may be seen.
    fn limited<'b>(&self, b: &'b Value, snap: &Snapshot, sights: Option<&Value>) -> Cow<'b, Value> {
        let mut b = limited(b, sights);
        if sights.is_some() && b.get("suggest").is_some_and(|s| !s.is_null()) {
            let open = snap.indices().filter(|i| self.may(i) == Some(None)).map(str::to_string);
            crate::query::with_open(&mut b.to_mut()["query"], open.collect());
        }
        b
    }

    /// How to show how many hits there are.
    fn total(&self, b: &Value) -> search::Total {
        match (b.get("track_total_hits"), self.flag("rest_total_hits_as_int")) {
            (Some(Value::Bool(false)), _) => search::Total::Hidden,
            (_, true) => search::Total::Number,
            _ => search::Total::Object,
        }
    }

    fn run_search(&self, app: &App, index: &str, b: &Value) -> Result<(String, Taken)> {
        self.valid(b)?;
        let show = self.total(b);
        if let Some(id) = b["pit"]["id"].as_str() {
            let ttl = Some(&b["pit"]["keep_alive"]).filter(|t| !t.is_null());
            let ttl = ttl.map(|t| alive("keep_alive", &crate::fields::text(t))).transpose()?;
            let (snap, sights) = {
                let mut p = app.pits.lock();
                let Some(c) = p.get_mut(id).filter(|c| c.owner == self.who.mark()) else {
                    return Err(gone(id).into());
                };
                c.ttl = ttl.unwrap_or(c.ttl);
                c.expires = Instant::now() + c.ttl;
                c.state.snap.last(c.ttl);
                (c.state.snap.clone(), c.state.sights.clone())
            };
            Request::parse(b)?;
            let b = &*self.weighed(app, b, &snap)?;
            let b = &*self.limited(b, &snap, sights.as_ref());
            let mut r = search::run(&snap, &Request::parse(b)?, b)?;
            self.partial(&r.shards)?;
            r.show = show;
            if self.flag("typed_keys") {
                r.with_types(&snap, b);
            }
            return Ok(r.to_json(&format!("\"pit_id\":{},", json!(id))));
        }
        // What is wrong with the request comes first.
        let mut req = Request::parse(b)?;
        let Resolved { list, sights } = self.look(app, index)?;
        let snap = search::snapshot(&app.engine, list)?;
        let weighed = self.weighed(app, b, &snap)?;
        let b = &*self.limited(&weighed, &snap, sights.as_ref());
        if sights.is_some() || matches!(weighed, Cow::Owned(_)) {
            req = Request::parse(b)?;
        }
        let mut r = search::run(&snap, &req, b)?;
        self.partial(&r.shards)?;
        r.show = show;
        if snap.is_empty() {
            r.aggs = None;
        }
        if self.flag("typed_keys") {
            r.with_types(&snap, b);
        }
        Ok(r.to_json(""))
    }

    /// Whether an answer may be shown when some parts of indices could not be searched.
    fn partial(&self, s: &search::Shards) -> Result<()> {
        match s.failure() {
            Some(e) if self.param("allow_partial_search_results") == Some("false") => Err(e.clone().into()),
            _ => Ok(()),
        }
    }

    fn msearch(&self, app: &App, default: &str) -> Result<Reply> {
        let t = Instant::now();
        // An empty header line is allowed, so lines cannot simply be filtered.
        let lines: Vec<&str> = self.text()?.trim_end().split('\n').collect();
        let mut out = Vec::new();
        // All answers wait for the last one.
        let mut taken = Vec::new();
        for c in lines.chunks(2) {
            let run = || -> Result<(String, Taken)> {
                let head: Value =
                    if c[0].trim().is_empty() { json!({}) } else { serde_json::from_str(c[0])? };
                let index = match &head["index"] {
                    Value::String(s) if !s.is_empty() => s.clone(),
                    Value::Array(a) if !a.is_empty() => {
                        a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(",")
                    }
                    _ => default.to_string(),
                };
                let mut body: Value = serde_json::from_str(c.get(1).unwrap_or(&"{}"))
                    .map_err(|e| EsError::parsing(format!("bad search body: {e}")))?;
                app.inline_all(&mut body)?;
                let pit = body["pit"]["id"].as_str().map(str::to_string);
                self.look_up(app, &mut body, || self.around(app, pit.as_deref(), &index))?;
                self.run_search(app, &index, &body)
            };
            out.push(match run() {
                Ok((mut s, t)) => {
                    taken.push(t);
                    s.pop();
                    s.push_str(",\"status\":200}");
                    s
                }
                Err(e) => String::from_utf8(failure(&e).body)?,
            });
        }
        raw(200, format!("{{\"took\":{},\"responses\":[{}]}}", t.elapsed().as_millis(), out.join(",")))
    }

    /// Fails if a search asks for things that do not go together.
    fn valid(&self, b: &Value) -> Result<()> {
        let mut wrong = Vec::new();
        let set = |k: &str| b.get(k).is_some_and(|v| !v.is_null());
        let number = |k: &str| b.get(k).and_then(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
        if self.param("scroll").is_some() {
            if set("track_total_hits") && b["track_total_hits"] != true {
                wrong.push("disabling [track_total_hits] is not allowed in a scroll context");
            }
            if number("from").is_some_and(|n| n > 0.0) {
                wrong.push("using [from] is not allowed in a scroll context");
            }
            if number("size") == Some(0.0) {
                wrong.push("[size] cannot be [0] in a scroll context");
            }
            if set("rescore") && b["rescore"] != json!([]) {
                wrong.push("using [rescore] is not allowed in a scroll context");
            }
            if set("search_after") {
                wrong.push("[search_after] cannot be used in a scroll context");
            }
            if set("collapse") {
                wrong.push("cannot use `collapse` in a scroll context");
            }
            if self.flag("request_cache") {
                wrong.push("[request_cache] cannot be used in a scroll context");
            }
            if set("pit") {
                wrong.push("using [point in time] is not allowed in a scroll context");
            }
        } else {
            if set("slice") && !set("pit") {
                wrong.push("[slice] can only be used with [scroll] or [point-in-time] requests");
            }
            if set("search_after") && number("from").is_some_and(|n| n > 0.0) {
                wrong.push("[from] parameter must be set to 0 when [search_after] is used");
            }
        }
        if wrong.is_empty() {
            return Ok(());
        }
        let l = wrong.iter().enumerate().map(|(n, m)| format!("{}: {m};", n + 1));
        let m = format!("Validation Failed: {}", l.collect::<String>());
        Err(EsError::bad("action_request_validation_exception", m).into())
    }

    fn scroll_start(&self, app: &App, index: &str, b: &Value) -> Result<Reply> {
        let ttl = self.ttl("scroll")?;
        let full = || {
            let m = "too many open scrolls, close those that are not needed with DELETE _search/scroll";
            EsError::new(429, "too_many_scroll_contexts_exception", m)
        };
        if app.scrolls.lock().len() >= MAX_CURSORS {
            return Err(full().into());
        }
        // What is wrong with the request comes first.
        Request::parse(b)?;
        let Resolved { list, sights } = self.look(app, index)?;
        let mut snap = search::snapshot(&app.engine, list)?;
        let b = self.weighed(app, b, &snap)?;
        let b = self.limited(&b, &snap, sights.as_ref());
        snap.keep(ttl)?;
        let snap = Arc::new(snap);
        let (scroll, mut r) = Scroll::new(snap.clone(), &b).inspect_err(|_| snap.close())?;
        r.show = self.total(&b);
        if self.flag("typed_keys") {
            r.with_types(&snap, &b);
        }
        let id = app.own_id();
        let state = Scrolling { snap: snap.clone(), scroll: Arc::new(Mutex::new(scroll)) };
        let mut s = app.scrolls.lock();
        if s.len() >= MAX_CURSORS {
            snap.close();
            return Err(full().into());
        }
        s.insert(id.clone(), Cursor { expires: Instant::now() + ttl, ttl, state, owner: self.who.mark() });
        drop(s);
        raw(200, r.to_json(&format!("\"_scroll_id\":{},", json!(id))).0)
    }

    fn scroll_next(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let id = id.or(self.param("scroll_id")).or(b["scroll_id"].as_str()).unwrap_or("");
        let ttl = match self.param("scroll").is_some() || !b["scroll"].is_null() {
            true => Some(self.ttl("scroll")?),
            false => None,
        };
        let (snap, scroll, ttl) = {
            let mut s = app.scrolls.lock();
            let Some(c) = s.get_mut(id).filter(|c| c.owner == self.who.mark()) else {
                return Err(gone(id).into());
            };
            c.ttl = ttl.unwrap_or(c.ttl);
            c.expires = Instant::now() + c.ttl;
            (c.state.snap.clone(), c.state.scroll.clone(), c.ttl)
        };
        snap.last(ttl);
        let mut r = scroll.lock().turn()?;
        // It may have taken longer than that.
        if let Some(c) = app.scrolls.lock().get_mut(id) {
            c.expires = c.expires.max(Instant::now() + ttl);
        }
        r.show = self.total(&Value::Null);
        r.typed = self.flag("typed_keys");
        raw(200, r.to_json(&format!("\"_scroll_id\":{},", json!(id))).0)
    }

    fn count(&self, app: &App, index: &str) -> Result<Reply> {
        let b = self.query_body(app)?;
        let known = |k: &&String| matches!(k.as_str(), "query" | "runtime_mappings");
        if let Some(k) = b.as_object().and_then(|o| o.keys().find(|k| !known(k))) {
            return Err(EsError::parsing(format!("request does not support [{k}]")).into());
        }
        let q = json!({"query": b.get("query").cloned().unwrap_or_else(|| json!({"match_all": {}}))});
        let Resolved { list, sights } = self.look(app, index)?;
        let q = limited(&q, sights.as_ref());
        let snap = search::snapshot(&app.engine, list)?;
        let (n, shards) = search::count(&snap, &q["query"], b.get("runtime_mappings"))?;
        ok(json!({"count": n, "_shards": shards.json()}))
    }

    fn show_doc(
        idx: &Idx,
        id: &str,
        doc: Option<shards::read::Row>,
        source: &Option<Value>,
    ) -> Result<Value> {
        let Some(doc) = doc else {
            return Ok(json!({"_index": idx.name, "_id": id, "found": false}));
        };
        let mut d = json!({"_index": idx.name, "_id": id, "_version": doc.version, "_seq_no": doc.seq, "_primary_term": 1, "found": true});
        let f = SourceFilter::parse(source.as_ref());
        if f != SourceFilter::None && !doc.source.is_empty() {
            d["_source"] = f.apply(&serde_json::from_str(&doc.source)?);
        }
        Ok(d)
    }

    fn mget(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let docs = b["docs"].as_array().cloned().unwrap_or_default();
        let ids = b["ids"].as_array().into_iter().flatten().map(|i| json!({"_id": i}));
        let asked = docs.into_iter().chain(ids).map(|d| {
            let index = d["_index"].as_str().or(default).unwrap_or("").to_string();
            let source = d.get("_source").cloned().or_else(|| self.source_param());
            let id = crate::event::display(&d["_id"]);
            let found = self.single(app, &index).and_then(|f| {
                if d.get("routing").is_none() {
                    self.check_routing(app, &index, Some(&id))?;
                }
                Ok(f)
            });
            (found, index, id, source)
        });
        let asked: Vec<_> = asked.collect();
        let there = asked.iter().filter_map(|(i, _, id, _)| {
            let (i, sights) = i.as_ref().ok()?;
            Some((i.clone(), id.as_str(), sights.clone()))
        });
        let there: Vec<_> = there.collect();
        // Not all at once, because they can be large.
        let mut later = there.chunks(100);
        let mut found = Vec::new().into_iter();
        let mut out = Vec::with_capacity(asked.len());
        let mut taken = app.engine.room.start();
        for (idx, index, id, source) in &asked {
            let shown = match idx {
                Ok((i, _)) => {
                    if found.len() == 0 {
                        found = self.docs(app, later.next().unwrap_or_default())?.into_iter();
                    }
                    Self::show_doc(i, id, found.next().flatten(), source)?
                }
                Err(e) => json!({"_index": index, "_id": id, "error": error_json(&to_es(e))}),
            };
            taken.add_value(&shown)?;
            out.push(shown);
        }
        ok(json!({"docs": out}))
    }

    /// Lets the parts of those indices that are divided do something. Returns how much was done.
    fn on_parts(&self, app: &App, l: &[Arc<Idx>], work: impl Fn() -> Work + Sync) -> Result<u64> {
        let l: Vec<Arc<Idx>> = l.iter().filter(|i| i.groups().is_some()).cloned().collect();
        if l.is_empty() {
            return Ok(0);
        }
        let mut n = 0;
        for a in shards::read::shards(&app.engine)?.for_all(&l, work).into_iter().flatten() {
            match a {
                PartAnswer::Count(k) => n += k,
                PartAnswer::Failed(e) => return Err(e.into()),
                _ => {
                    let m = "a part of the index does not know its mapping yet";
                    return Err(EsError::new(503, "unavailable_shards_exception", m).into());
                }
            }
        }
        Ok(n)
    }

    fn each_index(&self, app: &App, expr: &str, f: fn(&Idx) -> Result<()>) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        l.iter().try_for_each(|i| f(i))?;
        ok(json!({"_shards": {"total": l.len(), "successful": l.len(), "failed": 0}}))
    }

    fn force_merge(&self, app: &App, expr: &str) -> Result<Reply> {
        if crate::entry::index() == 0 {
            return self.each_index(app, expr, Idx::force_merge);
        }
        // Nothing else in the log could go on meanwhile.
        let l = self.indices(app, expr)?;
        let r = self.each_index(app, expr, |_| Ok(()));
        std::thread::Builder::new().name("merge".into()).spawn(move || {
            for i in l {
                if let Err(e) = i.force_merge() {
                    eprintln!("error: index {}: merge: {e:#}", i.name);
                }
            }
        })?;
        r
    }

    fn mappings(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"mappings": i.mapping.read().to_json()})))
            .collect::<Map<_, _>>()
            .into())
    }

    /// The definitions of some fields, without the objects around them.
    fn field_mappings(&self, app: &App, expr: &str, wanted: &str) -> Result<Reply> {
        let mut out = Map::new();
        for i in self.indices(app, expr)? {
            let mut l = Map::new();
            for (name, def) in i.mapping.read().definitions() {
                if wanted.split(',').any(|w| glob(w, &name)) {
                    let last = name.rsplit('.').next().unwrap_or_default().to_string();
                    l.insert(name.clone(), json!({"full_name": name, "mapping": {last: def}}));
                }
            }
            out.insert(i.name.clone(), json!({"mappings": l}));
        }
        ok(out.into())
    }

    fn settings(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"settings": settings_of(i, self.flag("flat_settings"))})))
            .collect::<Map<_, _>>()
            .into())
    }

    fn put_settings(&self, app: &App, expr: &str) -> Result<Reply> {
        let b = self.json()?;
        let b = b.get("settings").unwrap_or(&b);
        self.indices(app, expr)?.iter().try_for_each(|x| x.put_settings(b))?;
        acknowledged()
    }

    fn rollover(&self, app: &App, target: &str, new: Option<&str>) -> Result<Reply> {
        let e = &app.engine;
        let b = self.json()?;
        let Some(idx) = e.existing_target(target)? else {
            return Err(EsError::index_not_found(target).into());
        };
        let conditions = b.get("conditions").cloned().unwrap_or_else(|| json!({}));
        // Whoever sent this through the log has decided already.
        let stat = match conditions.as_object().is_some_and(|c| !c.is_empty()) {
            true => shards::read::stats(e, std::slice::from_ref(&idx))?.remove(0),
            false => Default::default(),
        };
        let met = lifecycle::conditions(&idx, &stat, &conditions)?;
        // Another node of the cluster may have done it already.
        let late = self.param("pudu_from").is_some_and(|n| n != idx.name);
        let mut roll = lifecycle::fulfilled(&met) && !self.flag("dry_run") && !late;
        let (old, name) = if let (true, Some(c)) = (roll, e.cluster()) {
            let r = self.share_rollover(&c, &idx.name, &b)?;
            roll = r["rolled_over"] == true;
            let s = |k: &str| r[k].as_str().unwrap_or_default().to_string();
            (s("old_index"), s("new_index"))
        } else if roll {
            e.rollover(target, new, &b)?
        } else {
            let next = match new {
                Some(n) => n.to_string(),
                None => e.next_name(&idx.name)?,
            };
            (idx.name.clone(), next)
        };
        let met: Map<String, Value> = met.into_iter().map(|c| (c.text, json!(c.met))).collect();
        ok(json!({
            "acknowledged": roll, "shards_acknowledged": roll, "old_index": old, "new_index": name,
            "rolled_over": roll, "dry_run": self.flag("dry_run"), "conditions": met
        }))
    }

    fn streams(&self, app: &App, expr: &str) -> Result<Reply> {
        let e = &app.engine;
        let mut out = Vec::new();
        for pat in expr.split(',') {
            let l: Vec<_> = e.state_list("data_stream").into_iter().filter(|(n, _)| glob(pat, n)).collect();
            if l.is_empty() && !pat.contains('*') {
                return Err(EsError::index_not_found(pat).into());
            }
            for (n, d) in l {
                let policy = e.existing_target(&n)?.and_then(|i| lifecycle::policy_of(&i));
                let list: Vec<Value> = e.stream(&n).unwrap_or_default().iter().map(|i| {
                    let uuid = e.index(i).map(|i| i.uuid.clone());
                    json!({"index_name": i, "index_uuid": uuid, "ilm_policy": policy, "prefer_ilm": true, "managed_by": if policy.is_some() { "Index Lifecycle Management" } else { "Unmanaged" }})
                }).collect();
                out.push(json!({
                    "name": n, "timestamp_field": {"name": "@timestamp"}, "indices": list, "generation": d["generation"],
                    "status": "GREEN", "template": d["template"], "ilm_policy": policy, "lifecycle": d["lifecycle"],
                    "_meta": d["meta"], "hidden": d["hidden"], "system": false, "allow_custom_routing": false,
                    "replicated": false, "rollover_on_write": false
                }));
            }
        }
        ok(json!({ "data_streams": out }))
    }

    fn alias_named(&self, app: &App, index: Option<&str>, alias: &str) -> Result<Reply> {
        let within = match index {
            Some(i) => Some(self.indices(app, i)?),
            None => None,
        };
        let mut o = Map::new();
        let mut missing: Vec<&str> = alias.split(',').filter(|a| !a.contains('*')).collect();
        for (n, t) in app.engine.aliases() {
            if !alias.split(',').any(|a| a == "_all" || glob(a, &n)) {
                continue;
            }
            for (i, opts) in t {
                if !self.shows(&n) && !self.shows(&i) {
                    continue;
                }
                if within.as_ref().is_none_or(|w| w.iter().any(|x| x.name == i)) {
                    missing.retain(|m| *m != n);
                    o.entry(i).or_insert_with(|| json!({"aliases": {}}))["aliases"][n.as_str()] = opts;
                }
            }
        }
        if !missing.is_empty() {
            let m = format!("alias [{}] missing", missing.join(","));
            o.insert("error".into(), json!(m));
            o.insert("status".into(), json!(404));
            return with(404, Value::Object(o));
        }
        ok(Value::Object(o))
    }

    fn change_aliases(&self, app: &App) -> Result<Reply> {
        let e = &app.engine;
        let b = self.json()?;
        let (mut actions, mut gone) = (Vec::new(), Vec::new());
        let mut l = alias_changes(e, &b)?.into_iter();
        for act in alias_actions(&b) {
            let mut opts = act.1.clone();
            for k in ["index", "indices", "alias", "aliases", "must_exist"] {
                opts.as_object_mut().map(|o| o.shift_remove(k));
            }
            // Those that came from this action.
            for (kind, index, alias) in l.by_ref() {
                match (kind.as_str(), alias) {
                    ("add", Some(a)) => actions.push(AliasAction::Add(a, index, opts.clone())),
                    ("remove", Some(a)) => actions.push(AliasAction::Remove(a, index)),
                    ("remove_index", _) => gone.push(index),
                    _ => break,
                }
            }
        }
        // An index can make way for an alias of its name.
        gone.iter().try_for_each(|i| e.delete(i))?;
        e.alias_all(&actions)?;
        ok(json!({"acknowledged": true, "errors": false}))
    }

    fn aliases(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        ok(l.iter()
            .map(|i| (i.name.clone(), json!({"aliases": self.aliases_of(app, &i.name)})))
            .collect::<Map<_, _>>()
            .into())
    }

    /// The aliases of an index that may be known here.
    fn aliases_of(&self, app: &App, index: &str) -> Value {
        let l = app.engine.aliases().into_iter().filter(|(a, _)| self.shows(a));
        l.filter_map(|(a, mut t)| Some((a, t.shift_remove(index)?))).collect::<Map<_, _>>().into()
    }

    fn field_caps(&self, app: &App, expr: &str) -> Result<Reply> {
        let b = self.json()?;
        let pats: Vec<String> = match (self.param("fields"), &b["fields"]) {
            (Some(f), _) => f.split(',').map(Into::into).collect(),
            (_, Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            (_, Value::String(s)) => vec![s.clone()],
            _ => vec!["*".into()],
        };
        let mut l = self.look(app, expr)?.list;
        if let Some(q) = b.get("index_filter") {
            // Only what may have something to show. Whoever may see the names of fields but no documents is
            // not told which of them match, so those indices stay.
            let read = |n: &str| self.who.on(n, rights::index::READ);
            let Resolved { list: ask, sights } = app.engine.look(expr, true, true, &read)?;
            let ask: Vec<_> = ask.into_iter().filter(|a| l.iter().any(|i| i.name == a.name)).collect();
            let snap = search::snapshot(&app.engine, ask.clone())?;
            let q = json!({ "query": q });
            let q = limited(&q, sights.as_ref());
            let (n, _) = search::count_each(&snap, &q["query"], b.get("runtime_mappings"))?;
            let none: Vec<&str> =
                ask.iter().zip(&n).filter(|x| *x.1 == 0).map(|x| x.0.name.as_str()).collect();
            l.retain(|i| !none.contains(&i.name.as_str()));
        }
        let types: Vec<&str> =
            self.param("types").into_iter().flat_map(|t| t.split(',')).filter(|t| !t.is_empty()).collect();
        let filters: Vec<&str> =
            self.param("filters").into_iter().flat_map(|t| t.split(',')).filter(|t| !t.is_empty()).collect();
        let extra = Runtime::parse_all(b.get("runtime_mappings"))?;
        // Whether it is a field of all documents, can be searched and sorted on, and the indexes that
        // have it.
        type Able<'a> = (bool, bool, bool, Vec<&'a str>);
        // By name and type.
        let mut out: BTreeMap<String, BTreeMap<String, Able>> = BTreeMap::new();
        for i in &l {
            let m = i.mapping.read();
            let mut all: Vec<(String, String, bool, bool, bool)> = Vec::new();
            for (f, ty, search, sort) in [
                ("_id", "_id", true, false),
                ("_index", "_index", true, true),
                ("_seq_no", "_seq_no", true, true),
                ("_source", "_source", false, false),
                ("_version", "_version", false, true),
            ] {
                all.push((f.into(), ty.into(), true, search, sort));
            }
            let own = |(f, t, search, sort): (String, String, bool, bool)| {
                (f, mapping::family(&t).to_string(), false, search, sort)
            };
            all.extend(m.list().into_iter().map(own));
            for r in m.runtime.values().chain(&extra) {
                all.retain(|f| f.0 != r.name);
                all.push((r.name.clone(), r.ty.name().into(), false, true, true));
            }
            let nested = m.nested_paths();
            let within = |f: &str| nested.iter().any(|p| f.starts_with(&format!("{p}.")));
            all.retain(|(f, t, meta, ..)| {
                !(filters.contains(&"-metadata") && *meta
                    || filters.contains(&"+metadata") && !meta
                    || filters.contains(&"-nested") && within(f)
                    || filters.contains(&"-multifield")
                        && f.rsplit_once('.').is_some_and(|(of, _)| m.fields.contains_key(of))
                    || !types.is_empty() && !types.contains(&t.as_str()))
                    && !matches!(t.as_str(), "object" | "nested")
                    && pats.iter().any(|p| glob(p, f))
            });
            if !filters.contains(&"-parent") {
                // The objects that these fields are in, whatever their own names are.
                let mut around = BTreeSet::new();
                for f in all.iter().filter(|f| !f.2) {
                    let f = m.real(&f.0);
                    around.extend(
                        f.match_indices('.').map(|(i, _)| &f[..i]).filter(|p| !m.fields.contains_key(*p)),
                    );
                }
                let object = |p: &str| {
                    let t = if m.is_nested(p) { "nested" } else { "object" };
                    (p.to_string(), t.to_string(), false, false, false)
                };
                let around: Vec<_> = around.into_iter().map(object).collect();
                all.extend(around);
            }
            for (f, t, meta, search, sort) in all {
                let e = out.entry(f).or_default().entry(t).or_insert((meta, true, true, vec![]));
                e.1 &= search;
                e.2 &= sort;
                e.3.push(&i.name);
            }
        }
        let missing = self.flag("include_unmapped");
        let mut fields = Map::new();
        for (f, types) in out {
            let mut o = Map::new();
            let mapped: usize = types.values().map(|t| t.3.len()).sum();
            let several = types.len() > 1 || missing && mapped < l.len();
            for (t, (meta, search, sort, on)) in &types {
                let mut c =
                    json!({"type": t, "metadata_field": meta, "searchable": search, "aggregatable": sort});
                if several {
                    c["indices"] = json!(on);
                }
                o.insert(t.clone(), c);
            }
            if missing && mapped < l.len() {
                let has = |i: &str| types.values().any(|t| t.3.contains(&i));
                let on: Vec<&String> = l.iter().map(|i| &i.name).filter(|i| !has(i)).collect();
                o.insert(
                    "unmapped".into(),
                    json!({"type": "unmapped", "metadata_field": false, "searchable": false, "aggregatable": false, "indices": on}),
                );
            }
            fields.insert(f, o.into());
        }
        ok(json!({"indices": l.iter().map(|i| &i.name).collect::<Vec<_>>(), "fields": fields}))
    }

    fn stats(&self, app: &App, expr: &str) -> Result<Reply> {
        let mut o = Map::new();
        let (mut parts, mut missing) = (0, 0);
        let part = |docs: u64, deleted: u64, bytes: u64, segments: usize| {
            json!({
                "docs": {"count": docs, "deleted": deleted, "total_size_in_bytes": bytes},
                "store": {"size_in_bytes": bytes, "total_data_set_size_in_bytes": bytes, "reserved_in_bytes": 0},
                "segments": {"count": segments}
            })
        };
        let mut sum = (0, 0, 0, 0);
        let l = self.indices(app, expr)?;
        for (i, s) in l.iter().zip(shards::read::stats_there(&app.engine, &l)?.0) {
            sum = (sum.0 + s.docs, sum.1 + s.deleted, sum.2 + s.bytes, sum.3 + s.segments);
            parts += i.spread().0;
            missing += s.missing;
            let t = part(s.docs, s.deleted, s.bytes, s.segments);
            o.insert(
                i.name.clone(),
                json!({"uuid": i.uuid, "health": health(&s), "status": "open", "primaries": t, "total": t}),
            );
        }
        let t = part(sum.0, sum.1, sum.2, sum.3);
        ok(json!({
            "_shards": {"total": parts, "successful": parts - missing, "failed": missing}, "_all": {"primaries": t, "total": t}, "indices": o
        }))
    }

    fn status(&self, app: &App) -> Result<Reply> {
        use std::sync::atomic::Ordering::Relaxed;
        let e = &app.engine;
        let all = e.all();
        let (mut docs, mut bytes) = (0, 0);
        for s in shards::read::stats_there(e, &all)?.0 {
            docs += s.docs;
            bytes += s.bytes;
        }
        let pipes: Vec<Value> = app.pipelines.lock().iter().map(|p| json!({
            "name": p.name, "path": p.path.to_string_lossy(), "received": p.stats.received.load(Relaxed),
            "stored": p.stats.stored.load(Relaxed), "rejected": p.stats.rejected.load(Relaxed),
        })).collect();
        let (rss, private) = memory();
        ok(json!({
            "cluster": e.cluster().map(|c| c.about()),
            "version": env!("CARGO_PKG_VERSION"), "uptime_seconds": e.started.elapsed().as_secs(),
            "memory": {"resident_bytes": rss, "private_bytes": private},
            "indices": all.len(), "docs": docs, "disk_bytes": bytes, "pipelines": pipes,
            "auth": app.users.is_on(),
            "retention": e.cfg.retention.iter().map(|r| json!({"pattern": r.pattern, "max_age": r.max_age, "max_size_mb": r.max_size_mb})).collect::<Vec<_>>(),
        }))
    }

    fn cat(&self, app: &App, rest: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        let rows: Vec<Vec<(&str, String)>> = match rest {
            ["indices", x @ ..] => {
                let mut v = Vec::new();
                let l = self.indices(app, x.first().unwrap_or(&""))?;
                for (i, s) in l.iter().zip(shards::read::stats_there(e, &l)?.0) {
                    let size = |b: u64| match self.param("bytes") {
                        Some("b") => b.to_string(),
                        _ => human(b),
                    };
                    let (parts, copies) = i.spread();
                    v.push(vec![
                        ("health", health(&s).into()),
                        ("status", "open".into()),
                        ("index", i.name.clone()),
                        ("uuid", i.uuid.clone()),
                        ("pri", parts.to_string()),
                        ("rep", (copies - 1).to_string()),
                        ("docs.count", s.docs.to_string()),
                        ("docs.deleted", s.deleted.to_string()),
                        ("store.size", size(s.bytes * copies as u64)),
                        ("pri.store.size", size(s.bytes)),
                    ]);
                }
                v
            }
            ["health"] => {
                let (status, up, _) = app.health();
                vec![vec![
                    ("cluster", "pudu".into()),
                    ("status", status),
                    ("node.total", up.to_string()),
                    ("shards", (e.all().len() * up).to_string()),
                ]]
            }
            ["shards", x @ ..] => {
                let l = self.indices(app, x.first().unwrap_or(&""))?;
                let (divided, whole): (Vec<_>, Vec<_>) = l.into_iter().partition(|i| i.groups().is_some());
                let mut v = Vec::new();
                let row = |r: Map<String, Value>| {
                    let get = |k: &str| r.get(k).filter(|v| !v.is_null()).map(crate::event::display);
                    ["index", "shard", "prirep", "state", "docs", "store", "node"]
                        .map(|k| match (k, get(k)) {
                            ("store", Some(b)) if self.param("bytes") != Some("b") => {
                                (k, human(b.parse().unwrap_or(0)))
                            }
                            (k, v) => (k, v.unwrap_or_default()),
                        })
                        .to_vec()
                };
                for i in whole {
                    let s = i.stats();
                    let r = json!({"index": i.name, "shard": 0, "prirep": "p", "state": "STARTED",
                                   "docs": s.docs, "store": s.bytes, "node": app.node()});
                    v.extend(r.as_object().cloned().map(row));
                }
                if !divided.is_empty() {
                    v.extend(shards::read::shards(e)?.copies(&divided)?.into_iter().map(row));
                }
                v
            }
            ["count", x @ ..] => {
                let Resolved { list, sights } = self.look(app, x.first().unwrap_or(&"*"))?;
                let s = search::snapshot(e, list)?;
                let q = limited(&Value::Null, sights.as_ref())["query"].clone();
                let q = if q.is_null() { json!({"match_all": {}}) } else { q };
                vec![vec![("count", search::count(&s, &q, None)?.0.to_string())]]
            }
            ["aliases", ..] => e
                .aliases()
                .into_iter()
                .flat_map(|(a, t)| t.into_iter().map(move |(i, _)| (a.clone(), i)))
                .filter(|(a, i)| self.shows(a) || self.shows(i))
                .map(|(a, i)| vec![("alias", a), ("index", i)])
                .collect(),
            ["nodes"] => match e.cluster() {
                None => vec![vec![
                    ("name", "pudu".into()),
                    ("version", ES_VERSION.into()),
                    ("ram.current", human(memory().0)),
                ]],
                Some(c) => {
                    let v = c.about();
                    let s = |v: &Value| crate::event::display(v);
                    let row = |n: &Value| {
                        let up = match n["up"].as_bool() {
                            Some(true) => "up",
                            Some(false) => "down",
                            None => "-",
                        };
                        vec![
                            ("name", s(&n["name"])),
                            ("master", if n["leader"] == true { "*".into() } else { "-".into() }),
                            ("state", up.to_string()),
                            ("behind", if n["behind"].is_null() { "-".into() } else { s(&n["behind"]) }),
                            ("url", s(&n["url"])),
                        ]
                    };
                    v["nodes"].as_array().into_iter().flatten().map(row).collect()
                }
            },
            ["snapshots" | "repositories", ..] => self.cat_snapshots(app, rest)?,
            [] => {
                let l =
                    ["aliases", "count", "health", "indices", "nodes", "repositories", "shards", "snapshots"];
                let body = l.map(|l| format!("/_cat/{l}\n")).concat().into_bytes();
                return Ok(Reply { status: 200, ctype: "text/plain", body, csp: false, more: vec![] });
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
        Ok(Reply {
            status: 200,
            ctype: "text/plain; charset=UTF-8",
            body: text.into_bytes(),
            csp: false,
            more: vec![],
        })
    }

    /// Templates and ingest pipelines: named JSON documents.
    fn stored(&self, app: &App, m: &str, section: &str, list_key: &str, rest: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        match (m, rest) {
            ("GET", _) => {
                let pat = rest.first().unwrap_or(&"*");
                let l: Vec<(String, Value)> =
                    e.state_list(section).into_iter().filter(|(n, _)| glob(pat, n)).collect();
                if l.is_empty() && matches!((section, rest), ("template" | "ingest_pipeline", [_])) {
                    return with(404, json!({}));
                }
                if l.is_empty() && !pat.contains('*') {
                    let m = match section {
                        "index_template" => format!("index template matching [{pat}] not found"),
                        "component_template" => format!("component template matching [{pat}] not found"),
                        _ => format!("[{pat}] not found"),
                    };
                    return Err(EsError::new(404, "resource_not_found_exception", m).into());
                }
                if list_key.is_empty() {
                    return ok(l.into_iter().collect::<Map<_, _>>().into());
                }
                let l: Vec<Value> = l.into_iter().map(|(n, v)| json!({"name": n, section: v})).collect();
                ok(json!({ list_key: l }))
            }
            ("PUT" | "POST", [name]) => {
                let mut b = self.json()?;
                if !b.is_object() {
                    return Err(EsError::parsing("request body is required").into());
                }
                if section == "ingest_pipeline" {
                    crate::filters::Ingest::new(&b, &e.env())
                        .map_err(|e| EsError::bad("parse_exception", format!("{e:#}")))?;
                }
                if section == "ilm_policy" {
                    let old = e.state_get(section, name).and_then(|p| p["version"].as_u64());
                    b["version"] = json!(old.unwrap_or(0) + 1);
                    b["modified_date"] = json!(crate::dates::format_ms(crate::dates::now_ms()));
                    if let Some(phases) = b["policy"]["phases"].as_object_mut() {
                        for phase in phases.values_mut().filter_map(Value::as_object_mut) {
                            phase.entry("min_age").or_insert(json!("0ms"));
                        }
                    }
                }
                if section.ends_with("template") {
                    e.check_template(section, name, &b)?;
                }
                e.state_put(section, name, Some(b))?;
                acknowledged()
            }
            ("DELETE", [name]) => {
                if e.state_put(section, name, None)? {
                    return acknowledged();
                }
                Err(if section.ends_with("template") {
                    let m = format!("index_template [{name}] missing");
                    EsError::new(404, "index_template_missing_exception", m)
                } else {
                    EsError::new(404, "resource_not_found_exception", format!("[{name}] not found"))
                }
                .into())
            }
            _ => Err(EsError::new(405, "illegal_argument_exception", "method not allowed").into()),
        }
    }

    /// Stored scripts.
    fn script(&self, app: &App, method: &str, id: &str) -> Result<Reply> {
        let e = &app.engine;
        let missing = || {
            EsError::new(404, "resource_not_found_exception", format!("stored script [{id}] does not exist"))
        };
        match method {
            "PUT" | "POST" => {
                let b = self.json()?;
                if b["script"]["source"].as_str().is_none() {
                    return Err(EsError::bad(
                        "illegal_argument_exception",
                        "must specify <script> with <source>",
                    )
                    .into());
                }
                e.state_put("script", id, Some(b))?;
                ingest::forget(e);
                acknowledged()
            }
            "DELETE" => {
                if !e.state_put("script", id, None)? {
                    return Err(missing().into());
                }
                ingest::forget(e);
                acknowledged()
            }
            _ => match e.state_get("script", id) {
                Some(s) => ok(json!({"_id": id, "found": true, "script": s["script"]})),
                None => with(404, json!({"_id": id, "found": false})),
            },
        }
    }

    fn simulate(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let p = match id {
            Some(id) => ingest::pipeline(&app.engine, id)?,
            None => Arc::new(
                crate::filters::Ingest::new(&b["pipeline"], &app.engine.env())
                    .map_err(|e| EsError::bad("parse_exception", format!("{e:#}")))?,
            ),
        };
        // Those who only may look at pipelines would see what these know otherwise.
        let sees = self.who.cluster(rights::cluster::ENRICH_READ | rights::cluster::PIPES);
        let docs = b["docs"].as_array().into_iter().flatten().map(|d| {
            let get = |k: &str| d.get(k).and_then(Value::as_str).unwrap_or(k).to_string();
            let doc = d["_source"].as_object().cloned().unwrap_or_default();
            let run = || p.run(crate::filters::ingested(doc, &get("_index"), Some(&get("_id"))));
            match if sees { run() } else { crate::enrich::without(run) } {
                Ok(Some(mut e)) => {
                    let m = |e: &mut crate::event::Event, k| e.meta.shift_remove(k).unwrap_or_default();
                    json!({"doc": {"_index": m(&mut e, "_index"), "_id": m(&mut e, "_id"), "_ingest": m(&mut e, "_ingest"), "_source": e.data}})
                }
                Ok(None) => Value::Null,
                Err(m) => json!({"error": {"type": "illegal_argument_exception", "reason": m}}),
            }
        });
        ok(json!({"docs": docs.collect::<Vec<_>>()}))
    }
}

/// The actions of an `_aliases` request.
fn alias_actions(b: &Value) -> impl Iterator<Item = (&String, &Value)> {
    b["actions"].as_array().into_iter().flatten().filter_map(|a| a.as_object()?.iter().next())
}

/// One change for each index and alias that an `_aliases` request is about: what to do, the index and
/// the alias. An empty one ends each action.
fn alias_changes(e: &Engine, b: &Value) -> Result<Vec<(String, String, Option<String>)>> {
    let mut out = Vec::new();
    for (k, v) in alias_actions(b) {
        let names = |one: &str, many: &str| -> Vec<String> {
            match v.get(one).or_else(|| v.get(many)) {
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
                Some(Value::String(s)) => vec![s.clone()],
                _ => vec![],
            }
        };
        if !matches!(k.as_str(), "add" | "remove" | "remove_index") {
            return Err(EsError::parsing(format!("alias action [{k}] is not supported")).into());
        }
        for i in names("index", "indices") {
            for x in e.resolve(&i, false)? {
                if k == "remove_index" {
                    out.push((k.clone(), x.name.clone(), None));
                    continue;
                }
                for a in names("alias", "aliases") {
                    if k == "add" {
                        out.push((k.clone(), x.name.clone(), Some(a)));
                        continue;
                    }
                    let there = e.aliases();
                    let hits = there.iter().filter(|(n, t)| glob(&a, n) && t.contains_key(&x.name));
                    let hits: Vec<&String> = hits.map(|(n, _)| n).collect();
                    if hits.is_empty() && v["must_exist"] != false && !a.contains('*') {
                        let m = format!("aliases [{a}] missing");
                        return Err(EsError::new(404, "aliases_not_found_exception", m).into());
                    }
                    out.extend(hits.into_iter().map(|h| (k.clone(), x.name.clone(), Some(h.clone()))));
                }
            }
        }
        out.push(Default::default());
    }
    Ok(out)
}

fn not_found() -> EsError {
    EsError::new(404, "resource_not_found_exception", "not found")
}

fn acknowledged() -> Result<Reply> {
    ok(json!({"acknowledged": true}))
}

fn status_of(o: Outcome) -> u16 {
    match o {
        Outcome::Created => 201,
        Outcome::NotFound => 404,
        _ => 200,
    }
}

fn result_json(index: &str, d: &Done) -> Value {
    json!({
        "_index": d.place.as_deref().unwrap_or(index), "_id": d.id, "_version": d.stamp.version, "result": d.outcome.name(),
        "_shards": {"total": 1, "successful": 1, "failed": 0}, "_seq_no": d.stamp.seq, "_primary_term": 1
    })
}

fn settings_of(i: &Idx, flat: bool) -> Value {
    shown_settings(&i.settings.read(), Some(i), flat)
}

/// Settings the way Elasticsearch shows them: nested, and every value a string.
fn shown_settings(settings: &Value, i: Option<&Idx>, flat: bool) -> Value {
    let (parts, copies) = i.map_or((1, 1), Idx::spread);
    let mut all =
        json!({"number_of_shards": parts.to_string(), "number_of_replicas": (copies - 1).to_string()});
    if let Some(i) = i {
        all["uuid"] = json!(i.uuid);
        all["provided_name"] = json!(i.name);
        all["creation_date"] = json!(i.created.to_string());
        all["version.created"] = json!("8521000");
        if i.hidden() {
            all["hidden"] = json!("true");
        }
    }
    let fixed = ["number_of_shards", "number_of_replicas", "uuid", "creation_date"];
    for (k, v) in settings.as_object().into_iter().flatten() {
        if !k.starts_with("pudu.") && !fixed.contains(&k.as_str()) {
            all[k] = match v {
                Value::Array(a) => a.iter().map(|v| json!(crate::event::display(v))).collect(),
                v => json!(crate::event::display(v)),
            };
        }
    }
    let all = all.as_object().unwrap();
    if flat {
        return all.iter().map(|(k, v)| (format!("index.{k}"), v.clone())).collect::<Map<_, _>>().into();
    }
    let mut e = Event::default();
    for (k, v) in all {
        e.set(&crate::event::Path::dotted(&format!("index.{k}")), v.clone());
    }
    Value::Object(e.data)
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

/// The color of an index.
fn health(s: &shards::read::Stat) -> &'static str {
    if s.missing > 0 {
        "red"
    } else {
        "green"
    }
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
