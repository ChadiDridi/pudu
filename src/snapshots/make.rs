//! Makes snapshots.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::jobs::{Job, Moved};
use super::repo::{IndexData, Known, Manifest, Part, Repo};
use super::{repository, STATE};
use crate::api::App;
use crate::cluster::wire::{known as known_kind, Request};
use crate::cluster::Cluster;
use crate::dates::{format_ms, now_ms};
use crate::error::EsError;
use crate::security::Who;
use crate::shards::parallel;
use crate::storage::{Engine, Idx};

/// Snapshots in which files are looked for that need not be read again. What is not found there
/// is read, but not sent.
const LOOK_BACK: usize = 3;
/// Another node stops to help when nobody asked it for so long how far it is.
const LONELY: Duration = Duration::from_secs(30);

/// What to put into a snapshot.
#[derive(Debug, Clone)]
pub struct Spec {
    /// A list of names and patterns, everything if it is empty.
    pub indices: String,
    pub ignore_unavailable: bool,
    /// Templates, pipelines, policies, dashboards and so on.
    pub state: bool,
    /// Go on without parts of indices that no node has at the moment.
    pub partial: bool,
    pub metadata: Value,
}

/// A list as in `"a,b"` or `["a", "b"]`.
pub fn list(v: &Value) -> Result<String, EsError> {
    let bad = || EsError::parsing(format!("malformed list of names: {v}"));
    match v {
        Value::Null => Ok(String::new()),
        Value::String(s) => Ok(s.clone()),
        Value::Array(a) => {
            let l: Option<Vec<&str>> = a.iter().map(Value::as_str).collect();
            Ok(l.ok_or_else(bad)?.join(","))
        }
        _ => Err(bad()),
    }
}

/// `true`, `"true"` and the like.
pub fn flag(b: &Value, k: &str, or: bool) -> Result<bool, EsError> {
    match &b[k] {
        Value::Null => Ok(or),
        Value::Bool(b) => Ok(*b),
        Value::String(s) if s == "true" || s == "false" => Ok(s == "true"),
        v => {
            Err(EsError::bad("illegal_argument_exception", format!("[{k}] must be true or false, not [{v}]")))
        }
    }
}

/// Nothing may be asked for that is not done.
pub fn only(b: &Value, what: &str, known: &[&str]) -> Result<(), EsError> {
    if !b.is_object() && !b.is_null() {
        return Err(EsError::parsing("the request body must be an object"));
    }
    match b.as_object().into_iter().flat_map(Map::keys).find(|k| !known.contains(&k.as_str())) {
        Some(k) => {
            Err(EsError::bad("illegal_argument_exception", format!("[{what}] does not support [{k}]")))
        }
        None => Ok(()),
    }
}

impl Spec {
    pub fn parse(b: &Value) -> Result<Spec, EsError> {
        let known = [
            "indices",
            "ignore_unavailable",
            "include_global_state",
            "partial",
            "metadata",
            "expand_wildcards",
            "feature_states",
        ];
        only(b, "snapshot", &known)?;
        // Hidden indices are always meant too.
        if !matches!(b["expand_wildcards"].as_str(), None | Some("all")) {
            return Err(EsError::bad("illegal_argument_exception", "[expand_wildcards] can only be [all]"));
        }
        no_features(b)?;
        if !b["metadata"].is_object() && !b["metadata"].is_null() {
            return Err(EsError::parsing("[metadata] must be an object"));
        }
        Ok(Spec {
            indices: list(&b["indices"])?,
            ignore_unavailable: flag(b, "ignore_unavailable", false)?,
            state: flag(b, "include_global_state", true)?,
            partial: flag(b, "partial", false)?,
            metadata: b["metadata"].clone(),
        })
    }
}

/// Indices of Kibana and others are chosen by their names here.
pub fn no_features(b: &Value) -> Result<(), EsError> {
    match list(&b["feature_states"])?.as_str() {
        "" | "none" => Ok(()),
        _ => Err(EsError::bad(
            "illegal_argument_exception",
            "[feature_states] is not supported, use [indices]",
        )),
    }
}

pub fn check_name(repo: &str, name: &str) -> Result<(), EsError> {
    let bad = |c: char| c.is_uppercase() || c.is_whitespace() || c.is_control() || "\\/*?\"<>|,#".contains(c);
    if name.is_empty() || name.len() > 150 || name.starts_with(['_', '.', '-']) || name.contains(bad) {
        let m = format!(
            "[{repo}:{name}] Invalid snapshot name [{name}], use lowercase letters, digits, and - . _ in between"
        );
        return Err(EsError::bad("invalid_snapshot_name_exception", m));
    }
    Ok(())
}

/// A directory that is deleted in the end.
pub struct Stage(pub PathBuf);

impl Stage {
    pub fn new(e: &Engine, id: &str) -> Result<Stage> {
        // On the same file system as the indices, whose files are shared.
        let d = root(e).join(id);
        std::fs::create_dir_all(&d).with_context(|| d.display().to_string())?;
        Ok(Stage(d))
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn root(e: &Engine) -> PathBuf {
    e.cfg.data.join("snapshots")
}

fn size_of(d: &Path) -> u64 {
    crate::storage::dir_size(&d.join("index"))
}

/// Makes a snapshot, and returns what there is to say about it.
pub fn create(app: &App, job: &Job, spec: &Spec) -> Result<Value> {
    let e = &app.engine;
    let name = &job.snapshot;
    check_name(&job.repository, name)?;
    let repo = repository(app, &job.repository)?;
    repo.check_writable()?;
    let old = repo.summaries(&app.jobs.cache)?;
    if old.iter().any(|s| s["snapshot"] == **name) {
        let m = format!("[{}:{name}] snapshot with the same name already exists", job.repository);
        return Err(EsError::bad("snapshot_name_already_in_use_exception", m).into());
    }
    let expr = if spec.indices.is_empty() { "*" } else { &spec.indices };
    let mut indices: Vec<Arc<Idx>> = e.resolve_with(expr, spec.ignore_unavailable, true)?;
    indices.retain(|i| !i.is_restoring());
    job.ready();

    let begin = now_ms();
    let uuid = App::fresh_id();
    let before: Vec<String> =
        old.iter().rev().take(LOOK_BACK).filter_map(|s| Some(s["uuid"].as_str()?.to_string())).collect();
    let mut m = describe(e, &indices, spec);
    let stage = Stage::new(e, &uuid)?;
    // All at the same time, or nearly so. The files are only linked, which is quick.
    for (i, d) in indices.iter().zip(&m.indices).filter(|(i, _)| i.groups().is_none()) {
        let to = stage.0.join(&d.uuid);
        i.freeze(&to).with_context(|| format!("index {}", i.name))?;
        job.moved.total.fetch_add(size_of(&to), Ordering::Relaxed);
    }
    let go_on = || job.go_on(app);
    let mut failures = Vec::new();
    send_parts(app, job, &repo, &indices, &before, spec.partial, &mut m, &mut failures)?;
    let known = repo.known(&before)?;
    for (_, d) in indices.iter().zip(&mut m.indices).filter(|(i, _)| i.groups().is_none()) {
        let from = stage.0.join(&d.uuid);
        let p = repo.send(&from.join("index"), &known, &job.moved, &go_on);
        d.parts = vec![Some(p.with_context(|| format!("index {}", d.name))?)];
        // What has been merged since then need not stay for longer.
        let _ = std::fs::remove_dir_all(from);
    }
    drop(stage);
    go_on()?;
    let end = now_ms();
    let total: usize = m.indices.iter().map(|i| i.parts.len()).sum();
    let mut about = json!({
        "snapshot": name, "uuid": uuid, "version_id": 8_170_099, "version": crate::api::ES_VERSION,
        "indices": m.indices.iter().map(|i| &i.name).collect::<Vec<_>>(),
        "data_streams": m.streams.keys().collect::<Vec<_>>(), "include_global_state": spec.state,
        "state": if failures.is_empty() { "SUCCESS" } else { "PARTIAL" },
        "start_time": format_ms(begin), "start_time_in_millis": begin, "end_time": format_ms(end),
        "end_time_in_millis": end, "duration_in_millis": end - begin, "failures": failures,
        "shards": {"total": total, "failed": failures.len(), "successful": total - failures.len()},
        "feature_states": [],
        "pudu": {
            "version": env!("CARGO_PKG_VERSION"), "cluster": e.cluster_uuid(), "moved": job.moved.show(),
            "docs": m.indices.iter().flat_map(|i| i.parts.iter().flatten()).map(|p| p.docs).sum::<u64>(),
        },
    });
    if !spec.metadata.is_null() {
        about["metadata"] = spec.metadata.clone();
    }
    repo.finish(&uuid, name, &m, &about)?;
    Ok(about)
}

/// Everything except for the files.
fn describe(e: &Engine, indices: &[Arc<Idx>], spec: &Spec) -> Manifest {
    let mut m = Manifest::new();
    let aliases = e.aliases();
    for i in indices {
        let (settings, mappings) = i.definition();
        let of = aliases.iter().filter_map(|(a, l)| Some((a.clone(), l.get(&i.name)?.clone())));
        m.indices.push(IndexData {
            name: i.name.clone(),
            uuid: i.uuid.clone(),
            created: i.created,
            settings,
            mappings,
            aliases: of.collect(),
            parts: vec![None; i.groups().map_or(1, |g| g.len())],
        });
    }
    let all = |d: &Value| {
        let l = d["indices"].as_array().into_iter().flatten();
        l.filter_map(Value::as_str).all(|n| indices.iter().any(|i| i.name == n))
    };
    m.streams = e.state_list("data_stream").into_iter().filter(|(_, d)| all(d)).collect();
    if spec.state {
        m.state = Some(STATE.iter().map(|s| (s.to_string(), e.state_list(s))).collect());
    }
    m
}

/// Lets a node of each group send the parts of divided indices.
#[allow(clippy::too_many_arguments)]
fn send_parts(
    app: &App,
    job: &Job,
    repo: &Repo,
    indices: &[Arc<Idx>],
    before: &[String],
    partial: bool,
    m: &mut Manifest,
    failures: &mut Vec<Value>,
) -> Result<()> {
    // For each group: the places of its parts among the indices.
    let mut groups: BTreeMap<u32, Vec<(usize, usize)>> = BTreeMap::new();
    for (n, i) in indices.iter().enumerate() {
        for (p, g) in i.groups().unwrap_or_default().into_iter().enumerate() {
            groups.entry(g).or_default().push((n, p));
        }
    }
    if groups.is_empty() {
        return Ok(());
    }
    let c = app.engine.cluster().context("divided indices without a cluster")?;
    let last = before.first().and_then(|b| repo.manifest(b).ok()).unwrap_or_default();
    let done = parallel(groups.into_iter().collect(), |(g, places)| {
        let uuids: Vec<&str> = places.iter().map(|(n, _)| indices[*n].uuid.as_str()).collect();
        // Another copy has other files, even though the same is in them.
        let sent = |(n, p): &(usize, usize)| {
            let i = last.indices.iter().find(|i| i.uuid == indices[*n].uuid)?;
            i.parts.get(*p)?.as_ref()?.node.clone()
        };
        let first = places.iter().find_map(sent);
        let r = ask_group(app, job, &c, g, &uuids, before, first);
        (g, places, r)
    });
    for (g, places, r) in done {
        match r {
            Ok(mut parts) => {
                for (n, p) in places {
                    m.indices[n].parts[p] = Some(parts.remove(&indices[n].uuid).unwrap_or_default());
                }
            }
            Err(e) if partial && job.go_on(app).is_ok() => {
                let e = EsError::of(&e);
                failures.extend(places.iter().map(|(n, p)| {
                    json!({"index": indices[*n].name, "index_uuid": indices[*n].uuid, "shard_id": p,
                           "reason": e.reason, "status": "INTERNAL_SERVER_ERROR"})
                }));
            }
            Err(e) => {
                let i = &indices[places[0].0].name;
                return Err(e.context(format!("a part of index {i}, group {g}")));
            }
        }
    }
    Ok(())
}

/// Lets some node of a group send its parts, and waits until that is done.
fn ask_group(
    app: &App,
    job: &Job,
    c: &Arc<Cluster>,
    group: u32,
    uuids: &[&str],
    before: &[String],
    first: Option<String>,
) -> Result<BTreeMap<String, Part>> {
    let mut nodes = c.shards().map(|s| s.nodes_of(group)).unwrap_or_default();
    nodes.sort_by_key(|n| first.as_ref() != Some(n));
    let mut last = anyhow!("no node has it");
    for n in nodes {
        match ask_node(app, job, c, &n, group, uuids, before) {
            Ok(l) => return Ok(l),
            Err(e) => last = e.context(format!("node {n}")),
        }
        job.go_on(app)?;
    }
    Err(last)
}

fn ask_node(
    app: &App,
    job: &Job,
    c: &Cluster,
    node: &str,
    group: u32,
    uuids: &[&str],
    before: &[String],
) -> Result<BTreeMap<String, Part>> {
    let id = App::fresh_id();
    let to = c.id(node).context("unknown node")?;
    let ask = |b: Value| -> Result<Value> {
        let path = ["_pudu", "snapshots", "_part"].map(String::from).to_vec();
        let params = [(crate::cluster::http::HERE.to_string(), String::new())].into();
        let r = Request { method: "POST".into(), path, params, body: b.to_string().into_bytes() };
        let r = c.ask(to, &r, &Who::system())?;
        let v: Value = serde_json::from_slice(&r.body)?;
        if r.status >= 300 {
            let e = &v["error"];
            let text = |k: &str| e[k].as_str().unwrap_or("?");
            return Err(EsError::new(r.status, known_kind(text("type")), text("reason")).into());
        }
        Ok(v)
    };
    let mut v = ask(json!({
        "id": id, "repository": job.repository, "group": group, "indices": uuids, "before": before,
        "need": c.applied(),
    }))?;
    loop {
        if v["parts"].is_object() {
            job.moved.add(&v["moved"]);
            let mut l: BTreeMap<String, Part> = serde_json::from_value(v["parts"].take())?;
            l.values_mut().for_each(|p| p.node = Some(node.to_string()));
            return Ok(l);
        }
        std::thread::sleep(Duration::from_millis(300));
        let stop = job.go_on(app).is_err();
        v = ask(json!({"id": id, "stop": stop}))?;
    }
}

/// Something that this node does for the leader.
pub struct Helper {
    stop: AtomicBool,
    asked: Mutex<Instant>,
    moved: Moved,
    result: Mutex<Option<Result<BTreeMap<String, Part>, EsError>>>,
}

impl Helper {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    fn go_on(&self) -> Result<()> {
        if self.stop.load(Ordering::Relaxed) || self.asked.lock().elapsed() > LONELY {
            return Err(EsError::new(500, "snapshot_exception", "was aborted").into());
        }
        Ok(())
    }
}

/// Answers `ask_node`.
pub fn help(app: &App, b: &Value) -> Result<Value> {
    let id = b["id"].as_str().context("id")?.to_string();
    let helpers = &app.jobs.helpers;
    if b["indices"].is_array() {
        let h = Arc::new(Helper {
            stop: Default::default(),
            asked: Mutex::new(Instant::now()),
            moved: Default::default(),
            result: Default::default(),
        });
        helpers.lock().retain(|_, h| h.go_on().is_ok());
        helpers.lock().insert(id.clone(), h.clone());
        let me = app.me().context("the server is starting")?;
        let (b, name) = (b.clone(), id.clone());
        std::thread::Builder::new().name("snapshot".into()).spawn(move || {
            let r = send_own(&me, &h, &name, &b).map_err(|e| EsError::of(&e));
            *h.result.lock() = Some(r);
        })?;
    }
    let h = helpers.lock().get(&id).cloned();
    let h = h.ok_or_else(|| EsError::new(404, "resource_not_found_exception", "nobody knows about this"))?;
    *h.asked.lock() = Instant::now();
    if b["stop"] == true {
        h.cancel();
    }
    let done = h.result.lock().take();
    if done.is_some() {
        helpers.lock().remove(&id);
    }
    match done {
        Some(Ok(l)) => Ok(json!({"parts": l, "moved": h.moved.show()})),
        Some(Err(e)) => Err(e.into()),
        None => Ok(json!({"moved": h.moved.show()})),
    }
}

/// Sends the parts that this node has of some indices.
fn send_own(app: &App, h: &Helper, id: &str, b: &Value) -> Result<BTreeMap<String, Part>> {
    let hub = app.engine.cluster().context("no cluster")?;
    // Only then does it know about the repository.
    if !hub.wait_for(b["need"].as_u64().unwrap_or(0), Instant::now() + Duration::from_secs(10)) {
        anyhow::bail!("this node is too far behind");
    }
    let group = b["group"].as_u64().context("group")? as u32;
    let c = hub.shards().and_then(|s| s.local(group)).context("the group is not on this node")?;
    let engine = c.engine().context("this node only votes")?;
    if !c.is_up_to_date() {
        let m = format!("group {group} has no leader, or this node is too far behind");
        return Err(EsError::new(503, "unavailable_shards_exception", m).into());
    }
    let texts = |k: &str| -> Vec<String> {
        b[k].as_array().into_iter().flatten().filter_map(Value::as_str).map(Into::into).collect()
    };
    let repo = repository(app, b["repository"].as_str().unwrap_or_default())?;
    repo.check_writable()?;
    let stage = Stage::new(&app.engine, id)?;
    let mut parts = Vec::new();
    for u in texts("indices") {
        // One that never got a document is not there.
        if let Some(i) = engine.index(&u) {
            i.freeze(&stage.0.join(&u))?;
            parts.push(u);
        }
    }
    let known: Known = repo.known(&texts("before"))?;
    let mut out = BTreeMap::new();
    for u in parts {
        let from = stage.0.join(&u);
        out.insert(u, repo.send(&from.join("index"), &known, &h.moved, &|| h.go_on())?);
        let _ = std::fs::remove_dir_all(from);
    }
    Ok(out)
}
