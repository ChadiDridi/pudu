//! Reads topics of Kafka as a member of a consumer group.
//!
//! One thread belongs to the group: it says that this member is alive, and commits what is stored. Others
//! read, one for each broker that leads some of the partitions.

use std::collections::BTreeMap;
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::{unpack, Ctx, Source, BATCH};
use crate::event::Event;
use crate::filters::Opts;
use crate::kafka::{crc32c, error_name, In, Link, Meta, Out};
use crate::net::Conn;

/// Which parts of which topics.
type Share = BTreeMap<String, Vec<i32>>;

/// Requests that belong to a group.
const LIST_OFFSETS: i16 = 2;
const COMMIT: i16 = 8;
const COMMITTED: i16 = 9;
const COORDINATOR: i16 = 10;
const JOIN: i16 = 11;
const BEAT: i16 = 12;
const LEAVE: i16 = 13;
const SYNC: i16 = 14;
const FETCH: i16 = 1;

const OUT_OF_RANGE: i16 = 1;
const OLD_GENERATION: i16 = 22;
const UNKNOWN_MEMBER: i16 = 25;
const REBALANCING: i16 = 27;

/// How often everybody is asked whether there are new topics or partitions.
const LOOK_AROUND: Duration = Duration::from_secs(60);
/// The same while one of them is missing.
const LOOK_FOR_MISSING: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq)]
enum Reset {
    Earliest,
    Latest,
    Fail,
}

#[derive(Clone, Copy, PartialEq)]
enum Notes {
    None,
    Basic,
    Headers,
}

pub struct Consumer {
    link: Link,
    topics: Vec<String>,
    pattern: Option<regex::Regex>,
    group: String,
    threads: usize,
    reset: Reset,
    session: i32,
    rebalance: i32,
    beat: Duration,
    wait: i32,
    least: i32,
    most: i32,
    most_each: i32,
    notes: Notes,
}

type Part = (String, i32);

/// A batch that was handed on. It is over when it is stored, and also when it never will be.
struct Open(Arc<Generation>);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The time between joining a group and joining it again.
struct Generation {
    number: i32,
    member: String,
    /// Where to go on reading.
    at: Mutex<BTreeMap<Part, i64>>,
    /// Up to where everything is stored. New since the last commit.
    done: Mutex<BTreeMap<Part, i64>>,
    /// Batches that were handed on and are not stored yet.
    open: AtomicUsize,
    /// Reading has to end, because the group or the leaders change.
    over: AtomicBool,
    moved: AtomicBool,
}

impl Consumer {
    pub fn new(o: &mut Opts) -> Result<Consumer> {
        let topics = o.strs("topics");
        let pattern = match o.str("topics_pattern") {
            Some(p) => Some(regex::Regex::new(&format!("^(?:{p})$")).context("topics_pattern")?),
            None => None,
        };
        // They only say how, not what.
        o.ignore(&[
            "check_crcs",
            "enable_auto_commit",
            "auto_commit_interval_ms",
            "exclude_internal_topics",
            "key_deserializer_class",
            "value_deserializer_class",
            "max_poll_interval_ms",
            "max_poll_records",
            "poll_timeout_ms",
        ]);
        if let Some(a) =
            o.str("partition_assignment_strategy").filter(|a| !a.to_lowercase().contains("range"))
        {
            bail!("partition_assignment_strategy => {a} is not supported, only range");
        }
        if let Some(l) = o.str("isolation_level").filter(|l| l != "read_uncommitted") {
            bail!("isolation_level => {l} is not supported, only read_uncommitted");
        }
        let c = Consumer {
            reset: match o.str("auto_offset_reset").as_deref() {
                Some("earliest" | "smallest" | "beginning") => Reset::Earliest,
                None | Some("latest" | "largest" | "end") => Reset::Latest,
                Some("none") => Reset::Fail,
                Some(r) => bail!("auto_offset_reset => {r}: expected earliest, latest or none"),
            },
            notes: match o.str("decorate_events").as_deref() {
                None | Some("none" | "false") => Notes::None,
                Some("basic" | "true") => Notes::Basic,
                Some("extended") => Notes::Headers,
                Some(d) => bail!("decorate_events => {d}: expected none, basic or extended"),
            },
            group: o.str("group_id").unwrap_or_else(|| "logstash".into()),
            threads: o.num("consumer_threads")?.unwrap_or(1).clamp(1, 64) as usize,
            session: o.num("session_timeout_ms")?.unwrap_or(10_000).clamp(1000, 1_800_000) as i32,
            rebalance: 60_000,
            beat: Duration::from_millis(o.num("heartbeat_interval_ms")?.unwrap_or(3000).max(100) as u64),
            wait: o.num("fetch_max_wait_ms")?.unwrap_or(500).clamp(0, 5000) as i32,
            least: o.num("fetch_min_bytes")?.unwrap_or(1).clamp(1, 1 << 20) as i32,
            // Kafka would send up to 50 MB at once.
            most: o.num("fetch_max_bytes")?.unwrap_or(4 << 20).clamp(1024, 64 << 20) as i32,
            most_each: o.num("max_partition_fetch_bytes")?.unwrap_or(1 << 20).clamp(1024, 64 << 20) as i32,
            topics: if topics.is_empty() && pattern.is_none() { vec!["logstash".into()] } else { topics },
            pattern,
            link: Link::new(o)?,
        };
        ensure!(
            c.pattern.is_none() || c.topics.is_empty(),
            "only one of topics and topics_pattern can be used"
        );
        Ok(c)
    }

    /// The topics that somebody who uses this configuration wants to read.
    fn wanted(&self) -> Result<Vec<String>> {
        let Some(p) = &self.pattern else { return Ok(self.topics.clone()) };
        let all = self.link.describe(None, false, &[])?;
        let l = all.topics.into_iter().filter(|(t, r)| r.is_ok() && !t.starts_with("__") && p.is_match(t));
        Ok(l.map(|t| t.0).collect())
    }

    fn coordinator(&self) -> Result<Conn> {
        let mut o = Out::default();
        o.str(&self.group);
        o.0.push(0);
        let mut last = anyhow::anyhow!("no servers");
        for (h, p) in self.link.servers() {
            let asked =
                self.link.open(h, *p).and_then(|mut c| self.link.call(&mut c, 1, COORDINATOR, 1, &o.0));
            let read = |a: Vec<u8>| -> Result<(String, u16)> {
                let mut i = In(&a);
                i.i32()?;
                let code = i.i16()?;
                i.str()?;
                ensure!(code == 0, "group {}: {}", self.group, error_name(code));
                i.i32()?;
                Ok((i.str()?.context("no coordinator")?, i.i32()? as u16))
            };
            match asked.and_then(read) {
                Ok((h, p)) => return self.link.open(&h, p),
                Err(e) => last = e.context(format!("{h}:{p}")),
            }
        }
        Err(last)
    }

    /// Joins the group. The answer is the number of the generation, and what to read in it.
    fn join(&self, ctx: &Ctx, c: &mut Conn, member: &mut String) -> Result<Option<(i32, Share, bool)>> {
        let wanted = self.wanted()?;
        let mut about = Out::default();
        about.i16(0).i32(wanted.len() as i32);
        for t in &wanted {
            about.str(t);
        }
        about.i32(-1);
        let mut o = Out::default();
        o.str(&self.group).i32(self.session).i32(self.rebalance).str(member).str("consumer");
        o.i32(1).str("range").bytes(&about.0);
        // The answer comes when all the others have joined, or were given up.
        c.tcp().set_read_timeout(Some(Duration::from_millis(self.rebalance as u64 + 15_000)))?;
        let a = self.link.call(c, 2, JOIN, 2, &o.0)?;
        c.tcp().set_read_timeout(Some(crate::net::TIMEOUT))?;
        let mut i = In(&a);
        i.i32()?;
        let code = i.i16()?;
        if code == UNKNOWN_MEMBER {
            member.clear();
            return Ok(None);
        }
        ensure!(code == 0, "cannot join the group {}: {}", self.group, error_name(code));
        let number = i.i32()?;
        i.str()?;
        let leader = i.str()?.unwrap_or_default();
        *member = i.str()?.unwrap_or_default();
        let leads = leader == *member;
        let mut all = BTreeMap::new();
        for _ in 0..i.list()? {
            let id = i.str()?.unwrap_or_default();
            all.insert(id, subscription(i.bytes()?)?);
        }
        let mut o = Out::default();
        o.str(&self.group).i32(number).str(member);
        if leads {
            let mut topics: Vec<String> = all.values().flatten().cloned().collect();
            topics.sort();
            topics.dedup();
            // Those that do not exist yet are made if the brokers are set up to.
            let meta = self.link.describe(Some(&topics), true, &[])?;
            for (t, r) in &meta.topics {
                if let Err(code) = r {
                    ctx.warn(&anyhow::anyhow!("topic {t}: {}", error_name(*code)));
                }
            }
            let shares = share(&all, &meta);
            o.i32(shares.len() as i32);
            for (id, parts) in &shares {
                o.str(id).bytes(&assignment(parts));
            }
        } else {
            o.i32(0);
        }
        let a = self.link.call(c, 3, SYNC, 1, &o.0)?;
        let mut i = In(&a);
        i.i32()?;
        match i.i16()? {
            0 => {}
            REBALANCING => return Ok(None),
            UNKNOWN_MEMBER | OLD_GENERATION => {
                member.clear();
                return Ok(None);
            }
            code => bail!("group {}: {}", self.group, error_name(code)),
        }
        Ok(Some((number, assigned(i.bytes()?)?, leads)))
    }

    /// Up to where the group has read, or where to begin.
    fn positions(&self, c: &mut Conn, mine: &Share, meta: &Meta) -> Result<(BTreeMap<Part, i64>, bool)> {
        let mut o = Out::default();
        o.str(&self.group).i32(mine.len() as i32);
        for (t, l) in mine {
            o.str(t).i32(l.len() as i32);
            for p in l {
                o.i32(*p);
            }
        }
        let a = self.link.call(c, 4, COMMITTED, 2, &o.0)?;
        let mut i = In(&a);
        let (mut at, mut new) = (BTreeMap::new(), Vec::new());
        for _ in 0..i.list()? {
            let t = i.str()?.unwrap_or_default();
            for _ in 0..i.list()? {
                let (p, offset) = (i.i32()?, i.i64()?);
                i.str()?;
                let code = i.i16()?;
                ensure!(code == 0, "{t}/{p}: {}", error_name(code));
                match offset {
                    ..0 => new.push((t.clone(), p)),
                    n => drop(at.insert((t.clone(), p), n)),
                }
            }
        }
        let code = i.i16()?;
        ensure!(code == 0, "group {}: {}", self.group, error_name(code));
        let some = !new.is_empty();
        for (t, p) in new {
            ensure!(
                self.reset != Reset::Fail,
                "the group {} has not read {t}/{p} yet, and auto_offset_reset is none",
                self.group
            );
            let n = self.edge(meta, &t, p, self.reset)?;
            at.insert((t, p), n);
        }
        Ok((at, some))
    }

    /// The first or the next offset of a partition.
    fn edge(&self, meta: &Meta, topic: &str, part: i32, which: Reset) -> Result<i64> {
        let mut c = self.leader(meta, topic, part)?;
        let mut o = Out::default();
        o.i32(-1).i32(1).str(topic).i32(1).i32(part).i64(if which == Reset::Earliest { -2 } else { -1 });
        let a = self.link.call(&mut c, 5, LIST_OFFSETS, 1, &o.0)?;
        let mut i = In(&a);
        ensure!(i.list()? == 1, "unexpected answer");
        i.str()?;
        ensure!(i.list()? == 1, "unexpected answer");
        i.i32()?;
        let code = i.i16()?;
        ensure!(code == 0, "{topic}/{part}: {}", error_name(code));
        i.i64()?;
        i.i64()
    }

    fn leader(&self, meta: &Meta, topic: &str, part: i32) -> Result<Conn> {
        let l = meta.topics.get(topic).and_then(|t| t.as_ref().ok()).and_then(|l| l.get(part as usize));
        let (h, p) =
            l.and_then(|l| meta.brokers.get(l)).with_context(|| format!("{topic}/{part} has no leader"))?;
        self.link.open(h, *p)
    }

    /// Tells the group what is stored. The answer says how the group is, like the one to `alive`.
    fn commit(&self, c: &mut Conn, g: &Generation) -> Result<i16> {
        let done = std::mem::take(&mut *g.done.lock());
        if done.is_empty() {
            return Ok(0);
        }
        let mut topics: BTreeMap<&str, Vec<(i32, i64)>> = BTreeMap::new();
        for ((t, p), n) in &done {
            topics.entry(t).or_default().push((*p, *n));
        }
        let mut o = Out::default();
        o.str(&self.group).i32(g.number).str(&g.member).i64(-1).i32(topics.len() as i32);
        for (t, l) in topics {
            o.str(t).i32(l.len() as i32);
            for (p, n) in l {
                o.i32(p).i64(n).i16(-1);
            }
        }
        let r = self.link.call(c, 6, COMMIT, 2, &o.0).and_then(|a| {
            let mut i = In(&a);
            for _ in 0..i.list()? {
                let t = i.str()?.unwrap_or_default();
                for _ in 0..i.list()? {
                    match (i.i32()?, i.i16()?) {
                        (_, 0) => {}
                        (_, code @ (OLD_GENERATION | UNKNOWN_MEMBER | REBALANCING)) => return Ok(code),
                        (p, code) => bail!("cannot commit {t}/{p}: {}", error_name(code)),
                    }
                }
            }
            Ok(0)
        });
        if !matches!(r, Ok(0)) {
            // Later ones may be there by now.
            let mut d = g.done.lock();
            for (k, n) in done {
                d.entry(k).or_insert(n);
            }
        }
        r
    }

    /// Whether the group goes on as it is.
    fn alive(&self, c: &mut Conn, g: &Generation) -> Result<i16> {
        let mut o = Out::default();
        o.str(&self.group).i32(g.number).str(&g.member);
        let a = self.link.call(c, 7, BEAT, 1, &o.0)?;
        let mut i = In(&a);
        i.i32()?;
        i.i16()
    }

    /// Belongs to the group for as long as nothing changes in it.
    fn generation(&self, ctx: &Arc<Ctx>, member: &mut String) -> Result<()> {
        let mut c = self.coordinator()?;
        let Some((number, mine, leads)) = self.join(ctx, &mut c, member)? else { return Ok(()) };
        let mut meta = Meta::default();
        let topics: Vec<String> = mine.keys().cloned().collect();
        if !mine.is_empty() {
            meta = self.link.describe(Some(&topics), false, &[])?;
        }
        let (at, new) =
            if mine.is_empty() { Default::default() } else { self.positions(&mut c, &mine, &meta)? };
        let g = Arc::new(Generation {
            number,
            member: member.clone(),
            // Without this, what comes before the first commit would be lost if this ended now.
            done: Mutex::new(if new { at.clone() } else { BTreeMap::new() }),
            at: Mutex::new(at),
            open: AtomicUsize::new(0),
            over: AtomicBool::new(false),
            moved: AtomicBool::new(false),
        });
        let mut looked = Instant::now();
        let known = if leads { self.sizes()? } else { Vec::new() };
        let mut again = true;
        let mut fails = 0;
        while again {
            g.moved.store(false, Ordering::Relaxed);
            let mut brokers: BTreeMap<i32, Vec<Part>> = BTreeMap::new();
            for (t, l) in &mine {
                for p in l {
                    let leader = meta.topics.get(t).and_then(|x| x.as_ref().ok()?.get(*p as usize).copied());
                    brokers
                        .entry(leader.filter(|l| meta.brokers.contains_key(l)).unwrap_or(-1))
                        .or_default()
                        .push((t.clone(), *p));
                }
            }
            // Those without a leader have to wait for one.
            let waiting = brokers.remove(&-1).is_some();
            let r = std::thread::scope(|s| -> Result<bool> {
                for (b, parts) in &brokers {
                    let (g, addr) = (&g, &meta.brokers[b]);
                    s.spawn(move || {
                        if let Err(e) = self.read(ctx, g, addr, parts) {
                            if !ctx.stopping() && !g.over.load(Ordering::Relaxed) {
                                ctx.warn(&e.context(format!("{}:{}", addr.0, addr.1)));
                            }
                            g.moved.store(true, Ordering::Relaxed);
                        }
                    });
                }
                let r = self.belong(ctx, &g, &mut c, member, leads.then_some((&known, &mut looked)), waiting);
                if !matches!(r, Ok(true)) {
                    g.over.store(true, Ordering::Relaxed);
                }
                g.moved.store(true, Ordering::Relaxed);
                r
            });
            again = match r {
                Ok(b) => b,
                Err(e) => {
                    self.settle(ctx, &mut c, &g);
                    return Err(e);
                }
            };
            if again {
                fails += 1;
                ctx.pause(Duration::from_millis((200 * fails).min(5000)));
                // While nobody reads, the group has to know that this one is there.
                match self.link.describe(Some(&topics), false, &[]) {
                    Ok(m) => meta = m,
                    Err(e) => ctx.warn(&e),
                }
            }
        }
        self.settle(ctx, &mut c, &g);
        if ctx.stopping() {
            let mut o = Out::default();
            o.str(&self.group).str(member);
            let _ = self.link.call(&mut c, 8, LEAVE, 1, &o.0);
        }
        Ok(())
    }

    /// Waits for what was handed on, and commits it.
    fn settle(&self, ctx: &Ctx, c: &mut Conn, g: &Generation) {
        let t = Instant::now();
        // The others wait, but not for longer than this one may be silent.
        let most = Duration::from_millis(self.session as u64 / 2);
        while g.open.load(Ordering::Acquire) > 0 && t.elapsed() < most {
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Err(e) = self.commit(c, g) {
            if !ctx.stopping() {
                ctx.warn(&e);
            }
        }
    }

    /// The topics there are to read, with the number of their partitions.
    fn sizes(&self) -> Result<Vec<(String, usize)>> {
        let l = self.wanted()?;
        if l.is_empty() {
            return Ok(vec![]);
        }
        let m = self.link.describe(Some(&l), false, &[])?;
        Ok(m.topics.into_iter().map(|(t, l)| (t, l.map_or(0, |l| l.len()))).collect())
    }

    /// What the thread of the group does while others read. True if only the leaders have changed.
    fn belong(
        &self,
        ctx: &Ctx,
        g: &Generation,
        c: &mut Conn,
        member: &mut String,
        mut leads: Option<(&Vec<(String, usize)>, &mut Instant)>,
        waiting: bool,
    ) -> Result<bool> {
        let (mut beat, mut commit, begin) = (Instant::now(), Instant::now(), Instant::now());
        loop {
            if ctx.stopping() {
                return Ok(false);
            }
            if g.moved.load(Ordering::Relaxed) || waiting && begin.elapsed() > Duration::from_secs(1) {
                return Ok(true);
            }
            if commit.elapsed() > Duration::from_secs(1) {
                commit = Instant::now();
                match self.commit(c, g)? {
                    0 => {}
                    // The heartbeat will say so too.
                    _ => beat -= self.beat,
                }
            }
            if beat.elapsed() >= self.beat {
                beat = Instant::now();
                match self.alive(c, g)? {
                    0 => {}
                    REBALANCING => return Ok(false),
                    OLD_GENERATION | UNKNOWN_MEMBER => {
                        member.clear();
                        return Ok(false);
                    }
                    code => bail!("group {}: {}", self.group, error_name(code)),
                }
            }
            if let Some((known, looked)) = &mut leads {
                let missing = known.is_empty() || known.iter().any(|t| t.1 == 0);
                if looked.elapsed() > if missing { LOOK_FOR_MISSING } else { LOOK_AROUND } {
                    **looked = Instant::now();
                    // Joining again shares everything out anew.
                    match self.sizes() {
                        Ok(now) if now != **known => return Ok(false),
                        Ok(_) => {}
                        Err(e) => ctx.warn(&e),
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Reads the partitions that one broker leads.
    fn read(&self, ctx: &Arc<Ctx>, g: &Arc<Generation>, addr: &(String, u16), parts: &[Part]) -> Result<()> {
        let mut c = self.link.open(&addr.0, addr.1)?;
        let mut id = 0;
        let mut first = 0;
        while !ctx.stopping() && !g.moved.load(Ordering::Relaxed) {
            let mut o = Out::default();
            o.i32(-1).i32(self.wait).i32(self.least).i32(self.most);
            o.0.push(0);
            o.i32(0).i32(-1);
            let mut topics: Vec<(&str, Vec<(i32, i64)>)> = Vec::new();
            // Each is the first now and then, because the answer may be full before the last one.
            first = (first + 1) % parts.len();
            for (t, p) in parts[first..].iter().chain(&parts[..first]) {
                let at = g.at.lock()[&(t.clone(), *p)];
                match topics.iter_mut().find(|x| x.0 == t) {
                    Some(x) => x.1.push((*p, at)),
                    None => topics.push((t, vec![(*p, at)])),
                }
            }
            o.i32(topics.len() as i32);
            for (t, l) in &topics {
                o.str(t).i32(l.len() as i32);
                for (p, at) in l {
                    o.i32(*p).i32(-1).i64(*at).i64(-1).i32(self.most_each);
                }
            }
            o.i32(0);
            id += 1;
            let a = self.link.call(&mut c, id, FETCH, 10, &o.0)?;
            let mut i = In(&a);
            i.i32()?;
            let code = i.i16()?;
            ensure!(code == 0, "{}", error_name(code));
            i.i32()?;
            for _ in 0..i.list()? {
                let t = i.str()?.unwrap_or_default();
                for _ in 0..i.list()? {
                    let (p, code) = (i.i32()?, i.i16()?);
                    i.skip(24)?;
                    for _ in 0..i.list()? {
                        i.skip(16)?;
                    }
                    let data = i.bytes()?;
                    let part = (t.clone(), p);
                    match code {
                        0 => {}
                        OUT_OF_RANGE => {
                            // The oldest messages were deleted before they were read.
                            let was = g.at.lock()[&part];
                            ensure!(
                                self.reset != Reset::Fail,
                                "{t}/{p}: offset {was} is gone, and auto_offset_reset is none"
                            );
                            let meta = self.link.describe(Some(std::slice::from_ref(&t)), false, &[])?;
                            let n = self.edge(&meta, &t, p, self.reset)?;
                            ctx.warn(&anyhow::anyhow!("{t}/{p}: offset {was} is gone, going on at {n}"));
                            g.at.lock().insert(part, n);
                            continue;
                        }
                        code => bail!("{t}/{p}: {}", error_name(code)),
                    }
                    if !self.hand_on(ctx, g, part, data)? {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// Hands on the messages of a partition. False if the server stops.
    fn hand_on(&self, ctx: &Arc<Ctx>, g: &Arc<Generation>, part: Part, data: &[u8]) -> Result<bool> {
        let from = g.at.lock()[&part];
        let mut next = from;
        let mut events = Vec::new();
        let mut rest = data;
        let send = |events: Vec<Event>, next: i64| -> bool {
            g.open.fetch_add(1, Ordering::AcqRel);
            let (open, part) = (Open(g.clone()), part.clone());
            let ack = move || {
                open.0.done.lock().insert(part, next);
            };
            ctx.send(events, Some(Box::new(ack)))
        };
        while let Some((records, after, end)) =
            batch(rest).with_context(|| format!("{}/{}", part.0, part.1))?
        {
            rest = after;
            for r in records {
                if r.offset < from {
                    continue;
                }
                let Some(v) = r.value else { continue };
                let new = ctx.codec.whole(String::from_utf8_lossy(v.as_slice()).into_owned());
                events.extend(
                    new.into_iter()
                        .map(|e| self.annotate(e, &part, r.offset, r.time, r.key.as_deref(), &r.headers)),
                );
            }
            next = next.max(end);
            if events.len() >= BATCH {
                g.at.lock().insert(part.clone(), next);
                if !send(std::mem::take(&mut events), next) {
                    return Ok(false);
                }
            }
        }
        if next > from && g.at.lock().insert(part.clone(), next) != Some(next) {
            // Also if there is nothing in it but the marks of a transaction.
            return Ok(send(events, next));
        }
        Ok(true)
    }

    fn annotate(
        &self,
        mut e: Event,
        part: &Part,
        offset: i64,
        time: i64,
        key: Option<&[u8]>,
        headers: &[(String, Option<Vec<u8>>)],
    ) -> Event {
        if self.notes == Notes::None {
            return e;
        }
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let mut k = json!({
            "topic": part.0, "consumer_group": self.group, "partition": part.1, "offset": offset,
            "timestamp": time, "key": key.map(text)
        });
        if self.notes == Notes::Headers {
            let h: Map<String, Value> =
                headers.iter().map(|(k, v)| (k.clone(), json!(v.as_deref().map(text)))).collect();
            k["headers"] = h.into();
        }
        e.meta.insert("kafka".into(), k);
        e
    }

    fn member(&self, ctx: &Arc<Ctx>) {
        let mut member = String::new();
        let mut wait = 1;
        while !ctx.stopping() {
            let t = Instant::now();
            match self.generation(ctx, &mut member) {
                Ok(()) => wait = 1,
                Err(e) => {
                    if ctx.stopping() {
                        return;
                    }
                    if t.elapsed() > Duration::from_secs(60) {
                        wait = 1;
                    }
                    ctx.warn(&e.context(format!("trying again in {wait} s")));
                    ctx.pause(Duration::from_secs(wait));
                    wait = (wait * 2).min(30);
                }
            }
        }
    }
}

impl Source for Consumer {
    fn identity(&self) -> String {
        self.group.clone()
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        std::thread::scope(|s| {
            for _ in 1..self.threads {
                s.spawn(|| self.member(&ctx));
            }
            self.member(&ctx);
        });
    }
}

/// The topics that a member wants.
fn subscription(b: &[u8]) -> Result<Vec<String>> {
    let mut i = In(b);
    i.i16()?;
    (0..i.list()?).map(|_| Ok(i.str()?.unwrap_or_default())).collect()
}

fn assignment(parts: &Share) -> Vec<u8> {
    let mut o = Out::default();
    o.i16(0).i32(parts.len() as i32);
    for (t, l) in parts {
        o.str(t).i32(l.len() as i32);
        for p in l {
            o.i32(*p);
        }
    }
    o.i32(-1);
    o.0
}

fn assigned(b: &[u8]) -> Result<Share> {
    let mut out = BTreeMap::new();
    if b.is_empty() {
        return Ok(out);
    }
    let mut i = In(b);
    i.i16()?;
    for _ in 0..i.list()? {
        let t = i.str()?.unwrap_or_default();
        let l = (0..i.list()?).map(|_| i.i32()).collect::<Result<Vec<i32>>>()?;
        if !l.is_empty() {
            out.insert(t, l);
        }
    }
    Ok(out)
}

/// Shares partitions out like the assignor "range" of the Java client: of each topic, everybody gets
/// some that follow each other.
fn share(all: &BTreeMap<String, Vec<String>>, meta: &Meta) -> BTreeMap<String, Share> {
    let mut out: BTreeMap<String, Share> = all.keys().map(|m| (m.clone(), BTreeMap::new())).collect();
    for (t, l) in &meta.topics {
        let Ok(l) = l else { continue };
        let who: Vec<&String> = all.iter().filter(|(_, w)| w.contains(t)).map(|m| m.0).collect();
        if who.is_empty() {
            continue;
        }
        let (each, more) = (l.len() / who.len(), l.len() % who.len());
        let mut p = 0;
        for (n, m) in who.into_iter().enumerate() {
            let k = each + usize::from(n < more);
            if k > 0 {
                out.get_mut(m).unwrap().insert(t.clone(), (p..p + k).map(|p| p as i32).collect());
            }
            p += k;
        }
    }
    out
}

struct Record {
    offset: i64,
    time: i64,
    key: Option<Vec<u8>>,
    value: Option<Vec<u8>>,
    headers: Vec<(String, Option<Vec<u8>>)>,
}

/// The first batch of an answer, what comes after it, and the offset after its last message. `None` if
/// there is not a whole one.
#[allow(clippy::type_complexity)]
fn batch(b: &[u8]) -> Result<Option<(Vec<Record>, &[u8], i64)>> {
    let mut i = In(b);
    if b.len() < 17 {
        return Ok(None);
    }
    let base = i.i64()?;
    let len = i.i32()?;
    ensure!(len > 9, "a broken batch");
    let Ok(body) = i.slice(len as usize) else { return Ok(None) };
    let after = i.0;
    let mut i = In(body);
    i.i32()?;
    let [magic] = i.take()?;
    ensure!(magic == 2, "messages in the format from before Kafka 0.11 are not supported");
    let sum = i.i32()? as u32;
    ensure!(crc32c(i.0) == sum, "a batch at offset {base} is broken: wrong checksum");
    let flags = i.i16()?;
    let end = base + i64::from(i.i32()?) + 1;
    let (first, last) = (i.i64()?, i.i64()?);
    i.skip(14)?;
    let n = i.list()?;
    if flags & 32 != 0 {
        // Says how a transaction ended.
        return Ok(Some((vec![], after, end)));
    }
    let plain;
    let body = match flags & 7 {
        0 => i.0,
        1 => {
            let mut v = Vec::new();
            flate2::read::MultiGzDecoder::new(i.0).read_to_end(&mut v)?;
            plain = v;
            &plain
        }
        2 => {
            plain = unpack::snappy(i.0)?;
            &plain
        }
        3 => {
            plain = unpack::lz4(i.0)?;
            &plain
        }
        4 => {
            plain = zstd::decode_all(i.0)?;
            &plain
        }
        k => bail!("unknown compression {k}"),
    };
    let mut i = In(body);
    let mut out = Vec::with_capacity(n.min(body.len() / 7));
    for _ in 0..n {
        let len = i.varint()?.max(0) as usize;
        let mut r = In(i.slice(len)?);
        r.skip(1)?;
        let time = first + r.varint()?;
        let offset = base + r.varint()?;
        let bytes = |r: &mut In| -> Result<Option<Vec<u8>>> {
            match r.varint()? {
                ..0 => Ok(None),
                n => Ok(Some(r.slice(n as usize)?.to_vec())),
            }
        };
        let (key, value) = (bytes(&mut r)?, bytes(&mut r)?);
        let mut headers = Vec::new();
        for _ in 0..r.varint()?.max(0) {
            let k = bytes(&mut r)?.unwrap_or_default();
            headers.push((String::from_utf8_lossy(&k).into_owned(), bytes(&mut r)?));
        }
        // The broker may have put its own time on them.
        out.push(Record { offset, time: if flags & 8 != 0 { last } else { time }, key, value, headers });
    }
    Ok(Some((out, after, end)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares() {
        let who = |l: &[(&str, &[&str])]| -> BTreeMap<String, Vec<String>> {
            l.iter().map(|(m, t)| (m.to_string(), t.iter().map(|t| t.to_string()).collect())).collect()
        };
        let mut meta = Meta::default();
        meta.topics.insert("x".into(), Ok(vec![0; 5]));
        meta.topics.insert("y".into(), Ok(vec![0; 1]));
        meta.topics.insert("z".into(), Err(3));
        let s = share(&who(&[("a", &["x", "y"]), ("b", &["x", "z"]), ("c", &["y"])]), &meta);
        assert_eq!(s["a"], BTreeMap::from([("x".into(), vec![0, 1, 2]), ("y".into(), vec![0])]));
        assert_eq!(s["b"], BTreeMap::from([("x".into(), vec![3, 4])]));
        assert!(s["c"].is_empty());
        for p in s.values() {
            assert_eq!(assigned(&assignment(p)).unwrap(), *p);
        }
        assert!(assigned(&[]).unwrap().is_empty());
    }

    #[test]
    fn broken_batches() {
        assert!(batch(&[]).unwrap().is_none());
        // Only a part of it has come.
        let mut b = vec![0; 8];
        b.extend(100i32.to_be_bytes());
        b.extend([0; 20]);
        assert!(batch(&b).unwrap().is_none());
        let mut b = vec![0; 8];
        b.extend(49i32.to_be_bytes());
        b.extend([0; 4]);
        b.push(2);
        b.extend([0; 44]);
        let e = batch(&b).err().unwrap();
        assert!(e.to_string().contains("checksum"), "{e}");
        b[16] = 1;
        assert!(batch(&b).err().unwrap().to_string().contains("0.11"));
    }
}
