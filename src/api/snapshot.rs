//! `_snapshot` and `_slm`: repositories, snapshots, and policies that make them.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{acknowledged, not_found, ok, with, App, Call, Reply};
use crate::cluster::Cluster;
use crate::dates::{format_ms, now_ms};
use crate::error::EsError;
use crate::security::{Who, KEYS, ROLES, USERS};
use crate::snapshots::jobs::Job;
use crate::snapshots::make::{create, flag, help, Spec};
use crate::snapshots::slm::{self, POLICIES, STATES};
use crate::snapshots::{self, back, is_meant, missing, missing_repository, repository, unknown};
use crate::snapshots::{PATIENCE, REPOSITORIES};

/// With this parameter, a request that takes long is answered with a job to ask about.
const JOB: &str = "pudu_job";
/// How long the answer about a job may take, if it is not done.
const POLL: Duration = Duration::from_millis(250);

/// Whether only the leader of a cluster can answer a request.
pub(super) fn is_led(p: &[&str]) -> bool {
    matches!(
        p,
        ["_snapshot" | "_slm", ..] | ["_cat", "snapshots" | "repositories", ..] | ["_pudu", "snapshots"]
    )
}

/// Whether the leader sends the changes that a request makes itself.
pub(super) fn is_alone(p: &[&str]) -> bool {
    matches!(p, ["_snapshot" | "_slm", ..] | ["_pudu", "snapshots", "_part" | "_verify" | "_job", ..])
}

fn bad(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

impl Call<'_> {
    /// Asks the leader, and then again and again if it takes a while.
    pub(super) fn led(&self, c: &Cluster) -> Option<Result<Reply>> {
        let mut r = self.request();
        r.params.insert(JOB.into(), String::new());
        let end = std::time::Instant::now() + Duration::from_secs(10);
        let mut a = match c.ask_leader(&r, &self.who, end) {
            Ok(None) => return None,
            Ok(Some(r)) => super::cluster::reply(r),
            Err(e) => return Some(Err(e)),
        };
        loop {
            let id = match &a {
                Ok(r) if r.status == 202 => {
                    let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                    v[JOB].as_str().map(str::to_string)
                }
                _ => None,
            };
            let Some(id) = id else { return Some(a) };
            let node = id.split_once(super::cluster::MARK).and_then(|(n, _)| c.id(n));
            let Some(node) = node else { return Some(a) };
            std::thread::sleep(POLL);
            let params = match self.waits(false) {
                true => vec![("wait".to_string(), String::new())],
                false => vec![],
            };
            let r = crate::cluster::wire::Request {
                method: "GET".into(),
                path: ["_pudu", "snapshots", "_job", &id].map(String::from).to_vec(),
                params: params
                    .into_iter()
                    .chain([(crate::cluster::http::HERE.into(), String::new())])
                    .collect(),
                body: vec![],
            };
            a = match c.ask(node, &r, &Who::system()) {
                Ok(r) => super::cluster::reply(r),
                Err(e) => {
                    return Some(Err(e.context(format!("the leader is gone, see what became of {id}"))))
                }
            };
        }
    }

    /// Whether the client wants the result of what it asks for.
    fn waits(&self, or: bool) -> bool {
        let p: Vec<&str> = self.path.iter().map(String::as_str).collect();
        // For these, there is nothing else to say.
        let short = self.method == axum::http::Method::DELETE
            || !match p[..] {
                ["_snapshot", _, s] => !s.starts_with('_'),
                ["_snapshot", _, _, "_restore"] => true,
                _ => false,
            };
        match self.param("wait_for_completion") {
            Some(v) => v != "false",
            None => short || or,
        }
    }

    fn answer(&self, j: Arc<Job>) -> Result<Reply> {
        if self.param(JOB).is_some() {
            return with(202, json!({ JOB: j.id }));
        }
        match j.wait(self.waits(false)) {
            Some(r) => ok(r?),
            None => ok(json!({"accepted": true})),
        }
    }

    pub(super) fn snapshots(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        Some(match p {
            ["_snapshot", rest @ ..] => self.snapshot(app, m, rest),
            ["_slm", rest @ ..] => self.slm(app, m, rest),
            ["_pudu", "snapshots", rest @ ..] => self.inside(app, m, rest),
            _ => return None,
        })
    }

    fn snapshot(&self, app: &App, m: &str, p: &[&str]) -> Result<Reply> {
        let write = matches!(m, "PUT" | "POST");
        match p {
            [] if m == "GET" => self.repositories(app, "_all"),
            ["_status"] if m == "GET" => self.running(app, "_all"),
            [r] if m == "GET" => self.repositories(app, r),
            [r] if write => {
                let (def, verify) = (self.json()?, self.param("verify") != Some("false"));
                let f = move |app: &App, job: &Job| snapshots::register(app, job, &def, verify);
                self.answer(app.begin("register", r, "", PATIENCE, f)?)
            }
            [r] if m == "DELETE" => {
                let l: Vec<String> =
                    app.engine.state_list(REPOSITORIES).into_keys().filter(|n| is_meant(r, n)).collect();
                if l.is_empty() {
                    return Err(missing_repository(r));
                }
                if let Some(j) = app.jobs.running().filter(|j| l.contains(&j.repository)) {
                    let m = format!("[{}] is in use by [{}] of [{}]", j.repository, j.kind, j.snapshot);
                    return Err(EsError::new(500, "repository_exception", m).into());
                }
                l.iter().try_for_each(|n| app.keep(REPOSITORIES, n, &Value::Null))?;
                acknowledged()
            }
            [r, "_verify"] if m == "POST" => {
                let f = |app: &App, job: &Job| {
                    let r = &job.repository;
                    let def = app.engine.state_get(REPOSITORIES, r).ok_or_else(|| missing_repository(r))?;
                    let l = snapshots::check_nodes(app, r, &def)?;
                    let l: Map<String, Value> =
                        l.into_iter().map(|n| (n.clone(), json!({"name": n}))).collect();
                    Ok(json!({ "nodes": l }))
                };
                self.answer(app.begin("verify", r, "", PATIENCE, f)?)
            }
            [r, "_cleanup"] if m == "POST" => {
                self.answer(app.begin("cleanup", r, "", PATIENCE, snapshots::clean)?)
            }
            [r, "_status"] if m == "GET" => self.running(app, r),
            [r, s] if m == "GET" => self.list(app, r, s),
            [r, s] if write => {
                let (s, spec) = (crate::storage::date_name(s)?.into_owned(), Spec::parse(&self.json()?)?);
                let f = move |app: &App, job: &Job| Ok(json!({"snapshot": create(app, job, &spec)?}));
                self.answer(app.begin("create", r, &s, Duration::ZERO, f)?)
            }
            [r, s] if m == "DELETE" => {
                // One that is being made is given up.
                if let Some(j) = app.jobs.running() {
                    if j.kind == "create" && j.repository == **r && is_meant(s, &j.snapshot) {
                        j.cancel();
                        j.wait(true);
                        if app.engine.state_get(REPOSITORIES, r).is_some()
                            && j.result().is_some_and(|r| r.is_err())
                            && *s == j.snapshot
                        {
                            return acknowledged();
                        }
                    }
                }
                self.answer(app.begin("delete", r, s, PATIENCE, snapshots::delete)?)
            }
            [r, s, "_status"] if m == "GET" => self.status_of(app, r, s),
            [r, s, "_restore"] if write => {
                let ask = back::Ask::parse(&self.json()?)?;
                let f = move |app: &App, job: &Job| back::restore(app, job, &ask);
                self.answer(app.begin("restore", r, s, Duration::ZERO, f)?)
            }
            [r, s, "_clone", to] if write => {
                let b = self.json()?;
                snapshots::make::only(&b, "clone", &["indices", "ignore_unavailable"])?;
                let (from, expr) = (s.to_string(), snapshots::make::list(&b["indices"])?);
                let lenient = flag(&b, "ignore_unavailable", false)?;
                let f = move |app: &App, job: &Job| snapshots::copy(app, job, &from, &expr, lenient);
                self.answer(app.begin("clone", r, to, PATIENCE, f)?)
            }
            _ => Err(not_found().into()),
        }
    }

    fn repositories(&self, app: &App, expr: &str) -> Result<Reply> {
        let all = app.engine.state_list(REPOSITORIES);
        if let Some(n) = unknown(expr, |n| all.contains_key(n)) {
            return Err(missing_repository(n));
        }
        let l = all.iter().filter(|(n, _)| is_meant(expr, n));
        ok(Value::Object(l.map(|(n, d)| (n.clone(), snapshots::show_repository(d))).collect()))
    }

    /// The names of the repositories that a request is about.
    fn meant(app: &App, expr: &str) -> Result<Vec<String>> {
        let all = app.engine.state_list(REPOSITORIES);
        if let Some(n) = unknown(expr, |n| all.contains_key(n)) {
            return Err(missing_repository(n));
        }
        Ok(all.into_keys().filter(|n| is_meant(expr, n)).collect())
    }

    /// Snapshots, those that are being made last.
    fn found(&self, app: &App, repos: &str, expr: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for r in Self::meant(app, repos)? {
            let running = app.jobs.running().filter(|j| j.kind == "create" && j.repository == r);
            let mut l: Vec<Value> = Vec::new();
            if expr != "_current" {
                let e = |e: anyhow::Error| match e.downcast_ref::<EsError>() {
                    Some(_) => e,
                    None => snapshots::repo::broken(&r, format!("{e:#}")),
                };
                let repo = repository(app, &r)?;
                repo.check()?;
                l.extend(repo.summaries(&app.jobs.cache).map_err(e)?.iter().map(|s| (**s).clone()));
            }
            l.extend(running.map(|j| {
                json!({"snapshot": j.snapshot, "uuid": j.id, "indices": [], "data_streams": [], "failures": [],
                       "state": "IN_PROGRESS", "start_time": format_ms(j.begin), "start_time_in_millis": j.begin,
                       "end_time_in_millis": 0, "duration_in_millis": now_ms() - j.begin,
                       "shards": {"total": 0, "failed": 0, "successful": 0}, "pudu": {"moved": j.moved.show()}})
            }));
            let name = |s: &Value| s["snapshot"].as_str().unwrap_or_default().to_string();
            if expr != "_current" {
                if let Some(n) = unknown(expr, |n| l.iter().any(|s| name(s) == n)) {
                    if !self.flag("ignore_unavailable") {
                        return Err(missing(&r, n));
                    }
                }
                l.retain(|s| is_meant(expr, &name(s)));
            }
            for s in &mut l {
                s["repository"] = json!(r);
            }
            out.extend(l);
        }
        Ok(out)
    }

    fn list(&self, app: &App, repos: &str, expr: &str) -> Result<Reply> {
        let mut l = self.found(app, repos, expr)?;
        if let Some(p) = self.param("slm_policy_filter") {
            l.retain(|s| match s["metadata"]["policy"].as_str() {
                Some(n) => is_meant(p, n),
                None => p.split(',').any(|p| p == "_none"),
            });
        }
        let key = |s: &Value| -> (i64, String) {
            let n = |k: &str| s[k].as_i64().unwrap_or(0);
            let count = |k: &str| s[k].as_array().map_or(0, |l| l.len() as i64);
            match self.param("sort").unwrap_or("start_time") {
                "name" => (0, s["snapshot"].to_string()),
                "repository" => (0, s["repository"].to_string()),
                "duration" => (n("duration_in_millis"), String::new()),
                "index_count" => (count("indices"), String::new()),
                "shard_count" => (s["shards"]["total"].as_i64().unwrap_or(0), String::new()),
                "failed_shard_count" => (s["shards"]["failed"].as_i64().unwrap_or(0), String::new()),
                _ => (n("start_time_in_millis"), String::new()),
            }
        };
        l.sort_by_key(key);
        if self.param("order") == Some("desc") {
            l.reverse();
        }
        let total = l.len();
        let number = |k: &str| -> Result<Option<usize>> {
            match self.param(k) {
                None | Some("-1") => Ok(None),
                Some(v) => Ok(Some(v.parse().map_err(|_| bad(format!("[{k}] is not a number: [{v}]")))?)),
            }
        };
        let from = number("offset")?.unwrap_or(0).min(total);
        let size = number("size")?.unwrap_or(total).min(total - from);
        let l: Vec<Value> = l.drain(from..from + size).collect();
        ok(json!({"snapshots": l, "total": total, "remaining": total - from - size}))
    }

    fn status_of(&self, app: &App, repo: &str, expr: &str) -> Result<Reply> {
        let show = |s: Value| {
            let (running, m) = (s["state"] == "IN_PROGRESS", &s["pudu"]["moved"]);
            let (total, failed) = (s["shards"]["total"].clone(), s["shards"]["failed"].clone());
            let state = match s["state"].as_str() {
                Some("IN_PROGRESS") => "STARTED",
                Some(s) => s,
                None => "FAILED",
            };
            json!({
                "snapshot": s["snapshot"], "repository": s["repository"], "uuid": s["uuid"], "state": state,
                "include_global_state": s["include_global_state"],
                "shards_stats": {"initializing": 0, "started": u8::from(running), "finalizing": 0,
                                 "done": s["shards"]["successful"], "failed": failed, "total": total},
                "stats": {
                    "incremental": {"file_count": m["sent_files"], "size_in_bytes": m["sent_bytes"]},
                    "total": {"file_count": m["files"], "size_in_bytes": m["bytes"]},
                    "start_time_in_millis": s["start_time_in_millis"], "time_in_millis": s["duration_in_millis"],
                },
                "indices": {},
            })
        };
        ok(json!({"snapshots": self.found(app, repo, expr)?.into_iter().map(show).collect::<Vec<_>>()}))
    }

    fn running(&self, app: &App, repo: &str) -> Result<Reply> {
        self.status_of(app, repo, "_current")
    }

    /// `_cat/snapshots` and `_cat/repositories`.
    pub(super) fn cat_snapshots(&self, app: &App, rest: &[&str]) -> Result<Vec<Vec<(&'static str, String)>>> {
        if rest[0] == "repositories" {
            let l = app.engine.state_list(REPOSITORIES).into_iter();
            return Ok(l
                .map(|(n, d)| vec![("id", n), ("type", d["type"].as_str().unwrap_or("").into())])
                .collect());
        }
        let row = |s: Value| {
            let text = |k: &str| s[k].as_str().unwrap_or("-").to_string();
            let n = |k: &str| s["shards"][k].to_string();
            let (from, to) = (s["start_time_in_millis"].as_i64(), s["end_time_in_millis"].as_i64());
            let clock = |t: Option<i64>| t.map_or("-".into(), |t| format_ms(t)[11..19].to_string());
            let epoch = |t: Option<i64>| (t.unwrap_or(0) / 1000).to_string();
            vec![
                ("id", text("snapshot")),
                ("repository", text("repository")),
                ("status", text("state")),
                ("start_epoch", epoch(from)),
                ("start_time", clock(from)),
                ("end_epoch", epoch(to)),
                ("end_time", clock(to)),
                ("duration", format!("{}ms", s["duration_in_millis"])),
                ("indices", s["indices"].as_array().map_or(0, Vec::len).to_string()),
                ("successful_shards", n("successful")),
                ("failed_shards", n("failed")),
                ("total_shards", n("total")),
            ]
        };
        Ok(self.found(app, rest.get(1).unwrap_or(&"_all"), "_all")?.into_iter().map(row).collect())
    }

    fn slm(&self, app: &App, m: &str, p: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        match (m, p) {
            ("GET", ["policy"] | ["policy", _]) => {
                let expr = p.get(1).unwrap_or(&"_all");
                let all = e.state_list(POLICIES);
                if let Some(n) = unknown(expr, |n| all.contains_key(n)) {
                    let m = format!(
                        "snapshot lifecycle policy or policies [{n}] not found, no policies are configured"
                    );
                    return Err(EsError::new(404, "resource_not_found_exception", m).into());
                }
                let l = all.iter().filter(|(n, _)| is_meant(expr, n));
                ok(Value::Object(l.map(|(n, p)| (n.clone(), app.show_policy(n, p))).collect()))
            }
            ("PUT", ["policy", id]) => {
                let b = self.json()?;
                slm::check(app, id, &b)?;
                let version = e.state_get(POLICIES, id).and_then(|p| p["version"].as_u64()).unwrap_or(0) + 1;
                let now = now_ms();
                let p = json!({"version": version, "modified_date": format_ms(now), "modified_date_millis": now,
                               "policy": b});
                app.keep(POLICIES, id, &p)?;
                acknowledged()
            }
            ("DELETE", ["policy", id]) => {
                self.policy(app, id)?;
                app.keep(POLICIES, id, &Value::Null)?;
                app.keep(STATES, id, &Value::Null)?;
                acknowledged()
            }
            ("PUT" | "POST", ["policy", id, "_execute"]) => {
                ok(json!({"snapshot_name": app.run_policy(id, &self.policy(app, id)?)?}))
            }
            ("POST", ["_execute_retention"]) => {
                app.expire_snapshots()?;
                acknowledged()
            }
            ("POST", ["start" | "stop"]) => {
                app.keep("setting", "slm", &json!(p[0] == "start"))?;
                acknowledged()
            }
            ("GET", ["status"]) => {
                let off = e.state_get("setting", "slm") == Some(json!(false));
                ok(json!({"operation_mode": if off { "STOPPED" } else { "RUNNING" }}))
            }
            ("GET", ["stats"]) => ok(app.policy_stats()),
            _ => Err(not_found().into()),
        }
    }

    fn policy(&self, app: &App, id: &str) -> Result<Value> {
        app.engine.state_get(POLICIES, id).ok_or_else(|| {
            let m = format!("snapshot lifecycle policy [{id}] not found");
            EsError::new(404, "resource_not_found_exception", m).into()
        })
    }

    /// What the server and its nodes ask of each other, and an overview for the user interface.
    fn inside(&self, app: &App, m: &str, p: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        match (m, p) {
            ("GET", []) => {
                let show = |l: BTreeMap<String, Value>, f: &dyn Fn(&str, &Value) -> Value| -> Value {
                    Value::Object(l.iter().map(|(n, d)| (n.clone(), f(n, d))).collect())
                };
                let paths: Vec<String> =
                    e.cfg.snapshots.paths.iter().map(|p| p.display().to_string()).collect();
                ok(json!({
                    "paths": paths, "clients": e.cfg.snapshots.s3.keys().collect::<Vec<_>>(),
                    "repositories": show(e.state_list(REPOSITORIES), &|_, d| snapshots::show_repository(d)),
                    "policies": show(e.state_list(POLICIES), &|n, p| app.show_policy(n, p)),
                    "jobs": app.jobs.all().iter().map(|j| j.show()).collect::<Vec<_>>(),
                }))
            }
            ("GET", ["_job", id]) => {
                let Some(j) = app.jobs.get(id) else {
                    let m = format!("nothing is known about [{id}]");
                    return Err(EsError::new(404, "resource_not_found_exception", m).into());
                };
                match (j.result(), j.is_ready() && self.param("wait").is_none()) {
                    (Some(r), _) => ok(r?),
                    (None, true) => ok(json!({"accepted": true})),
                    (None, false) => with(202, json!({ JOB: j.id })),
                }
            }
            ("POST", ["_part"]) => ok(help(app, &self.json()?)?),
            ("POST", ["_verify"]) => ok(snapshots::check_here(app, &self.json()?)?),
            ("PUT" | "DELETE", ["_state", section, name]) => {
                if !matches!(
                    (*section, *name),
                    (REPOSITORIES | POLICIES | STATES | USERS | ROLES | KEYS, _) | ("setting", "slm")
                ) {
                    return Err(not_found().into());
                }
                let v = if m == "PUT" { Some(self.json()?) } else { None };
                e.state_put(section, name, v)?;
                acknowledged()
            }
            ("PUT", ["_restore", id]) => ok(e.begin_restore(id, &self.json()?)?),
            ("POST", ["_restore", id]) => {
                back::accept_state(app, &self.json()?["state"])?;
                e.end_restore(id)?;
                acknowledged()
            }
            ("DELETE", ["_restore", id]) => {
                e.drop_restore(id)?;
                acknowledged()
            }
            _ => Err(not_found().into()),
        }
    }
}
