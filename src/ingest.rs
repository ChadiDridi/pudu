//! Writes that may go through an ingest pipeline first.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde_json::{Map, Value};

use crate::cluster::wire::{Answer, Change, Docs, Written};
use crate::error::EsError;
use crate::filters::{ingested, Ingest, IngestCache};
use crate::storage::{flat_settings, setting, Done, Engine, Idx, Op, Outcome};
use crate::wal::Stamp;

fn cache() -> &'static IngestCache {
    static C: OnceLock<IngestCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

pub fn pipeline(engine: &Engine, name: &str) -> Result<Arc<Ingest>> {
    let Some(def) = engine.state_get("ingest_pipeline", name) else {
        let m = format!("pipeline with id [{name}] does not exist");
        return Err(EsError::bad("illegal_argument_exception", m).into());
    };
    let mut c = cache().lock();
    if let Some((d, p)) = c.get(name) {
        if *d == def {
            return Ok(p.clone());
        }
    }
    let p = Arc::new(Ingest::new(&def, &engine.env())?);
    c.insert(name.to_string(), (def, p.clone()));
    Ok(p)
}

/// Forgets compiled pipelines, whose stored scripts may have changed.
pub fn forget() {
    cache().lock().clear();
}

/// Writes to an index by name, which is created if needed.
pub struct Batch {
    pub index: String,
    /// Instead of the default pipeline of the index. `_none` turns it off.
    pub pipeline: Option<String>,
    pub ops: Vec<Op>,
}

/// Runs the pipelines and writes what they leave. The results are in the order of the batches.
pub fn write_all(engine: &Engine, batches: Vec<Batch>, refresh: bool) -> Result<Vec<Written>> {
    // The pipelines may have been changed through another node.
    if engine.cluster().is_some_and(|c| !c.is_fit_to_write()) {
        let m = "this node does not have all data yet";
        return Err(EsError::new(503, "unavailable_shards_exception", m).into());
    }
    let mut docs = Vec::with_capacity(batches.len());
    let mut open: Vec<Result<Option<Piped>, EsError>> = Vec::with_capacity(batches.len());
    for b in batches {
        let p = match pipeline_for(engine, &b) {
            Ok(p) => p,
            Err(e) => {
                open.push(Err(EsError::of(&e)));
                continue;
            }
        };
        let (ops, piped) = match p {
            None => (b.ops, None),
            Some(p) => {
                let (ops, piped) = run(&p, &b.index, b.ops);
                (ops, Some(piped))
            }
        };
        docs.push(Docs { index: b.index, refresh, ops });
        open.push(Ok(piped));
    }
    // What pipelines sent elsewhere comes after what stays.
    for p in open.iter_mut().flatten().flatten() {
        for (to, at, ops) in &mut p.away {
            p.places.push((docs.len(), std::mem::take(at)));
            docs.push(Docs { index: std::mem::take(to), refresh, ops: std::mem::take(ops) });
        }
    }
    let mut done: Vec<Option<Written>> = store(engine, docs)?.into_iter().map(Some).collect();
    let mut next = 0;
    let mut out = Vec::with_capacity(open.len());
    for o in open {
        let piped = match o {
            Err(e) => {
                out.push(Err(e));
                continue;
            }
            Ok(p) => p,
        };
        let mine = done[next].take().unwrap();
        next += 1;
        let Some(p) = piped else {
            out.push(mine);
            continue;
        };
        let mut fill = p.out;
        for (d, at) in p.places {
            match done[d].take().unwrap() {
                Ok((_, l)) => at.into_iter().zip(l).for_each(|(i, r)| fill[i] = Some(r)),
                Err(e) => at.into_iter().for_each(|i| fill[i] = Some(Err(e.clone()))),
            }
        }
        out.push(mine.map(|(index, l)| {
            let mut l = l.into_iter();
            (index, fill.into_iter().map(|o| o.unwrap_or_else(|| l.next().unwrap())).collect())
        }));
    }
    Ok(out)
}

/// The same for one batch.
pub fn write(
    engine: &Engine,
    index: &str,
    pipeline: Option<&str>,
    ops: Vec<Op>,
    refresh: bool,
) -> Result<(String, Vec<Result<Done, EsError>>)> {
    let b = Batch { index: index.into(), pipeline: pipeline.map(Into::into), ops };
    Ok(write_all(engine, vec![b], refresh)?.pop().unwrap()?)
}

fn pipeline_for(engine: &Engine, b: &Batch) -> Result<Option<Arc<Ingest>>> {
    let name = match &b.pipeline {
        Some(p) => Some(p.clone()),
        None => default_pipeline(engine, &b.index)?,
    };
    name.filter(|n| n != "_none" && !n.is_empty()).map(|n| pipeline(engine, &n)).transpose()
}

/// The pipeline in the settings of an index, or in those it is going to get.
fn default_pipeline(engine: &Engine, index: &str) -> Result<Option<String>> {
    let of = |s: &Value| setting(s, "default_pipeline").and_then(Value::as_str).map(str::to_string);
    if let Some(i) = engine.existing_target(index)? {
        return Ok(of(&i.settings.read()));
    }
    let l = engine.matching_templates(index);
    Ok(l.iter().rev().find_map(|t| of(&flat_settings(t.get("settings")?))))
}

/// What became of the writes of a batch in a pipeline.
struct Piped {
    /// `None` for those that are still to be written.
    out: Vec<Option<Result<Done, EsError>>>,
    /// Documents for another index, and where they were in the batch.
    away: Vec<(String, Vec<usize>, Vec<Op>)>,
    /// The same after they were handed over: which part of the request they are.
    places: Vec<(usize, Vec<usize>)>,
}

fn run(p: &Ingest, index: &str, ops: Vec<Op>) -> (Vec<Op>, Piped) {
    let mut out = Vec::with_capacity(ops.len());
    let mut run = Vec::new();
    let mut away: BTreeMap<String, (Vec<usize>, Vec<Op>)> = BTreeMap::new();
    for op in ops {
        let Op::Index { id, source, create, check } = op else {
            out.push(None);
            run.push(op);
            continue;
        };
        let doc: Result<Map<String, Value>, _> = serde_json::from_str(&source);
        let r = doc.map_err(|e| e.to_string()).and_then(|d| p.run(ingested(d, index, id.as_deref())));
        out.push(match r {
            Ok(Some(e)) => {
                let id = e.meta.get("_id").and_then(Value::as_str).map(str::to_string);
                let to = e.meta.get("_index").and_then(Value::as_str).unwrap_or(index).to_string();
                let op = Op::Index { id, source: Value::Object(e.data).to_string(), create, check };
                if to == index {
                    run.push(op);
                } else {
                    let a = away.entry(to).or_default();
                    a.0.push(out.len());
                    a.1.push(op);
                }
                None
            }
            Ok(None) => {
                Some(Ok(Done { id: id.unwrap_or_default(), outcome: Outcome::Noop, stamp: Stamp::default() }))
            }
            Err(m) => Some(Err(EsError::bad("illegal_argument_exception", m))),
        });
    }
    let away = away.into_iter().map(|(to, (at, ops))| (to, at, ops)).collect();
    (run, Piped { out, away, places: vec![] })
}

/// Writes documents as they are, in a cluster on all nodes.
fn store(engine: &Engine, docs: Vec<Docs>) -> Result<Vec<Written>> {
    match engine.cluster() {
        Some(c) => match c.shards().filter(|s| s.is_on() || engine.plan().is_some()) {
            Some(s) => s.store(&c, docs),
            None => match c.submit(Change::Docs(docs))? {
                Answer::Docs(l) => Ok(l),
                _ => anyhow::bail!("a bug made this write fail, see the log of the leader"),
            },
        },
        None => Ok(apply(engine, docs)),
    }
}

/// All writes to one index.
struct Target {
    idx: Arc<Idx>,
    /// How many documents came before, for generated ids.
    place: u64,
    refresh: bool,
    ops: Vec<Op>,
    /// Which part of the request they came from, and how many each has.
    parts: Vec<(usize, usize)>,
}

/// Writes documents to the indices of this server. Each index gets all of its writes at once.
pub fn apply(engine: &Engine, docs: Vec<Docs>) -> Vec<Written> {
    let fail = |e: anyhow::Error| {
        crate::entry::check(&e);
        EsError::of(&e)
    };
    let mut out: Vec<Written> = Vec::with_capacity(docs.len());
    let mut targets: Vec<Target> = Vec::new();
    let mut place = 0;
    for (n, mut d) in docs.into_iter().enumerate() {
        let (part, begins) = ((n, d.ops.len()), place);
        place += d.ops.len() as u64;
        let idx = match engine.write_target(&d.index) {
            Ok(i) => i,
            Err(e) => {
                out.push(Err(fail(e)));
                continue;
            }
        };
        out.push(Ok((idx.name.clone(), vec![])));
        match targets.iter_mut().find(|t| Arc::ptr_eq(&t.idx, &idx)) {
            Some(t) => {
                t.refresh |= d.refresh;
                t.ops.append(&mut d.ops);
                t.parts.push(part);
            }
            None => {
                targets.push(Target { idx, place: begins, refresh: d.refresh, ops: d.ops, parts: vec![part] })
            }
        }
    }
    for Target { idx, place, refresh, ops, parts } in targets {
        crate::entry::go_to(place);
        let r = if ops.is_empty() { Ok(vec![]) } else { idx.apply(ops) };
        match r {
            Ok(l) => {
                let mut l = l.into_iter();
                for (n, count) in parts {
                    if let Ok(o) = &mut out[n] {
                        o.1 = l.by_ref().take(count).map(|r| r.map_err(fail)).collect();
                    }
                }
            }
            Err(e) => {
                let e = fail(e);
                parts.into_iter().for_each(|(n, _)| out[n] = Err(e.clone()));
            }
        }
        if refresh {
            if let Err(e) = idx.refresh() {
                fail(e);
            }
        }
    }
    out
}
