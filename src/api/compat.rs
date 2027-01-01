//! What Kibana and other tools of the Elastic stack ask a server besides documents and searches.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::facts::{self, Counts};
use super::{memory, ok, raw, settings_of, with, App, Call, Reply, ES_VERSION};
use crate::dates::now_ms;
use crate::entry;
use crate::error::EsError;
use crate::lifecycle;
use crate::security::rights::index;
use crate::shards::EXCLUDE;
use crate::storage::{self, deep_merge, flat_settings, glob, is_pattern, mapping_for, Idx, Scope};

/// Finished searches that wait to be picked up take at most this much memory.
const KEPT_BYTES: usize = 32 << 20;

/// The answer to an `_async_search`.
pub struct Kept {
    pub expires: Instant,
    start: i64,
    end: i64,
    /// The response as JSON.
    body: Arc<str>,
    /// See `Call::finished`.
    flat: bool,
    /// See `Who::mark`.
    owner: String,
}

/// The parts of the Elastic stack, whether they belong to a basic licence, and whether they are
/// switched on. Kibana hides what is not.
const FEATURES: [(&str, bool, bool); 27] = [
    ("aggregate_metric", true, false),
    ("analytics", true, true),
    ("archive", false, true),
    ("ccr", false, true),
    ("data_streams", true, true),
    ("data_tiers", true, false),
    ("enrich", true, true),
    ("enterprise_search", false, true),
    ("eql", true, false),
    ("esql", true, true),
    ("frozen_indices", true, false),
    ("graph", false, true),
    ("ilm", true, true),
    ("logsdb", true, false),
    ("logstash", false, true),
    ("ml", false, false),
    ("monitoring", true, false),
    ("rollup", true, false),
    ("searchable_snapshots", false, true),
    ("security", true, false),
    ("slm", true, true),
    ("spatial", true, true),
    ("sql", true, true),
    ("transform", true, false),
    ("universal_profiling", false, true),
    ("voting_only", true, false),
    ("watcher", false, true),
];

fn features() -> Map<String, Value> {
    FEATURES.iter().map(|(n, a, e)| (n.to_string(), json!({"available": a, "enabled": e}))).collect()
}

/// The parts of a JSON value that a `filter_path` such as `hits.hits._id,**.name` keeps.
fn keep(v: &Value, paths: &[&[&str]]) -> Option<Value> {
    match v {
        Value::Array(a) => {
            let l: Vec<Value> = a.iter().filter_map(|v| keep(v, paths)).collect();
            (!l.is_empty()).then_some(Value::Array(l))
        }
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, v) in o {
                match below(k, paths) {
                    None => {
                        out.insert(k.clone(), v.clone());
                    }
                    Some(next) if next.is_empty() => {}
                    Some(next) => {
                        if let Some(v) = keep(v, &next) {
                            out.insert(k.clone(), v);
                        }
                    }
                }
            }
            (!out.is_empty()).then_some(Value::Object(out))
        }
        _ => None,
    }
}

/// What is left of the paths below a key. `None` when one of them ends here.
fn below<'a>(key: &str, paths: &[&'a [&'a str]]) -> Option<Vec<&'a [&'a str]>> {
    let mut next = Vec::new();
    for p in paths {
        match p {
            ["**"] => return None,
            ["**", rest @ ..] => {
                next.push(*p);
                if glob(rest[0], key) {
                    match &rest[1..] {
                        [] => return None,
                        r => next.push(r),
                    }
                }
            }
            [first, rest @ ..] if glob(first, key) => match rest {
                [] => return None,
                r => next.push(r),
            },
            _ => {}
        }
    }
    Some(next)
}

fn drop_paths(v: &mut Value, paths: &[&[&str]]) {
    match v {
        Value::Array(a) => a.iter_mut().for_each(|v| drop_paths(v, paths)),
        Value::Object(o) => o.retain(|k, v| match below(k, paths) {
            None => false,
            Some(next) => {
                if !next.is_empty() {
                    drop_paths(v, &next);
                }
                true
            }
        }),
        _ => {}
    }
}

pub fn filter_path(v: Value, spec: &str) -> Value {
    let split = |out: bool| -> Vec<Vec<&str>> {
        let l = spec.split(',').map(str::trim).filter(|p| !p.is_empty() && p.starts_with('-') == out);
        l.map(|p| p.trim_start_matches('-').split('.').collect()).collect()
    };
    let (keeps, drops) = (split(false), split(true));
    let mut v = if keeps.is_empty() {
        v
    } else {
        keep(&v, &keeps.iter().map(Vec::as_slice).collect::<Vec<_>>()).unwrap_or_else(|| json!({}))
    };
    drop_paths(&mut v, &drops.iter().map(Vec::as_slice).collect::<Vec<_>>());
    v
}

impl Call<'_> {
    /// The nodes that a request wants to have no parts of indices. That is the only setting of the
    /// cluster that can be changed.
    pub(super) fn exclude(&self) -> Result<Option<String>> {
        let b = self.json()?;
        let mut out = None;
        for kind in ["persistent", "transient"] {
            for (k, v) in
                flat_settings(&b[kind]).as_object().into_iter().flatten().filter(|(k, _)| !k.is_empty())
            {
                if k != EXCLUDE.1 || !(v.is_string() || v.is_null()) {
                    let m = format!("[{k}] cannot be changed, only {}. See pudu.toml", EXCLUDE.1);
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                out = Some(v.as_str().filter(|v| !v.is_empty()).map(Into::into));
            }
        }
        out.ok_or_else(|| EsError::bad("action_request_validation_exception", "no settings to update").into())
    }

    /// Requests that are only here for the sake of other programs. `None` if it is not one.
    pub(super) fn compat(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        let e = &app.engine;
        Some(match (m, p) {
            ("GET", ["_cluster", "health", rest @ ..]) => self.health(app, rest.first().copied()),
            ("GET", ["_cluster", "state"]) => self.cluster_state(app, "_all", None),
            ("GET", ["_cluster", "state", metrics]) => self.cluster_state(app, metrics, None),
            ("GET", ["_cluster", "state", metrics, l]) => self.cluster_state(app, metrics, Some(l)),
            ("GET", ["_cluster", "stats"]) => self.cluster_stats(app, None),
            ("GET", ["_cluster", "stats", "nodes", l]) => self.cluster_stats(app, Some(l)),
            ("GET", ["_cluster", "settings"]) => {
                let mut v = json!({"persistent": {}, "transient": {}});
                if let Some(x) = e.state_get(EXCLUDE.0, EXCLUDE.1) {
                    v["persistent"] = if self.flag("flat_settings") {
                        json!({EXCLUDE.1: x})
                    } else {
                        json!({"cluster": {"routing": {"allocation": {"exclude": {"_name": x}}}}})
                    };
                }
                if self.flag("include_defaults") {
                    let mb = e.cfg.storage.max_body_mb;
                    v["defaults"] = if self.flag("flat_settings") {
                        json!({
                            "action.auto_create_index": "true", "http.max_content_length": format!("{mb}mb"),
                            "search.allow_expensive_queries": "true", "script.allowed_types": [],
                            "script.disable_max_compilations_rate": "false"
                        })
                    } else {
                        json!({
                            "action": {"auto_create_index": "true"}, "http": {"max_content_length": format!("{mb}mb")},
                            "search": {"allow_expensive_queries": "true"}, "script": {"allowed_types": []}
                        })
                    };
                }
                ok(v)
            }
            // Checked before all nodes get it.
            ("PUT", ["_cluster", "settings"]) if entry::index() > 0 => self.exclude().and_then(|x| {
                e.state_put(EXCLUDE.0, EXCLUDE.1, x.clone().map(Value::String))?;
                ok(json!({"acknowledged": true, "persistent": {EXCLUDE.1: x}, "transient": {}}))
            }),
            ("PUT", ["_cluster", "settings"]) => Err(EsError::bad(
                "illegal_argument_exception",
                "cluster settings cannot be changed, see pudu.toml",
            )
            .into()),
            ("GET", ["_nodes", ..]) => self.nodes(app),
            ("GET", ["_license"]) => ok(json!({"license": {
                "status": "active", "uid": e.cluster_uuid(), "type": "basic", "issue_date": "2024-01-01T00:00:00.000Z",
                "issue_date_in_millis": 1_704_067_200_000i64, "max_nodes": 1000, "max_resource_units": null,
                "issued_to": "pudu", "issuer": "pudu", "start_date_in_millis": -1
            }})),
            ("GET", ["_xpack"]) => ok(json!({
                "build": {"hash": "pudu", "date": "2024-01-01T00:00:00.000Z"},
                "license": {"uid": e.cluster_uuid(), "type": "basic", "mode": "basic", "status": "active"},
                "features": features()
            })),
            ("GET", ["_xpack", "usage"]) => ok(features().into()),
            ("GET", ["_ilm", "policy", rest @ ..]) => self.policies(app, rest.first().unwrap_or(&"*")),
            // Kibana sends its own measurements, which Elasticsearch ignores too unless told not to.
            ("POST", ["_monitoring", "bulk"]) => ok(json!({"took": 0, "ignored": true, "errors": false})),
            ("GET", [_, "_ccr", "info"]) => ok(json!({"follower_indices": []})),
            ("GET", ["_rollup", "data", _] | [_, "_rollup", "data"]) => ok(json!({})),
            ("GET", ["_remote", "info"]) => ok(super::remote::info(app)),
            ("GET", ["_resolve", "index", x]) if super::remote::is_abroad(x) => self.resolve_abroad(app, x),
            ("GET", ["_ml", "anomaly_detectors", ..]) => ok(json!({"count": 0, "jobs": []})),
            ("GET", ["_resolve", "index", x]) => self.resolve_index(app, x),
            ("GET", ["_resolve", "cluster", rest @ ..]) => self.resolve_cluster(app, rest.first().copied()),
            ("POST", ["_index_template", "_simulate", rest @ ..]) => {
                self.simulate_template(app, rest.first())
            }
            ("POST", ["_index_template", "_simulate_index", name]) => {
                self.compose(app, e.matching_templates(name))
            }
            ("POST" | "GET", ["_async_search"]) => self.async_start(app, "*"),
            ("POST" | "GET", [i, "_async_search"]) => self.async_start(app, i),
            ("GET", ["_async_search", "status", id]) => self.async_get(app, id, true),
            ("GET", ["_async_search", id]) => self.async_get(app, id, false),
            ("DELETE", ["_async_search", id]) => self.async_delete(app, id),
            _ => return None,
        })
    }

    /// Applies the parameters that change the form of any answer.
    pub(super) fn shaped(&self, r: Reply) -> Result<Reply> {
        let (spec, readable) = (self.param("filter_path"), self.is_readable());
        if r.ctype != "application/json" || (spec.is_none() && !readable) {
            return Ok(r);
        }
        let mut v = serde_json::from_slice(&r.body)?;
        if readable {
            super::overview::for_people(&mut v);
        }
        if let Some(spec) = spec {
            v = filter_path(v, spec);
        }
        Ok(Reply { body: v.to_string().into_bytes(), ..r })
    }

    /// The state of the cluster, or of some indices. It can wait until that is good enough.
    fn health(&self, app: &App, expr: Option<&str>) -> Result<Reply> {
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let level = self.param("level").unwrap_or("cluster");
        if !matches!(level, "cluster" | "indices" | "shards") {
            let m = "level parameter must be one of [cluster] or [indices] or [shards] but was";
            return Err(bad(format!("{m} [{level}]")).into());
        }
        let colors = ["green", "yellow", "red"];
        let color = |s: &str| colors.iter().position(|c| s.eq_ignore_ascii_case(c));
        let wanted = match self.param("wait_for_status") {
            Some(s) => Some(color(s).ok_or_else(|| bad(format!("unknown cluster health status [{s}]")))?),
            None => None,
        };
        let nodes = self.param("wait_for_nodes").map(few).transpose()?;
        let copies = match self.param("wait_for_active_shards") {
            None => None,
            Some("all") => Some(usize::MAX),
            Some(n) => Some(n.parse().map_err(|_| bad(format!("cannot parse ActiveShardCount[{n}]")))?),
        };
        let time = match self.param("timeout") {
            None => Duration::from_secs(30),
            Some("0") => Duration::ZERO,
            Some(t) => super::alive("timeout", t)?,
        };
        let end = Instant::now() + time;
        loop {
            let found = match expr {
                None => Some(app.engine.all()),
                Some(x) if self.is_nothing(x) => Some(vec![]),
                Some(x) => match self.indices(app, x) {
                    Ok(l) => Some(l),
                    Err(e) if EsError::of(&e).kind == "index_not_found_exception" => None,
                    Err(e) => return Err(e),
                },
            };
            let about = app.engine.cluster().map(|c| c.about());
            let (mut status, up, _) = facts::health(about.as_ref());
            let there = found.is_some();
            let l = found.unwrap_or_default();
            let counts = facts::count(&l, about.as_ref());
            let sum = facts::sum(&counts);
            if !there {
                status = "red".into();
            } else if expr.is_some() && about.as_ref().is_none_or(|a| a["leader"].is_string()) {
                status = sum.status().into();
            }
            let enough = there
                && wanted.is_none_or(|w| color(&status).is_some_and(|c| c <= w))
                && nodes.as_ref().is_none_or(|n| n(up))
                && copies.is_none_or(|n| if n == usize::MAX { sum.missing == 0 } else { sum.active >= n });
            let late = !enough && Instant::now() >= end;
            if !enough && !late {
                crate::halt::check()?;
                std::thread::sleep(Duration::from_millis(100).min(end - Instant::now().min(end)));
                continue;
            }
            let mut v = json!({
                "cluster_name": "pudu", "status": status, "timed_out": late, "number_of_nodes": up,
                "number_of_data_nodes": up, "active_primary_shards": sum.first, "active_shards": sum.active,
                "relocating_shards": 0, "initializing_shards": 0, "unassigned_shards": sum.missing,
                "unassigned_primary_shards": sum.missing_first, "delayed_unassigned_shards": 0,
                "number_of_pending_tasks": 0, "number_of_in_flight_fetch": 0,
                "task_max_waiting_in_queue_millis": 0, "active_shards_percent_as_number": sum.percent()
            });
            if level != "cluster" {
                let each =
                    l.iter().zip(&counts).map(|(i, c)| (i.name.clone(), of_index(i, c, level == "shards")));
                v["indices"] = Value::Object(each.collect());
            }
            return super::with(if late { 408 } else { 200 }, v);
        }
    }

    /// What the nodes are, and with `stats` also how they are doing.
    fn nodes(&self, app: &App) -> Result<Reply> {
        let stats = self.path.iter().skip(1).any(|p| p == "stats");
        let l = if stats { facts::everywhere(app, true) } else { facts::known(app) };
        // This request does not count.
        let busy = app.engine.server.busy().saturating_sub(1);
        let all = l.len();
        let node = |f: facts::Facts| {
            let host = f.address().0;
            let mut v = json!({
                "name": f.name, "ip": host, "host": host, "version": ES_VERSION, "build_flavor": "default",
                "roles": ["data", "ingest", "master"], "http": {"publish_address": f.addr}
            });
            if f.here {
                v["process"] = json!({"mem": {"resident_in_bytes": memory().0}});
                v["indices"] = json!({"search": {"query_current": busy}});
            }
            let a = &f.about;
            if a.is_object() {
                let n = |p: &str| a.pointer(p).cloned().unwrap_or_default();
                let left = |all: &str, free: &str| {
                    Some(a.pointer(all)?.as_u64()?.saturating_sub(a.pointer(free)?.as_u64()?))
                };
                v["timestamp"] = json!(now_ms());
                v["process"] = json!({
                    "timestamp": now_ms(), "open_file_descriptors": n("/files/open"),
                    "max_file_descriptors": n("/files/limit"),
                    "mem": {"resident_in_bytes": n("/memory/resident"), "private_in_bytes": n("/memory/private")}
                });
                let ram = left("/ram/total", "/ram/free");
                let load = |i: usize| a["load"][i].clone();
                v["os"] = json!({
                    "timestamp": now_ms(),
                    "cpu": {"percent": a["cpu"], "load_average": {"1m": load(0), "5m": load(1), "15m": load(2)}},
                    "mem": {"total_in_bytes": n("/ram/total"), "free_in_bytes": n("/ram/free"), "used_in_bytes": ram}
                });
                let (total, free) = (n("/disk/total"), n("/disk/free"));
                let disk =
                    json!({"total_in_bytes": total, "free_in_bytes": free, "available_in_bytes": free});
                v["fs"] = json!({"timestamp": now_ms(), "total": disk});
                v["indices"]["docs"] = json!({"count": n("/indices/docs")});
                v["indices"]["store"] = json!({"size_in_bytes": n("/indices/bytes")});
                v["indices"]["search"] =
                    json!({"query_current": if f.here { json!(busy) } else { n("/busy") }});
            }
            v
        };
        let is_there = |f: &facts::Facts| f.up || f.here;
        let nodes: Map<String, Value> =
            l.into_iter().filter(is_there).map(|f| (f.id.clone(), node(f))).collect();
        ok(json!({
            "_nodes": {"total": all, "successful": nodes.len(), "failed": all - nodes.len()},
            "cluster_name": "pudu", "nodes": nodes
        }))
    }

    fn policies(&self, app: &App, pat: &str) -> Result<Reply> {
        let e = &app.engine;
        let mut out = Map::new();
        for (n, p) in e.state_list("ilm_policy").into_iter().filter(|(n, _)| glob(pat, n)) {
            let all = e.all();
            let used = all.iter().filter(|i| lifecycle::policy_of(i).as_deref() == Some(&n));
            let sees = |i: &&String| self.who.on(i, index::VIEW | index::MONITOR).is_some();
            let used: Vec<&String> = used.map(|i| &i.name).filter(sees).collect();
            let names = |t: &Value| {
                let s = flat_settings(t["template"].get("settings").unwrap_or(&Value::Null));
                storage::setting(&s, "lifecycle.name").is_some_and(|x| x == n.as_str())
            };
            let templates = e.state_list("index_template").into_iter().filter(|(_, t)| names(t));
            let mut streams: Vec<String> = used.iter().filter_map(|i| e.stream_of(i)).collect();
            streams.dedup();
            let used = json!({
                "indices": used, "data_streams": streams,
                "composable_templates": templates.map(|(n, _)| n).collect::<Vec<_>>()
            });
            let v = p.get("version").cloned().unwrap_or(json!(1));
            let at = p.get("modified_date").cloned().unwrap_or(json!("2024-01-01T00:00:00.000Z"));
            out.insert(
                n,
                json!({"version": v, "modified_date": at, "policy": p["policy"], "in_use_by": used}),
            );
        }
        if out.is_empty() && !pat.contains('*') {
            let m = format!("Lifecycle policy not found: {pat}");
            return Err(EsError::new(404, "resource_not_found_exception", m).into());
        }
        ok(out.into())
    }

    fn resolve_index(&self, app: &App, expr: &str) -> Result<Reply> {
        let scope = self.scope();
        if !scope.open && !scope.closed && !scope.lenient {
            // Then a pattern is the name of something that there is not.
            if let Some(p) = expr.split(',').find(|p| p.contains('*')) {
                return Err(EsError::index_not_found(p).into());
            }
        }
        storage::check_list(expr, scope)?;
        let e = &app.engine;
        for (_, n) in storage::parts(expr).filter(|(out, n)| !out && !is_pattern(n) && !scope.lenient) {
            if !self.shows(n) && !e.stream_of(n).is_some_and(|s| self.shows(&s)) {
                return Err(crate::security::forbidden(n).into());
            }
            if e.index(n).is_none() && e.stream(n).is_none() && !e.aliases().contains_key(n) {
                return Err(EsError::index_not_found(n).into());
            }
        }
        let v = self.resolved(app, expr);
        let none = v.as_object().into_iter().flatten().all(|l| l.1.as_array().is_some_and(Vec::is_empty));
        if none && self.param("allow_no_indices") == Some("false") {
            return Err(EsError::index_not_found(expr).into());
        }
        ok(v)
    }

    /// The names of indices, aliases and data streams that fit, and that somebody may know about.
    pub(super) fn resolved(&self, app: &App, expr: &str) -> Value {
        self.resolved_for(app, expr, self.scope(), &|n| self.shows(n))
    }

    /// The same for somebody who may see some names.
    pub(super) fn resolved_for(
        &self,
        app: &App,
        expr: &str,
        scope: Scope,
        shows: &dyn Fn(&str) -> bool,
    ) -> Value {
        let (e, hidden) = (&app.engine, scope.hidden);
        let fits = |n: &str, hide: bool| {
            let shown = shows(n) || e.stream_of(n).is_some_and(|s| shows(&s));
            shown
                && storage::parts(expr).fold(false, |hit, (out, p)| match out {
                    true => hit && !glob(p, n),
                    false => {
                        let fits = p == "_all" || glob(p, n);
                        hit || (fits && (hidden || !hide || !is_pattern(p) || p.starts_with('.')))
                    }
                })
        };
        let mut of: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let aliases = e.aliases();
        for (a, t) in aliases.iter().filter(|(a, _)| shows(a)) {
            t.keys().for_each(|i| of.entry(i.clone()).or_default().push(a.clone()));
        }
        let mut indices = Vec::new();
        // Only patterns leave out what is closed or open.
        let named = |n: &str| expr.split(',').any(|p| p == n);
        let meant = |i: &Idx| if i.is_closed() { scope.closed } else { scope.open } || named(&i.name);
        for i in e.all().into_iter().filter(|i| fits(&i.name, i.hidden()) && meant(i)) {
            let state = if i.is_closed() { "closed" } else { "open" };
            let about = if i.hidden() { vec!["hidden", state] } else { vec![state] };
            let mut v = json!({"name": i.name, "attributes": about});
            if let Some(a) = of.get(&i.name) {
                v["aliases"] = json!(a);
            }
            if let Some(s) = e.stream_of(&i.name) {
                v["data_stream"] = json!(s);
            }
            indices.push(v);
        }
        let named = aliases.iter().filter(|(a, t)| fits(a, t.values().any(|o| o["is_hidden"] == true)));
        let named: Vec<Value> =
            named.map(|(a, t)| json!({"name": a, "indices": t.keys().collect::<Vec<_>>()})).collect();
        let streams = e.state_list("data_stream").into_iter().filter(|(n, d)| fits(n, d["hidden"] == true));
        let streams: Vec<Value> = streams
            .map(|(n, _)| {
                let l = e.stream(&n).unwrap_or_default();
                json!({"name": n, "backing_indices": l, "timestamp_field": "@timestamp"})
            })
            .collect();
        json!({"indices": indices, "aliases": named, "data_streams": streams})
    }

    fn simulate_template(&self, app: &App, name: Option<&&str>) -> Result<Reply> {
        let b = self.json()?;
        let t = match name {
            _ if b.is_object() => b,
            Some(n) => app.engine.state_get("index_template", n).ok_or_else(|| {
                EsError::bad(
                    "illegal_argument_exception",
                    format!("unable to simulate template [{n}] that does not exist"),
                )
            })?,
            None => return Err(EsError::parsing("request body is required").into()),
        };
        self.compose(app, app.engine.composed(&t))
    }

    /// What a new index would get from a list of templates.
    fn compose(&self, app: &App, templates: Vec<Value>) -> Result<Reply> {
        let (mut settings, mut aliases) = (json!({}), json!({}));
        for t in &templates {
            if let Some(s) = t.get("settings") {
                deep_merge(&mut settings, &flat_settings(s));
            }
            if let Some(a) = t.get("aliases") {
                deep_merge(&mut aliases, a);
            }
        }
        let mut mapping = mapping_for(&app.engine.cfg, "", &settings)?;
        mapping.modern = true;
        for m in templates.iter().filter_map(|t| t.get("mappings")) {
            mapping.merge_lenient(m)?;
        }
        ok(json!({
            "template": {"settings": super::shown_settings(&settings, None, false), "mappings": mapping.shown(), "aliases": aliases},
            "overlapping": []
        }))
    }

    /// Searches are fast enough to be waited for, so there is only ever a finished answer.
    fn async_start(&self, app: &App, index: &str) -> Result<Reply> {
        let start = now_ms();
        let b = self.search_body(app)?;
        let (body, _taken) = self.run_search(app, index, &b)?;
        self.finished(app, start, body, false)
    }

    /// Shows an answer, and keeps it if the client asks for that. `flat` ones are not inside of
    /// anything.
    pub(super) fn finished(&self, app: &App, start: i64, body: String, flat: bool) -> Result<Reply> {
        let b = self.json().unwrap_or_default();
        let ttl = match self.param("keep_alive").or(b["keep_alive"].as_str()) {
            Some(_) => self.ttl("keep_alive")?,
            None => Duration::from_secs(5 * 86400),
        };
        let k = Kept {
            expires: Instant::now() + ttl,
            start,
            end: now_ms(),
            body: body.into(),
            flat,
            owner: self.who.mark(),
        };
        if !self.flag("keep_on_completion") && b["keep_on_completion"] != true {
            return raw(200, k.to_json(None, false));
        }
        let id = app.own_id();
        let answer = k.to_json(Some(&id), false);
        let mut all = app.kept.lock();
        all.insert(id, k);
        while all.len() > 1 && all.values().map(|k| k.body.len()).sum::<usize>() > KEPT_BYTES {
            // The one that would go first anyway.
            let Some(first) = all.iter().min_by_key(|(_, k)| k.expires).map(|(i, _)| i.clone()) else {
                break;
            };
            all.remove(&first);
        }
        raw(200, answer)
    }

    pub(super) fn async_delete(&self, app: &App, id: &str) -> Result<Reply> {
        let mut all = app.kept.lock();
        if all.get(id).is_none_or(|k| k.owner != self.who.mark()) {
            return Err(gone(id));
        }
        all.remove(id);
        ok(json!({"acknowledged": true}))
    }

    pub(super) fn async_get(&self, app: &App, id: &str, status: bool) -> Result<Reply> {
        let ttl = self.param("keep_alive").map(|_| self.ttl("keep_alive")).transpose()?;
        let mut all = app.kept.lock();
        let k = all.get_mut(id).filter(|k| k.owner == self.who.mark()).ok_or_else(|| gone(id))?;
        if let Some(t) = ttl {
            k.expires = k.expires.max(Instant::now() + t);
        }
        raw(200, k.to_json(Some(id), status))
    }

    /// Fails if a parameter asks for a kind of index that there is not.
    pub(super) fn wildcards(&self) -> Result<()> {
        const KINDS: [&str; 5] = ["open", "closed", "hidden", "none", "all"];
        let l = self.param("expand_wildcards").unwrap_or("").split(',').map(str::trim);
        match l.into_iter().find(|k| !k.is_empty() && !KINDS.contains(k)) {
            Some(k) => Err(EsError::bad(
                "illegal_argument_exception",
                format!("No valid expand wildcard value [{k}]"),
            )
            .into()),
            None => Ok(()),
        }
    }

    /// `GET /index`: everything about indexes.
    pub(super) fn about(&self, app: &App, expr: &str) -> Result<Reply> {
        let list = self.indices(app, expr)?;
        if list.is_empty() && !expr.contains('*') && !self.flag("ignore_unavailable") {
            return Err(EsError::index_not_found(expr).into());
        }
        let wants = |f: &str| self.param("features").is_none_or(|l| l.split(',').any(|x| x == f));
        let mut o = Map::new();
        for x in list {
            let mut v = json!({});
            if wants("aliases") {
                v["aliases"] = self.aliases_of(app, &x.name);
            }
            if wants("mappings") {
                v["mappings"] = x.mapping.read().shown();
            }
            if wants("settings") {
                v["settings"] = settings_of(&x, self.flag("flat_settings"));
            }
            if let Some(s) = app.engine.stream_of(&x.name) {
                v["data_stream"] = json!(s);
            }
            o.insert(x.name.clone(), v);
        }
        with(200, Value::Object(o))
    }
}

fn gone(id: &str) -> anyhow::Error {
    EsError::new(404, "resource_not_found_exception", id).into()
}

impl Kept {
    fn to_json(&self, id: Option<&str>, status: bool) -> String {
        let id = id.map_or(String::new(), |i| format!("\"id\":{},", json!(i)));
        let left = self.expires.saturating_duration_since(Instant::now()).as_millis() as i64;
        let head = format!(
            "{id}\"is_partial\":false,\"is_running\":false,\"start_time_in_millis\":{},\"expiration_time_in_millis\":{},\"completion_time_in_millis\":{}",
            self.start,
            now_ms() + left,
            self.end
        );
        if status {
            let shards = "{\"total\":1,\"successful\":1,\"skipped\":0,\"failed\":0}";
            return format!("{{{head},\"_shards\":{shards},\"completion_status\":200}}");
        }
        if self.flat {
            let rest = self.body.strip_prefix('{').unwrap_or("}");
            return format!("{{{id}\"is_partial\":false,\"is_running\":false,{rest}");
        }
        format!("{{{head},\"response\":{}}}", self.body)
    }
}

/// The state of one index, and of each of its parts.
fn of_index(i: &Idx, parts: &[Counts], each: bool) -> Value {
    let c = facts::sum(&[parts.to_vec()]);
    let mut v = json!({
        "status": c.status(), "number_of_shards": parts.len(), "number_of_replicas": i.spread().1 - 1,
        "active_primary_shards": c.first, "active_shards": c.active, "relocating_shards": 0,
        "initializing_shards": 0, "unassigned_shards": c.missing, "unassigned_primary_shards": c.missing_first
    });
    if each {
        let part = |(n, c): (usize, &Counts)| {
            let v = json!({
                "status": c.status(), "primary_active": c.first == 1, "active_shards": c.active,
                "relocating_shards": 0, "initializing_shards": 0, "unassigned_shards": c.missing,
                "unassigned_primary_shards": c.missing_first
            });
            (n.to_string(), v)
        };
        v["shards"] = Value::Object(parts.iter().enumerate().map(part).collect());
    }
    v
}

/// How many nodes there have to be: `3`, `>=2`, `<5` or `ge(2)`.
fn few(s: &str) -> Result<impl Fn(usize) -> bool> {
    let ops = [(">=", "ge("), ("<=", "le("), (">", "gt("), ("<", "lt(")];
    let found = ops.iter().position(|(a, b)| s.starts_with(a) || s.starts_with(b));
    let number = match found {
        Some(o) => {
            s.strip_prefix(ops[o].0).or_else(|| s.strip_prefix(ops[o].1)?.strip_suffix(')')).unwrap_or("")
        }
        None => s,
    };
    let n: usize = number
        .trim()
        .parse()
        .map_err(|_| EsError::bad("number_format_exception", format!("For input string: \"{number}\"")))?;
    Ok(move |up: usize| match found {
        Some(0) => up >= n,
        Some(1) => up <= n,
        Some(2) => up > n,
        Some(3) => up < n,
        _ => up == n,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths() {
        let v = json!({"took": 1, "hits": {"total": 2, "hits": [{"_id": "a", "_source": {"x": {"name": 1}}}, {"_id": "b"}]}, "e": {}});
        let f = |s: &str| filter_path(v.clone(), s);
        assert_eq!(f("took,hits.total"), json!({"took": 1, "hits": {"total": 2}}));
        assert_eq!(f("hits.hits._id"), json!({"hits": {"hits": [{"_id": "a"}, {"_id": "b"}]}}));
        assert_eq!(f("**.name"), json!({"hits": {"hits": [{"_source": {"x": {"name": 1}}}]}}));
        assert_eq!(f("h*.t*"), json!({"hits": {"total": 2}}));
        assert_eq!(f("nope"), json!({}));
        assert_eq!(f("-hits,-e"), json!({"took": 1}));
        assert_eq!(f("hits,-hits.hits"), json!({"hits": {"total": 2}}));
        assert_eq!(f("hits.**"), json!({"hits": v["hits"]}));
    }
}
