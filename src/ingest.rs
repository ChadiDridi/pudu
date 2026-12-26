//! Writes that may go through an ingest pipeline first.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde_json::{Map, Value};

use crate::cluster::wire::{Answer, Change, Docs, Written};
use crate::error::EsError;
use crate::filters::{ingested, Ingest, IngestCache};
use crate::security::rights::{index as rights, Set};
use crate::security::{forbidden, need_of, Who};
use crate::storage::{date_name, flat_settings, setting, Done, Engine, Idx, Op, Outcome};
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
    /// The documents were found with what the writer may see and change, so that only what pipelines
    /// make of them is still to be looked at.
    pub seen: bool,
}

/// Why somebody may not do some of the writes to an index: one place for each of them.
fn refusals(engine: &Engine, who: &Who, index: &str, ops: &[Op]) -> Vec<Option<EsError>> {
    let name = match date_name(index) {
        Ok(n) => n,
        // It is told why when it is written to.
        Err(_) => return vec![None; ops.len()],
    };
    let stream = engine.stream_of(&name);
    let on = |need: Set| {
        let way = who.on(&name, need).or_else(|| who.on(stream.as_deref()?, need));
        way.map(|s| s.is_some())
    };
    // Whether something is in the way of all of them.
    let is_new = matches!(engine.find_target(&name), Ok(None));
    let closed = is_new && on(rights::AUTO | rights::CREATE_INDEX).is_none();
    let one = |op: &Op| {
        let fine = !closed && on(need_of(op)).is_some();
        if !fine {
            return Some(forbidden(&name));
        }
        // It would become a part of the new document, and scripts can tell what is in the old one.
        let blind = matches!(op, Op::Update { .. })
            && (on(rights::UPDATE) == Some(true) || on(rights::READ) == Some(true));
        blind.then(|| {
            let m = format!("documents of [{name}] cannot be updated by those who only see some of them");
            EsError::new(403, "security_exception", m)
        })
    };
    ops.iter().map(one).collect()
}

/// Whether somebody may change documents but not read them. Mistakes in scripts and values would tell them
/// what is in there.
fn is_blind(engine: &Engine, who: &Who, index: &str) -> bool {
    let Ok(name) = date_name(index) else { return true };
    let stream = engine.stream_of(&name);
    who.on(&name, rights::READ).or_else(|| who.on(stream.as_deref()?, rights::READ)).is_none()
}

/// Refuses at once to do what would be refused for each document.
pub fn authorize(engine: &Engine, who: &Who, index: &str, op: &Op) -> Result<(), EsError> {
    match refusals(engine, who, index, std::slice::from_ref(op)).pop().flatten() {
        Some(e) if !who.is_all() => Err(e),
        _ => Ok(()),
    }
}

/// Runs the pipelines and writes what they leave, as far as it is allowed. The results are in the
/// order of the batches.
pub fn write_all(engine: &Engine, who: &Who, batches: Vec<Batch>, refresh: bool) -> Result<Vec<Written>> {
    if who.is_all() {
        return write_batches(engine, who, batches, refresh);
    }
    let mut refused = Vec::with_capacity(batches.len());
    let mut fine = Vec::with_capacity(batches.len());
    for mut b in batches {
        let l = if b.seen { vec![None; b.ops.len()] } else { refusals(engine, who, &b.index, &b.ops) };
        let blind = !b.seen && is_blind(engine, who, &b.index);
        let quiet: Vec<bool> = b.ops.iter().map(|o| blind && matches!(o, Op::Update { .. })).collect();
        let mut no = l.iter().map(Option::is_some);
        b.ops.retain(|_| !no.next().unwrap_or(true));
        // An index must not come into being because of nothing.
        let some = !b.ops.is_empty() || l.is_empty();
        refused.push((b.index.clone(), l, quiet, some));
        if some {
            fine.push(b);
        }
    }
    let mut done = write_batches(engine, who, fine, refresh)?.into_iter();
    let merge = |(index, l, quiet, some): (String, Vec<Option<EsError>>, Vec<bool>, bool)| {
        let (name, r) =
            if some { done.next().unwrap_or_else(|| Ok((index, vec![])))? } else { (index, vec![]) };
        let mut r = r.into_iter();
        let mut next = || r.next().unwrap_or_else(|| Err(EsError::new(500, "exception", "no result")));
        let hush = |r: Result<Done, EsError>| {
            r.map_err(|mut e| {
                if e.status == 400 {
                    e.reason = "the update failed, only those who may read this index are told why".into();
                }
                e
            })
        };
        let all = l.into_iter().map(|e| e.map_or_else(&mut next, Err)).zip(quiet);
        Ok((name, all.map(|(r, q)| if q { hush(r) } else { r }).collect()))
    };
    Ok(refused.into_iter().map(merge).collect())
}

fn write_batches(engine: &Engine, who: &Who, batches: Vec<Batch>, refresh: bool) -> Result<Vec<Written>> {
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
                let (ops, mut piped) = run(&p, &b.index, b.ops);
                if !who.is_all() {
                    piped.keep_allowed(engine, who);
                }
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
                Ok((name, l)) => {
                    let name: Arc<str> = name.into();
                    let there = |d| Done { place: Some(name.clone()), ..d };
                    at.into_iter().zip(l).for_each(|(i, r)| fill[i] = Some(r.map(there)));
                }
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
    who: &Who,
    batch: Batch,
    refresh: bool,
) -> Result<(String, Vec<Result<Done, EsError>>)> {
    Ok(write_all(engine, who, vec![batch], refresh)?.pop().unwrap()?)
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

impl Piped {
    /// Pipelines can send documents where their writer may not send them.
    fn keep_allowed(&mut self, engine: &Engine, who: &Who) {
        for (to, at, ops) in &mut self.away {
            let l = refusals(engine, who, to, ops);
            let mut no = l.iter().map(Option::is_some);
            ops.retain(|_| !no.next().unwrap_or(true));
            for (i, e) in at.iter().zip(&l) {
                if let Some(e) = e {
                    self.out[*i] = Some(Err(e.clone()));
                }
            }
            let mut no = l.iter().map(Option::is_some);
            at.retain(|_| !no.next().unwrap_or(true));
        }
        self.away.retain(|a| !a.2.is_empty());
    }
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
            Ok(None) => Some(Ok(Done {
                id: id.unwrap_or_default(),
                outcome: Outcome::Noop,
                stamp: Stamp::default(),
                place: None,
            })),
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
