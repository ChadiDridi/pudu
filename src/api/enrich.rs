//! Enrich policies: `_enrich`.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use super::{acknowledged, not_found, ok, App, Call, Reply};
use crate::dates::now_ms;
use crate::enrich::{self, Policy, POLICIES};
use crate::entry;
use crate::error::EsError;
use crate::ingest;
use crate::outputs::url_encode;
use crate::search::{Pages, SourceFilter};
use crate::security::rights::index::{READ, VIEW};
use crate::storage::{Check, Idx, Op, Resolved, Routes};

/// How many documents are copied at once.
const PAGE: usize = 1000;

/// A policy that is being executed.
struct Running<'a>(&'a App, &'a str);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.enriching.lock().remove(self.1);
    }
}

fn busy(name: &str) -> EsError {
    let m = format!(
        "Could not obtain lock because policy execution for [{name}] is already in progress. Try again later."
    );
    EsError::new(429, "es_rejected_execution_exception", m)
}

impl Call<'_> {
    /// Looks at what the log cannot know: who asks, and whether they may see what will be copied.
    pub(super) fn may_enrich(&self, app: &App, m: &str, p: &[&str]) -> Result<()> {
        if entry::index() > 0 {
            return Ok(());
        }
        match (m, p) {
            (_, ["_pudu", "enrich", ..]) if !self.who.is_system() => Err(not_found().into()),
            ("PUT", ["_enrich", "policy", name]) => {
                let policy = Policy::parse(name, &self.json()?)?;
                enrich::is_new(&app.engine, name)?;
                let l = self.sources(app, &policy)?;
                // Patterns may be about indices that are still to come.
                if !l.is_empty() {
                    policy.mapping(&l)?;
                }
                Ok(())
            }
            ("DELETE", ["_enrich", "policy", name]) if app.enriching.lock().contains(*name) => {
                Err(busy(name).into())
            }
            _ => Ok(()),
        }
    }

    pub(super) fn enrich(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        let e = &app.engine;
        Some(match (m, p) {
            ("GET", ["_enrich", "policy"]) => {
                let l: Vec<Value> = Policy::all(e).iter().map(Policy::shown).collect();
                ok(json!({ "policies": l }))
            }
            ("GET", ["_enrich", "policy", names]) => {
                let l = names.split(',').filter_map(|n| Policy::get(e, n));
                let l: std::collections::BTreeMap<String, Value> =
                    l.map(|p| (p.name.clone(), p.shown())).collect();
                ok(json!({ "policies": l.into_values().collect::<Vec<_>>() }))
            }
            ("PUT", ["_enrich", "policy", name]) => (|| {
                enrich::add(e, &Policy::parse(name, &self.json()?)?)?;
                acknowledged()
            })(),
            ("DELETE", ["_enrich", "policy", name]) => enrich::remove(e, name).and_then(|_| acknowledged()),
            ("PUT" | "POST", ["_enrich", "policy", name, "_execute"]) => self.execute(app, name),
            ("GET", ["_enrich", "_stats"]) => {
                let l: Vec<Value> = app.enriching.lock().iter().map(|n| json!({ "name": n })).collect();
                let node = app.node();
                ok(json!({
                    "executing_policies": l,
                    "coordinator_stats": [{
                        "node_id": node, "queue_size": 0, "remote_requests_current": 0,
                        "remote_requests_total": 0, "executed_searches_total": e.copies.searches(),
                    }],
                    "cache_stats": [e.copies.stats(&node)],
                }))
            }
            ("PUT", ["_pudu", "enrich", name]) => {
                self.json().and_then(|b| enrich::swap(e, name, &b)).and_then(|used| ok(json!({"used": used})))
            }
            (_, ["_enrich", ..] | ["_pudu", "enrich", ..]) => {
                let m = format!("Incorrect HTTP method for uri [/{}] and method [{m}]", p.join("/"));
                Err(EsError::new(405, "illegal_argument_exception", m).into())
            }
            _ => return None,
        })
    }

    /// The indices that a policy copies. Those who do not see all of their documents cannot have them copied,
    /// because others would see them then.
    fn sources(&self, app: &App, p: &Policy) -> Result<Vec<Arc<Idx>>> {
        let expr = p.indices.join(",");
        if expr.is_empty() {
            return Ok(vec![]);
        }
        let may = |n: &str| self.who.on(n, VIEW).and_then(|_| self.who.on(n, READ));
        let Resolved { mut list, sights, .. } = app.engine.look(&expr, false, false, &may)?;
        if sights.is_some() || list.iter().any(|i| i.whole.is_some()) {
            let m = format!("policy [{}] would show more of [{expr}] than this user may see", p.name);
            return Err(EsError::new(403, "security_exception", m).into());
        }
        list.retain(|i| enrich::origin(&i.name).is_none());
        Ok(list)
    }

    fn execute(&self, app: &App, name: &str) -> Result<Reply> {
        let e = &app.engine;
        if let Some(c) = e.cluster() {
            c.fresh();
        }
        let Some(policy) = Policy::get(e, name) else {
            let m = format!("policy [{name}] does not exist");
            return Err(EsError::new(404, "resource_not_found_exception", m).into());
        };
        let from = self.sources(app, &policy)?;
        let mappings = policy.mapping(&from)?;
        if !app.enriching.lock().insert(name.into()) {
            return Err(busy(name).into());
        }
        let _running = Running(app, name);
        let index = format!("{}-{}", policy.alias(), now_ms());
        let settings = json!({
            "number_of_shards": 1, "number_of_replicas": 0, "auto_expand_replicas": "0-all", "hidden": true,
        });
        let path = format!("/{}", url_encode(&index));
        app.call("PUT", &path, &json!({"settings": settings, "mappings": mappings}))?;
        let used = self.copy(app, &policy, from, &index).and_then(|_| {
            let uuid = e.index(&index).map(|i| i.uuid.clone());
            let b = json!({"index": index, "uuid": uuid, "policy": policy.json()});
            app.call("PUT", &format!("/_pudu/enrich/{}", url_encode(name)), &b)
        });
        if !used.as_ref().is_ok_and(|u| u["used"] == true) {
            if let Err(e) = app.call("DELETE", &path, &Value::Null) {
                eprintln!("error: enrich policy {name}: {index} is left behind: {e:#}");
            }
        }
        used?;
        let r = json!({"status": {"phase": "COMPLETE"}});
        self.finish(app, "cluster:admin/xpack/enrich/execute", 200, r)
    }

    /// Fills the copy of a policy.
    fn copy(&self, app: &App, p: &Policy, from: Vec<Arc<Idx>>, to: &str) -> Result<()> {
        let e = &app.engine;
        let begun = now_ms();
        let all = json!({"match_all": {}});
        let query = p.query.as_ref().unwrap_or(&all);
        let filter = SourceFilter::parse(Some(&p.copied()));
        let snap = self.fixed(app, from, &Routes::default())?;
        let mut number = 0;
        let mut copy = || -> Result<()> {
            let mut pages = Pages::new(&snap, query, u32::MAX as usize);
            while let Some((name, page)) = pages.next(PAGE)? {
                Self::has_sources(name, &page)?;
                let mut ops = Vec::with_capacity(page.len());
                for d in page {
                    let source = filter.apply(&serde_json::from_str(&d.source)?).to_string();
                    let id = Some(enrich::id(number));
                    let check = Check::default();
                    ops.push(Op::Index { id, source, create: true, check, routing: None });
                    number += 1;
                }
                if now_ms() - begun > enrich::OLD / 2 {
                    return Err(anyhow::anyhow!(
                        "copying the documents of policy [{}] takes too long",
                        p.name
                    ));
                }
                let b = ingest::Batch {
                    index: to.into(),
                    pipeline: Some("_none".into()),
                    ops,
                    seen: false,
                    alias: false,
                };
                let (_, l) = ingest::write(e, &crate::security::Who::system(), b, false)?;
                if let Some(e) = l.into_iter().find_map(Result::err) {
                    let m = format!("a document could not be copied: {}", e.reason);
                    return Err(EsError { reason: m, ..e }.into());
                }
            }
            Ok(())
        };
        let r = copy();
        snap.close();
        r?;
        let path = url_encode(to);
        app.call("POST", &format!("/{path}/_refresh"), &Value::Null)?;
        // One piece is searched faster than many.
        app.call("POST", &format!("/{path}/_forcemerge?max_num_segments=1"), &Value::Null)?;
        Ok(())
    }
}

impl App {
    /// Deletes copies that nobody uses, because a server stopped before they were finished.
    pub(super) fn tidy_copies(&self) {
        let e = &self.engine;
        for i in e.all() {
            let Some((policy, begun)) = enrich::origin(&i.name) else { continue };
            let is_old = now_ms() - begun > enrich::OLD;
            if !is_old || enrich::current(e, policy).is_some_and(|c| c.name == i.name) {
                continue;
            }
            // One that came out of a snapshot may belong to a policy that is not here.
            if e.state_get(POLICIES, policy).is_none() && is_blocked(&i) {
                continue;
            }
            eprintln!("enrich: deleting {}, which was never finished", i.name);
            if let Err(e) = self.call("DELETE", &format!("/{}", url_encode(&i.name)), &Value::Null) {
                eprintln!("error: {e:#}");
            }
        }
    }
}

/// Whether nothing can be written to an index, as in all copies that were in use once.
fn is_blocked(i: &Idx) -> bool {
    let s = i.settings.read();
    crate::storage::setting(&s, "blocks.write").is_some_and(|v| *v == true || v == "true")
}
