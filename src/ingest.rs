//! Writes that may go through an ingest pipeline first.

pub mod doc;
pub mod fail;
mod fields;
pub mod make;
mod old;
mod opts;
mod parts;
mod places;
mod prints;
pub mod run;
pub mod simulate;
mod texts;
mod times;
mod web;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value};

use crate::cluster::wire::{Answer, Change, Docs, Written};
use crate::error::EsError;
use crate::security::rights::{index as rights, Set};
use crate::security::{forbidden, need_of, Who};
use crate::storage::{
    self, date_name, flat_settings, merged, setting, Check, Done, Engine, Idx, Merged, Op, Outcome,
};
use crate::wal::Stamp;
use doc::Doc;
use fail::Fail;
use make::Maker;
use run::{Flow, Pipeline, Run};

/// Compiled pipelines, by name and definition.
pub type Known = parking_lot::Mutex<HashMap<String, (Value, Arc<Pipeline>)>>;

/// The values of a list, or the only one.
fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(l) => l,
        v => vec![v],
    }
}

/// A stored pipeline, if there is one.
fn stored(engine: &Engine, name: &str) -> Result<Option<Arc<Pipeline>>, Fail> {
    let Some(def) = engine.state_get("ingest_pipeline", name) else { return Ok(None) };
    if let Some((d, p)) = engine.pipelines.lock().get(name) {
        if *d == def {
            return Ok(Some(p.clone()));
        }
    }
    let p = Arc::new(Maker { env: &engine.env(), strict: false }.pipeline(name, &def)?);
    engine.pipelines.lock().insert(name.to_string(), (def, p.clone()));
    Ok(Some(p))
}

pub fn pipeline(engine: &Engine, name: &str) -> Result<Arc<Pipeline>, Fail> {
    stored(engine, name)?.ok_or_else(|| Fail::arg(format!("pipeline with id [{name}] does not exist")))
}

/// Says what is wrong with a pipeline that somebody wants to store.
pub fn check(engine: &Engine, name: &str, def: &Value) -> Result<()> {
    let env = engine.env();
    // Older nodes decide in their way, and all nodes have to decide the same.
    if crate::entry::level() < 5 {
        return old::check(def, &env).map_err(|m| EsError::bad("parse_exception", m).into());
    }
    Maker { env: &env, strict: true }.pipeline(name, def)?;
    Ok(())
}

/// Forgets compiled pipelines, whose stored scripts may have changed.
pub fn forget(engine: &Engine) {
    engine.pipelines.lock().clear();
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
    /// Only to be written if the name stands for other indices (`require_alias`).
    pub alias: bool,
}

impl Batch {
    pub fn new(index: &str, pipeline: Option<String>, ops: Vec<Op>) -> Batch {
        Batch { index: index.into(), pipeline, ops, seen: false, alias: false }
    }
}

/// Fails for a name that is no alias.
fn check_alias(engine: &Engine, name: &str) -> Result<(), EsError> {
    let name = date_name(name).map_err(|e| EsError::of(&e))?;
    if engine.aliases().contains_key(&*name) {
        return Ok(());
    }
    let mut e = EsError::index_not_found(&name);
    e.reason += &format!(" and [require_alias] request flag is [true] and [{name}] is not an alias");
    Err(e)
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
        way.map(|s| !s.is_all())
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
        blind.then(|| unseen(&name))
    };
    ops.iter().map(one).collect()
}

/// Refuses to change documents for those who do not see everything in there.
pub fn unseen(index: &str) -> EsError {
    let m = format!("documents of [{index}] cannot be updated by those who only see a part of them");
    EsError::new(403, "security_exception", m)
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
        let hush = |r: Result<Done, EsError>| r.map_err(hushed);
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
    let mut docs: Vec<Docs> = Vec::with_capacity(batches.len());
    // Whether the documents are there already, and may have come before an index knew of routings.
    let mut seen = Vec::with_capacity(batches.len());
    let mut open: Vec<Result<Option<Piped>, EsError>> = Vec::with_capacity(batches.len());
    for b in batches {
        let (alias, given) = (b.alias, b.index.clone());
        let p = match Pipes::of(engine, &b.index, b.pipeline.as_deref()) {
            Ok(p) => p,
            Err(e) => {
                open.push(Err(EsError::of(&e)));
                continue;
            }
        };
        let (ops, piped) = match p {
            Pipes { first: None, last: None } => (b.ops, None),
            p => {
                let (ops, mut piped) = run(engine, &p, &b.index, b.ops);
                if alias {
                    piped.keep(|to, ops| vec![check_alias(engine, to).err(); ops.len()]);
                }
                if !who.is_all() {
                    piped.keep(|to, ops| refusals(engine, who, to, ops));
                }
                (ops, Some(piped))
            }
        };
        if let Err(e) = if alias && !ops.is_empty() { check_alias(engine, &given) } else { Ok(()) } {
            open.push(Err(e));
            continue;
        }
        docs.push(Docs { index: b.index, refresh, ops });
        seen.push(b.seen);
        open.push(Ok(piped));
    }
    // What pipelines sent elsewhere comes after what stays.
    for p in open.iter_mut().flatten().flatten() {
        for (to, at, ops) in &mut p.away {
            p.places.push((docs.len(), std::mem::take(at)));
            docs.push(Docs { index: std::mem::take(to), refresh, ops: std::mem::take(ops) });
        }
    }
    seen.resize(docs.len(), false);
    let lost: Vec<_> = docs.iter_mut().zip(seen).map(|(d, seen)| routed(engine, d, seen)).collect();
    let mut done: Vec<Option<Written>> = store(engine, docs)?.into_iter().map(Some).collect();
    for (w, l) in done.iter_mut().zip(lost) {
        if let Some(Ok((_, w))) = w {
            l.into_iter().for_each(|(at, e)| w.insert(at, Err(e)));
        }
    }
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

/// The routing that is needed where there is none.
pub fn no_routing(index: &str, id: Option<&str>) -> EsError {
    let m = format!("routing is required for [{index}]/[{}]", id.unwrap_or("null"));
    EsError::bad("routing_missing_exception", m)
}

/// Gives documents the routing that belongs to the name they are written under. Those that cannot have it, or have none
/// where one is needed, are taken out. Returns where they were, and what is wrong.
fn routed(engine: &Engine, d: &mut Docs, seen: bool) -> Vec<(usize, EsError)> {
    // What else is wrong with the name is found when it is written to.
    let Ok(Some(idx)) = engine.find_target(&d.index) else { return vec![] };
    let needed = !seen && idx.mapping.read().needs_routing();
    let mut lost = Vec::new();
    let mut own = None;
    let (mut at, name) = (0, std::mem::take(&mut d.index));
    d.ops.retain_mut(|op| {
        at += 1;
        // Nearly all have none, and then they get the same.
        let r = match op.routing() {
            None => own.get_or_insert_with(|| engine.routing_for(&name, &idx, None)).clone(),
            r => engine.routing_for(&name, &idx, r),
        };
        let r = match r {
            Ok(None) if needed => Err(no_routing(&idx.name, op.id())),
            r => r,
        };
        match r {
            Ok(r) => op.set_routing(r),
            Err(e) => {
                lost.push((at - 1, e));
                return false;
            }
        }
        true
    });
    d.index = name;
    lost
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

type Named = Option<(String, Arc<Pipeline>)>;

/// What documents for an index go through.
#[derive(Clone)]
struct Pipes {
    first: Named,
    /// Runs in any case, and after everything else.
    last: Named,
}

impl Pipes {
    fn of(engine: &Engine, index: &str, asked: Option<&str>) -> Result<Pipes> {
        let (first, last) = usual(engine, index)?;
        let find = |n: Option<String>| {
            let n = n.filter(|n| n != "_none" && !n.is_empty());
            n.map(|n| Ok::<_, anyhow::Error>((n.clone(), pipeline(engine, &n)?))).transpose()
        };
        Ok(Pipes { first: find(asked.map(String::from).or(first))?, last: find(last)? })
    }
}

/// The first and the last pipeline in the settings of an index, or in those it is going to get.
fn usual(engine: &Engine, index: &str) -> Result<(Option<String>, Option<String>)> {
    let of = |s: &Value, k: &str| setting(s, k).and_then(Value::as_str).map(str::to_string);
    const NAMES: [&str; 2] = ["default_pipeline", "final_pipeline"];
    let [first, last] = match engine.existing_target(index)? {
        Some(i) => NAMES.map(|k| of(&i.settings.read(), k)),
        None => {
            let l = engine.matching_templates(index);
            let l: Vec<Value> =
                l.iter().rev().filter_map(|t| Some(flat_settings(t.get("settings")?))).collect();
            NAMES.map(|k| l.iter().find_map(|s| of(s, k)))
        }
    };
    Ok((first, last))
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
    fn keep(&mut self, refused: impl Fn(&str, &[Op]) -> Vec<Option<EsError>>) {
        for (to, at, ops) in &mut self.away {
            let l = refused(to, ops);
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

/// Takes a document through all of its pipelines. `None` if one of them did not want it.
fn through(engine: &Engine, pipes: &Pipes, known: &mut HashMap<String, Pipes>, d: &mut Doc) -> Result<Flow> {
    let index = |d: &Doc| d.text("_index").unwrap_or_default().to_string();
    let id = |d: &Doc| d.text("_id").unwrap_or("null").to_string();
    let mut at = index(d);
    let mut seen = vec![at.clone()];
    let mut pipes = pipes.clone();
    let mut find = |name: &str| -> Result<Pipes> {
        if let Some(p) = known.get(name) {
            return Ok(p.clone());
        }
        let p = Pipes::of(engine, name, None)?;
        known.insert(name.into(), p.clone());
        Ok(p)
    };
    while let Some((name, p)) = pipes.first.take() {
        let mut run = Run::default();
        if p.run(&name, d, &mut run)? == Flow::Drop {
            return Ok(Flow::Drop);
        }
        let now = index(d);
        if now == at {
            break;
        }
        let next = find(&now)?;
        if !run.moved {
            pipes.last = next.last;
            at = now;
            break;
        }
        let again = seen.contains(&now);
        seen.push(now.clone());
        if again {
            let (id, l) = (id(d), seen.join(", "));
            let m =
                format!("index cycle detected while processing pipeline [{name}] for document [{id}]: [{l}]");
            return Err(Fail::new("illegal_state_exception", m).into());
        }
        (pipes, at) = (next, now);
    }
    if let Some((name, p)) = pipes.last {
        if p.run(&name, d, &mut Run::default())? == Flow::Drop {
            return Ok(Flow::Drop);
        }
        let now = index(d);
        if now != at {
            let id = id(d);
            let m = format!("final pipeline [{name}] can't change the target index (from [{at}] to [{now}]) for document [{id}]");
            return Err(Fail::new("illegal_state_exception", m).into());
        }
    }
    Ok(Flow::Go)
}

/// What `_version` says of documents that may replace others, and of those that may not.
const ANY: i64 = -3;
const NEW: i64 = -4;

/// The result for a document that a pipeline did not want.
fn dropped(id: Option<String>, create: bool) -> Done {
    let version = if create { NEW } else { ANY };
    let stamp = Stamp { seq: 0, version: version as u64 };
    Done { id: id.unwrap_or_else(|| "auto-generated".into()), outcome: Outcome::Noop, stamp, place: None }
}

impl Done {
    /// Whether a pipeline did not want it.
    pub fn was_dropped(&self) -> bool {
        (self.stamp.version as i64) < 0
    }
}

/// In a request with many writes, pipelines see of an update only what it writes if there is no document yet.
fn new_part(
    engine: &Engine,
    pipes: &Pipes,
    known: &mut HashMap<String, Pipes>,
    index: &str,
    id: &str,
    mut body: Value,
) -> Result<Option<Value>> {
    let k = if body["doc_as_upsert"] == true { "doc" } else { "upsert" };
    let Some(Value::Object(m)) = body.get_mut(k) else { return Ok(Some(body)) };
    let mut d = Doc::new(std::mem::take(m), index, Some(id));
    if through(engine, pipes, known, &mut d)? == Flow::Drop {
        return Ok(None);
    }
    body[k] = Value::Object(d.source);
    Ok(Some(body))
}

/// Updates one document. Where an index has pipelines, all of the new document goes through them. So it is read
/// here, and only written if nobody else did in the meantime.
pub fn update(engine: &Engine, who: &Who, mut b: Batch, retries: usize, refresh: bool) -> Result<Written> {
    let Some(op @ Op::Update { .. }) = b.ops.pop() else { return Ok(Ok((b.index, vec![]))) };
    let is_plain = matches!(Pipes::of(engine, &b.index, None), Ok(Pipes { first: None, last: None }));
    if is_plain {
        b.ops.push(op);
        return Ok(write_all(engine, who, vec![b], refresh)?.pop().expect("one result"));
    }
    if !who.is_all() {
        if let Some(e) = refusals(engine, who, &b.index, std::slice::from_ref(&op)).pop().flatten() {
            return Ok(Err(e));
        }
    }
    let mut one = Docs { index: b.index.clone(), refresh, ops: vec![op] };
    let lost = routed(engine, &mut one, false).pop();
    let Some(Op::Update { id, body, check, routing, moves }) = one.ops.pop() else {
        let e = lost.map_or_else(|| EsError::new(500, "exception", "no result"), |l| l.1);
        return Ok(Ok((b.index, vec![Err(e)])));
    };
    let mut tries = 0;
    loop {
        let r = update_once(engine, who, &b, (&id, &body, &routing, moves), check, refresh)?;
        let lost = r.as_ref().is_ok_and(|(_, l)| matches!(l.last(), Some(Err(e)) if e.status == 409));
        if !lost || check.seq.is_some() || tries >= retries.max(5) {
            return Ok(r);
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(5 << tries.min(5)));
    }
}

fn update_once(
    engine: &Engine,
    who: &Who,
    b: &Batch,
    (id, body, routing, moves): (&str, &Value, &Option<String>, bool),
    mut check: Check,
    refresh: bool,
) -> Result<Written> {
    let idx = engine.find_target(&b.index)?;
    let name = idx.as_ref().map_or_else(|| b.index.clone(), |i| i.name.clone());
    let old = match idx {
        Some(i) => crate::shards::read::get(engine, &[(i, id, routing.as_deref())])?.pop().flatten(),
        None => None,
    };
    let old = old.map(|r| storage::Doc {
        source: r.source,
        stamp: Stamp { seq: r.seq, version: r.version },
        routing: r.routing,
    });
    let new = merged(&name, id, old.as_ref(), body)?;
    let new = match new {
        Ok(Merged::None) => {
            let stamp = old.map_or(Stamp::default(), |d| d.stamp);
            let d = Done { id: id.into(), outcome: Outcome::Noop, stamp, place: None };
            return Ok(Ok((name, vec![Ok(d)])));
        }
        Ok(new) => Ok(new),
        Err(e) => Err(EsError::of(&e)),
    };
    check.seq = check.seq.or(old.as_ref().map(|d| d.stamp.seq));
    let create = old.is_none();
    let routing = old.map_or(routing.clone(), |d| d.routing_after(routing, moves));
    let op = new.map(|new| match new {
        Merged::Write(source) => Op::Index { id: Some(id.into()), source, create, check, routing },
        _ => Op::Delete { id: id.into(), check, routing },
    });
    // What is wrong may tell what is in the document.
    let blind = is_blind(engine, who, &b.index);
    let quiet = |e: EsError| if blind { hushed(e) } else { e };
    let op = match op {
        Ok(op) => op,
        Err(e) => return Ok(Ok((name, vec![Err(quiet(e))]))),
    };
    let b = Batch { index: b.index.clone(), pipeline: None, ops: vec![op], seen: true, alias: b.alias };
    let r = write_all(engine, who, vec![b], refresh)?.pop().expect("one result");
    Ok(r.map(|(name, l)| (name, l.into_iter().map(|r| r.map_err(quiet)).collect())))
}

fn hushed(mut e: EsError) -> EsError {
    if !matches!(e.status, 403 | 404 | 409 | 503) {
        e.reason = "the update failed, only those who may read this index are told why".into();
        e.more = None;
    }
    e
}

fn run(engine: &Engine, pipes: &Pipes, index: &str, ops: Vec<Op>) -> (Vec<Op>, Piped) {
    let mut out = Vec::with_capacity(ops.len());
    let mut run = Vec::new();
    let mut away: BTreeMap<String, (Vec<usize>, Vec<Op>)> = BTreeMap::new();
    let mut known = HashMap::new();
    let mut held = 0;
    for op in ops {
        let (id, source, create, mut check, routing) = match op {
            Op::Index { id, source, create, check, routing } => (id, source, create, check, routing),
            Op::Update { id, body, check, routing, moves } => {
                match new_part(engine, pipes, &mut known, index, &id, body) {
                    Ok(Some(body)) => {
                        out.push(None);
                        run.push(Op::Update { id, body, check, routing, moves });
                    }
                    Ok(None) => out.push(Some(Ok(dropped(Some(id), false)))),
                    Err(e) => out.push(Some(Err(EsError::of(&e)))),
                }
                continue;
            }
            op => {
                out.push(None);
                run.push(op);
                continue;
            }
        };
        let doc: Result<Map<String, Value>, _> = serde_json::from_str(&source);
        let one = || -> Result<Option<Doc>> {
            let doc = doc.map_err(|e| Fail::new("x_content_parse_exception", e.to_string()))?;
            let mut d = Doc::new(doc, index, id.as_deref());
            if let Some(r) = routing.filter(|r| !r.is_empty()) {
                d.about.insert("_routing".into(), r.into());
            }
            if create {
                d.about.insert("_version".into(), NEW.into());
            }
            if let Some((v, same)) = check.external {
                d.about.insert("_version".into(), v.into());
                let kind = if same { "external_gte" } else { "external" };
                d.about.insert("_version_type".into(), kind.into());
            }
            let flow = through(engine, pipes, &mut known, &mut d)?;
            Ok((flow == Flow::Go).then_some(d))
        };
        out.push(match one() {
            Ok(Some(d)) => {
                if let (Some(t @ ("external" | "external_gte")), Some(v)) =
                    (d.text("_version_type"), d.about.get("_version").and_then(Value::as_u64))
                {
                    check.external = id.as_ref().map(|_| (v, t == "external_gte"));
                }
                if let Some(n) = d.about.get("_if_seq_no").and_then(Value::as_u64) {
                    check.seq = id.as_ref().map(|_| n);
                }
                let id = d.text("_id").map(str::to_string);
                let to = d.text("_index").unwrap_or(index).to_string();
                let routing = d.text("_routing").map(str::to_string);
                let source = Value::Object(d.source).to_string();
                held += source.len();
                if held > 4 * doc::MOST {
                    // One may get large, but not all of them.
                    out.push(Some(Err(EsError::of(&doc::too_large().into()))));
                    continue;
                }
                let op = Op::Index { id, source, create, check, routing };
                if to == index {
                    run.push(op);
                } else {
                    let a = away.entry(to).or_default();
                    a.0.push(out.len());
                    a.1.push(op);
                }
                None
            }
            Ok(None) => Some(Ok(dropped(id, create))),
            Err(e) => Some(Err(EsError::of(&e))),
        });
    }
    let away = away.into_iter().map(|(to, (at, ops))| (to, at, ops)).collect();
    (run, Piped { out, away, places: vec![] })
}

/// Writes documents as they are, in a cluster on all nodes.
fn store(engine: &Engine, docs: Vec<Docs>) -> Result<Vec<Written>> {
    // Nothing is made only to delete something from it.
    let nowhere = |d: &Docs| {
        let only = |o: &Op| matches!(o, Op::Delete { check, .. } if check.external.is_none());
        let nothing = !d.ops.is_empty() && d.ops.iter().all(only);
        let n = date_name(&d.index).ok().filter(|_| nothing)?;
        matches!(engine.existing_target(&n), Ok(None)).then(|| EsError::index_not_found(&n))
    };
    let missing: Vec<Option<EsError>> = docs.iter().map(nowhere).collect();
    let names: Vec<String> = docs.iter().map(|d| d.index.clone()).collect();
    let rest: Vec<Docs> =
        docs.into_iter().zip(&missing).filter(|(_, e)| e.is_none()).map(|(d, _)| d).collect();
    let mut done = if rest.is_empty() { vec![] } else { store_all(engine, rest)? }.into_iter();
    let out = missing.into_iter().zip(names).map(|(e, name)| match e {
        Some(e) => Err(e),
        None => done.next().unwrap_or_else(|| Err(EsError::index_not_found(&name))).map_err(|e| {
            // Other nodes only told what was wrong.
            let closed = e.kind == "index_closed_exception" && e.more.is_none();
            let i = if closed { engine.find_target(&name).ok().flatten() } else { None };
            i.map_or(e, |i| i.closed())
        }),
    });
    Ok(out.collect())
}

fn store_all(engine: &Engine, docs: Vec<Docs>) -> Result<Vec<Written>> {
    if engine.cfg.analysis.files.is_some() {
        // An index that is made for these takes the words in files as they are now.
        for (i, d) in docs.iter().enumerate() {
            let first = !docs[..i].iter().any(|o| o.index == d.index);
            if first && matches!(engine.find_target(&d.index), Ok(None)) {
                // The documents are worth more than that.
                engine.read_files_for(&d.index).unwrap_or_else(|e| eprintln!("error: {e:#}"));
            }
        }
    }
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Weak;

    use serde_json::json;

    use super::make::Maker;
    use super::*;
    use crate::filters::Env;

    fn env() -> Env {
        let geoip = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        Env { geoip, engine: Weak::new() }
    }

    fn all(def: Value, doc: Value) -> Result<Option<Doc>, Fail> {
        let e = env();
        let p = Maker { env: &e, strict: true }.pipeline("p", &def)?;
        let mut d = Doc::new(doc.as_object().unwrap().clone(), "i", Some("1"));
        match p.run("p", &mut d, &mut run::Run::default())? {
            run::Flow::Go => Ok(Some(d)),
            run::Flow::Drop => Ok(None),
        }
    }

    fn ingest(def: Value, doc: Value) -> Result<Option<Value>, String> {
        all(def, doc).map(|d| d.map(|d| Value::Object(d.source))).map_err(|f| f.root().to_string())
    }

    #[test]
    fn nothing_grows_without_end() {
        let steps = |l: Vec<Value>| json!({ "processors": l });
        let fails = |l: Vec<Value>, doc: Value, why: &str| {
            let e = ingest(steps(l), doc).unwrap_err();
            assert!(e.contains(why), "{e}");
        };
        // Each step doubles what is there.
        let copy = |n: usize| json!({"set": {"field": format!("b.x{n}"), "copy_from": "b"}});
        fails((0..40).map(copy).collect(), json!({"b": {"y": 1}}), "too large");
        let list = json!({"append": {"field": "l", "value": ["{{{l}}}", "{{{l}}}"]}});
        fails(vec![list; 45], json!({"l": ["x"]}), "too long");
        let gsub = json!({"gsub": {"field": "a", "pattern": "", "replacement": "$0".to_string() + &"x".repeat(999)}});
        fails(vec![gsub; 9], json!({"a": "aaa"}), "too large");
        let join = json!({"join": {"field": "l", "separator": "x".repeat(100_000)}});
        fails(vec![join], json!({"l": vec!["a"; 100_000]}), "too large");
        // Nor may it get so deep that nothing can walk through it.
        fails(
            vec![json!({"set": {"field": vec!["a"; 100_000].join("."), "value": 1}})],
            json!({}),
            "too deep",
        );
        fails(
            vec![json!({"dot_expander": {"field": "*"}})],
            json!({vec!["a"; 5000].join("."): 1}),
            "too deep",
        );
    }

    #[test]
    fn many_names_with_dots() {
        let dots = json!({"processors": [{"dot_expander": {"field": "*"}}]});
        let keep = json!({"processors": [{"remove": {"keep": ["k.x7", "k.x8.y"]}}]});
        let mut doc: Map<String, Value> = (0..50_000).map(|n| (format!("k.x{n}"), n.into())).collect();
        let all = ingest(dots.clone(), doc.clone().into()).unwrap().unwrap();
        assert_eq!((all["k"]["x49999"].as_i64(), all.as_object().unwrap().len()), (Some(49_999), 1));
        assert_eq!(ingest(keep, all).unwrap(), Some(json!({"k": {"x7": 7, "x8": 8}})));
        // What comes after a failure is not lost.
        doc = json!({"a.b": 1, "c": 2, "c.d": 3, "e.f": 4}).as_object().unwrap().clone();
        let p = Maker { env: &env(), strict: true }.pipeline("p", &dots).unwrap();
        let mut d = Doc::new(doc, "i", None);
        p.run("p", &mut d, &mut run::Run::default()).unwrap_err();
        assert_eq!(Value::Object(d.source), json!({"a": {"b": 1}, "c": 2, "c.d": 3, "e.f": 4}));
    }

    /// What older versions stored has to work after an update, in whatever state it is.
    #[test]
    fn stored_long_ago() {
        let e = env();
        let run = |def: Value, doc: Value| {
            assert!(Maker { env: &e, strict: true }.pipeline("p", &def).is_err(), "{def}");
            let p = Maker { env: &e, strict: false }.pipeline("p", &def).unwrap();
            let mut d = Doc::new(doc.as_object().unwrap().clone(), "i", Some("1"));
            p.run("p", &mut d, &mut run::Run::default())
                .map(|_| Value::Object(d.source))
                .map_err(|f| f.root().to_string())
        };
        let set = |f: &str| json!({"set": {"field": f, "value": 1}});
        let steps = |l: Value| json!({ "processors": l });
        // Options that nobody knows.
        assert_eq!(
            run(steps(json!([{"set": {"field": "a", "value": 1, "nope": 2}}])), json!({})),
            Ok(json!({"a": 1}))
        );
        // A template that is none is text.
        assert_eq!(
            run(steps(json!([{"set": {"field": "a", "value": "{{b"}}])), json!({})),
            Ok(json!({"a": "{{b"}))
        );
        // What cannot be made fails for each document, and that can be handled.
        let broken = json!([{"grok": {"field": "a", "patterns": ["%{NOPE}"]}}, set("after")]);
        assert!(run(steps(broken.clone()), json!({"a": "x"})).unwrap_err().contains("NOPE"));
        let r = run(json!({"processors": broken, "on_failure": [set("failed")]}), json!({"a": "x"}));
        assert_eq!(r, Ok(json!({"a": "x", "failed": 1})));
        let own = json!([{"nope": {"on_failure": [set("failed")]}}, set("after")]);
        assert_eq!(run(steps(own), json!({})), Ok(json!({"failed": 1, "after": 1})));
        let quiet = json!([{"nope": {"ignore_failure": true}}, set("after")]);
        assert_eq!(run(steps(quiet), json!({})), Ok(json!({"after": 1})));
        // An empty list of handlers meant to go on.
        let r = run(
            json!({"processors": [{"fail": {"message": "x"}}, set("after")], "on_failure": []}),
            json!({}),
        );
        assert_eq!(r, Ok(json!({"after": 1})));
    }

    fn one(p: Value, doc: Value) -> Option<Value> {
        ingest(json!({"processors": [p]}), doc).unwrap()
    }

    #[test]
    fn a_pipeline() {
        let def = json!({"processors": [
            {"grok": {"field": "message", "patterns": ["%{IP:client.ip} %{NUMBER:ms:int}"]}},
            {"set": {"field": "env", "value": "prod-{{client.ip}}"}},
            {"set": {"field": "n", "value": 5}},
            {"rename": {"field": "gone", "target_field": "x", "ignore_missing": true}},
            {"remove": {"field": "message"}}
        ]});
        assert_eq!(
            ingest(def.clone(), json!({"message": "10.0.0.1 55"})).unwrap().unwrap(),
            json!({"client": {"ip": "10.0.0.1"}, "ms": 55, "env": "prod-10.0.0.1", "n": 5})
        );
        assert!(ingest(def, json!({"message": "nope"})).is_err());
        assert!(ingest(json!({"processors": [{"script": {}}]}), json!({})).is_err());
    }

    #[test]
    fn failures() {
        let set = |f: &str, v: &str| json!({"set": {"field": f, "value": v}});
        // The handler of a pipeline ends it.
        let def = json!({"processors": [set("a", "1"), {"json": {"field": "m", "tag": "t"}}, set("b", "1")],
            "on_failure": [set("err", "{{_ingest.on_failure_processor_type}} {{_ingest.on_failure_processor_tag}} \
                {{_ingest.on_failure_pipeline}}")]});
        assert_eq!(
            ingest(def, json!({"m": "{"})).unwrap().unwrap(),
            json!({"m": "{", "a": "1", "err": "json t p"})
        );
        // That of a processor does not, and fields that were set stay.
        let def = json!({"processors": [
            {"fail": {"message": "no {{a}}", "on_failure": [set("e", "{{_ingest.on_failure_message}}")]}},
            set("b", "1")]});
        assert_eq!(ingest(def, json!({"a": 1})).unwrap().unwrap(), json!({"a": 1, "e": "no 1", "b": "1"}));
        let def = json!({"processors": [{"fail": {"message": "no", "ignore_failure": true}}, set("b", "1")]});
        assert_eq!(ingest(def, json!({})).unwrap().unwrap(), json!({"b": "1"}));
        let def =
            json!({"processors": [{"fail": {"message": "x", "on_failure": [{"fail": {"message": "y"}}]}}]});
        assert_eq!(ingest(def, json!({})).unwrap_err(), "y");
    }

    #[test]
    fn processors() {
        assert_eq!(
            one(
                json!({"script": {"source": "ctx.b = ctx.a * params.f; ctx.remove('a')", "params": {"f": 3}}}),
                json!({"a": 2})
            ),
            Some(json!({"b": 6}))
        );
        let only = json!({"set": {"if": "ctx.user?.name == 'ada' && ctx.containsKey('n')", "field": "hit", "value": true}});
        assert_eq!(one(only.clone(), json!({"user": {"name": "ada"}, "n": 1})).unwrap()["hit"], true);
        assert_eq!(one(only, json!({"n": 1})), Some(json!({"n": 1})));
        assert_eq!(one(json!({"drop": {"if": "ctx.n > 5"}}), json!({"n": 6})), None);
        let each = |p: Value| json!({"foreach": {"field": "l", "processor": p}});
        assert_eq!(
            one(each(json!({"uppercase": {"field": "_ingest._value"}})), json!({"l": ["a", "b"]})),
            Some(json!({"l": ["A", "B"]}))
        );
        assert_eq!(
            one(each(json!({"remove": {"field": "_ingest._value.x"}})), json!({"l": [{"x": 1, "y": 2}]})),
            Some(json!({"l": [{"y": 2}]}))
        );
        for (p, before, after) in [
            (json!({"set": {"field": "a", "value": 1, "override": false}}), json!({"a": 5}), json!({"a": 5})),
            (
                json!({"set": {"field": "a", "value": "{{b}}", "ignore_empty_value": true}}),
                json!({}),
                json!({}),
            ),
            (json!({"remove": {"field": ["a", "b"]}}), json!({"a": 1, "b": 1, "c": 1}), json!({"c": 1})),
            (
                json!({"remove": {"keep": ["a.x"]}}),
                json!({"a": {"x": 1, "y": 2}, "b": 1}),
                json!({"a": {"x": 1}}),
            ),
            (json!({"bytes": {"field": "s"}}), json!({"s": "1.5kb"}), json!({"s": 1536})),
            (
                json!({"sort": {"field": "l", "order": "desc"}}),
                json!({"l": [1, 10, 9]}),
                json!({"l": [10, 9, 1]}),
            ),
            (json!({"dot_expander": {"field": "a.b"}}), json!({"a.b": 1}), json!({"a": {"b": 1}})),
            (
                json!({"csv": {"field": "m", "target_fields": ["a", "b"]}}),
                json!({"m": "1,x"}),
                json!({"m": "1,x", "a": "1", "b": "x"}),
            ),
            (json!({"geoip": {"field": "ip"}}), json!({"ip": "10.0.0.1"}), json!({"ip": "10.0.0.1"})),
        ] {
            assert_eq!(one(p.clone(), before), Some(after), "{p}");
        }
    }

    #[test]
    fn places_and_browsers() {
        let d = one(json!({"geoip": {"field": "ip"}}), json!({"ip": "89.160.20.112"})).unwrap();
        assert_eq!((&d["geoip"]["country_iso_code"], d["geoip"].get("timezone")), (&json!("SE"), None));
        let d = one(
            json!({"geoip": {"field": "ip", "database_file": "missing.mmdb"}}),
            json!({"ip": "89.160.20.112"}),
        );
        assert_eq!(d.unwrap()["tags"][0], "_geoip_database_unavailable_missing.mmdb");
        let d = one(
            json!({"user_agent": {"field": "ua", "extract_device_type": true}}),
            json!({"ua": "Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0"}),
        )
        .unwrap();
        let a = &d["user_agent"];
        assert_eq!((&a["name"], &a["version"]), (&json!("Firefox"), &json!("120.0")));
        assert_eq!(a["device"]["type"], "Desktop");
    }

    #[test]
    fn mistakes() {
        for (def, m) in [
            (json!({}), "[processors] required property is missing"),
            (json!({"processors": [{"nope": {}}]}), "No processor type exists with name [nope]"),
            (json!({"processors": [{"set": {"value": 1}}]}), "[field] required property is missing"),
            (
                json!({"processors": [{"trim": {"field": "a", "x": 1, "y": 2}}]}),
                "processor [trim] doesn't support one or more provided configuration parameters [x, y]",
            ),
        ] {
            assert_eq!(ingest(def, json!({})).unwrap_err(), m);
        }
    }
}
