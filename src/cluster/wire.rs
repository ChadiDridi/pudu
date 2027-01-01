//! How messages, writes and their results are written down.

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde_json::Value;

use super::raft::{Ballot, Entry, Members, Msg, Reply};
use crate::entry::LEVEL;
use crate::error::EsError;
use crate::storage::{blocks, Check, Done, Op, Outcome};
use crate::wal::Stamp;

/// What an entry does. An entry without data does nothing.
pub enum Change {
    Docs(Vec<Docs>),
    Request(Request),
    /// For a group of nodes: something to do with parts of indices.
    Parts(Vec<PartWork>),
    /// Fields that came with documents of some parts.
    Learn(Vec<Learn>),
    /// Something about the groups, see `shards::accept`.
    Plan(Vec<u8>),
}

/// Something to do with a part of an index.
pub struct PartWork {
    /// Of the index.
    pub uuid: String,
    pub part: u32,
    /// Of the settings and the mapping that the sender goes by. An older part cannot do this.
    pub version: u64,
    /// What there is to know about the index, for parts that do not.
    pub about: Option<Value>,
    pub work: Work,
}

pub enum Work {
    Write {
        ops: Vec<Op>,
        refresh: bool,
        /// Do not wait for the index to learn about new fields.
        last: bool,
    },
    /// Deletes what matches a query.
    Delete(Value),
    Refresh,
    Merge,
    /// The index is gone.
    Drop,
    /// It was closed, or something was blocked. The part has nothing to do but to know that from now on.
    Know,
}

pub struct Learn {
    pub index: String,
    pub uuid: String,
    pub fields: Vec<(String, Value)>,
}

/// What became of some work.
#[derive(Debug, Clone, PartialEq)]
pub enum PartAnswer {
    /// The part does not know enough about its index, or is not there. Nothing was done.
    Stale,
    /// See `storage::Wrote`.
    Wrote {
        done: Vec<Result<Done, EsError>>,
        news: Vec<(String, Value)>,
    },
    Count(u64),
    Failed(EsError),
}

/// Writes to one index.
pub struct Docs {
    pub index: String,
    pub refresh: bool,
    pub ops: Vec<Op>,
}

/// An API request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Request {
    pub method: String,
    pub path: Vec<String>,
    pub params: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

/// The answer to a request.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub json: bool,
    pub body: Vec<u8>,
}

/// The index that was written to, and what became of each write. Or why nothing was written.
pub type Written = Result<(String, Vec<Result<Done, EsError>>), EsError>;

pub enum Answer {
    Docs(Vec<Written>),
    Response(Response),
    Parts(Vec<PartAnswer>),
}

#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    pub fn num(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.num(b.len() as u64);
        self.0.extend_from_slice(b);
    }

    fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    fn error(&mut self, e: &EsError) {
        self.num(e.status as u64);
        self.str(e.kind);
        self.str(&e.reason);
    }

    fn check(&mut self, c: &Check) {
        let flags = u8::from(c.seq.is_some()) | u8::from(c.external.is_some()) << 1;
        self.u8(flags | u8::from(c.external.is_some_and(|e| e.1)) << 2);
        if let Some(s) = c.seq {
            self.num(s);
        }
        if let Some(e) = c.external {
            self.num(e.0);
        }
    }

    fn json(&mut self, v: &Value) {
        self.str(&v.to_string());
    }

    /// Nodes that understand less than level 9 are not told about routings, which they do not keep.
    fn ops(&mut self, l: &[Op], level: u64) {
        self.num(l.len() as u64);
        for op in l {
            let routing = op.routing().filter(|_| level >= 9);
            match op {
                Op::Index { id, source, create, check, .. } => {
                    let routed = u8::from(routing.is_some()) << 3;
                    self.u8(u8::from(*create) | u8::from(id.is_some()) << 1 | routed);
                    id.iter().for_each(|i| self.str(i));
                    routing.iter().for_each(|r| self.str(r));
                    self.check(check);
                    self.str(source);
                }
                Op::Update { id, body, check, moves, .. } => {
                    self.u8(if routing.is_none() { 4 } else { 6 + u8::from(*moves) });
                    self.str(id);
                    routing.iter().for_each(|r| self.str(r));
                    self.check(check);
                    self.json(body);
                }
                // It is in the right place already.
                Op::Delete { id, check, .. } => {
                    self.u8(5);
                    self.str(id);
                    self.check(check);
                }
            }
        }
    }

    fn done(&mut self, l: &[Result<Done, EsError>]) {
        self.num(l.len() as u64);
        for r in l {
            match r {
                Err(e) => {
                    self.u8(9);
                    self.error(e);
                }
                Ok(d) => {
                    self.u8(OUTCOMES.iter().position(|x| *x == d.outcome).unwrap() as u8);
                    self.str(&d.id);
                    self.num(d.stamp.seq);
                    self.num(d.stamp.version);
                }
            }
        }
    }

    fn fields(&mut self, l: &[(String, Value)]) {
        self.num(l.len() as u64);
        for (path, def) in l {
            self.str(path);
            self.json(def);
        }
    }
}

pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    fn u8(&mut self) -> Result<u8> {
        let (a, rest) = self.0.split_first().context("the message is cut off")?;
        self.0 = rest;
        Ok(*a)
    }

    pub fn num(&mut self) -> Result<u64> {
        let (mut v, mut shift) = (0, 0);
        loop {
            let b = self.u8()?;
            v |= u64::from(b & 0x7f) << shift;
            if b < 0x80 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                bail!("a number in the message is too long");
            }
        }
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.num()? as usize;
        if n > self.0.len() {
            bail!("the message is cut off");
        }
        let (a, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(a)
    }

    fn str(&mut self) -> Result<String> {
        Ok(std::str::from_utf8(self.bytes()?)?.to_string())
    }

    fn list<T>(&mut self, f: impl Fn(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.num()? as usize;
        let mut out = Vec::with_capacity(n.min(self.0.len()));
        for _ in 0..n {
            out.push(f(self)?);
        }
        Ok(out)
    }

    fn error(&mut self) -> Result<EsError> {
        let status = self.num()? as u16;
        Ok(EsError::new(status, known(&self.str()?), self.str()?))
    }

    fn check(&mut self) -> Result<Check> {
        let f = self.u8()?;
        let seq = (f & 1 > 0).then(|| self.num()).transpose()?;
        let external = (f & 2 > 0).then(|| self.num()).transpose()?.map(|v| (v, f & 4 > 0));
        Ok(Check { seq, external })
    }

    fn json(&mut self) -> Result<Value> {
        Ok(serde_json::from_slice(self.bytes()?)?)
    }

    fn ops(&mut self) -> Result<Vec<Op>> {
        self.list(|i| {
            Ok(match i.u8()? {
                f @ (4 | 6 | 7) => {
                    let id = i.str()?;
                    let routing = (f > 4).then(|| i.str()).transpose()?;
                    let check = i.check()?;
                    Op::Update { id, body: i.json()?, check, routing, moves: f == 7 }
                }
                5 => Op::Delete { id: i.str()?, check: i.check()?, routing: None },
                f if f & !11 == 0 => {
                    let id = (f & 2 > 0).then(|| i.str()).transpose()?;
                    let routing = (f & 8 > 0).then(|| i.str()).transpose()?;
                    Op::Index { id, create: f & 1 > 0, check: i.check()?, source: i.str()?, routing }
                }
                f => bail!("unknown write {f}: is this node older than the leader?"),
            })
        })
    }

    fn done(&mut self) -> Result<Vec<Result<Done, EsError>>> {
        self.list(|i| {
            let k = i.u8()?;
            if k == 9 {
                return Ok(Err(i.error()?));
            }
            let outcome = *OUTCOMES.get(k as usize).context("unknown outcome")?;
            let id = i.str()?;
            Ok(Ok(Done { id, outcome, stamp: Stamp { seq: i.num()?, version: i.num()? }, place: None }))
        })
    }

    fn fields(&mut self) -> Result<Vec<(String, Value)>> {
        self.list(|i| Ok((i.str()?, i.json()?)))
    }
}

/// Names of errors are part of the program, and there are few of them.
pub fn known(s: &str) -> &'static str {
    static ALL: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut l = ALL.get_or_init(Default::default).lock();
    if let Some(k) = l.get(s) {
        return k;
    }
    let k: &'static str = Box::leak(s.to_string().into_boxed_str());
    l.insert(k);
    k
}

/// Logs shrink to a fifth, which counts for the disk and the network alike.
pub fn pack(b: Vec<u8>) -> Vec<u8> {
    if b.len() > 512 {
        if let Ok(mut z) = zstd::bulk::compress(&b, 1) {
            if z.len() < b.len() {
                z.insert(0, 1);
                z.extend_from_slice(&(b.len() as u32).to_le_bytes());
                return z;
            }
        }
    }
    let mut out = Vec::with_capacity(b.len() + 1);
    out.push(0);
    out.extend_from_slice(&b);
    out
}

pub fn unpack(b: &[u8]) -> Result<std::borrow::Cow<'_, [u8]>> {
    unpack_most(b, usize::MAX)
}

/// The same, if it does not get larger than that.
pub fn unpack_most(b: &[u8], most: usize) -> Result<std::borrow::Cow<'_, [u8]>> {
    match b.split_first() {
        Some((0, rest)) => Ok(rest.into()),
        Some((1, rest)) if rest.len() > 4 => {
            let (z, n) = rest.split_at(rest.len() - 4);
            let n = u32::from_le_bytes(n.try_into().unwrap()) as usize;
            if n > most {
                bail!("the message is too large");
            }
            Ok(zstd::bulk::decompress(z, n)?.into())
        }
        _ => bail!("the message cannot be unpacked"),
    }
}

/// Added to the first byte of a change for every level since the first one.
const STEP: u8 = 16;

impl Change {
    /// Writes it down for nodes that understand `level`, see `entry::LEVEL`.
    pub fn encode(&self, level: u64) -> Vec<u8> {
        let mut o = Out::default();
        self.write(&mut o, level);
        o.0[0] += STEP * (level.clamp(1, LEVEL) - 1) as u8;
        pack(o.0)
    }

    fn write(&self, o: &mut Out, level: u64) {
        match self {
            Change::Docs(l) => {
                o.u8(1);
                o.num(l.len() as u64);
                for d in l {
                    o.str(&d.index);
                    o.u8(d.refresh.into());
                    o.ops(&d.ops, level);
                }
            }
            Change::Request(r) => {
                o.u8(2);
                r.write(o);
            }
            Change::Parts(l) => {
                o.u8(3);
                o.num(l.len() as u64);
                for p in l {
                    o.str(&p.uuid);
                    o.num(p.part.into());
                    o.num(p.version);
                    o.u8(p.about.is_some().into());
                    p.about.iter().for_each(|a| o.json(a));
                    match &p.work {
                        Work::Write { ops, refresh, last } => {
                            o.u8(1);
                            o.u8(u8::from(*refresh) | u8::from(*last) << 1);
                            o.ops(ops, level);
                        }
                        Work::Delete(q) => {
                            o.u8(2);
                            o.json(q);
                        }
                        Work::Refresh => o.u8(3),
                        Work::Merge => o.u8(4),
                        Work::Drop => o.u8(5),
                        // Older ones would not understand it. They just wait for what came before.
                        Work::Know => o.u8(if level < blocks::SINCE { 3 } else { 6 }),
                    }
                }
            }
            Change::Learn(l) => {
                o.u8(4);
                o.num(l.len() as u64);
                for n in l {
                    o.str(&n.index);
                    o.str(&n.uuid);
                    o.fields(&n.fields);
                }
            }
            Change::Plan(b) => {
                o.u8(5);
                o.bytes(b);
            }
        }
    }

    /// Also returns the level it was written for.
    pub fn decode(b: &[u8]) -> Result<(Change, u64)> {
        let b = unpack(b)?;
        let mut i = In(&b);
        let first = i.u8()?;
        let c = match first % STEP {
            1 => Change::Docs(i.list(|i| Ok(Docs { index: i.str()?, refresh: i.u8()? > 0, ops: i.ops()? }))?),
            2 => Change::Request(Request::read(&mut i)?),
            3 => Change::Parts(i.list(|i| {
                Ok(PartWork {
                    uuid: i.str()?,
                    part: i.num()? as u32,
                    version: i.num()?,
                    about: (i.u8()? > 0).then(|| i.json()).transpose()?,
                    work: match i.u8()? {
                        1 => {
                            let f = i.u8()?;
                            Work::Write { refresh: f & 1 > 0, last: f & 2 > 0, ops: i.ops()? }
                        }
                        2 => Work::Delete(i.json()?),
                        3 => Work::Refresh,
                        4 => Work::Merge,
                        5 => Work::Drop,
                        6 => Work::Know,
                        f => bail!("unknown work {f}: is this node older than the leader?"),
                    },
                })
            })?),
            4 => {
                Change::Learn(i.list(|i| Ok(Learn { index: i.str()?, uuid: i.str()?, fields: i.fields()? }))?)
            }
            5 => Change::Plan(i.bytes()?.to_vec()),
            f => bail!("unknown entry {f}: is this node older than the leader?"),
        };
        Ok((c, 1 + u64::from(first / STEP)))
    }
}

impl Request {
    fn write(&self, o: &mut Out) {
        o.str(&self.method);
        o.num(self.path.len() as u64);
        self.path.iter().for_each(|p| o.str(p));
        o.num(self.params.len() as u64);
        self.params.iter().for_each(|(k, v)| {
            o.str(k);
            o.str(v);
        });
        o.bytes(&self.body);
    }

    fn read(i: &mut In) -> Result<Request> {
        Ok(Request {
            method: i.str()?,
            path: i.list(|i| i.str())?,
            params: i.list(|i| Ok((i.str()?, i.str()?)))?.into_iter().collect(),
            body: i.bytes()?.to_vec(),
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        self.write(&mut o);
        pack(o.0)
    }

    pub fn decode(b: &[u8]) -> Result<Request> {
        Request::read(&mut In(&unpack(b)?))
    }
}

const OUTCOMES: [Outcome; 5] =
    [Outcome::Created, Outcome::Updated, Outcome::Deleted, Outcome::NotFound, Outcome::Noop];

impl Answer {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        match self {
            Answer::Response(r) => {
                o.u8(1);
                o.num(r.status as u64);
                o.u8(r.json.into());
                o.bytes(&r.body);
            }
            Answer::Docs(l) => {
                o.u8(2);
                o.num(l.len() as u64);
                for w in l {
                    match w {
                        Err(e) => {
                            o.u8(0);
                            o.error(e);
                        }
                        Ok((index, l)) => {
                            o.u8(1);
                            o.str(index);
                            o.done(l);
                        }
                    }
                }
            }
            Answer::Parts(l) => {
                o.u8(3);
                o.num(l.len() as u64);
                for a in l {
                    match a {
                        PartAnswer::Stale => o.u8(0),
                        PartAnswer::Wrote { done, news } => {
                            o.u8(1);
                            o.done(done);
                            o.fields(news);
                        }
                        PartAnswer::Count(n) => {
                            o.u8(2);
                            o.num(*n);
                        }
                        PartAnswer::Failed(e) => {
                            o.u8(3);
                            o.error(e);
                        }
                    }
                }
            }
        }
        pack(o.0)
    }

    pub fn decode(b: &[u8]) -> Result<Answer> {
        let b = unpack(b)?;
        let mut i = In(&b);
        Ok(match i.u8()? {
            1 => Answer::Response(Response {
                status: i.num()? as u16,
                json: i.u8()? > 0,
                body: i.bytes()?.to_vec(),
            }),
            2 => Answer::Docs(i.list(|i| {
                if i.u8()? == 0 {
                    return Ok(Err(i.error()?));
                }
                Ok(Ok((i.str()?, i.done()?)))
            })?),
            3 => Answer::Parts(i.list(|i| {
                Ok(match i.u8()? {
                    0 => PartAnswer::Stale,
                    1 => PartAnswer::Wrote { done: i.done()?, news: i.fields()? },
                    2 => PartAnswer::Count(i.num()?),
                    3 => PartAnswer::Failed(i.error()?),
                    f => bail!("unknown answer {f}"),
                })
            })?),
            f => bail!("unknown answer {f}"),
        })
    }
}

impl Msg {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        match self {
            Msg::Vote { term, pre, last, first } => {
                o.u8(1);
                [*term, last.0, last.1].into_iter().for_each(|n| o.num(n));
                o.u8(u8::from(*pre) | u8::from(*first) << 1);
            }
            Msg::Append { term, prev, commit, sure, witness, entries } => {
                o.u8(2);
                [*term, prev.0, prev.1, *commit].into_iter().for_each(|n| o.num(n));
                o.u8(u8::from(*sure) | u8::from(*witness) << 1);
                o.num(entries.len() as u64);
                for e in entries {
                    [e.index, e.term, e.time as u64].into_iter().for_each(|n| o.num(n));
                    // Packed already.
                    o.bytes(&e.data);
                }
            }
            Msg::Snapshot { term, last, name, members } => {
                o.u8(3);
                [*term, last.0, last.1].into_iter().for_each(|n| o.num(n));
                o.str(name);
                o.num(members.0);
                o.bytes(&members.1.entry());
            }
            Msg::Go { term } => {
                o.u8(4);
                o.num(*term);
            }
        }
        o.0
    }

    pub fn decode(b: &[u8]) -> Result<Msg> {
        let mut i = In(b);
        Ok(match i.u8()? {
            1 => {
                let (term, last) = (i.num()?, (i.num()?, i.num()?));
                let f = i.u8()?;
                Msg::Vote { term, pre: f & 1 > 0, last, first: f & 2 > 0 }
            }
            2 => {
                let (term, prev, commit, f) = (i.num()?, (i.num()?, i.num()?), i.num()?, i.u8()?);
                let entries = i.list(|i| {
                    let (index, term, time) = (i.num()?, i.num()?, i.num()? as i64);
                    Ok(Entry { index, term, time, data: i.bytes()?.to_vec() })
                })?;
                Msg::Append { term, prev, commit, sure: f & 1 > 0, witness: f & 2 > 0, entries }
            }
            3 => {
                let (term, last, name) = (i.num()?, (i.num()?, i.num()?), i.str()?);
                // Version 0.2 did not say who takes part, because it was always everybody.
                let members = match i.0.is_empty() {
                    true => (0, Members::default()),
                    false => (i.num()?, Members::parse(i.bytes()?).context("not a list of nodes")?),
                };
                Msg::Snapshot { term, last, name, members }
            }
            4 => Msg::Go { term: i.num()? },
            f => bail!("unknown message {f}"),
        })
    }
}

const BALLOTS: [Ballot; 4] = [Ballot::Yes, Ballot::No, Ballot::Found, Ballot::Abstain];

impl Reply {
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Out::default();
        match self {
            Reply::Vote { term, pre, ballot } => {
                o.u8(1);
                o.num(*term);
                o.u8((*pre).into());
                o.u8(BALLOTS.iter().position(|b| b == ballot).unwrap() as u8);
            }
            Reply::Append { term, ok, index, witness, joined } => {
                o.u8(2);
                o.num(*term);
                o.u8(u8::from(*ok) | u8::from(*witness) << 1 | u8::from(*joined) << 2);
                o.num(*index);
            }
            Reply::Busy { term } => {
                o.u8(3);
                o.num(*term);
            }
        }
        o.0
    }

    pub fn decode(b: &[u8]) -> Result<Reply> {
        let mut i = In(b);
        Ok(match i.u8()? {
            1 => {
                let (term, pre) = (i.num()?, i.u8()? > 0);
                Reply::Vote { term, pre, ballot: *BALLOTS.get(i.u8()? as usize).context("unknown ballot")? }
            }
            2 => {
                let (term, f) = (i.num()?, i.u8()?);
                let (witness, joined) = (f & 2 > 0, f & 4 > 0);
                Reply::Append { term, ok: f & 1 > 0, index: i.num()?, witness, joined }
            }
            3 => Reply::Busy { term: i.num()? },
            f => bail!("unknown reply {f}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn everything_comes_back() {
        let check = Check { seq: Some(300), external: None };
        let ext = Check { seq: None, external: Some((7, true)) };
        let long = "x".repeat(2000);
        let update = |routing: Option<&str>, moves| Op::Update {
            id: "u".into(),
            body: json!({"doc": {"a": 1.5}}),
            check,
            routing: routing.map(String::from),
            moves,
        };
        let c = Change::Docs(vec![
            Docs {
                index: "a".into(),
                refresh: true,
                ops: vec![
                    Op::Index {
                        id: None,
                        source: "{}".into(),
                        create: true,
                        check: Check::default(),
                        routing: None,
                    },
                    Op::Index {
                        id: Some("ü".into()),
                        source: long.clone(),
                        create: false,
                        check: ext,
                        routing: Some("é".into()),
                    },
                    update(None, false),
                    Op::Delete { id: "d".into(), check, routing: Some("r".into()) },
                    update(Some("r"), false),
                    update(Some("s"), true),
                ],
            },
            Docs { index: "b".into(), refresh: false, ops: vec![] },
        ]);
        let b = c.encode(LEVEL);
        assert!(b.len() < 250);
        let (Change::Docs(l), LEVEL) = Change::decode(&b).unwrap() else { panic!() };
        assert_eq!((l.len(), l[0].index.as_str(), l[0].refresh, l[1].ops.len()), (2, "a", true, 0));
        assert!(matches!(&l[0].ops[0], Op::Index { id: None, create: true, .. }));
        assert!(matches!(&l[0].ops[1], Op::Index { id: Some(i), source, create: false, check, .. }
            if i == "ü" && *source == long && *check == ext));
        let routings = |l: &[Op]| l.iter().map(|o| o.routing().map(String::from)).collect::<Vec<_>>();
        let r = |s: &str| Some(s.to_string());
        assert_eq!(routings(&l[0].ops), [None, r("é"), None, None, r("r"), r("s")]);
        let moves = |o: &Op| matches!(o, Op::Update { moves: true, .. });
        assert_eq!(l[0].ops.iter().map(moves).collect::<Vec<_>>(), [false, false, false, false, false, true]);
        // Older nodes do not know of routings, and would not understand it.
        let (Change::Docs(l), 8) = Change::decode(&c.encode(8)).unwrap() else { panic!() };
        assert_eq!(routings(&l[0].ops), [const { None }; 6]);
        assert_eq!(l[0].ops[1].id(), Some("ü"));
        assert!(
            matches!(&l[0].ops[2], Op::Update { body, check: c, .. } if body["doc"]["a"] == 1.5 && *c == check)
        );
        assert!(matches!(&l[0].ops[3], Op::Delete { id, .. } if id == "d"));
        assert!(Change::decode(&b[..b.len() - 9]).is_err() && Change::decode(b"").is_err());

        let r = Request {
            method: "PUT".into(),
            path: vec!["a b".into(), "_mapping".into()],
            params: [("x".into(), "1".into())].into(),
            body: vec![0, 255],
        };
        assert_eq!(Request::decode(&r.encode()).unwrap(), r);

        let e = EsError::new(409, "version_conflict_engine_exception", "no");
        let d = Done {
            id: "1".into(),
            outcome: Outcome::Deleted,
            stamp: Stamp { seq: 1 << 40, version: 3 },
            place: None,
        };
        let a = Answer::Docs(vec![Ok(("i".into(), vec![Ok(d.clone()), Err(e.clone())])), Err(e)]);
        let Answer::Docs(l) = Answer::decode(&a.encode()).unwrap() else { panic!() };
        let (i, x) = l[0].as_ref().unwrap();
        assert_eq!((i.as_str(), x[0].as_ref().unwrap()), ("i", &d));
        assert_eq!(x[1].as_ref().unwrap_err().kind, "version_conflict_engine_exception");
        assert_eq!(l[1].as_ref().unwrap_err().status, 409);

        let part = |work, about| PartWork { uuid: "u".into(), part: 3, version: 1 << 35, about, work };
        let ops = vec![Op::Delete { id: "d".into(), check, routing: None }];
        let c = Change::Parts(vec![
            part(Work::Write { ops, refresh: true, last: false }, Some(json!({"name": "i"}))),
            part(Work::Delete(json!({"match_all": {}})), None),
            part(Work::Refresh, None),
            part(Work::Merge, None),
            part(Work::Drop, None),
            part(Work::Know, None),
        ]);
        let (Change::Parts(l), LEVEL) = Change::decode(&c.encode(LEVEL)).unwrap() else { panic!() };
        assert!(l.iter().all(|p| (p.uuid.as_str(), p.part, p.version) == ("u", 3, 1 << 35)));
        assert!(
            matches!(&l[0], PartWork { about: Some(a), work: Work::Write { ops, refresh: true, last: false }, .. }
            if a["name"] == "i" && matches!(&ops[..], [Op::Delete { id, check: c, .. }] if id == "d" && *c == check))
        );
        assert!(
            matches!(&l[1], PartWork { about: None, work: Work::Delete(q), .. } if q["match_all"].is_object())
        );
        assert!(matches!([&l[2].work, &l[3].work, &l[4].work], [Work::Refresh, Work::Merge, Work::Drop]));
        assert!(matches!(l[5].work, Work::Know));
        let (Change::Parts(l), _) = Change::decode(&c.encode(blocks::SINCE - 1)).unwrap() else { panic!() };
        assert!(matches!(l[5].work, Work::Refresh));

        let fields = vec![("a.b".to_string(), json!({"type": "long"}))];
        let c = Change::Learn(vec![Learn { index: "i".into(), uuid: "u".into(), fields: fields.clone() }]);
        let (Change::Learn(l), LEVEL) = Change::decode(&c.encode(LEVEL)).unwrap() else { panic!() };
        assert_eq!((l[0].index.as_str(), l[0].uuid.as_str(), &l[0].fields), ("i", "u", &fields));
        assert!(
            matches!(Change::decode(&Change::Plan(vec![0, 7]).encode(3)), Ok((Change::Plan(b), 3)) if b == [0, 7])
        );
        // What version 0.8 wrote.
        let old = Change::decode(&pack(vec![5, 2, 0, 7]));
        assert!(matches!(old, Ok((Change::Plan(b), 1)) if b == [0, 7]));

        let failed = EsError::new(400, "x", "y");
        let parts = vec![
            PartAnswer::Stale,
            PartAnswer::Wrote { done: vec![Ok(d.clone()), Err(failed.clone())], news: fields },
            PartAnswer::Count(1 << 40),
            PartAnswer::Failed(failed),
        ];
        let Answer::Parts(l) = Answer::decode(&Answer::Parts(parts.clone()).encode()).unwrap() else {
            panic!()
        };
        assert_eq!(l, parts);

        let entries = vec![Entry { index: 9, term: 2, time: -5, data: vec![1, 2, 3] }];
        let members =
            (4, Members { data: vec!["a".into(), "b".into()], witness: vec!["c".into()], version: 7 });
        for m in [
            Msg::Vote { term: 1, pre: true, last: (3, 4), first: false },
            Msg::Append { term: 300, prev: (8, 2), commit: 7, sure: true, witness: true, entries },
            Msg::Snapshot { term: 5, last: (6, 7), name: "s".into(), members },
            Msg::Go { term: 9 },
        ] {
            assert_eq!(Msg::decode(&m.encode()).unwrap(), m);
        }
        for r in [
            Reply::Vote { term: 1, pre: false, ballot: Ballot::Abstain },
            Reply::Append { term: 2, ok: true, index: 1 << 33, witness: true, joined: true },
            Reply::Busy { term: 3 },
        ] {
            assert_eq!(Reply::decode(&r.encode()).unwrap(), r);
        }
    }
}
