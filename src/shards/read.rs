//! Asks the groups for what their parts of indices have, and answers such questions.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tantivy::DocAddress;

use super::write::{parallel, unavailable};
use super::Shards;
use crate::aggs::Key;
use crate::cluster::wire::{known, pack, unpack};
use crate::cluster::{Cluster, Fresh};
use crate::error::EsError;
use crate::halt::{self, Halt};
use crate::search::{self, Fruit, Got, Hit, Near, Request, Snapshot};
use crate::storage::{part_of, Doc, Engine, Idx};
use crate::table::plan::Plan;
use crate::table::read::{self as table, Part as Rows};

/// How long a node keeps what it searched, for the second question of the same search.
const MOMENT: Duration = Duration::from_secs(10);
/// The most snapshots kept for others.
const MAX_KEPT: usize = 10_000;
/// Up to this many hits are sent by every group right away. With more, only those are that will
/// be shown, after they have been compared.
const FEW: usize = 20;
/// A node that could not be reached is asked last for this long.
const SLOW: Duration = Duration::from_secs(10);

/// A part of an index, and its place among all that are searched.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Part {
    pub at: usize,
    name: String,
    uuid: String,
}

/// A question to a node that has the data of a group.
#[derive(Serialize, Deserialize)]
pub struct Question {
    group: u32,
    on: On,
    what: What,
    /// Answer even if there is no leader that knows whether something newer was written.
    alone: bool,
    /// What it is asked for, see [`halt`].
    name: String,
}

#[derive(Serialize, Deserialize)]
enum On {
    /// The parts as they are now, but not before the node knows everything about indices up to this
    /// entry. They are kept for some milliseconds, if that is not 0.
    Now { need: u64, parts: Vec<Part>, keep: u64 },
    /// What was kept, for so much longer.
    Kept { id: String, keep: u64 },
}

/// A search body is sent as text, with the time that it was received.
#[derive(Serialize, Deserialize)]
enum What {
    Nothing,
    /// The vectors that are closest.
    Near(String, i64),
    Search {
        body: String,
        now: i64,
        near: Vec<Vec<Near>>,
        /// Show the hits as well.
        show: bool,
    },
    /// Shows hits of a search, or of one of the `top_hits` aggregations in it.
    Show {
        body: String,
        now: i64,
        top: Option<usize>,
        hits: Vec<Hit>,
    },
    /// In how many documents these terms are.
    /// In how many documents each term of a field is, of those that match a query if there is one.
    Terms(String, Vec<Key>, Option<String>, i64),
    /// Matches of a query, with runtime fields.
    Count(String, String, i64),
    /// Where all matches are. Only versions before 0.12 ask this.
    All(String, i64, usize),
    /// Matches of a query in one part, in the order they were written, up to a number of them.
    Written(usize, String, usize),
    Read(Vec<(usize, DocAddress)>),
    /// Documents by their id.
    Get(Vec<(usize, String)>),
    Stats,
    /// The first steps of a plan, on the matches of a query.
    Table(Box<Plan>, String),
    /// What the suggesters of a search find.
    Suggest(String, i64),
}

#[derive(Serialize, Deserialize)]
struct Answer {
    /// The name under which the parts are kept.
    kept: Option<String>,
    found: Found,
}

#[derive(Serialize, Deserialize)]
enum Found {
    Nothing,
    Near(Vec<Vec<Near>>),
    /// What was found, how many documents there are, and the hits as text.
    Search(Fruit, u64, Vec<String>),
    Texts(Vec<String>),
    Counts(Vec<u64>),
    Matches(Vec<(usize, u64)>),
    Hits(Vec<Hit>),
    Places(Vec<DocAddress>),
    Rows(Vec<Option<Row>>),
    Stats(Vec<(usize, Stat)>),
    Table(Rows),
    Suggest(Vec<Option<Got>>),
}

/// A document as it is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Row {
    pub id: String,
    pub source: String,
    pub seq: u64,
    pub version: u64,
}

impl Doc {
    fn row(self, id: &str) -> Row {
        Row { id: id.into(), source: self.source, seq: self.stamp.seq, version: self.stamp.version }
    }
}

/// How large an index or a part of it is.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Stat {
    pub docs: u64,
    pub deleted: u64,
    pub segments: usize,
    pub bytes: u64,
    /// The latest `@timestamp`.
    pub newest: Option<i64>,
    /// How many parts this says nothing about, because no node with them answers.
    pub missing: usize,
}

impl Stat {
    pub fn of(i: &Idx) -> Result<Stat> {
        let s = i.stats();
        let newest = search::newest_timestamp(i)?;
        Ok(Stat {
            docs: s.docs,
            deleted: s.deleted,
            segments: s.segments,
            bytes: s.bytes,
            newest,
            missing: 0,
        })
    }

    fn add(&mut self, o: Stat) {
        self.docs += o.docs;
        self.deleted += o.deleted;
        self.segments += o.segments;
        self.bytes += o.bytes;
        self.newest = self.newest.max(o.newest);
        self.missing -= 1;
    }
}

/// Parts that are kept for somebody.
pub(super) struct Kept {
    pub until: Instant,
    here: Arc<Snapshot>,
}

/// JSON inside of what is written in another way.
pub mod text {
    use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<T: Serialize, S: Serializer>(v: &T, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&serde_json::to_string(v).map_err(serde::ser::Error::custom)?)
    }

    pub fn deserialize<'a, T: DeserializeOwned, D: Deserializer<'a>>(d: D) -> Result<T, D::Error> {
        serde_json::from_str(&String::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

type Outcome = Result<Answer, (u16, String, String)>;

/// Parts of indices on other nodes, or in other groups on this one.
pub struct Far {
    shards: Arc<Shards>,
    need: u64,
    groups: Vec<Group>,
    /// For how many milliseconds the nodes keep what they have, each time that they are asked.
    keep: AtomicU64,
    /// When all groups were last asked to keep what they have.
    touched: Mutex<Instant>,
}

struct Group {
    number: u32,
    parts: Vec<Part>,
    /// The node that keeps them, and under which name.
    kept: Option<(String, String)>,
}

impl Far {
    /// The parts of divided indices, given with the place of their first one.
    pub fn new(e: &Engine, l: &[(usize, Arc<Idx>)]) -> Result<Far> {
        let shards = shards(e)?;
        let need = shards.hub.upgrade().map_or(0, |h| h.applied());
        let mut groups: Vec<Group> = Vec::new();
        for (first, i) in l {
            for (n, g) in i.groups().unwrap_or_default().into_iter().enumerate() {
                let part = Part { at: first + n, name: i.name.clone(), uuid: i.uuid.clone() };
                match groups.iter_mut().find(|x| x.number == g) {
                    Some(x) => x.parts.push(part),
                    None => groups.push(Group { number: g, parts: vec![part], kept: None }),
                }
            }
        }
        Ok(Far { shards, need, groups, keep: AtomicU64::new(0), touched: Mutex::new(Instant::now()) })
    }

    pub fn has(&self, at: usize) -> bool {
        self.group_of(at).is_some()
    }

    /// The nodes can forget about what they kept.
    pub fn close(&self) {
        let l = self.groups.iter().filter_map(|g| Some((g.number, g.kept.as_ref()?)));
        parallel(l.collect(), |(g, (node, id))| {
            let _ = self.shards.ask(g, Some(node), On::Kept { id: id.clone(), keep: 0 }, What::Nothing);
        });
    }

    /// Lets the nodes keep all parts as they are now. Without one of them this fails.
    pub fn keep(&mut self, ttl: Duration) -> Result<()> {
        let all: Vec<usize> = (0..self.groups.len()).collect();
        let me = &*self;
        let l = parallel(all, |g| {
            let on =
                On::Now { need: me.need, parts: me.groups[g].parts.clone(), keep: ttl.as_millis() as u64 };
            me.shards.ask(me.groups[g].number, None, on, What::Nothing)
        });
        for (g, a) in self.groups.iter_mut().zip(l) {
            let (node, a) = a?;
            g.kept = a.kept.map(|k| (node, k));
        }
        self.keep.store(ttl.as_millis() as u64, Relaxed);
        Ok(())
    }

    /// Lets the nodes keep it for another time from now on.
    pub fn last(&self, ttl: Duration) {
        if self.keep.swap(ttl.as_millis() as u64, Relaxed) != ttl.as_millis() as u64 {
            self.touch_all();
        }
    }

    /// Some groups may not be asked for a while, but have to keep what they have.
    fn touch(&self) {
        let ttl = Duration::from_millis(self.keep.load(Relaxed));
        if !ttl.is_zero() && self.touched.lock().elapsed() >= ttl / 4 {
            self.touch_all();
        }
    }

    fn touch_all(&self) {
        *self.touched.lock() = Instant::now();
        let keep = self.keep.load(Relaxed);
        let l = self.groups.iter().filter_map(|g| Some((g.number, g.kept.as_ref()?)));
        parallel(l.collect(), |(g, (node, id))| {
            let on = On::Kept { id: id.clone(), keep };
            let _ = self.shards.ask(g, Some(node), on, What::Nothing);
        });
    }

    /// Begins to ask questions that belong together.
    pub fn visit(&self) -> Visit<'_> {
        self.touch();
        Visit {
            far: self,
            kept: self.groups.iter().map(|g| g.kept.clone()).collect(),
            failed: vec![None; self.groups.len()],
            shown: HashMap::new(),
            docs: 0,
        }
    }

    fn group_of(&self, at: usize) -> Option<usize> {
        self.groups.iter().position(|g| g.parts.iter().any(|p| p.at == at))
    }
}

/// Several questions about the same state of some parts.
pub struct Visit<'a> {
    far: &'a Far,
    kept: Vec<Option<(String, String)>>,
    /// Why there is nothing from a group.
    failed: Vec<Option<EsError>>,
    /// Hits that came as text already.
    shown: HashMap<(usize, DocAddress), String>,
    /// How many documents there are in all parts.
    docs: u64,
}

impl Visit<'_> {
    /// Asks groups at the same time. Those that have no node to answer are left out from then on.
    /// With `again`, there will be more questions.
    fn ask(&mut self, l: Vec<(usize, What)>, again: bool) -> Result<Vec<(usize, Found)>> {
        let l: Vec<_> = l.into_iter().filter(|(g, _)| self.failed[*g].is_none()).collect();
        let me = &*self;
        let answers = parallel(l, |(g, what)| {
            let group = &me.far.groups[g];
            let moment = if again { MOMENT.as_millis() as u64 } else { 0 };
            let (node, on) = match &me.kept[g] {
                Some((node, id)) => {
                    let keep = moment.max(me.far.keep.load(Relaxed));
                    (Some(node.as_str()), On::Kept { id: id.clone(), keep })
                }
                None => (None, On::Now { need: me.far.need, parts: group.parts.clone(), keep: moment }),
            };
            (g, me.far.shards.ask(group.number, node, on, what))
        });
        let mut out = Vec::new();
        for (g, a) in answers {
            match a {
                Ok((node, a)) => {
                    if let (Some(id), None) = (a.kept, &self.kept[g]) {
                        self.kept[g] = Some((node, id));
                    }
                    out.push((g, a.found));
                }
                // The request is wrong, and not the node.
                Err(e) if e.status < 500 && e.status != 404 => return Err(e.into()),
                Err(e) => self.failed[g] = Some(e),
            }
        }
        Ok(out)
    }

    fn all(&mut self, what: impl Fn() -> What, again: bool) -> Result<Vec<(usize, Found)>> {
        let l = (0..self.far.groups.len()).map(|g| (g, what())).collect();
        self.ask(l, again)
    }

    /// How many parts could not be asked, and why the first of them could not.
    pub fn failures(&self) -> Option<(usize, EsError)> {
        let l = self.failed.iter().zip(&self.far.groups);
        let l: Vec<_> = l.filter_map(|(e, g)| Some((g.parts.len(), e.as_ref()?))).collect();
        Some((l.iter().map(|x| x.0).sum(), l.first()?.1.clone()))
    }

    /// The same as an error, for what makes no sense with something missing.
    pub fn complete(&self) -> Result<()> {
        match self.failures() {
            Some((_, e)) => Err(e.into()),
            None => Ok(()),
        }
    }

    pub fn nearest(&mut self, body: &str, now: i64) -> Result<Vec<Vec<Vec<Near>>>> {
        let l = self.all(|| What::Near(body.into(), now), true)?;
        Ok(l.into_iter().filter_map(|(_, f)| if let Found::Near(n) = f { Some(n) } else { None }).collect())
    }

    /// Searches all parts. `more` if there will be questions about what was found, besides showing
    /// some of the hits. `alone` if nothing else is searched, and `later` if not all hits are shown now.
    pub fn search(
        &mut self,
        (body, now): (&str, i64),
        near: &[Vec<Near>],
        (from, size, later): (usize, usize, bool),
        more: bool,
        alone: bool,
    ) -> Result<Vec<Fruit>> {
        let all = from == 0 && alone && self.far.groups.len() == 1;
        let show = size > 0 && !later && (from + size <= FEW || all);
        let what = || What::Search { body: body.into(), now, near: near.to_vec(), show };
        let l = self.all(what, more || size > 0 && !show)?;
        let mut out = Vec::new();
        for (_, f) in l {
            if let Found::Search(f, docs, texts) = f {
                self.docs += docs;
                self.shown.extend(f.hits.iter().zip(texts).map(|(h, t)| ((h.index, h.addr), t)));
                out.push(f);
            }
        }
        Ok(out)
    }

    /// What the suggesters of a search find in each group.
    pub fn suggest(&mut self, body: &str, now: i64) -> Result<Vec<Vec<Option<Got>>>> {
        let l = self.all(|| What::Suggest(body.into(), now), true)?;
        let own = |(_, f)| if let Found::Suggest(l) = f { Some(l) } else { None };
        Ok(l.into_iter().filter_map(own).collect())
    }

    /// How many documents there are, as of the last search.
    pub fn documents(&self) -> u64 {
        self.docs
    }

    /// Asks for something about each of some documents, given with their places. `None` for those
    /// of a group that does not answer.
    fn each<T, R>(
        &mut self,
        l: Vec<(usize, T)>,
        what: impl Fn(Vec<T>) -> What,
        again: bool,
        take: impl Fn(Found) -> Vec<Option<R>>,
    ) -> Result<Vec<Option<R>>> {
        let mut out: Vec<Option<R>> = l.iter().map(|_| None).collect();
        let mut numbers = vec![vec![]; self.far.groups.len()];
        let mut ask: Vec<Vec<T>> = numbers.iter().map(|_| vec![]).collect();
        for (n, (at, x)) in l.into_iter().enumerate() {
            if let Some(g) = self.far.group_of(at) {
                numbers[g].push(n);
                ask[g].push(x);
            }
        }
        let ask = ask.into_iter().enumerate().filter(|(_, l)| !l.is_empty());
        for (g, f) in self.ask(ask.map(|(g, l)| (g, what(l))).collect(), again)? {
            numbers[g].iter().zip(take(f)).for_each(|(n, r)| out[*n] = r);
        }
        Ok(out)
    }

    /// Shows hits, in their order. `None` for those of a node that is gone.
    pub fn show(
        &mut self,
        (body, now): (&str, i64),
        top: Option<usize>,
        hits: Vec<Hit>,
    ) -> Result<Vec<Option<String>>> {
        let there = |h: &Hit| self.shown.remove(&(h.index, h.addr)).filter(|_| top.is_none());
        let mut out: Vec<Option<String>> = hits.iter().map(there).collect();
        let left: Vec<usize> = (0..out.len()).filter(|n| out[*n].is_none()).collect();
        let ask = hits.into_iter().enumerate().filter(|(n, _)| out[*n].is_none()).map(|(_, h)| (h.index, h));
        let what = |hits| What::Show { body: body.into(), now, top, hits };
        let take = |f| if let Found::Texts(l) = f { l.into_iter().map(Some).collect() } else { vec![] };
        let ask = ask.collect();
        left.into_iter().zip(self.each(ask, what, true, take)?).for_each(|(n, t)| out[n] = t);
        Ok(out)
    }

    /// Shows the documents of suggestions, whatever was shown of them as hits of the search.
    pub fn options(&mut self, (body, now): (&str, i64), hits: Vec<Hit>) -> Result<Vec<Option<String>>> {
        let what = |hits| What::Show { body: body.into(), now, top: None, hits };
        let take = |f| if let Found::Texts(l) = f { l.into_iter().map(Some).collect() } else { vec![] };
        self.each(hits.into_iter().map(|h| (h.index, h)).collect(), what, true, take)
    }

    /// In how many documents each of these terms is.
    pub fn terms(&mut self, field: &str, keys: &[Key], among: Option<&Value>, now: i64) -> Result<Vec<u64>> {
        let mut out = vec![0; keys.len()];
        let among = among.map(Value::to_string);
        for (_, f) in self.all(|| What::Terms(field.into(), keys.to_vec(), among.clone(), now), true)? {
            if let Found::Counts(l) = f {
                out.iter_mut().zip(l).for_each(|(a, b)| *a += b);
            }
        }
        Ok(out)
    }

    /// How many documents match, in each part. `again` says whether more will be asked after this.
    pub fn count(
        &mut self,
        q: &Value,
        runtime: Option<&Value>,
        now: i64,
        again: bool,
    ) -> Result<Vec<(usize, u64)>> {
        let (q, runtime) = (q.to_string(), runtime.unwrap_or(&Value::Null).to_string());
        let l = self.all(|| What::Count(q.clone(), runtime.clone(), now), again)?;
        Ok(l.into_iter().flat_map(|(_, f)| if let Found::Matches(l) = f { l } else { vec![] }).collect())
    }

    /// Where the matches of a query are in one part, in the order they were written.
    pub fn written(&mut self, at: usize, q: &Value, max: usize) -> Result<Vec<DocAddress>> {
        let Some(g) = self.far.group_of(at) else { return Ok(vec![]) };
        let l = self.ask(vec![(g, What::Written(at, q.to_string(), max))], true)?;
        self.complete()?;
        Ok(l.into_iter().flat_map(|(_, f)| if let Found::Places(l) = f { l } else { vec![] }).collect())
    }

    /// Reads documents.
    pub fn read(&mut self, l: &[(usize, DocAddress)]) -> Result<Vec<Option<Row>>> {
        self.far.touch();
        let l = l.iter().map(|x| (x.0, *x)).collect();
        let out = self.each(l, What::Read, true, |f| if let Found::Rows(l) = f { l } else { vec![] })?;
        self.complete()?;
        Ok(out)
    }

    /// Reads documents by their ids, given with the part each of them belongs to.
    pub fn get(&mut self, l: Vec<(usize, String)>) -> Result<Vec<Option<Row>>> {
        let l = l.into_iter().map(|x| (x.0, x)).collect();
        let out = self.each(l, What::Get, false, |f| if let Found::Rows(l) = f { l } else { vec![] })?;
        self.complete()?;
        Ok(out)
    }

    /// Runs the first steps of a plan on all parts.
    pub fn table(&mut self, plan: &Plan, q: &Value) -> Result<Vec<Rows>> {
        let q = q.to_string();
        let l = self.all(|| What::Table(plan.clone().into(), q.clone()), false)?;
        self.complete()?;
        Ok(l.into_iter().filter_map(|(_, f)| if let Found::Table(p) = f { Some(p) } else { None }).collect())
    }

    /// How large each part is. Parts of groups that do not answer are missing.
    pub fn stats(&mut self) -> Result<Vec<(usize, Stat)>> {
        let l = self.all(|| What::Stats, false)?;
        Ok(l.into_iter().flat_map(|(_, f)| if let Found::Stats(l) = f { l } else { vec![] }).collect())
    }
}

impl Shards {
    /// Asks one of the nodes that have the data of a group. Returns which one it was.
    fn ask(&self, group: u32, node: Option<&str>, on: On, what: What) -> Result<(String, Answer), EsError> {
        let hub = self.hub.upgrade().ok_or_else(|| unavailable("this node is shutting down"))?;
        let name = halt::own().name().to_string();
        let mut q = Question { group, on, what, alone: false, name };
        if let Some(n) = node {
            return self.ask_all(&hub, vec![n.to_string()], &q);
        }
        let begin = Instant::now();
        let halt = halt::own();
        loop {
            if halt.is_gone() {
                return Err(unavailable("nobody waits for the answer"));
            }
            let nodes = self.copies_of(&hub, group);
            let r = self.ask_all(&hub, nodes, &q);
            if r.is_ok() {
                self.alone.lock().remove(&group);
            }
            let Err(e) = r else { return r };
            if e.status != 503 || q.alone {
                return Err(e);
            }
            // There may be another leader in a moment. If not, something old is better than nothing.
            let long = |t: &Instant| t.elapsed() < Duration::from_secs(30);
            if begin.elapsed() > Duration::from_secs(3) || self.alone.lock().get(&group).is_some_and(long) {
                self.alone.lock().insert(group, Instant::now());
                q.alone = true;
                continue;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Asks one node after the other until one answers.
    fn ask_all(&self, hub: &Cluster, nodes: Vec<String>, q: &Question) -> Result<(String, Answer), EsError> {
        let mut why = format!("no node with data of group {} answers", q.group);
        let mut bytes = None;
        let several = nodes.len() > 1;
        for n in nodes {
            if n == hub.name() {
                match self.serve(hub, q) {
                    Ok(a) => return a.map(|a| (n, a)).map_err(|(s, k, r)| EsError::new(s, known(&k), r)),
                    Err(m) => why = format!("{n}: {m}"),
                }
                continue;
            }
            if several && !self.is_there(hub, &n) {
                why = format!("{n} does not answer");
                continue;
            }
            let bytes = bytes.get_or_insert_with(|| pack(postcard::to_stdvec(q).unwrap_or_default()));
            let (to, name, node) = (self.hub.clone(), q.name.clone(), n.clone());
            halt::own().with(&n, move || {
                if let Some(h) = to.upgrade() {
                    h.tell(&node, "halt", name.as_bytes());
                }
            });
            match hub.ask_group(0, &n, "read", bytes) {
                Ok((200, b)) => {
                    self.seen.lock().insert(n.clone(), Ok(Instant::now()));
                    let a = unpack(&b).and_then(|b| Ok(postcard::from_bytes::<Outcome>(&b)?));
                    match a {
                        Ok(a) => return a.map(|a| (n, a)).map_err(|(s, k, r)| EsError::new(s, known(&k), r)),
                        Err(e) => why = format!("{n}: {e:#}"),
                    }
                }
                Ok((_, m)) => why = format!("{n}: {}", String::from_utf8_lossy(&m)),
                Err(_) => {
                    self.seen.lock().insert(n.clone(), Err(Instant::now()));
                    why = format!("{n} does not answer");
                }
            }
        }
        Err(unavailable(why))
    }

    /// The nodes with the data of a group, the best one to ask first. It is always the same one, so
    /// that what is sorted alike comes in the same order every time.
    fn copies_of(&self, hub: &Cluster, group: u32) -> Vec<String> {
        let mut l = self.nodes_of(group);
        if l.is_empty() {
            return l;
        }
        let turn = (hub.me + group as usize) % l.len();
        l.rotate_left(turn);
        let seen = self.seen.lock();
        let gone = |n: &String| matches!(seen.get(n), Some(Err(t)) if t.elapsed() < SLOW);
        l.sort_by_key(|n| (gone(n), n != hub.name()));
        l
    }

    /// Whether a node still answers. A search may take long, so when nothing came from it for a
    /// while, it gets a question first that never does.
    fn is_there(&self, hub: &Cluster, n: &str) -> bool {
        if matches!(self.seen.lock().get(n), Some(Ok(t)) if t.elapsed() < Duration::from_secs(1)) {
            return true;
        }
        let there = hub.is_there(n);
        let now = Instant::now();
        self.seen.lock().insert(n.to_string(), if there { Ok(now) } else { Err(now) });
        there
    }

    /// Answers another node.
    pub fn answer(&self, b: &[u8]) -> Result<Vec<u8>, String> {
        let hub = self.hub.upgrade().ok_or("is stopping")?;
        let q: Question = unpack(b)
            .and_then(|b| Ok(postcard::from_bytes(&b)?))
            .map_err(|_| "it does not understand the question, is it of another version?".to_string())?;
        let halt = Halt::new(&self.engine.server);
        self.running.lock().entry(q.name.clone()).or_default().push(halt.clone());
        let a = halt.work(|| self.serve(&hub, &q));
        if let std::collections::hash_map::Entry::Occupied(mut l) = self.running.lock().entry(q.name) {
            l.get_mut().retain(|h| !Arc::ptr_eq(h, &halt));
            if l.get().is_empty() {
                l.remove();
            }
        }
        Ok(pack(postcard::to_stdvec(&a?).map_err(|e| e.to_string())?))
    }

    /// Another node does not need what it asked for under this name.
    pub fn halt(&self, name: &str) {
        self.running.lock().get(name).into_iter().flatten().for_each(|h| h.stop());
    }

    /// Answers a question. An error means that another node should.
    fn serve(&self, hub: &Cluster, q: &Question) -> Result<Outcome, String> {
        let fail = |e: anyhow::Error| {
            let e = EsError::of(&e);
            Ok(Err((e.status, e.kind.to_string(), e.reason)))
        };
        let (here, kept) = match &q.on {
            On::Now { need, parts, keep } => {
                let used = self.used(q.group).filter(|u| !u.cluster.is_witness());
                let used = used.ok_or("it does not have the data of this group")?;
                let c = &used.cluster;
                let engine = c.engine().ok_or("it does not have the data of this group")?;
                if !hub.wait_for(*need, Instant::now() + Duration::from_secs(2)) {
                    return Err("it does not know all indices yet".into());
                }
                match c.catch_up() {
                    Fresh::Alone if !q.alone => return Err(format!("group {} has no leader", q.group)),
                    // One that is still empty would find nothing.
                    Fresh::Alone if c.applied() > 0 => {}
                    Fresh::Yes => {}
                    _ => return Err("it does not have all data yet".into()),
                }
                let mut l = Snapshot::on(&self.engine);
                for p in parts {
                    // Without documents there is no part yet.
                    let there = self.engine.index(&p.name).filter(|i| i.uuid == p.uuid);
                    let (Some(idx), Some(part)) = (there, engine.index(&p.uuid)) else { continue };
                    let s = match &q.what {
                        What::Get(_) => part.snapshot(),
                        _ => match part.searcher() {
                            Ok(s) => s,
                            Err(e) => return fail(e),
                        },
                    };
                    let number = idx.groups().and_then(|l| l.iter().position(|g| *g == q.group)).unwrap_or(0);
                    l.add((p.at, number), idx, part, s);
                }
                let l = Arc::new(l);
                (l.clone(), (*keep > 0).then(|| self.keep(l, Duration::from_millis(*keep))))
            }
            On::Kept { id, keep } => {
                let mut all = self.kept.lock();
                let Some(k) = all.get_mut(id) else {
                    let m = format!("No search context found for id [{id}]");
                    return Ok(Err((404, "search_context_missing_exception".into(), m)));
                };
                let here = k.here.clone();
                if *keep == 0 {
                    all.remove(id);
                } else {
                    k.until = k.until.max(Instant::now() + Duration::from_millis(*keep));
                }
                (here, None)
            }
        };
        match find(&here, &q.what) {
            Ok(found) => Ok(Ok(Answer { kept, found })),
            Err(e) => fail(e),
        }
    }

    fn keep(&self, here: Arc<Snapshot>, d: Duration) -> String {
        let id = crate::storage::new_id();
        let mut l = self.kept.lock();
        if l.len() >= MAX_KEPT {
            if let Some(k) = l.iter().min_by_key(|(_, k)| k.until).map(|(k, _)| k.clone()) {
                l.remove(&k);
            }
        }
        l.insert(id.clone(), Kept { until: Instant::now() + d, here });
        id
    }
}

/// Answers a question about parts on this node.
fn find(snap: &Snapshot, what: &What) -> Result<Found> {
    let parse = |body: &str, now: i64| Request::parse_at(&serde_json::from_str(body)?, now);
    Ok(match what {
        What::Nothing => Found::Nothing,
        What::Near(body, now) => Found::Near(search::nearest(snap, &parse(body, *now)?)?),
        What::Search { body, now, near, show } => {
            let (f, texts) = search::run_part(snap, &parse(body, *now)?, near, *show)?;
            Found::Search(f, search::documents(snap)?, texts)
        }
        What::Show { body, now, top, hits } => {
            Found::Texts(search::show(snap, &parse(body, *now)?, *top, hits.clone())?)
        }
        What::Terms(field, keys, among, now) => {
            let among = among.as_deref().map(serde_json::from_str).transpose()?;
            Found::Counts(search::frequencies(snap, field, keys, among.as_ref(), *now)?)
        }
        What::Count(q, runtime, now) => {
            let runtime: Value = serde_json::from_str(runtime)?;
            let runtime = Some(&runtime).filter(|r| !r.is_null());
            Found::Matches(search::counts(snap, &serde_json::from_str(q)?, runtime, *now)?)
        }
        What::All(body, now, limit) => Found::Hits(search::all_hits(snap, &parse(body, *now)?, *limit)?),
        What::Written(at, q, max) => Found::Places(match snap.place(*at) {
            Some(p) => search::written(p, &serde_json::from_str(q)?, *max)?,
            None => vec![],
        }),
        What::Read(l) => {
            let row = |(at, a): &(usize, DocAddress)| snap.place(*at).map(|p| p.row(*a)).transpose();
            Found::Rows(l.iter().map(row).collect::<Result<_>>()?)
        }
        What::Get(l) => {
            let mut out = Vec::with_capacity(l.len());
            for (at, id) in l {
                let doc = snap.place(*at).map(|p| p.data().get(id)).transpose()?.flatten();
                out.push(doc.map(|d| d.row(id)));
            }
            Found::Rows(out)
        }
        What::Suggest(body, now) => Found::Suggest(search::suggestions(snap, &parse(body, *now)?)?),
        What::Table(plan, q) => Found::Table(table::find(snap, plan, &serde_json::from_str(q)?)?),
        What::Stats => {
            let l = snap.here().iter().map(|p| Ok((p.at, Stat::of(p.data())?)));
            Found::Stats(l.collect::<Result<_>>()?)
        }
    })
}

/// What knows about the parts of indices.
pub fn shards(e: &Engine) -> Result<Arc<Shards>, EsError> {
    let hub = e.cluster().ok_or_else(|| unavailable("the parts of this index are in a cluster"))?;
    hub.shards().cloned().ok_or_else(|| unavailable("this node is still starting"))
}

/// How large some indices are, wherever they are. Something that is missing must not look small, or
/// old, so this fails then.
pub fn stats(e: &Engine, l: &[Arc<Idx>]) -> Result<Vec<Stat>> {
    let (l, why) = stats_there(e, l)?;
    why.map_or(Ok(l), |e| Err(e.into()))
}

/// The same, to be looked at. Says why if there is something missing.
pub fn stats_there(e: &Engine, l: &[Arc<Idx>]) -> Result<(Vec<Stat>, Option<EsError>)> {
    let (mut out, mut divided, mut of) = (vec![], vec![], vec![]);
    for (n, i) in l.iter().enumerate() {
        out.push(match i.groups() {
            None => Stat::of(i)?,
            Some(g) => {
                divided.push((of.len(), i.clone()));
                of.extend(g.iter().map(|_| n));
                Stat { missing: g.len(), ..Stat::default() }
            }
        });
    }
    if divided.is_empty() {
        return Ok((out, None));
    }
    let far = Far::new(e, &divided)?;
    let mut v = far.visit();
    v.stats()?.into_iter().for_each(|(at, s)| out[of[at]].add(s));
    Ok((out, v.failures().map(|f| f.1)))
}

/// Reads documents by their ids.
pub fn get(e: &Engine, l: &[(Arc<Idx>, &str)]) -> Result<Vec<Option<Row>>> {
    let mut out = vec![None; l.len()];
    let (mut divided, mut end) = (Vec::<(usize, Arc<Idx>)>::new(), 0);
    let (mut ids, mut places) = (vec![], vec![]);
    for (n, (i, id)) in l.iter().enumerate() {
        let Some(g) = i.groups() else {
            out[n] = i.get(id)?.map(|d| d.row(id));
            continue;
        };
        let first = match divided.iter().find(|d| d.1.uuid == i.uuid) {
            Some(d) => d.0,
            None => {
                divided.push((end, i.clone()));
                end += g.len();
                end - g.len()
            }
        };
        ids.push((first + part_of(id, g.len() as u32) as usize, id.to_string()));
        places.push(n);
    }
    if !ids.is_empty() {
        let far = Far::new(e, &divided)?;
        let rows = far.visit().get(ids)?;
        places.into_iter().zip(rows).for_each(|(n, r)| out[n] = r);
    }
    Ok(out)
}
