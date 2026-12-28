//! Sends documents to the parts of their index.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use super::Shards;
use crate::cluster::wire::{Answer, Change, Docs, Learn, PartAnswer, PartWork, Work, Written};
use crate::cluster::{Cluster, PATIENCE};
use crate::error::EsError;
use crate::halt;
use crate::storage::{is_whole, part_of, Done, Idx, Op};

/// How often documents are sent again because their index had to learn about new fields. After
/// that, a part keeps them to itself, and nobody finds anything in these fields.
const ROUNDS: usize = 5;
/// Documents that can go to any part are not spread in smaller pieces than this.
const PIECE: usize = 500;
/// How long they wait for a group to have a leader before they go to another one.
const SOON: Duration = Duration::from_secs(2);

/// Some of the documents of a request that belong to one part of an index.
struct Piece {
    idx: Arc<Idx>,
    group: u32,
    part: u32,
    refresh: bool,
    ops: Vec<Op>,
    /// Where they come from: which part of the request, and their number in there.
    from: Vec<(usize, usize)>,
}

/// What became of the documents of a request that go to divided indices.
#[derive(Default)]
struct Results(BTreeMap<usize, (String, Vec<Option<Outcome>>)>);

type Outcome = Result<Done, EsError>;

impl Results {
    fn set(&mut self, at: (usize, usize), r: Outcome) {
        if let Some((_, l)) = self.0.get_mut(&at.0) {
            l[at.1] = Some(r);
        }
    }

    fn fail(&mut self, p: Piece, e: &EsError) {
        p.from.into_iter().for_each(|f| self.set(f, Err(e.clone())));
    }
}

pub(super) fn unavailable(m: impl Into<String>) -> EsError {
    EsError::new(503, "unavailable_shards_exception", m)
}

/// Whether a write failed because there was no leader to send it to.
fn never_sent(e: &EsError) -> bool {
    e.kind == "master_not_discovered_exception"
}

/// What says in which part of an index something belongs. `None` if any of them can have it.
fn place_of<'a>(idx: &Idx, o: &'a Op) -> Option<&'a str> {
    o.id().map(|id| idx.place_of(id, o.routing())).or(o.routing().filter(|_| idx.is_routed()))
}

/// Runs something for each of some things at the same time.
pub fn parallel<T: Send, R: Send>(l: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let mut l = l.into_iter();
    let Some(first) = l.next() else { return vec![] };
    let halt = halt::own();
    std::thread::scope(|s| {
        let others: Vec<_> = l.map(|x| s.spawn(|| halt::during(&halt, || f(x)))).collect();
        let mut out = vec![f(first)];
        for t in others {
            match t.join() {
                Ok(r) => out.push(r),
                Err(p) => std::panic::resume_unwind(p),
            }
        }
        out
    })
}

impl Shards {
    /// Writes documents, some of them to indices that are divided. The results are in the order of
    /// the request.
    pub fn store(&self, hub: &Cluster, docs: Vec<Docs>) -> Result<Vec<Written>> {
        self.create(hub, &docs)?;
        let mut out: Vec<Option<Written>> = docs.iter().map(|_| None).collect();
        let (mut whole, mut at) = (vec![], vec![]);
        let mut results = Results::default();
        let mut pieces: Vec<Piece> = Vec::new();
        for (n, d) in docs.into_iter().enumerate() {
            let idx = match self.engine.find_target(&d.index) {
                Ok(i) => i,
                Err(e) => {
                    out[n] = Some(Err(EsError::of(&e)));
                    continue;
                }
            };
            let Some((idx, groups)) = idx.and_then(|i| i.groups().map(|g| (i, g))) else {
                at.push(n);
                whole.push(d);
                continue;
            };
            if let Err(e) = idx.check_blocks() {
                out[n] = Some(Err(EsError::of(&e)));
                continue;
            }
            results.0.insert(n, (idx.name.clone(), d.ops.iter().map(|_| None).collect()));
            let ops = d.ops.into_iter().enumerate().map(|(k, op)| (op, (n, k))).collect();
            self.split(&idx, &groups, ops, d.refresh, &mut pieces);
        }
        if !whole.is_empty() {
            let Answer::Docs(l) = hub.submit(Change::Docs(whole))? else {
                anyhow::bail!("a bug made this write fail, see the log of the leader")
            };
            at.into_iter().zip(l).for_each(|(n, w)| out[n] = Some(w));
        }
        self.write(hub, pieces, &mut results);
        let lost = || Err(unavailable("a bug made this write fail"));
        for (n, (index, l)) in results.0 {
            out[n] = Some(Ok((index, l.into_iter().map(|r| r.unwrap_or_else(lost)).collect())));
        }
        Ok(out
            .into_iter()
            .map(|w| w.unwrap_or_else(|| Err(unavailable("a bug made this write fail"))))
            .collect())
    }

    /// Makes sure that all indices are there.
    fn create(&self, hub: &Cluster, docs: &[Docs]) -> Result<()> {
        let mut missing: Vec<Docs> = Vec::new();
        for d in docs {
            let new = !missing.iter().any(|m| m.index == d.index);
            if new && matches!(self.engine.find_target(&d.index), Ok(None)) {
                missing.push(Docs { index: d.index.clone(), refresh: false, ops: vec![] });
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        if missing.iter().any(|d| !is_whole(&d.index, &Value::Null)) {
            self.wait()?;
        }
        // What is wrong with one of them is found again when it is written to.
        hub.submit(Change::Docs(missing)).map(|_| ())
    }

    /// Gives each document to the part it belongs to. They come with their places in the request.
    fn split(
        &self,
        idx: &Arc<Idx>,
        groups: &[u32],
        ops: Vec<(Op, (usize, usize))>,
        refresh: bool,
        out: &mut Vec<Piece>,
    ) {
        let parts = groups.len() as u32;
        let anywhere = ops.iter().filter(|o| place_of(idx, &o.0).is_none()).count();
        let mut free: Vec<u32> = {
            let down = self.down.lock();
            (0..parts).filter(|p| !down.contains(&groups[*p as usize])).collect()
        };
        if free.is_empty() {
            free = (0..parts).collect();
        }
        let chunks = (anywhere / PIECE).clamp(1, free.len());
        let begin = self.turn.fetch_add(chunks, Ordering::Relaxed);
        let mut count = 0;
        for (op, from) in ops {
            let part = match place_of(idx, &op) {
                Some(by) => part_of(by, parts),
                None => {
                    count += 1;
                    free[(begin + (count - 1) * chunks / anywhere) % free.len()]
                }
            };
            let same = |p: &Piece| p.part == part && p.idx.uuid == idx.uuid;
            let i = out.iter().position(same).unwrap_or_else(|| {
                out.push(Piece {
                    idx: idx.clone(),
                    group: groups[part as usize],
                    part,
                    refresh: false,
                    ops: vec![],
                    from: vec![],
                });
                out.len() - 1
            });
            out[i].refresh |= refresh;
            out[i].ops.push(op);
            out[i].from.push(from);
        }
    }

    /// Writes until everything has a result.
    fn write(&self, hub: &Cluster, mut pieces: Vec<Piece>, out: &mut Results) {
        let end = Instant::now() + PATIENCE;
        let mut rounds = 1;
        loop {
            let mut by: BTreeMap<u32, Vec<Piece>> = BTreeMap::new();
            for p in pieces.drain(..) {
                if self.engine.index(&p.idx.name).is_some_and(|i| i.uuid == p.idx.uuid) {
                    by.entry(p.group).or_default().push(p);
                } else {
                    let e = EsError::index_not_found(&p.idx.name);
                    out.fail(p, &e);
                }
            }
            if by.is_empty() {
                return;
            }
            let done = parallel(by.into_iter().collect(), |(g, l)| {
                let elsewhere =
                    |p: &Piece| p.idx.spread().0 > 1 && p.ops.iter().any(|o| place_of(&p.idx, o).is_none());
                let soon = l.iter().any(elsewhere) && !self.down.lock().contains(&g);
                self.send(g, l, rounds >= ROUNDS, if soon { end.min(Instant::now() + SOON) } else { end })
            });
            let mut learn: BTreeMap<String, Learn> = BTreeMap::new();
            for (mut p, a) in done.into_iter().flatten() {
                match a {
                    PartAnswer::Failed(e) if never_sent(&e) && Instant::now() < end => {
                        self.down.lock().insert(p.group);
                        let ops = p.ops.into_iter().zip(p.from).collect();
                        self.split(&p.idx, &p.idx.groups().unwrap_or_default(), ops, p.refresh, &mut pieces);
                    }
                    PartAnswer::Failed(e) => out.fail(p, &e),
                    PartAnswer::Count(_) => out.fail(p, &unavailable("a bug made this write fail")),
                    PartAnswer::Stale => pieces.push(p),
                    PartAnswer::Wrote { done, news } => {
                        let n = done.len().min(p.from.len());
                        p.from.drain(..n).zip(done).for_each(|(f, r)| out.set(f, r));
                        p.ops.drain(..n);
                        if p.from.is_empty() {
                            continue;
                        }
                        let l = learn.entry(p.idx.uuid.clone()).or_insert_with(|| Learn {
                            index: p.idx.name.clone(),
                            uuid: p.idx.uuid.clone(),
                            fields: vec![],
                        });
                        // The first one to see a field says what it is.
                        for (path, def) in news {
                            if !l.fields.iter().any(|(f, _)| *f == path) {
                                l.fields.push((path, def));
                            }
                        }
                        pieces.push(p);
                    }
                }
            }
            if !learn.is_empty() {
                rounds += 1;
                if let Err(e) = hub.submit(Change::Learn(learn.into_values().collect())) {
                    let e = EsError::of(&e);
                    pieces.drain(..).for_each(|p| out.fail(p, &e));
                }
            }
        }
    }

    /// Gives a group what belongs to it.
    fn send(&self, group: u32, mut l: Vec<Piece>, last: bool, end: Instant) -> Vec<(Piece, PartAnswer)> {
        let work = l.iter_mut().map(|p| {
            let ops = std::mem::take(&mut p.ops);
            self.work_for(&p.idx, group, p.part, Work::Write { ops, refresh: p.refresh, last })
        });
        let (work, done) = self.carry_out(group, work.collect(), end);
        for (p, w) in l.iter_mut().zip(work) {
            if let Work::Write { ops, .. } = w.work {
                p.ops = ops;
            }
        }
        l.into_iter().zip(done).collect()
    }

    /// Some work, with what the part has to know for it.
    fn work_for(&self, idx: &Idx, group: u32, part: u32, work: Work) -> PartWork {
        let known = self.known.lock().get(&(group, idx.uuid.clone())).copied();
        let (version, about) = match idx.version() {
            v if known.is_some_and(|k| k >= v) => (v, None),
            _ => {
                let (v, a) = idx.about();
                (v, Some(a))
            }
        };
        PartWork { uuid: idx.uuid.clone(), part, version, about, work }
    }

    /// Lets a group do some work. Gives the work back, with an answer for each piece of it.
    fn carry_out(&self, group: u32, work: Vec<PartWork>, end: Instant) -> (Vec<PartWork>, Vec<PartAnswer>) {
        let change = Change::Parts(work);
        let r = self.submit(group, &change, end);
        let Change::Parts(work) = change else { unreachable!() };
        let done = match r {
            Ok(l) if l.len() == work.len() => l,
            Ok(_) => vec![PartAnswer::Failed(unavailable("a bug made this fail, see the logs")); work.len()],
            Err(e) => vec![PartAnswer::Failed(EsError::of(&e)); work.len()],
        };
        let mut known = self.known.lock();
        for (w, a) in work.iter().zip(&done) {
            let k = (group, w.uuid.clone());
            match a {
                PartAnswer::Stale => known.remove(&k),
                PartAnswer::Wrote { .. } => known.insert(k, w.version),
                _ => None,
            };
        }
        drop(known);
        (work, done)
    }

    /// Lets all parts of some indices do the same. Returns what became of it, for each index and
    /// each of its parts.
    pub fn for_all(&self, l: &[Arc<Idx>], work: impl Fn() -> Work + Sync) -> Vec<Vec<PartAnswer>> {
        let mut out: Vec<Vec<PartAnswer>> = Vec::new();
        let mut todo: BTreeMap<u32, Vec<(usize, u32)>> = BTreeMap::new();
        for (n, i) in l.iter().enumerate() {
            let groups = i.groups().unwrap_or_default();
            out.push(vec![PartAnswer::Stale; groups.len()]);
            groups.iter().enumerate().for_each(|(p, g)| todo.entry(*g).or_default().push((n, p as u32)));
        }
        // The second time, they know what they did not the first time.
        for _ in 0..2 {
            let done = parallel(std::mem::take(&mut todo).into_iter().collect(), |(g, at)| {
                let work = at.iter().map(|(n, p)| self.work_for(&l[*n], g, *p, work())).collect();
                (g, at, self.carry_out(g, work, Instant::now() + PATIENCE).1)
            });
            for (g, at, done) in done {
                for ((n, p), a) in at.into_iter().zip(done) {
                    if a == PartAnswer::Stale {
                        todo.entry(g).or_default().push((n, p));
                    }
                    out[n][p as usize] = a;
                }
            }
        }
        out
    }

    /// Lets a group carry something out.
    fn submit(&self, group: u32, change: &Change, end: Instant) -> Result<Vec<PartAnswer>> {
        let hub = self.hub.upgrade().ok_or_else(|| unavailable("this node is shutting down"))?;
        let nobody =
            || EsError::new(503, "master_not_discovered_exception", format!("group {group} has no leader"));
        let a = match self.used(group) {
            Some(u) => u.cluster.submit_data(&change.encode(hub.level()), end)?,
            None => loop {
                let known = self.leaders.lock().get(&group).cloned();
                let leader = known.or_else(|| self.find_leader(&hub, group));
                // It may be this node, although it is about to leave.
                let own = leader.as_ref().filter(|l| *l == hub.name()).and_then(|_| self.local(group));
                if let Some(c) = own {
                    break c.submit_data(&change.encode(hub.level()), end)?;
                }
                if let Some(leader) = leader {
                    if let Some(a) = hub.submit_to_group(group, &leader, change)? {
                        break a;
                    }
                    self.leaders.lock().remove(&group);
                }
                if Instant::now() > end {
                    return Err(nobody().into());
                }
                std::thread::sleep(Duration::from_millis(20));
            },
        };
        match a {
            Answer::Parts(l) => Ok(l),
            _ => anyhow::bail!("a bug made this fail, see the logs of the nodes"),
        }
    }

    /// Asks the nodes of a group which of them leads.
    fn find_leader(&self, hub: &Cluster, group: u32) -> Option<String> {
        if let Some(c) = self.local(group).filter(|c| c.leads()) {
            return Some(c.name().to_string());
        }
        let plan = self.plan().unwrap_or_default();
        let g = plan.groups.get(&group)?;
        let others = g.target.data.iter().chain(&g.target.witness).filter(|n| *n != hub.name());
        let mut leader = others.filter_map(|n| String::from_utf8(hub.ask_soon(group, n, "leader")?).ok());
        let leader = leader.find(|n| hub.id(n).is_some())?;
        self.leaders.lock().insert(group, leader.clone());
        Some(leader)
    }

    /// Looks whether groups that had no leader have one now.
    pub(super) fn look_again(&self, hub: &Cluster) {
        let l: Vec<u32> = self.down.lock().iter().copied().collect();
        for g in l {
            if self.find_leader(hub, g).is_some() {
                self.down.lock().remove(&g);
            }
        }
    }
}
