//! What is different about requests when there are several nodes: which of them has to answer,
//! and which changes all of them have to make.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use axum::http::Method;
use serde_json::{json, Value};

use super::{failure, not_found, ok, App, Call, Reply};
use crate::cluster::http::HERE;
use crate::cluster::wire::{Answer, Change, Request, Response, Work};
use crate::cluster::Cluster;
use crate::entry;
use crate::error::EsError;
use crate::security::Who;
use crate::storage::new_id;

/// Separates the name of a node from what it keeps for a client, such as a scroll.
pub(super) const MARK: char = '~';

impl App {
    /// Handles a request that another node sent, or that all nodes carry out.
    pub fn perform(&self, r: &Request, who: Arc<Who>) -> Response {
        let method = Method::from_bytes(r.method.as_bytes()).unwrap_or(Method::GET);
        let body = r.body.as_slice().into();
        let c = Call { method, path: r.path.clone(), params: r.params.clone(), body, who };
        let r = c.route(self).unwrap_or_else(|e| {
            entry::check(&e);
            failure(&e)
        });
        Response { status: r.status, json: r.ctype == "application/json", body: r.body }
    }

    /// Whether this node has to do what only one may do. Without a cluster it always is.
    pub fn leads(&self) -> bool {
        self.engine.cfg.cluster.is_none() || self.engine.cluster().is_some_and(|c| c.leads())
    }

    /// The name of this server in answers.
    pub(crate) fn node(&self) -> String {
        self.engine.cfg.cluster.as_ref().map_or("pudu".into(), |c| c.name.clone())
    }

    /// An id for something that this server keeps for a client.
    pub(crate) fn own_id(&self) -> String {
        match &self.engine.cfg.cluster {
            Some(c) => format!("{}{MARK}{}", c.name, new_id()),
            None => new_id(),
        }
    }
}

pub(super) fn reply(r: Response) -> Result<Reply> {
    if r.status >= 400 {
        // An error like any other here, for those who look at them.
        let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
        if let (Some(kind), Some(reason)) = (v["error"]["type"].as_str(), v["error"]["reason"].as_str()) {
            let mut more = v["error"].as_object().cloned().unwrap_or_default();
            more.retain(|k, _| !matches!(k.as_str(), "type" | "reason" | "root_cause"));
            return Err(EsError::new(r.status, crate::cluster::wire::known(kind), reason).with(more).into());
        }
        if r.status >= 500 {
            return Err(anyhow::anyhow!("a bug made this request fail, see the log of the leader"));
        }
    }
    let ctype = if r.json { "application/json" } else { "text/plain" };
    Ok(Reply { status: r.status, ctype, body: r.body, csp: false, more: vec![] })
}

impl Call<'_> {
    pub(super) fn request(&self) -> Request {
        Request {
            method: self.method.to_string(),
            path: self.path.clone(),
            params: self.params.clone(),
            body: self.body.to_vec(),
        }
    }

    /// The ids in a request of things that one node keeps.
    fn kept(&self, p: &[&str]) -> Vec<String> {
        let body = || self.json().unwrap_or_default();
        let text = |v: &Value| match v {
            Value::Array(a) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            v => v.as_str().map(Into::into).into_iter().collect(),
        };
        match p {
            ["_search", "scroll", id] => vec![id.to_string()],
            ["_search", "scroll"] => match self.param("scroll_id") {
                Some(id) => vec![id.into()],
                None => text(&body()["scroll_id"]),
            },
            ["_pit"] => text(&body()["id"]),
            ["_async_search", "status", id] | ["_async_search", id] => vec![id.to_string()],
            ["_query" | "_sql", "async", .., id] => vec![id.to_string()],
            ["_sql"] | ["_sql", "close"] if self.body.windows(8).any(|w| w == b"\"cursor\"") => {
                text(&body()["cursor"])
            }
            ["_tasks", id] | ["_pudu", "remote", id] => vec![id.to_string()],
            [.., "_search" | "_async_search"] if self.body.windows(5).any(|w| w == b"\"pit\"") => {
                text(&body()["pit"]["id"])
            }
            _ => vec![],
        }
    }

    /// Lets the node answer that keeps the view a search wants, if that is another one.
    pub(super) fn keeper(&self, app: &App, b: &Value) -> Option<Result<Reply>> {
        let c = app.engine.cluster()?;
        let id = b["pit"]["id"].as_str()?;
        let n = id.split_once(MARK).and_then(|(n, _)| c.id(n)).filter(|n| *n != c.me)?;
        let mut r = self.request();
        (r.method, r.path, r.body) = ("POST".into(), vec!["_search".into()], b.to_string().into_bytes());
        // The rest is in the body, or not for a single search.
        r.params.retain(|k, _| {
            matches!(k.as_str(), "typed_keys" | "rest_total_hits_as_int" | "allow_partial_search_results")
        });
        Some(c.ask(n, &r, &self.who).and_then(reply))
    }

    /// Lets another node answer, if that knows more. `None` if this one has to.
    pub(super) fn elsewhere(&self, c: &Cluster, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        if self.param(HERE).is_some() {
            return None;
        }
        let who = &self.who;
        let sep = if p.first() == Some(&"_tasks") { ':' } else { MARK };
        for id in self.kept(p) {
            let owner = id.split_once(sep).and_then(|(n, _)| c.id(n)).filter(|n| *n != c.me);
            if let Some(n) = owner {
                return Some(c.ask(n, &self.request(), who).and_then(reply));
            }
        }
        if super::snapshot::is_led(p) {
            return self.led(c);
        }
        // One node checks the rules, so it is the one that knows about them.
        let one = matches!((m, p), ("GET", ["_pudu", "alert", ..]) | ("POST", ["_pudu", "lifecycle"]));
        let about_itself = match p {
            []
            | ["_cat"]
            | ["_cat", "nodes" | "health" | "master" | "thread_pool" | "plugins" | "nodeattrs"]
            | ["_pudu", "cluster", ..] => true,
            [i, ..] => matches!(*i, "_ui" | "favicon.ico" | "_cluster" | "_nodes" | "_license" | "_xpack"),
        };
        if !one {
            // All nodes agree on changes, so it does not matter what this one knows. But it may matter
            // for whether somebody may do that, or if it looks for the files of some indices first.
            let looks = matches!(
                p,
                [.., "_settings" | "_open" | "_close" | "_reload_search_analyzers" | "_delete_by_query"]
            ) || matches!(p, [_, "_block", _]);
            let decided = who.is_all() && self.is_shared(m, p) && !looks;
            if about_itself || decided || c.fresh() {
                return None;
            }
        }
        // It was away for long, or is new. The leader has everything.
        match c.ask_leader(&self.request(), who, Instant::now() + Duration::from_secs(10)) {
            Ok(None) => None,
            Ok(Some(r)) => Some(reply(r)),
            Err(e) => Some(Err(e)),
        }
    }

    /// Answers a request that is about the cluster, or lets all nodes carry it out. `None` if it is
    /// neither.
    pub(super) fn everywhere(&self, app: &App, c: &Cluster, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        match (m, p) {
            ("GET", ["_pudu", "cluster"]) => {
                return Some(ok(if self.param(HERE).is_some() { c.about_here() } else { c.about() }));
            }
            ("POST", ["_pudu", "cluster", "groups", g, "restart"]) => {
                return Some(self.restart_group(c, g));
            }
            (_, ["_pudu", "cluster", ..]) => return Some(Err(not_found().into())),
            _ => {}
        }
        if let ("PUT", ["_cluster", "settings"]) = (m, p) {
            let r = self.exclude().and_then(|x| match c.shards().filter(|s| s.is_on()) {
                Some(s) => Ok(s.nodes_without(&x.unwrap_or_default())?),
                None => Err(EsError::bad(
                    "illegal_argument_exception",
                    "every node has everything, see cluster.copies in docs/CLUSTER.md",
                )
                .into()),
            });
            if let Err(e) = r {
                return Some(Err(e));
            }
        }
        if let ("POST", [_, "_delete_by_query"]) = (m, p) {
            match self.search_body(app).and_then(|b| self.deletes_some(app, p[0], &b)) {
                Ok(false) => {}
                Ok(true) => return None,
                Err(e) => return Some(Err(e)),
            }
        }
        self.is_shared(m, p).then(|| self.share(app, c, m, p))
    }

    fn restart_group(&self, c: &Cluster, g: &str) -> Result<Reply> {
        let bad = |m: &str| EsError::bad("illegal_argument_exception", m);
        let s = c.shards().ok_or_else(|| bad("the indices of this cluster are not divided"))?;
        let g = g.parse().map_err(|_| bad("a group is a number"))?;
        if !self.flag("accept_data_loss") {
            let m = "this gives up everything that only the missing nodes of the group have, for good, and \
                     is only for when they will not come back. If that is so, add ?accept_data_loss=true";
            return Err(bad(m).into());
        }
        let without = self.param("without").unwrap_or_default();
        let without: Vec<&str> = without.split(',').map(str::trim).filter(|n| !n.is_empty()).collect();
        ok(s.restart(g, &without)?)
    }

    /// Whether every node has to carry out a request. That is so for all that are not known to
    /// change nothing, or to send their changes themselves.
    fn is_shared(&self, m: &str, p: &[&str]) -> bool {
        if super::snapshot::is_alone(p) {
            return false;
        }
        let api = match p {
            [i, api, ..] if !i.starts_with('_') || *i == "_all" => api,
            [api, ..] => api,
            [] => "",
        };
        if m == "GET" {
            return matches!(api, "_refresh" | "_flush" | "_reload_search_analyzers");
        }
        let alone = match api {
            "_search" | "_msearch" | "_rank_eval" | "_count" | "_mget" | "_field_caps" | "_analyze"
            | "_pit" | "_async_search" | "_query" | "_sql" | "_explain" | "_validate" | "_terms_enum"
            | "_render" | "_search_shards" | "_termvectors" | "_mtermvectors" | "_cache" => true,
            "_bulk" | "_doc" | "_create" | "_update" | "_update_by_query" | "_reindex" | "_rollover" => true,
            "_monitoring" | "_tasks" | "_security" => true,
            "_cluster" => p != ["_cluster", "settings"],
            "_ingest" => p.last() == Some(&"_simulate"),
            "_index_template" => p.get(1).is_some_and(|p| p.starts_with("_simulate")),
            "_scripts" => p.last() == Some(&"_execute"),
            "_ilm" => p.last() == Some(&"retry"),
            "_enrich" => p.last() == Some(&"_execute"),
            "_pudu" => matches!(p, ["_pudu", "lifecycle" | "remote", ..] | ["_pudu", "alert", "_test"]),
            _ => false,
        };
        !alone
    }

    fn share(&self, app: &App, c: &Cluster, m: &str, p: &[&str]) -> Result<Reply> {
        // An index that is new is divided over the groups there are.
        let creates = matches!((m, p), ("PUT", [i]) if !i.starts_with('_'))
            || matches!(
                (m, p),
                ("PUT" | "POST", ["_data_stream", ..]) | ("PUT", ["_pudu", "snapshots", "_restore", _])
            );
        if let (true, Some(s)) = (creates, c.shards()) {
            s.wait()?;
        }
        let mut r = self.request();
        // The result is kept here, not everywhere.
        r.params.remove("wait_for_completion");
        self.narrowed(app, p, &mut r)?;
        let (expr, api) = match p {
            [api] => ("*", *api),
            [i, api] => (*i, *api),
            _ => ("", ""),
        };
        let kind =
            Some(api).filter(|a| matches!(*a, "_refresh" | "_flush" | "_forcemerge" | "_delete_by_query"));
        let Some(api) = kind else {
            let a = share(c, r)?;
            if matches!(p, [_, "_close" | "_block", ..]) {
                c.fresh();
                self.tell_parts(app, p[0])?;
            }
            return Ok(a);
        };
        c.fresh();
        let l = self.look(app, expr)?.list;
        // All parts have to delete the same.
        let q = if api == "_delete_by_query" {
            serde_json::from_slice::<Value>(&r.body)?["query"].take()
        } else {
            Value::Null
        };
        let whole = l.iter().any(|i| i.groups().is_none());
        // What is wrong with the request shows there as well.
        let a = if whole || api == "_delete_by_query" || l.is_empty() { Some(share(c, r)?) } else { None };
        if api != "_delete_by_query" {
            self.on_parts(app, &l, || if api == "_forcemerge" { Work::Merge } else { Work::Refresh })?;
            let n: usize = l.iter().map(|i| i.spread().0).sum();
            return match a {
                Some(a) if n == l.len() => Ok(a),
                _ => ok(json!({"_shards": {"total": n, "successful": n, "failed": 0}})),
            };
        }
        let mut a: Value = a.map_or(Ok(Value::Null), |a| serde_json::from_slice(&a.body))?;
        let n = self.on_parts(app, &l, || Work::Delete(q.clone()))?;
        for k in ["total", "deleted"] {
            a[k] = json!(a[k].as_u64().unwrap_or(0) + n);
        }
        a["batches"] = json!(a["total"].as_u64().unwrap_or(0).div_ceil(1000));
        self.finish(app, "indices:data/write/delete/byquery", 200, a)
    }

    /// A rollover that this node decided on. Another one may have been faster.
    pub(super) fn share_rollover(&self, c: &Cluster, old: &str, body: &Value) -> Result<Value> {
        c.shards().map_or(Ok(()), |s| s.wait())?;
        let mut r = self.request();
        r.params = [("pudu_from".to_string(), old.to_string())].into();
        let mut b = body.clone();
        if let Some(b) = b.as_object_mut() {
            b.remove("conditions");
        }
        r.body = if b.is_null() { vec![] } else { b.to_string().into_bytes() };
        Ok(serde_json::from_slice(&share(c, r)?.body)?)
    }

    /// What only comes from the log.
    pub(super) fn entry_only(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        let ("PUT", ["_pudu", "cluster", "uuid", id]) = (m, p) else { return None };
        if entry::index() == 0 {
            return None;
        }
        let e = &app.engine;
        let put = |k: &str, v: Value| e.state_put("cluster", k, Some(v));
        Some(match e.state_get("cluster", "common") {
            Some(_) => ok(json!({})),
            None => {
                put("uuid", json!(id)).and_then(|_| put("common", json!(true))).and_then(|_| ok(json!({})))
            }
        })
    }
}

fn share(c: &Cluster, r: Request) -> Result<Reply> {
    match c.submit(Change::Request(r))? {
        Answer::Response(r) => reply(r),
        _ => Err(anyhow::anyhow!("the leader gave the wrong kind of answer")),
    }
}
