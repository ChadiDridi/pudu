//! Sends documents to the parts of their index.

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

use super::Shards;
use crate::cluster::wire::{Answer, Change, Docs, Learn, PartAnswer, PartWork, Work, Written};
use crate::cluster::Cluster;
use crate::error::EsError;
use crate::storage::{is_whole, part_of, Done, Idx, Op};

/// How often documents are sent again because their index had to learn about new fields. After
/// that, a part keeps them to itself, and nobody finds anything in these fields.
const ROUNDS: usize = 5;
/// Documents that can go to any part are not spread in smaller pieces than this.
const PIECE: usize = 500;
/// A group without a leader gets no such documents for this long.
const DOWN: Duration = Duration::from_secs(5);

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

/// Runs something for each of some things at the same time.
pub(super) fn parallel<T: Send, R: Send>(l: Vec<T>, f: impl Fn(T) -> R + Sync) -> Vec<R> {
    let mut l = l.into_iter();
    let Some(first) = l.next() else { return vec![] };
    std::thread::scope(|s| {
        let others: Vec<_> = l.map(|x| s.spawn(|| f(x))).collect();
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
            self.split(&idx, &groups, n, d, &mut pieces);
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

    /// Gives each document to the part it belongs to.
    fn split(&self, idx: &Arc<Idx>, groups: &[u32], n: usize, d: Docs, out: &mut Vec<Piece>) {
        let parts = groups.len() as u32;
        let anywhere = d.ops.iter().filter(|o| matches!(o, Op::Index { id: None, .. })).count();
        let mut free: Vec<u32> = {
            let down = self.down.lock();
            let up = |p: &u32| down.get(&groups[*p as usize]).is_none_or(|t| t.elapsed() > DOWN);
            (0..parts).filter(up).collect()
        };
        if free.is_empty() {
            free = (0..parts).collect();
        }
        let chunks = (anywhere / PIECE).clamp(1, free.len());
        let begin = self.turn.fetch_add(chunks, Ordering::Relaxed);
        let mut count = 0;
        for (k, op) in d.ops.into_iter().enumerate() {
            let part = match &op {
                Op::Index { id: None, .. } => {
                    count += 1;
                    free[(begin + (count - 1) * chunks / anywhere) % free.len()]
                }
                Op::Index { id: Some(id), .. } | Op::Update { id, .. } | Op::Delete { id, .. } => {
                    part_of(id, parts)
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
            out[i].refresh |= d.refresh;
            out[i].ops.push(op);
            out[i].from.push((n, k));
        }
    }

    /// Writes until everything has a result.
    fn write(&self, hub: &Cluster, mut pieces: Vec<Piece>, out: &mut Results) {
        for round in 1.. {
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
            let done = parallel(by.into_iter().collect(), |(g, l)| self.send(g, l, round >= ROUNDS));
            let mut learn: BTreeMap<String, Learn> = BTreeMap::new();
            for (mut p, a) in done.into_iter().flatten() {
                match a {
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
                if let Err(e) = hub.submit(Change::Learn(learn.into_values().collect())) {
                    let e = EsError::of(&e);
                    pieces.drain(..).for_each(|p| out.fail(p, &e));
                }
            }
        }
    }

    /// Gives a group what belongs to it.
    fn send(&self, group: u32, mut l: Vec<Piece>, last: bool) -> Vec<(Piece, PartAnswer)> {
        let work = l.iter_mut().map(|p| {
            let ops = std::mem::take(&mut p.ops);
            self.work_for(&p.idx, group, p.part, Work::Write { ops, refresh: p.refresh, last })
        });
        let (work, done) = self.carry_out(group, work.collect());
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
    fn carry_out(&self, group: u32, work: Vec<PartWork>) -> (Vec<PartWork>, Vec<PartAnswer>) {
        let change = Change::Parts(work);
        let r = self.submit(group, &change);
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
                (g, at, self.carry_out(g, work).1)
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
    pub(super) fn submit(&self, group: u32, change: &Change) -> Result<Vec<PartAnswer>> {
        let hub = self.hub.upgrade().ok_or_else(|| unavailable("this node is shutting down"))?;
        let r = match self.local(group) {
            Some(c) => c.submit_data(&change.encode()),
            None => {
                let end = Instant::now() + crate::cluster::PATIENCE;
                loop {
                    let Some(leader) = self.leader(&hub, group, end) else {
                        break Err(unavailable(format!("group {group} has no leader")).into());
                    };
                    if let Some(r) = hub.submit_to_group(group, &leader, change)? {
                        break Ok(r);
                    }
                    self.leaders.lock().remove(&group);
                    if Instant::now() > end {
                        break Err(unavailable(format!("group {group} has no lasting leader")).into());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        };
        match r {
            Ok(Answer::Parts(l)) => {
                self.down.lock().remove(&group);
                Ok(l)
            }
            Ok(_) => anyhow::bail!("a bug made this fail, see the logs of the nodes"),
            Err(e) => {
                self.down.lock().insert(group, Instant::now());
                Err(e)
            }
        }
    }

    /// The node that leads a group this one is not in.
    fn leader(&self, hub: &Cluster, group: u32, end: Instant) -> Option<String> {
        if let Some(l) = self.leaders.lock().get(&group) {
            return Some(l.clone());
        }
        loop {
            let plan = self.plan().unwrap_or_default();
            if let Some(g) = plan.groups.get(&group) {
                for n in g.target.data.iter().chain(&g.target.witness) {
                    let Ok((200, name)) = hub.ask_group(group, n, "leader", b"") else { continue };
                    let name = String::from_utf8(name).unwrap_or_default();
                    if hub.id(&name).is_some() {
                        self.leaders.lock().insert(group, name.clone());
                        return Some(name);
                    }
                }
            }
            if Instant::now() > end {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
