//! Restores indices from a snapshot.
//!
//! A single server gets their files, and then has what the other one had. The nodes of a cluster have
//! to agree on every change. There the documents are written again, each with the version it had,
//! which takes longer. In return the cluster may have another number of nodes, copies or parts.

use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use regex::Regex;
use serde_json::{json, Map, Value};

use super::jobs::Job;
use super::make::{flag, list, no_features, only, Stage};
use super::repo::{IndexData, Manifest, Repo};
use super::{is_meant, missing, repository, unknown, STATE};
use crate::api::App;
use crate::error::EsError;
use crate::ingest::{write, Batch};
use crate::mapping::Mapping;
use crate::security::Who;
use crate::storage::dated::PROVIDED;
use crate::storage::restore::{assemble, Files, DIRECT};
use crate::storage::words::{self, SETS};
use crate::storage::{flat_settings, new_id, Op};

/// How many bytes of documents are written at once in a cluster.
const BATCH: usize = 4 << 20;
/// How often that is tried again when the cluster is busy or looks for a leader.
const TRIES: u32 = 30;

/// What to restore, and how.
pub struct Ask {
    indices: String,
    ignore_unavailable: bool,
    rename: Option<(Regex, String)>,
    aliases: bool,
    state: bool,
    partial: bool,
    settings: Map<String, Value>,
    without: Vec<String>,
}

impl Ask {
    pub fn parse(b: &Value) -> Result<Ask, EsError> {
        let known = [
            "indices",
            "ignore_unavailable",
            "rename_pattern",
            "rename_replacement",
            "include_aliases",
            "include_global_state",
            "partial",
            "index_settings",
            "ignore_index_settings",
            "feature_states",
        ];
        only(b, "restore", &known)?;
        no_features(b)?;
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let rename = match (&b["rename_pattern"], &b["rename_replacement"]) {
            (Value::Null, Value::Null) => None,
            (Value::String(p), Value::String(r)) => {
                let re = Regex::new(p).map_err(|e| bad(format!("[rename_pattern] {e}")))?;
                // `$1x` is group 1 in Java, and a group with the name `1x` here.
                let digits = Regex::new(r"\$(\d)").unwrap();
                Some((re, digits.replace_all(r, "$${$1}").into_owned()))
            }
            _ => return Err(bad("[rename_pattern] and [rename_replacement] belong together".into())),
        };
        let settings = flat_settings(&b["index_settings"]).as_object().cloned().unwrap_or_default();
        Ok(Ask {
            indices: list(&b["indices"])?,
            ignore_unavailable: flag(b, "ignore_unavailable", false)?,
            rename,
            aliases: flag(b, "include_aliases", true)?,
            state: flag(b, "include_global_state", false)?,
            partial: flag(b, "partial", false)?,
            settings: settings
                .into_iter()
                .filter(|(k, _)| !k.is_empty() && !k.starts_with("pudu.") && k != PROVIDED)
                .collect(),
            without: list(&b["ignore_index_settings"])?
                .split(',')
                .map(|s| s.trim().replace("index.", ""))
                .collect(),
        })
    }

    fn renamed(&self, name: &str) -> String {
        match &self.rename {
            Some((re, to)) => re.replace_all(name, to.as_str()).into_owned(),
            None => name.to_string(),
        }
    }
}

fn names(d: &Value) -> impl Iterator<Item = &str> {
    d["indices"].as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// What will be there: indices with their new names, and the request that creates them.
fn plan<'a>(m: &'a Manifest, ask: &Ask, clustered: bool) -> Result<(Vec<(String, &'a IndexData)>, Value)> {
    let expr = if ask.indices.is_empty() { "*" } else { &ask.indices };
    let is = |n: &str| m.streams.contains_key(n) || m.indices.iter().any(|i| i.name == n);
    if let Some(n) = unknown(expr, is).filter(|_| !ask.ignore_unavailable) {
        return Err(EsError::index_not_found(n).into());
    }
    let streams: Vec<(&String, &Value)> = m.streams.iter().filter(|(n, _)| is_meant(expr, n)).collect();
    let mut chosen = Vec::new();
    for i in &m.indices {
        let of = streams.iter().find(|(_, d)| names(d).any(|n| n == i.name));
        let name = match of {
            Some((s, _)) => match i.name.strip_prefix(&format!(".ds-{s}-")) {
                Some(rest) => format!(".ds-{}-{rest}", ask.renamed(s)),
                None => ask.renamed(&i.name),
            },
            None if is_meant(expr, &i.name) => ask.renamed(&i.name),
            None => continue,
        };
        if chosen.iter().any(|(n, _)| *n == name) {
            let m = format!("two indices would get the name [{name}], see [rename_pattern]");
            return Err(EsError::new(500, "snapshot_restore_exception", m).into());
        }
        if i.parts.iter().any(Option::is_none) && !ask.partial {
            let m =
                format!("index [{}] is not complete in this snapshot, use [partial] to get the rest", i.name);
            return Err(EsError::new(500, "snapshot_restore_exception", m).into());
        }
        // The nodes of a cluster write the documents again, and what they do not find in them
        // would be gone.
        if clustered && !Mapping::keeps_all(&i.mappings) {
            let m = format!("index [{}] does not keep the whole [_source] of its documents: it can only be restored to a single node", i.name);
            return Err(EsError::new(500, "snapshot_restore_exception", m).into());
        }
        chosen.push((name, i));
    }
    let mut aliases: Map<String, Value> = Map::new();
    for (name, i) in chosen.iter().filter(|_| ask.aliases) {
        for (a, o) in &i.aliases {
            let l = aliases.entry(a.clone()).or_insert(json!({}));
            l[name.as_str()] = o.clone();
        }
    }
    let new_streams = streams.iter().map(|(n, d)| {
        let mut d = (*d).clone();
        let l = names(&d).filter_map(|n| Some(chosen.iter().find(|(_, i)| i.name == n)?.0.clone()));
        d["indices"] = json!(l.collect::<Vec<_>>());
        (ask.renamed(n), d)
    });
    let new_streams: Map<String, Value> = new_streams.collect();
    let indices = chosen.iter().map(|(name, i)| {
        let mut s = i.settings.as_object().cloned().unwrap_or_default();
        // How its files are to be read is no matter of choice.
        let own = |k: &str| k.starts_with("pudu.");
        s.retain(|k, _| own(k) || !ask.without.iter().any(|w| !w.is_empty() && crate::storage::glob(w, k)));
        s.extend(ask.settings.clone());
        if *name != i.name {
            // The next one after a rollover would be called like the old ones.
            s.shift_remove(PROVIDED);
        }
        json!({"name": name, "created": i.created, "settings": s, "mappings": i.mappings, "parts": i.parts.len()})
    });
    let mut what =
        json!({"indices": indices.collect::<Vec<_>>(), "aliases": aliases, "streams": new_streams});
    if !ask.aliases {
        // Then those of a closed index in its place stay.
        what["keep_aliases"] = json!(true);
    }
    Ok((chosen, what))
}

pub fn restore(app: &App, job: &Job, ask: &Ask) -> Result<Value> {
    let repo = repository(app, &job.repository)?;
    repo.check()?;
    let all = repo.summaries(&app.jobs.cache)?;
    let about = all.iter().find(|s| s["snapshot"] == *job.snapshot);
    let about = about.ok_or_else(|| missing(&job.repository, &job.snapshot))?;
    let m = repo.manifest(about["uuid"].as_str().unwrap_or_default())?;
    if ask.state && m.state.is_none() {
        let e = "there is no global state in this snapshot";
        return Err(EsError::new(500, "snapshot_restore_exception", e).into());
    }
    let (chosen, what) = plan(&m, ask, app.engine.cfg.cluster.is_some())?;
    let parts = chosen.iter().flat_map(|(_, i)| i.parts.iter().flatten());
    job.moved.total.store(parts.flat_map(|p| &p.files).map(|f| f.size).sum(), Ordering::Relaxed);
    let id = new_id();
    let step = |m: &str, v: &Value| app.call(m, &format!("/_pudu/snapshots/_restore/{id}"), v);
    let uuids = step("PUT", &what)?;
    job.ready();
    let fill = || -> Result<()> {
        for (name, i) in &chosen {
            let uuid = uuids[name.as_str()].as_str().context("an index was not made")?;
            fill(app, job, &repo, &id, uuid, i).with_context(|| format!("index {name}"))?;
        }
        job.go_on(app)?;
        let state = m.state.as_ref().filter(|_| ask.state);
        step("POST", &json!({ "state": state })).map(|_| ())
    };
    if let Err(e) = fill() {
        // If this fails too, somebody will find out about it later, see `App::tidy`.
        if let Err(e) = step("DELETE", &Value::Null) {
            eprintln!("error: cannot delete what was restored of {}: {e:#}", job.snapshot);
        }
        return Err(match e.downcast_ref::<EsError>() {
            Some(x) => EsError::new(x.status, x.kind, format!("{e:#}")).into(),
            None => e,
        });
    }
    let n: usize = chosen.iter().map(|(_, i)| i.parts.len()).sum();
    let lost = chosen.iter().flat_map(|(_, i)| &i.parts).filter(|p| p.is_none()).count();
    Ok(json!({"snapshot": {
        "snapshot": job.snapshot, "indices": chosen.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "shards": {"total": n, "failed": lost, "successful": n - lost},
    }}))
}

/// Gives an index that was just made what it had.
fn fill(app: &App, job: &Job, repo: &Repo, id: &str, uuid: &str, i: &IndexData) -> Result<()> {
    let go_on = || job.go_on(app);
    let e = &app.engine;
    let parts: Vec<_> = i.parts.iter().flatten().filter(|p| p.meta.is_object()).collect();
    let get = |l: &[&super::repo::Part], dir: &Path| -> Result<()> {
        let dir = dir.join("index");
        for p in l {
            repo.fetch(p, &dir, &job.moved, &go_on)?;
        }
        let files = |p: &&super::repo::Part| Files {
            meta: p.meta.clone(),
            names: p.files.iter().map(|f| f.name.clone()).collect(),
        };
        assemble(&dir, &l.iter().map(files).collect::<Vec<_>>())
    };
    if parts.is_empty() {
        return Ok(());
    }
    if e.cfg.cluster.is_none() {
        let stage = Stage::new(e, &format!("{id}-{uuid}"))?;
        get(&parts, &stage.0)?;
        return e.fill(uuid, &stage.0);
    }
    for (n, p) in parts.iter().enumerate() {
        let stage = Stage::new(e, &format!("{id}-{uuid}-{n}"))?;
        get(&[p], &stage.0)?;
        let from = e.open_files(&stage.0, &json!({"mappings": i.mappings, "settings": i.settings}))?;
        from.read_all(BATCH, |ops| {
            go_on()?;
            put(app, job, uuid, ops)
        })?;
    }
    Ok(())
}

/// Writes documents to an index that is being restored.
fn put(app: &App, job: &Job, uuid: &str, ops: Vec<Op>) -> Result<()> {
    let again = |ops: &[Op]| -> Vec<Op> {
        let one = |o: &Op| match o {
            Op::Index { id, source, create, check, routing } => Op::Index {
                id: id.clone(),
                source: source.clone(),
                create: *create,
                check: *check,
                routing: routing.clone(),
            },
            _ => unreachable!("only documents are restored"),
        };
        ops.iter().map(one).collect()
    };
    let index = format!("{DIRECT}{uuid}");
    let mut left = ops;
    for n in 0.. {
        let b = Batch {
            index: index.clone(),
            pipeline: Some("_none".into()),
            ops: again(&left),
            seen: true,
            alias: false,
        };
        let r = write(&app.engine, &Who::system(), b, false);
        // With their versions, it does no harm to write documents twice.
        let error = match r {
            Err(e) => EsError::of(&e),
            Ok((_, l)) => {
                let failed: Vec<bool> = l.iter().map(Result::is_err).collect();
                let Some(e) = l.into_iter().find_map(Result::err) else { return Ok(()) };
                let mut f = failed.into_iter();
                left.retain(|_| f.next().unwrap_or(true));
                e
            }
        };
        if n >= TRIES || !matches!(error.status, 429 | 503) {
            return Err(error.into());
        }
        job.go_on(app)?;
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!("not reached")
}

/// Puts the state of a snapshot in the place of what has the same names.
pub fn accept_state(app: &App, state: &Value) -> Result<()> {
    for s in STATE {
        if s == crate::enrich::POLICIES && !crate::enrich::is_known() {
            continue;
        }
        if s == SETS && words::is_known().is_err() {
            continue;
        }
        for (name, v) in state[s].as_object().into_iter().flatten() {
            app.engine.state_put(s, name, Some(v.clone()))?;
        }
    }
    crate::ingest::forget(&app.engine);
    // Other indices that are here may need the same sets.
    app.engine.renew_all()
}

impl App {
    /// Deletes what nobody finished to restore, because a server stopped.
    pub fn tidy_restores(&self) {
        let leads = self.engine.cluster().is_none_or(|c| c.is_sure());
        if !leads || self.jobs.running().is_some() {
            return;
        }
        for id in self.engine.restores() {
            // It may have begun just now.
            if self.jobs.running().is_some() {
                return;
            }
            eprintln!("snapshots: a restore was broken off, deleting what there is of it");
            if let Err(e) = self.call("DELETE", &format!("/_pudu/snapshots/_restore/{id}"), &Value::Null) {
                eprintln!("error: {e:#}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index(name: &str, parts: Vec<Option<super::super::repo::Part>>) -> IndexData {
        IndexData {
            name: name.into(),
            uuid: name.into(),
            created: 5,
            settings: json!({"number_of_shards": "1", "refresh_interval": "1s", "lifecycle.name": "p"}),
            mappings: json!({}),
            aliases: [("all".to_string(), json!({}))].into_iter().collect(),
            parts,
        }
    }

    #[test]
    fn what_is_restored() {
        let some = || vec![Some(Default::default())];
        let mut m = Manifest::new();
        m.indices =
            vec![index("a-1", some()), index(".ds-logs-2026-000001", some()), index("half", vec![None])];
        m.streams.insert("logs".into(), json!({"indices": [".ds-logs-2026-000001"], "generation": 1}));
        let go = |b: Value| plan(&m, &Ask::parse(&b).unwrap(), false);
        assert!(go(json!({})).is_err_and(|e| e.to_string().contains("not complete")));
        assert!(go(json!({"indices": "a-1,b"})).is_err_and(|e| e.to_string().contains("no such index [b]")));
        let (l, what) = go(json!({"indices": ["*", "-half"], "rename_pattern": "(.)(.*)", "rename_replacement": "new_$1x$2",
            "index_settings": {"index": {"number_of_replicas": 0}}, "ignore_index_settings": "index.lifecycle.*"}))
        .unwrap();
        assert_eq!(
            l.iter().map(|l| l.0.as_str()).collect::<Vec<_>>(),
            ["new_ax-1", ".ds-new_lxogs-2026-000001"]
        );
        assert_eq!(what["streams"]["new_lxogs"]["indices"], json!([".ds-new_lxogs-2026-000001"]));
        let s = json!({"number_of_shards": "1", "refresh_interval": "1s", "number_of_replicas": 0});
        assert_eq!(what["indices"][0]["settings"], s);
        assert_eq!(what["aliases"]["all"], json!({"new_ax-1": {}, ".ds-new_lxogs-2026-000001": {}}));
        let (_, what) = go(json!({"indices": "a*", "include_aliases": false})).unwrap();
        assert_eq!((&what["aliases"], &what["streams"]), (&json!({}), &json!({})));
        let twice = json!({"indices": "a-1,logs", "rename_pattern": ".*", "rename_replacement": "x"});
        assert!(go(twice).is_ok(), "a stream and an index have names of their own");
        assert!(Ask::parse(&json!({"rename_pattern": "a"})).is_err());
        assert!(Ask::parse(&json!({"indexes": "a"})).is_err());
    }
}
