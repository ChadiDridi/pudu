//! What there is and where: `_segments`, `_recovery`, `_cluster/state` and `_cluster/stats`. Programs that watch a
//! cluster ask for these.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::cat::{human, human_time, Copy, Places};
use super::facts::{self, Facts};
use super::{ok, settings_of, App, Call, Reply, ES_VERSION};
use crate::dates::{format_ms, now_ms};
use crate::error::EsError;
use crate::security::rights::{cluster, index, Set};
use crate::shards;
use crate::storage::{glob, Begun, Idx, Resolved, Scope};

/// How a copy of a part got its data, or gets it.
pub(super) struct Recovery {
    pub index: String,
    pub part: usize,
    pub first: bool,
    pub kind: &'static str,
    /// `DONE` if it is.
    pub stage: &'static str,
    /// In milliseconds since 1970.
    pub start: i64,
    pub took: u64,
    /// The node with the data, if it was another one.
    pub from: Option<String>,
    pub to: Option<String>,
    pub files: usize,
    pub bytes: u64,
    /// How many writes came from a log, if somebody has counted them.
    pub writes: Option<usize>,
}

/// What `facts::begun_here` says about one copy.
fn read_begun(v: &Value) -> Begun {
    let n = |k: &str| v[k].as_u64().unwrap_or(0);
    Begun {
        at: v["at"].as_i64().unwrap_or(0),
        took: n("took"),
        made: v["made"] == true,
        files: n("files") as usize,
        bytes: n("bytes"),
        writes: v["writes"].as_u64().map(|n| n as usize),
    }
}

fn share(a: u64, b: u64) -> String {
    format!("{:.1}%", if b > 0 { 100.0 * a as f64 / b as f64 } else { 0.0 })
}

impl Recovery {
    pub fn is_done(&self) -> bool {
        self.stage == "DONE"
    }

    /// How long it took, or takes until now.
    pub fn time(&self) -> i64 {
        if self.is_done() {
            self.took as i64
        } else {
            (now_ms() - self.start).max(0)
        }
    }

    fn json(&self, at: &Places, detailed: bool) -> Value {
        let node = |n: &Option<String>| match at.get(n.as_deref()) {
            Some(f) => {
                let host = f.address().0;
                json!({"id": f.id, "host": host, "transport_address": f.addr, "ip": host, "name": f.name})
            }
            None => json!({}),
        };
        let mut files = json!({
            "total": self.files, "reused": self.files, "recovered": 0,
            "percent": share(self.files as u64, self.files as u64)
        });
        if detailed {
            files["details"] = json!([]);
        }
        let (writes, percent) = match self.writes {
            Some(n) => (n as i64, "100.0%"),
            None => (-1, "-1.0%"),
        };
        let source = match self.kind {
            "EXISTING_STORE" => json!({"bootstrap_new_history_uuid": false}),
            "PEER" => node(&self.from),
            _ => json!({}),
        };
        let mut v = json!({
            "id": self.part, "type": self.kind, "stage": self.stage, "primary": self.first,
            "start_time_in_millis": self.start
        });
        if self.is_done() {
            v["stop_time_in_millis"] = json!(self.start + self.took as i64);
        }
        v["total_time_in_millis"] = json!(self.time());
        v["source"] = source;
        v["target"] = node(&self.to);
        v["index"] = json!({
            "size": {
                "total_in_bytes": self.bytes, "reused_in_bytes": self.bytes, "recovered_in_bytes": 0,
                "recovered_from_snapshot_in_bytes": 0, "percent": share(self.bytes, self.bytes)
            },
            "files": files, "total_time_in_millis": self.took, "source_throttle_time_in_millis": 0,
            "target_throttle_time_in_millis": 0
        });
        v["translog"] = json!({
            "recovered": writes.max(0), "total": writes, "percent": percent, "total_on_start": writes,
            "total_time_in_millis": 0
        });
        v["verify_index"] = json!({"check_index_time_in_millis": 0, "total_time_in_millis": 0});
        v
    }
}

/// A part of `_cluster/state` that can be asked for.
const METRICS: [&str; 7] =
    ["version", "master_node", "blocks", "nodes", "metadata", "routing_table", "routing_nodes"];

/// Who may see numbers of an index, or what it is like, may know that it is there.
const SEEN: Set = index::VIEW | index::MONITOR;

/// How long something waits for the next change if nobody says it.
const WAIT: Duration = Duration::from_secs(60);

impl Call<'_> {
    pub(super) fn segments(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        let copies = self.copies(app, &l)?;
        let (at, all) = (Places::new(app), facts::segments(app, &l));
        let mut out = Map::new();
        for i in &l {
            let mut parts = Map::new();
            for c in copies.iter().filter(|c| c.index == i.name && c.state == "STARTED") {
                let on = all.iter().filter(|a| Some(&a.0) == c.node.as_ref());
                let rows = on.flat_map(|a| a.2.as_array().into_iter().flatten());
                let rows = rows.filter(|s| s["index"] == c.index.as_str() && s["shard"] == c.part);
                let segments: Map<String, Value> = rows
                    .map(|s| {
                        let about = json!({
                            "generation": s["number"], "num_docs": s["docs"], "deleted_docs": s["deleted"],
                            "size_in_bytes": s["bytes"].as_u64().unwrap_or(0), "committed": true, "search": true,
                            "version": s["version"], "compound": false
                        });
                        (crate::event::display(&s["name"]), about)
                    })
                    .collect();
                let copy = json!({
                    "routing": {
                        "state": c.state, "primary": c.first, "node": at.get(c.node.as_deref()).map(|f| &f.id)
                    },
                    "num_committed_segments": segments.len(), "num_search_segments": segments.len(),
                    "segments": segments
                });
                let list = parts.entry(c.part.to_string()).or_insert_with(|| json!([]));
                list.as_array_mut().into_iter().for_each(|l| l.push(copy.clone()));
            }
            out.insert(i.name.clone(), json!({ "shards": parts }));
        }
        let there = copies.iter().filter(|c| c.state == "STARTED").count();
        ok(json!({
            "_shards": {"total": copies.len(), "successful": there, "failed": 0}, "indices": out
        }))
    }

    /// How the copies of some indices got their data.
    pub(super) fn recoveries(&self, app: &App, l: &[Arc<Idx>]) -> Result<Vec<Recovery>> {
        let copies = self.copies(app, l)?;
        let begun = facts::begun(app, l);
        let first = |c: &Copy| {
            let same = |o: &&Copy| o.first && o.index == c.index && o.part == c.part;
            copies.iter().find(same).and_then(|f| f.node.clone())
        };
        let mut out = Vec::new();
        for c in copies.iter().filter(|c| c.node.is_some()) {
            let on = begun.iter().filter(|b| Some(&b.0) == c.node.as_ref());
            let mut rows = on.flat_map(|b| b.2.as_array().into_iter().flatten());
            let row = rows.find(|b| b["index"] == c.index.as_str() && b["shard"] == c.part).map(read_begun);
            let Some(i) = l.iter().find(|i| i.name == c.index) else { continue };
            // A part without documents may not be there yet.
            let b = row.unwrap_or_else(|| Begun { at: i.created, made: true, ..Begun::default() });
            // Later, it was opened like any other.
            let restored = i.restored().filter(|t| *t >= b.at);
            out.push(Recovery {
                index: c.index.clone(),
                part: c.part,
                first: c.first,
                kind: match (c.first, restored) {
                    (false, _) => "PEER",
                    (_, Some(_)) => "SNAPSHOT",
                    _ if i.is_restoring() => "SNAPSHOT",
                    _ if b.made => "EMPTY_STORE",
                    _ => "EXISTING_STORE",
                },
                stage: match c.state {
                    "STARTED" if i.is_restoring() => "INDEX",
                    "STARTED" => "DONE",
                    _ => "TRANSLOG",
                },
                start: b.at,
                took: restored.map_or(b.took, |t| (t - b.at) as u64),
                from: if c.first { None } else { first(c) },
                to: c.node.clone(),
                files: b.files,
                bytes: b.bytes,
                writes: b.writes,
            });
        }
        out.retain(|r| !(r.is_done() && self.flag("active_only")));
        Ok(out)
    }

    pub(super) fn recovery(&self, app: &App, expr: &str) -> Result<Reply> {
        let (l, at) = (self.indices(app, expr)?, Places::new(app));
        let mut out = Map::new();
        for r in self.recoveries(app, &l)? {
            let i = out.entry(r.index.clone()).or_insert_with(|| json!({"shards": []}));
            let l = i["shards"].as_array_mut();
            l.into_iter().for_each(|l| l.push(r.json(&at, self.flag("detailed"))));
        }
        ok(Value::Object(out))
    }

    /// The indices that the state of the cluster tells about: those on which somebody has one of these privileges. To
    /// ask for it, nobody needs any of them.
    fn told(&self, app: &App, expr: Option<&str>, need: Set) -> Result<Vec<Arc<Idx>>> {
        self.wildcards()?;
        let may = |n: &str| self.who.on(n, need);
        let Some(expr) = expr else {
            return Ok(app.engine.look("", Scope::all(true, true), &may)?.list);
        };
        let scope = match self.param("expand_wildcards") {
            Some(_) => Scope { does: 0, ..self.scope() },
            None => Scope { closed: false, hidden: false, does: 0, ..self.scope() },
        };
        // What somebody has asked for is missing, or what only they may not see.
        let lenient = need != SEEN || self.param("ignore_unavailable").is_none_or(|v| v != "false");
        let Resolved { list, .. } = app.engine.look(expr, Scope { lenient, ..scope }, &may)?;
        if need == SEEN && list.is_empty() && self.param("allow_no_indices") == Some("false") {
            return Err(EsError::index_not_found(expr).into());
        }
        Ok(list)
    }

    /// Everything but documents. `metrics` are the parts that are wanted.
    pub(super) fn cluster_state(&self, app: &App, metrics: &str, expr: Option<&str>) -> Result<Reply> {
        let e = &app.engine;
        let expr = expr.filter(|x| *x != "_all");
        let mut out = json!({});
        if let Some(n) = self.param("wait_for_metadata_version") {
            let wrong = |m: String| EsError::bad("illegal_argument_exception", m);
            let n: u64 = match n.parse::<i64>() {
                Ok(n) if n >= 1 => n as u64,
                Ok(n) => {
                    let m = "provided waitForMetadataVersion should be >= 1, but instead is";
                    return Err(wrong(format!("{m} [{n}]")).into());
                }
                Err(_) => {
                    let m = "Failed to parse long parameter [wait_for_metadata_version] with value";
                    return Err(wrong(format!("{m} [{n}]")).into());
                }
            };
            let time = self.param("wait_for_timeout").map(|t| super::alive("wait_for_timeout", t));
            let end = Instant::now() + time.transpose()?.unwrap_or(WAIT);
            while e.version() < n {
                crate::halt::check()?;
                if Instant::now() >= end {
                    return ok(json!({"wait_for_timed_out": true, "cluster_name": "pudu"}));
                }
                std::thread::sleep(Duration::from_millis(50).min(end - Instant::now().min(end)));
            }
            out["wait_for_timed_out"] = json!(false);
        }
        let asked: Vec<&str> = metrics.split(',').collect();
        let wants = |m: &str| asked.iter().any(|a| *a == m || *a == "_all");
        let (uuid, at) = (e.cluster_uuid(), Places::new(app));
        out["cluster_name"] = json!("pudu");
        out["cluster_uuid"] = json!(uuid);
        for m in METRICS.into_iter().filter(|m| wants(m)) {
            match m {
                "version" => {
                    let n = e.version();
                    out["version"] = json!(n);
                    let hash = |k: &str| crate::sketch::hash_bytes(format!("{uuid}/{n}/{k}").as_bytes());
                    out["state_uuid"] = json!(format!("{:016x}{:016x}", hash("a"), hash("b")));
                }
                "master_node" => out[m] = json!(at.all().iter().find(|f| f.leads).map(|f| &f.id)),
                "blocks" => {
                    // As in Elasticsearch, these are those of all indices.
                    let l = self.told(app, None, SEEN)?;
                    let l = l.iter().map(|i| (i.name.clone(), i.shown_blocks()));
                    let l = l.filter(|b| !b.1.is_empty());
                    let l: Map<String, Value> = l.map(|(n, b)| (n, b.into())).collect();
                    out[m] = if l.is_empty() { json!({}) } else { json!({ "indices": l }) };
                }
                "nodes" => {
                    let node = |f: &Facts| {
                        let about = json!({
                            "name": f.name, "ephemeral_id": f.id, "transport_address": f.addr, "external_id": f.name,
                            "attributes": {}, "roles": ["data", "ingest", "master"], "version": ES_VERSION,
                            "min_index_version": 7_000_099, "max_index_version": 8_521_000
                        });
                        (f.id.clone(), about)
                    };
                    out[m] = Value::Object(at.all().iter().filter(|f| f.up || f.here).map(node).collect());
                }
                "metadata" => out[m] = self.metadata(app, &at, expr)?,
                _ => {
                    let l = self.told(app, expr, SEEN)?;
                    out[m] = self.places(app, &at, &l, m == "routing_nodes")?;
                }
            }
        }
        ok(out)
    }

    /// What is known about indices, and all that is stored besides them.
    fn metadata(&self, app: &App, at: &Places, expr: Option<&str>) -> Result<Value> {
        let e = &app.engine;
        let ids: Vec<&String> = at.all().iter().map(|f| &f.id).collect();
        let term = e.cluster().and_then(|c| c.about_here()["term"].as_u64()).unwrap_or(1);
        let l = self.told(app, expr, SEEN)?;
        let (aliases, now) = (e.aliases(), e.version());
        let sees = |n: &str, need: Set| self.who.on(n, need).is_some();
        // Names of fields are only for some of those who may see numbers.
        let open = self.told(app, expr, index::VIEW)?;
        let mut indices = Map::new();
        for i in &l {
            let parts = i.spread().0;
            let n = e.version_of(i);
            let own =
                aliases.iter().filter(|(a, t)| t.contains_key(&i.name) && sees(a, index::VIEW)).map(|a| a.0);
            let each =
                |v: Value| -> Map<String, Value> { (0..parts).map(|p| (p.to_string(), v.clone())).collect() };
            let m = open.iter().find(|o| o.name == i.name).map(|o| o.mapping.read().shown());
            let mut m = m.unwrap_or_else(|| json!({}));
            if m.as_object().is_some_and(|m| !m.is_empty()) {
                m = json!({ "_doc": m });
            }
            // As many as an index with so many parts could be split into.
            let most = (0..11).map(|k| parts << k).take_while(|n| *n <= 1024).last().unwrap_or(parts);
            let about = json!({
                // Nobody counts the changes of aliases one by one.
                "version": now, "mapping_version": n, "settings_version": n, "aliases_version": now,
                "routing_num_shards": most, "state": if i.is_closed() { "close" } else { "open" },
                "settings": settings_of(i, self.flag("flat_settings")), "mappings": m,
                "aliases": own.collect::<Vec<_>>(),
                "primary_terms": each(json!(1)), "in_sync_allocations": each(json!([])), "rollover_info": {},
                "system": false
            });
            indices.insert(i.name.clone(), about);
        }
        let mut out = json!({
            "cluster_uuid": e.cluster_uuid(), "cluster_uuid_committed": expr.is_none(),
            "cluster_coordination": {
                "term": term, "last_committed_config": ids, "last_accepted_config": ids, "voting_config_exclusions": []
            },
            "templates": {}, "indices": indices
        });
        out["index-graveyard"] = json!({"tombstones": []});
        // Those with one of these indices.
        let meant = |n: &str| {
            expr.is_none() || e.stream(n).unwrap_or_default().iter().any(|i| l.iter().any(|x| x.name == *i))
        };
        let streams = e.state_list("data_stream").into_iter().filter(|(n, _)| sees(n, SEEN) && meant(n)).map(|(n, d)| {
            let l = e.stream(&n).unwrap_or_default();
            let l = l.iter().map(|i| json!({"index_name": i, "index_uuid": e.index(i).map(|i| i.uuid.clone())}));
            let mut about = json!({
                "name": n, "timestamp_field": {"name": "@timestamp"}, "indices": l.collect::<Vec<_>>(),
                "generation": d["generation"], "hidden": d["hidden"] == true, "replicated": false, "system": false,
                "allow_custom_routing": false, "rollover_on_write": false
            });
            for (k, v) in [("_meta", &d["meta"]), ("lifecycle", &d["lifecycle"])] {
                if !v.is_null() {
                    about[k] = v.clone();
                }
            }
            (n, about)
        });
        let streams: Map<String, Value> = streams.collect();
        if !streams.is_empty() {
            out["data_stream"] = json!({"data_stream": streams, "data_stream_aliases": {}});
        }
        // Whoever asks for some indices gets only this.
        if expr.is_some() {
            return Ok(out);
        }
        let list = |section: &str| -> Map<String, Value> { e.state_list(section).into_iter().collect() };
        let may = |n| self.who.cluster(n);
        out["templates"] = list("template").into();
        out["index_template"] = json!({"index_template": list("index_template")});
        out["component_template"] = json!({"component_template": list("component_template")});
        let scripts = list("script").into_iter().map(|(n, s)| (n, s["script"].clone()));
        out["stored_scripts"] = Value::Object(scripts.collect());
        if may(cluster::ILM_READ) {
            let mode =
                if e.state_get("setting", "ilm").is_none_or(|v| v != false) { "RUNNING" } else { "STOPPED" };
            out["index_lifecycle"] = json!({"policies": list("ilm_policy"), "operation_mode": mode});
        }
        if may(cluster::PIPES_READ) {
            let l =
                list("ingest_pipeline").into_iter().map(|(id, config)| json!({"id": id, "config": config}));
            out["ingest"] = json!({"pipeline": l.collect::<Vec<_>>()});
        }
        if may(cluster::ENRICH_READ) {
            out["enrich"] = json!({"policies": list(crate::enrich::POLICIES)});
        }
        if may(cluster::SNAPS_READ) {
            let l = list(crate::snapshots::REPOSITORIES).into_iter();
            let l = l.map(|(n, d)| (n, crate::snapshots::show_repository(&d)));
            out["repositories"] = Value::Object(l.collect());
        }
        Ok(out)
    }

    /// Where the copies of some indices are, by index or by node.
    fn places(&self, app: &App, at: &Places, l: &[Arc<Idx>], by_node: bool) -> Result<Value> {
        let (mut indices, mut nodes, mut nowhere) = (Map::new(), Map::new(), Vec::new());
        for i in l {
            indices.insert(i.name.clone(), json!({"shards": {}}));
        }
        for f in at.all().iter().filter(|f| f.up || f.here) {
            nodes.insert(f.id.clone(), json!([]));
        }
        for c in self.copies(app, l)? {
            let node = at.get(c.node.as_deref()).map(|f| f.id.clone());
            let mut v = json!({
                "state": c.state, "primary": c.first, "node": node, "relocating_node": null, "shard": c.part,
                "index": c.index, "relocation_failure_info": {"failed_attempts": 0}
            });
            let uuid = l.iter().find(|i| i.name == c.index).map_or("", |i| &i.uuid);
            if let Some(n) = &node {
                v["allocation_id"] = json!({"id": format!("{uuid}-{}-{n}", c.part)});
            }
            if c.state != "STARTED" {
                v["recovery_source"] = json!({"type": if c.first { "EXISTING_STORE" } else { "PEER" }});
                v["unassigned_info"] =
                    json!({"reason": "NODE_LEFT", "delayed": false, "allocation_status": "no_attempt"});
            }
            if by_node {
                match node.and_then(|n| nodes.get_mut(&n)?.as_array_mut()) {
                    Some(l) => l.push(v),
                    None => nowhere.push(v),
                }
                continue;
            }
            let parts = &mut indices[c.index.as_str()]["shards"][c.part.to_string()];
            match parts.as_array_mut() {
                Some(l) => l.push(v),
                None => *parts = json!([v]),
            }
        }
        Ok(match by_node {
            true => json!({"unassigned": nowhere, "nodes": nodes}),
            false => json!({ "indices": indices }),
        })
    }

    /// Numbers about everything there is, or about what some nodes have.
    pub(super) fn cluster_stats(&self, app: &App, on: Option<&str>) -> Result<Reply> {
        let e = &app.engine;
        let all = facts::everywhere(app, false);
        let known = all.len();
        let meant: Vec<&Facts> = all.iter().filter(|f| on.is_none_or(|l| is_meant(f, l))).collect();
        let nodes: Vec<&Facts> = meant.iter().copied().filter(|f| f.up || f.here).collect();
        let names: HashSet<&str> = nodes.iter().map(|f| f.name.as_str()).collect();
        let indices = e.all();
        let copies = self.copies(app, &indices)?;
        let here: Vec<&Copy> = copies
            .iter()
            .filter(|c| c.state == "STARTED" && c.node.as_deref().is_some_and(|n| names.contains(n)))
            .collect();
        let total = if on.is_none() { known } else { meant.len() };
        let mut out = json!({
            "_nodes": {"total": total, "successful": nodes.len(), "failed": total - nodes.len()},
            "cluster_name": "pudu", "cluster_uuid": e.cluster_uuid(), "timestamp": now_ms()
        });
        if nodes.iter().any(|f| f.leads) {
            out["status"] = json!(facts::health(e.cluster().map(|c| c.about()).as_ref()).0);
        }
        let deleted = shards::read::stats_there(e, &indices)?.0.iter().map(|s| s.deleted).sum();
        out["indices"] = index_stats(&indices, &here, deleted);
        out["nodes"] = node_stats(app, &nodes);
        ok(out)
    }

    /// Whether sizes and times are also to be written for people. Only answers about the server are like that.
    pub(super) fn is_readable(&self) -> bool {
        let is =
            |p: &String| matches!(p.as_str(), "_cluster" | "_nodes" | "_stats" | "_segments" | "_recovery");
        self.method == "GET" && self.flag("human") && self.path.iter().take(2).any(is)
    }
}

/// Whether a list of nodes, by name, id or what they are, has one of them.
fn is_meant(f: &Facts, l: &str) -> bool {
    l.split(',').fold(false, |found, p| {
        if p.contains(':') && !p.contains('.') {
            // All nodes are the same in this. `data:false` leaves out what was found before.
            return match p.split_once(':') {
                Some(("data" | "ingest" | "master", on)) => on == "true" || found && on != "false",
                _ => found,
            };
        }
        let host = || glob(p, &f.addr) || glob(p, f.address().0);
        found
            || match p {
                "_all" => true,
                "_local" => f.here,
                "_master" => f.leads,
                _ => glob(p, &f.name) || glob(p, &f.id) || host(),
            }
    })
}

pub(super) fn for_people(v: &mut Value) {
    match v {
        Value::Array(l) => l.iter_mut().for_each(for_people),
        Value::Object(o) => {
            let old = std::mem::take(o);
            for (k, mut v) in old {
                for_people(&mut v);
                let size = k.strip_suffix("_in_bytes").map(str::to_string);
                let size = size.or_else(|| k.strip_suffix("_bytes").map(|k| format!("{k}_size")));
                if let (Some(k), Some(n)) = (size, v.as_u64()) {
                    o.insert(k, json!(human(n)));
                }
                if let (Some(k), Some(n)) = (k.strip_suffix("_in_millis"), v.as_i64()) {
                    let date = matches!(k, "start_time" | "stop_time");
                    o.insert(k.into(), json!(if date { format_ms(n) } else { human_time(n as f64) }));
                }
                o.insert(k, v);
            }
        }
        _ => {}
    }
}

fn index_stats(indices: &[Arc<Idx>], here: &[&Copy], deleted: u64) -> Value {
    let mut by: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for c in here {
        let n = by.entry(&c.index).or_default();
        n.0 += 1;
        n.1 += usize::from(c.first);
    }
    let sum = |f: &dyn Fn(&Copy) -> u64| here.iter().map(|c| f(c)).sum::<u64>();
    let bytes = sum(&|c| c.bytes.unwrap_or(0));
    let docs = sum(&|c| if c.first { c.docs.unwrap_or(0) } else { 0 });
    let first = here.iter().filter(|c| c.first).count();
    let ratio =
        |(all, first): (usize, usize)| if first > 0 { (all - first) as f64 / first as f64 } else { 0.0 };
    let spread = |l: Vec<f64>, whole: bool| {
        let (min, max) = l.iter().fold((f64::MAX, f64::MIN), |a, n| (a.0.min(*n), a.1.max(*n)));
        let n = |n: f64| if whole { json!(n as u64) } else { json!(n) };
        json!({"min": n(min), "max": n(max), "avg": l.iter().sum::<f64>() / l.len() as f64})
    };
    let shards = match here.is_empty() {
        true => json!({}),
        false => json!({
            "total": here.len(), "primaries": first, "replication": ratio((here.len(), first)),
            "index": {
                "shards": spread(by.values().map(|n| n.0 as f64).collect(), true),
                "primaries": spread(by.values().map(|n| n.1 as f64).collect(), true),
                "replication": spread(by.values().map(|n| ratio(*n)).collect(), false)
            }
        }),
    };
    let firsts = sum(&|c| if c.first { c.bytes.unwrap_or(0) } else { 0 });
    json!({
        "count": by.len(), "shards": shards,
        "docs": {"count": docs, "deleted": deleted, "total_size_in_bytes": firsts},
        "store": {"size_in_bytes": bytes, "total_data_set_size_in_bytes": bytes, "reserved_in_bytes": 0},
        // There are no such caches.
        "fielddata": {"memory_size_in_bytes": 0, "evictions": 0},
        "query_cache": {
            "memory_size_in_bytes": 0, "total_count": 0, "hit_count": 0, "miss_count": 0, "cache_size": 0,
            "cache_count": 0, "evictions": 0
        },
        "completion": {"size_in_bytes": 0},
        "segments": {"count": sum(&|c| c.segments.unwrap_or(0) as u64), "memory_in_bytes": 0},
        "mappings": field_stats(indices), "analysis": word_stats(indices),
        "versions": [{
            "version": ES_VERSION, "index_count": by.len(), "primary_shard_count": first,
            "total_primary_bytes": firsts
        }]
    })
}

/// How often something is used, in which indices, and how often in some special way.
#[derive(Default)]
struct Uses(BTreeMap<String, (usize, BTreeSet<usize>, usize)>);

impl Uses {
    fn add(&mut self, name: &str, index: usize, special: bool) {
        let n = self.0.entry(name.to_string()).or_default();
        n.0 += 1;
        n.1.insert(index);
        n.2 += usize::from(special);
    }

    /// `special` is what the last number is called, if it is told.
    fn json(&self, special: Option<&str>) -> Value {
        let one = |(n, (count, on, more)): (&String, &(usize, BTreeSet<usize>, usize))| {
            let mut v = json!({"name": n, "count": count, "index_count": on.len()});
            if let Some(k) = special {
                v[k] = json!(more);
            }
            v
        };
        self.0.iter().map(one).collect()
    }
}

/// Calls `f` for each field of a mapping, those in other fields too, with its type and definition.
fn each_field(m: &Value, f: &mut impl FnMut(&str, &Value)) {
    for k in ["properties", "fields"] {
        for def in m[k].as_object().into_iter().flat_map(Map::values) {
            f(def["type"].as_str().unwrap_or("object"), def);
            each_field(def, f);
        }
    }
}

fn field_stats(indices: &[Arc<Idx>]) -> Value {
    let (mut types, mut runtime) = (Uses::default(), Uses::default());
    let (mut count, mut once, mut bytes) = (0, 0, 0);
    let mut seen = HashSet::new();
    for (at, i) in indices.iter().enumerate() {
        let m = i.mapping.read().shown();
        let text = m.to_string();
        let mut n = 0;
        each_field(&m, &mut |t, def| {
            types.add(t, at, def.get("script").is_some());
            n += 1;
        });
        for def in m["runtime"].as_object().into_iter().flat_map(Map::values) {
            runtime.add(def["type"].as_str().unwrap_or("keyword"), at, def.get("script").is_none());
        }
        count += n;
        let size = text.len();
        if seen.insert(text) {
            once += n;
            bytes += size;
        }
    }
    json!({
        "total_field_count": count, "total_deduplicated_field_count": once,
        "total_deduplicated_mapping_size_in_bytes": bytes, "field_types": types.json(Some("script_count")),
        "runtime_field_types": runtime.json(Some("scriptless_count")), "source_modes": {"stored": indices.len()}
    })
}

/// How words are made, by what the settings and mappings say about that.
fn word_stats(indices: &[Arc<Idx>]) -> Value {
    const KINDS: [&str; 4] = ["char_filter", "tokenizer", "filter", "analyzer"];
    let (mut own, mut ready): ([Uses; 4], [Uses; 4]) = Default::default();
    for (at, i) in indices.iter().enumerate() {
        let s = settings_of(i, false);
        let words = &s["index"]["analysis"];
        for (n, kind) in KINDS.iter().enumerate() {
            for def in words[*kind].as_object().into_iter().flat_map(Map::values) {
                own[n].add(def["type"].as_str().unwrap_or("custom"), at, false);
            }
        }
        for def in words["analyzer"].as_object().into_iter().flat_map(Map::values) {
            for (n, kind) in KINDS.iter().enumerate().take(3) {
                let l = match &def[*kind] {
                    Value::Array(l) => l.clone(),
                    Value::Null => vec![],
                    v => vec![v.clone()],
                };
                for name in l.iter().filter_map(Value::as_str).filter(|x| words[*kind].get(*x).is_none()) {
                    ready[n].add(name, at, false);
                }
            }
        }
        each_field(&i.mapping.read().shown(), &mut |_, def| {
            for k in ["analyzer", "search_analyzer", "search_quote_analyzer"] {
                def[k].as_str().into_iter().for_each(|a| ready[3].add(a, at, false));
            }
        });
    }
    let mut out = Map::new();
    for (l, name) in [(&own, "types"), (&ready, "")] {
        for (n, kind) in KINDS.iter().enumerate() {
            let k = if name.is_empty() { format!("built_in_{kind}s") } else { format!("{kind}_types") };
            out.insert(k, l[n].json(None));
        }
    }
    out.into()
}

fn node_stats(app: &App, nodes: &[&Facts]) -> Value {
    let n = |f: &Facts, p: &str| f.about.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    let sum = |p: &str| nodes.iter().map(|f| n(f, p)).sum::<u64>();
    let most = |p: &str| nodes.iter().map(|f| n(f, p)).max().unwrap_or(0);
    let count = |p: &str, name: &str| -> Value {
        let mut l: BTreeMap<&str, usize> = BTreeMap::new();
        for s in nodes.iter().filter_map(|f| f.about.pointer(p)?.as_str()) {
            *l.entry(s).or_default() += 1;
        }
        l.into_iter().map(|(s, n)| json!({name: s, "count": n})).collect()
    };
    let all = nodes.len();
    let kind = |k: &str| if all > 0 { json!({k: all}) } else { json!({}) };
    let (ram, free) = (sum("/ram/total"), sum("/ram/free"));
    let used = ram.saturating_sub(free);
    let percent = |a: u64| if ram > 0 { (100.0 * a as f64 / ram as f64).round() as u64 } else { 0 };
    let files: Vec<u64> = nodes.iter().map(|f| n(f, "/files/open")).collect();
    let mut process = json!({"cpu": {"percent": sum("/own_cpu")}});
    if let (Some(min), Some(max)) = (files.iter().min(), files.iter().max()) {
        let avg = files.iter().sum::<u64>() / files.len() as u64;
        process["open_file_descriptors"] = json!({"min": min, "max": max, "avg": avg});
    }
    let roles = ["data", "ingest", "master"];
    let mut counts = json!({"total": all, "coordinating_only": 0});
    for r in [
        "data",
        "data_cold",
        "data_content",
        "data_frozen",
        "data_hot",
        "data_warm",
        "index",
        "ingest",
        "master",
        "ml",
        "remote_cluster_client",
        "search",
        "transform",
        "voting_only",
    ] {
        counts[r] = json!(if roles.contains(&r) { all } else { 0 });
    }
    let versions: BTreeSet<&str> = nodes.iter().filter_map(|f| f.about["version"].as_str()).collect();
    json!({
        "count": counts, "versions": if all > 0 { json!([ES_VERSION]) } else { json!([]) },
        "pudu_versions": versions,
        "os": {
            "available_processors": sum("/os/processors"), "allocated_processors": sum("/os/processors"),
            "names": count("/os/name", "name"), "pretty_names": count("/os/pretty_name", "pretty_name"),
            "architectures": count("/os/arch", "arch"),
            "mem": {
                "total_in_bytes": ram, "adjusted_total_in_bytes": ram, "free_in_bytes": free, "used_in_bytes": used,
                "free_percent": percent(free), "used_percent": percent(used)
            }
        },
        "process": process,
        // There is no such machine. This is the memory that the processes have for themselves, and what they may use.
        "jvm": {
            "max_uptime_in_millis": most("/uptime"), "versions": [],
            "mem": {"heap_used_in_bytes": sum("/memory/private"), "heap_max_in_bytes": sum("/memory/limit")},
            "threads": sum("/threads")
        },
        "fs": {
            "total_in_bytes": sum("/disk/total"), "free_in_bytes": sum("/disk/free"),
            "available_in_bytes": sum("/disk/free")
        },
        "plugins": [], "network_types": {"transport_types": kind("http"), "http_types": kind("http")},
        "discovery_types": kind(if app.engine.cfg.cluster.is_some() { "multi-node" } else { "single-node" }),
        "packaging_types": [{"flavor": "default", "type": "tar", "count": all}],
        "ingest": {"number_of_pipelines": app.engine.state_list("ingest_pipeline").len(), "processor_stats": {}}
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_for_people() {
        let mut v = json!({
            "a": [{"size_in_bytes": 4835, "start_time_in_millis": 0, "total_time_in_millis": 140}],
            "total_primary_bytes": 1024, "x_in_bytes": null, "count": 3
        });
        for_people(&mut v);
        assert_eq!(
            v,
            json!({
                "a": [{
                    "size": "4.7kb", "size_in_bytes": 4835, "start_time": "1970-01-01T00:00:00.000Z",
                    "start_time_in_millis": 0, "total_time": "140ms", "total_time_in_millis": 140
                }],
                "total_primary_size": "1kb", "total_primary_bytes": 1024, "x_in_bytes": null, "count": 3
            })
        );
    }
}
