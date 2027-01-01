//! Copies of indices in another place, to go back to when something is lost.
//!
//! The API is that of Elasticsearch: `_snapshot` for repositories and what is in them, and `_slm` for
//! making snapshots by the clock. How a repository looks inside is described in `repo`.
//!
//! In a cluster, the leader does all of this, one thing after the other. The parts of divided
//! indices are sent by a node that has them.

use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Map, Value};

use crate::api::App;
use crate::cluster::wire::Request;
use crate::dates::now_ms;
use crate::error::EsError;
use crate::outputs::url_encode;
use crate::security::Who;
use crate::storage::glob;

pub mod back;
pub mod jobs;
pub mod make;
pub mod repo;
pub mod slm;
pub mod store;

use jobs::Job;
use repo::{broken, Repo};

/// Where the state has the repositories.
pub const REPOSITORIES: &str = "repository";

/// The sections of the state that are a part of snapshots.
pub const STATE: [&str; 12] = [
    "component_template",
    "index_template",
    "template",
    "ingest_pipeline",
    "ilm_policy",
    "script",
    "saved_dashboard",
    "saved_search",
    "alert",
    "slm_policy",
    crate::enrich::POLICIES,
    crate::storage::words::SETS,
];

/// How long something waits for what is running before it.
pub const PATIENCE: Duration = Duration::from_secs(30);

pub fn missing_repository(name: &str) -> anyhow::Error {
    EsError::new(404, "repository_missing_exception", format!("[{name}] missing")).into()
}

/// A repository that is registered.
pub fn repository(app: &App, name: &str) -> Result<Repo> {
    let def = app.engine.state_get(REPOSITORIES, name).ok_or_else(|| missing_repository(name))?;
    Repo::open(&app.engine.cfg, name, &def)
}

/// Whether `name` is meant by a list of names and patterns, some of which may begin with a minus.
pub fn is_meant(expr: &str, name: &str) -> bool {
    expr.split(',').map(str::trim).filter(|p| !p.is_empty()).fold(false, |yes, p| match p.strip_prefix('-') {
        Some(p) => yes && !glob(p, name),
        None => yes || p == "_all" || glob(p, name),
    })
}

/// The first plain name in a list that is not among some names.
pub fn unknown(expr: &str, mut is: impl FnMut(&str) -> bool) -> Option<&str> {
    let l = expr.split(',').map(str::trim).filter(|p| !p.is_empty() && *p != "_all" && !p.contains('*'));
    l.filter(|p| !p.starts_with('-')).find(|p| !is(p))
}

impl App {
    /// Changes the state, in a cluster on all nodes.
    pub fn keep(&self, section: &str, name: &str, v: &Value) -> Result<()> {
        let m = if v.is_null() { "DELETE" } else { "PUT" };
        self.call(m, &format!("/_pudu/snapshots/_state/{section}/{}", url_encode(name)), v)?;
        Ok(())
    }
}

/// Registers a repository, after a look whether it works.
pub fn register(app: &App, job: &Job, def: &Value, verify: bool) -> Result<Value> {
    let name = &job.repository;
    if name.is_empty() || name.starts_with('_') || name.contains(|c: char| "\\/*?\"<>|,# ".contains(c)) {
        let m = format!("[{name}] invalid repository name");
        return Err(EsError::bad("repository_exception", m).into());
    }
    make::only(def, "repository", &["type", "settings", "uuid"])?;
    let mut def = json!({"type": def["type"], "settings": def["settings"]});
    let repo = Repo::open(&app.engine.cfg, name, &def)?;
    def["uuid"] = json!(repo.found()?);
    if verify {
        check_nodes(app, name, &def)?;
    }
    app.keep(REPOSITORIES, name, &def)?;
    Ok(json!({"acknowledged": true}))
}

/// Makes sure that all nodes see the same repository, and can write to it. Returns their names.
pub fn check_nodes(app: &App, name: &str, def: &Value) -> Result<Vec<String>> {
    let fail =
        |why: String| EsError::new(500, "repository_verification_exception", format!("[{name}] {why}"));
    let repo = Repo::open(&app.engine.cfg, name, def)?;
    repo.check()?;
    let me = app.node();
    if repo.is_readonly() {
        return Ok(vec![me]);
    }
    let id = App::fresh_id();
    let mut nodes = vec![me.clone()];
    let mut test = || -> Result<()> {
        repo.leave(&id, &me).map_err(|e| fail(format!("{e:#}")))?;
        if !repo.sees(&id, &me)? {
            return Err(fail("what was written is not there".into()).into());
        }
        let Some(c) = app.engine.cluster() else { return Ok(()) };
        let all = c.about_here();
        let up = all["nodes"].as_array().into_iter().flatten().filter(|n| n["up"] == true);
        for n in up.filter_map(|n| n["name"].as_str()).filter(|n| *n != me) {
            let body = json!({"name": name, "repository": def, "id": id, "from": me}).to_string();
            let r = Request {
                method: "POST".into(),
                path: ["_pudu", "snapshots", "_verify"].map(String::from).to_vec(),
                params: [(crate::cluster::http::HERE.to_string(), String::new())].into(),
                body: body.into_bytes(),
            };
            let r = c.ask(c.id(n).context("unknown node")?, &r, &Who::system())?;
            nodes.push(n.to_string());
            if r.status != 200 {
                let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                let why = v["error"]["reason"].as_str().unwrap_or("it does not know how");
                return Err(fail(format!("node {n}: {why}")).into());
            }
            if !repo.sees(&id, n)? {
                return Err(fail(format!("what node {n} writes does not arrive here: {SHARED}")).into());
            }
        }
        Ok(())
    };
    let r = test();
    repo.forget(&id, &nodes);
    r.map(|_| nodes)
}

const SHARED: &str =
    "the location has to be a directory that all nodes share, such as one on a network drive";

/// Does what `check_nodes` asks of another node.
pub fn check_here(app: &App, b: &Value) -> Result<Value> {
    let text = |k: &str| b[k].as_str().unwrap_or_default();
    let repo = Repo::open(&app.engine.cfg, text("name"), &b["repository"])?;
    let shared = |e: anyhow::Error| broken(text("name"), format!("{SHARED} ({e:#})"));
    if !repo.sees(text("id"), text("from"))? {
        return Err(shared(anyhow::anyhow!("what node {} wrote is not there", text("from"))));
    }
    repo.leave(text("id"), &app.node())?;
    Ok(json!({"acknowledged": true}))
}

/// Deletes the snapshots that a list of names and patterns means.
pub fn delete(app: &App, job: &Job) -> Result<Value> {
    let repo = repository(app, &job.repository)?;
    repo.check_writable()?;
    let all = repo.summaries(&app.jobs.cache)?;
    let is = |n: &str| all.iter().any(|s| s["snapshot"] == *n);
    if let Some(n) = unknown(&job.snapshot, is) {
        return Err(missing(&job.repository, n));
    }
    let gone: Vec<_> = all
        .iter()
        .filter(|s| is_meant(&job.snapshot, s["snapshot"].as_str().unwrap_or("")))
        .cloned()
        .collect();
    job.ready();
    if !gone.is_empty() {
        repo.remove(&all, &gone, now_ms())?;
    }
    Ok(json!({"acknowledged": true}))
}

pub fn missing(repo: &str, name: &str) -> anyhow::Error {
    EsError::new(404, "snapshot_missing_exception", format!("[{repo}:{name}] is missing")).into()
}

/// Deletes what belongs to no snapshot, for instance after a crash.
pub fn clean(app: &App, job: &Job) -> Result<Value> {
    let repo = repository(app, &job.repository)?;
    repo.check_writable()?;
    let all = repo.summaries(&app.jobs.cache)?;
    job.ready();
    let (n, bytes) = repo.remove(&all, &[], now_ms())?;
    Ok(json!({"results": {"deleted_bytes": bytes, "deleted_blobs": n}}))
}

/// Makes a snapshot of some indices of another one. Nothing has to be sent for that.
pub fn copy(app: &App, job: &Job, from: &str, expr: &str, lenient: bool) -> Result<Value> {
    make::check_name(&job.repository, &job.snapshot)?;
    let repo = repository(app, &job.repository)?;
    repo.check_writable()?;
    let all = repo.summaries(&app.jobs.cache)?;
    if all.iter().any(|s| s["snapshot"] == *job.snapshot) {
        let m = format!("[{}:{}] snapshot with the same name already exists", job.repository, job.snapshot);
        return Err(EsError::bad("snapshot_name_already_in_use_exception", m).into());
    }
    let old = all.iter().find(|s| s["snapshot"] == *from).ok_or_else(|| missing(&job.repository, from))?;
    let mut m = repo.manifest(old["uuid"].as_str().unwrap_or_default())?;
    if let Some(n) = unknown(expr, |n| m.indices.iter().any(|i| i.name == n)).filter(|_| !lenient) {
        return Err(EsError::index_not_found(n).into());
    }
    m.indices.retain(|i| is_meant(expr, &i.name));
    if m.indices.is_empty() {
        let e = "[indices] has to name at least one index of the snapshot";
        return Err(EsError::bad("illegal_argument_exception", e).into());
    }
    let names: Vec<&String> = m.indices.iter().map(|i| &i.name).collect();
    let mut about = (**old).clone();
    let whole = |d: &Value| {
        let l = d["indices"].as_array().into_iter().flatten().filter_map(Value::as_str);
        l.into_iter().all(|n| names.iter().any(|i| *i == n))
    };
    m.streams.retain(|_, d| whole(d));
    let parts = || m.indices.iter().flat_map(|i| &i.parts);
    let (total, failed) = (parts().count(), parts().filter(|p| p.is_none()).count());
    let uuid = App::fresh_id();
    let now = now_ms();
    about["snapshot"] = json!(job.snapshot);
    about["uuid"] = json!(uuid);
    about["indices"] = json!(names);
    about["data_streams"] = json!(m.streams.keys().collect::<Vec<_>>());
    about["shards"] = json!({"total": total, "failed": failed, "successful": total - failed});
    about["state"] = json!(if failed == 0 { "SUCCESS" } else { "PARTIAL" });
    about["pudu"]["docs"] = json!(parts().flatten().map(|p| p.docs).sum::<u64>());
    about["pudu"]["moved"] = job.moved.show();
    about["start_time"] = json!(crate::dates::format_ms(job.begin));
    about["start_time_in_millis"] = json!(job.begin);
    about["end_time"] = json!(crate::dates::format_ms(now));
    about["end_time_in_millis"] = json!(now);
    about["duration_in_millis"] = json!(now - job.begin);
    if let Some(l) = about["failures"].as_array_mut() {
        l.retain(|f| names.iter().any(|n| f["index"] == **n));
    }
    // A policy did not make this one, and should not delete it.
    if let Some(o) = about["metadata"].as_object_mut() {
        o.shift_remove("policy");
    }
    repo.finish(&uuid, &job.snapshot, &m, &about)?;
    Ok(json!({"acknowledged": true}))
}

/// What is shown of the definition of a repository.
pub fn show_repository(def: &Value) -> Value {
    let text = |v: &Value| json!(crate::event::display(v));
    let s = crate::storage::flat_settings(&def["settings"]);
    let s: Map<String, Value> =
        s.as_object().into_iter().flatten().map(|(k, v)| (k.clone(), text(v))).collect();
    json!({"type": def["type"], "uuid": def["uuid"], "settings": s})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_of_names() {
        assert!(is_meant("a,b*", "bc") && is_meant("_all", "x") && is_meant("*", ".x"));
        assert!(!is_meant("*,-.kibana*", ".kibana_1") && !is_meant("", "a") && !is_meant("-a", "b"));
        assert_eq!(unknown("a,-c,x*,b", |n| n == "a"), Some("b"));
        assert_eq!(unknown("a,_all", |n| n == "a"), None);
    }
}
