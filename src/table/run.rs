//! Computes columns, and puts rows into groups and in order. Knows nothing about documents.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::aggs::{self, State};
use super::funcs::{self, Cx, Fun, On, Prep, SINGLE};
use super::plan::{AggOf, Ex, Find, Key, Slot, Step};
use super::text::{self, Dissect};
use super::val::{decimal, Ty, Val};
use crate::enrich::{Ranges, Reader};
use crate::error::EsError;
use crate::grok::Grok;
use crate::halt::{self, Halt};
use crate::query::ip_text;
use crate::shape::{Drawn, Frame, Relation};

/// What the rows and groups of one query may take, in bytes.
const MOST: usize = 128 << 20;
/// Rows are looked at in blocks of this size.
pub const BLOCK: usize = 1024;
/// So many different problems are told.
const WARNINGS: usize = 20;

/// The memory that a query uses for what it has to remember.
pub struct Budget(AtomicUsize, Arc<Halt>);

impl Default for Budget {
    /// For what the current thread works for.
    fn default() -> Budget {
        Budget(AtomicUsize::new(0), halt::own())
    }
}

impl Budget {
    /// What it is for.
    pub fn halt(&self) -> &Arc<Halt> {
        &self.1
    }

    pub fn take(&self, bytes: usize) -> Result<()> {
        self.1.check()?;
        if bytes == 0 || self.0.fetch_add(bytes, Relaxed) + bytes <= MOST {
            return Ok(());
        }
        let m = format!("the query needs more memory than the limit of [{}mb]", MOST >> 20);
        Err(EsError::new(429, "circuit_breaking_exception", m).into())
    }

    fn give(&self, bytes: usize) {
        self.0.fetch_sub(bytes, Relaxed);
    }
}

/// Problems with single values: where in the plan, and what.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Warned(pub Vec<(u32, String)>);

impl Warned {
    pub fn add(&mut self, at: u32, m: Cow<'static, str>) {
        if self.0.len() < WARNINGS && !self.0.iter().any(|x| x.0 == at && x.1 == m) {
            self.0.push((at, m.into_owned()));
        }
    }

    pub fn extend(&mut self, o: Warned) {
        o.0.into_iter().for_each(|(at, m)| self.add(at, m.into()));
    }
}

/// Some rows, column by column.
#[derive(Default)]
pub struct Batch {
    pub n: usize,
    cols: Vec<Option<Vec<Val>>>,
}

impl Batch {
    pub fn new(n: usize) -> Batch {
        Batch { n, cols: vec![] }
    }

    pub fn has(&self, s: Slot) -> bool {
        self.cols.get(s as usize).is_some_and(Option::is_some)
    }

    pub fn put(&mut self, s: Slot, l: Vec<Val>) {
        let s = s as usize;
        if self.cols.len() <= s {
            self.cols.resize_with(s + 1, || None);
        }
        self.cols[s] = Some(l);
    }

    pub fn get(&self, s: Slot, i: usize) -> &Val {
        match self.cols.get(s as usize) {
            Some(Some(l)) => &l[i],
            _ => &Val::Null,
        }
    }

    pub fn take(&mut self, s: Slot) -> Vec<Val> {
        let l = self.cols.get(s as usize).cloned().flatten();
        l.unwrap_or_else(|| vec![Val::Null; self.n])
    }

    /// Forgets columns with lists, so that they are read again.
    pub fn drop_lists(&mut self) {
        for c in &mut self.cols {
            if c.as_ref().is_some_and(|l| l.iter().any(|v| matches!(v, Val::Many(_)))) {
                *c = None;
            }
        }
    }

    /// Leaves out rows.
    pub fn keep(&mut self, which: &[bool]) {
        for l in self.cols.iter_mut().flatten() {
            let mut i = 0;
            l.retain(|_| {
                i += 1;
                which[i - 1]
            });
        }
        self.n = which.iter().filter(|k| **k).count();
    }

    /// Makes new rows out of these: each number is one of an old row.
    fn pick(&mut self, rows: &[usize]) {
        for l in self.cols.iter_mut().flatten() {
            *l = rows.iter().map(|i| l[*i].clone()).collect();
        }
        self.n = rows.len();
    }

    pub fn from_rows(slots: &[Slot], rows: Vec<Vec<Val>>) -> Batch {
        let mut b = Batch::new(rows.len());
        let mut cols: Vec<Vec<Val>> = slots.iter().map(|_| Vec::with_capacity(rows.len())).collect();
        for r in rows {
            cols.iter_mut().zip(r).for_each(|(c, v)| c.push(v));
        }
        slots.iter().zip(cols).for_each(|(s, c)| b.put(*s, c));
        b
    }
}

/// An expression that is ready to be computed.
pub enum Code {
    Lit(Val),
    Col(Slot),
    /// Is it less, the same, more?
    Compare([bool; 3], Box<Code>, Box<Code>, u32),
    Fun {
        f: &'static Fun,
        args: Vec<Code>,
        ty: Ty,
        tys: Vec<Ty>,
        prep: Prep,
        at: u32,
    },
    Cast {
        e: Box<Code>,
        from: Ty,
        to: Ty,
        at: u32,
    },
    And(Vec<Code>),
    Or(Vec<Code>),
    Case(Vec<Code>, u32),
    Coalesce(Vec<Code>),
}

/// What is needed to compute something.
pub struct Eye<'a> {
    cx: &'a Cx,
    rows: &'a Batch,
    args: Vec<Val>,
    warned: &'a mut Warned,
}

impl Code {
    /// Fails if some constant in it is wrong.
    pub fn new(e: &Ex, cx: &Cx) -> Result<Code, String> {
        let all = |l: &[Ex]| l.iter().map(|e| Code::new(e, cx)).collect::<Result<Vec<_>, _>>();
        Ok(match e {
            Ex::Lit(v) => Code::Lit(v.clone()),
            Ex::Col(s) => Code::Col(*s),
            Ex::Cast { e, from, to, at } => {
                Code::Cast { e: Code::new(e, cx)?.into(), from: *from, to: *to, at: *at }
            }
            Ex::Call { f, args, ty, tys, at } => {
                let mut l = all(args)?;
                let order = match f.as_str() {
                    "and" => return Ok(Code::And(l)),
                    "or" => return Ok(Code::Or(l)),
                    "case" => return Ok(Code::Case(l, *at)),
                    "coalesce" => return Ok(Code::Coalesce(l)),
                    "<" => Some([true, false, false]),
                    "<=" => Some([true, true, false]),
                    "==" => Some([false, true, false]),
                    "!=" => Some([true, false, true]),
                    ">=" => Some([false, true, true]),
                    ">" => Some([false, false, true]),
                    _ => None,
                };
                if let (Some(o), 2) = (order, l.len()) {
                    let b = l.pop().map(Box::new).ok_or("no value")?;
                    let a = l.pop().map(Box::new).ok_or("no value")?;
                    return Ok(Code::Compare(o, a, b, *at));
                }
                // Those that an index has to answer are never computed.
                let Some(fun) = funcs::find(f) else { return Ok(Code::Lit(Val::Null)) };
                let prep = prepare(f, args, tys, cx).map_err(Cow::into_owned)?;
                if let Prep::Among(..) | Prep::Spans(_) = prep {
                    l.truncate(1);
                }
                Code::Fun { f: fun, args: l, ty: *ty, tys: tys.clone(), prep, at: *at }
            }
        })
    }

    /// The result for something that needs no columns.
    pub fn one(&self, cx: &Cx, warn: &mut dyn FnMut(u32, String)) -> Val {
        let mut w = Warned::default();
        let v = self.all(cx, &Batch::new(1), &mut w).pop().unwrap_or_default();
        w.0.into_iter().for_each(|(at, m)| warn(at, m));
        v
    }

    pub fn all(&self, cx: &Cx, rows: &Batch, warned: &mut Warned) -> Vec<Val> {
        let mut e = Eye { cx, rows, args: vec![], warned };
        (0..rows.n).map(|i| self.at(&mut e, i)).collect()
    }

    /// Without a copy, if it is there already.
    fn there<'a>(&'a self, rows: &'a Batch, i: usize) -> Option<&'a Val> {
        match self {
            Code::Lit(v) => Some(v),
            Code::Col(s) => Some(rows.get(*s, i)),
            _ => None,
        }
    }

    fn truth(&self, e: &mut Eye<'_>, i: usize) -> Option<bool> {
        match self.at(e, i) {
            Val::Bool(b) => Some(b),
            _ => None,
        }
    }

    fn at(&self, e: &mut Eye<'_>, i: usize) -> Val {
        match self {
            Code::Lit(v) => v.clone(),
            Code::Col(s) => e.rows.get(*s, i).clone(),
            Code::Compare(o, a, b, at) => {
                let rows = e.rows;
                let (x, y);
                let a = match a.there(rows, i) {
                    Some(v) => v,
                    None => {
                        x = a.at(e, i);
                        &x
                    }
                };
                let b = match b.there(rows, i) {
                    Some(v) => v,
                    None => {
                        y = b.at(e, i);
                        &y
                    }
                };
                if a.is_null() || b.is_null() {
                    return Val::Null;
                }
                let fits = |a: &Val, b: &Val| {
                    o[match a.order(b) {
                        Ordering::Less => 0,
                        Ordering::Equal => 1,
                        Ordering::Greater => 2,
                    }]
                };
                if matches!(a, Val::Many(_)) || matches!(b, Val::Many(_)) {
                    if e.cx.sql {
                        // One is enough, of the longer list.
                        let first = |v: &Val| v.all().first().cloned().unwrap_or_default();
                        return Val::Bool(match a.all().len() >= b.all().len() {
                            true => a.all().iter().any(|a| fits(a, &first(b))),
                            false => b.all().iter().any(|b| fits(&first(a), b)),
                        });
                    }
                    e.warned.add(*at, SINGLE.into());
                    return Val::Null;
                }
                Val::Bool(fits(a, b))
            }
            Code::Fun { f, args, ty, tys, prep, at } => {
                let base = e.args.len();
                for a in args {
                    let v = a.at(e, i);
                    if !f.whole && (v.is_null() || !e.cx.sql && matches!(v, Val::Many(_))) {
                        if !v.is_null() {
                            e.warned.add(*at, SINGLE.into());
                        }
                        e.args.truncate(base);
                        return Val::Null;
                    }
                    e.args.push(v);
                }
                let on = On { cx: e.cx, ty: *ty, tys, prep };
                let r = match e.cx.sql {
                    true => some(f, &on, &mut e.args[base..]),
                    false => (f.run)(&on, &e.args[base..]),
                };
                e.args.truncate(base);
                r.unwrap_or_else(|m| {
                    e.warned.add(*at, m);
                    Val::Null
                })
            }
            Code::Cast { e: inner, from, to, at } => {
                let v = inner.at(e, i);
                let mut one = |v: &Val| {
                    funcs::cast(v, *from, *to, e.cx).unwrap_or_else(|m| {
                        e.warned.add(*at, m);
                        Val::Null
                    })
                };
                match &v {
                    Val::Null => Val::Null,
                    Val::Many(l) => Val::many(l.iter().map(one).collect()),
                    v => one(v),
                }
            }
            Code::And(l) => {
                let mut out = Val::Bool(true);
                for c in l {
                    match c.truth(e, i) {
                        Some(true) => {}
                        Some(false) => return Val::Bool(false),
                        None => out = Val::Null,
                    }
                }
                out
            }
            Code::Or(l) => {
                let mut out = Val::Bool(false);
                for c in l {
                    match c.truth(e, i) {
                        Some(true) => return Val::Bool(true),
                        Some(false) => {}
                        None => out = Val::Null,
                    }
                }
                out
            }
            Code::Case(l, at) => {
                for c in l.chunks(2) {
                    let [cond, v] = c else { return c[0].at(e, i) };
                    match cond.at(e, i) {
                        Val::Bool(true) => return v.at(e, i),
                        Val::Many(_) => e.warned.add(*at, SINGLE.into()),
                        _ => {}
                    }
                }
                Val::Null
            }
            Code::Coalesce(l) => l.iter().map(|c| c.at(e, i)).find(|v| !v.is_null()).unwrap_or_default(),
        }
    }
}

/// A condition of SQL is true if it is for one of several values, as an index finds rows. Everything else
/// is about the first one.
fn some(f: &Fun, on: &On<'_>, args: &mut [Val]) -> funcs::Res {
    let Some(n) = args.iter().position(|v| matches!(v, Val::Many(_))) else { return (f.run)(on, args) };
    let l = std::mem::take(&mut args[n]);
    for v in &mut *args {
        if let Val::Many(l) = v {
            *v = l.first().cloned().unwrap_or_default();
        }
    }
    let mut last = Val::Null;
    for v in l.all() {
        args[n] = v.clone();
        last = (f.run)(on, args)?;
        if on.ty != Ty::Bool || last == Val::Bool(true) {
            break;
        }
    }
    Ok(last)
}

/// Whether the constants of a call are what it needs, without those within its arguments.
pub fn check_constants(e: &Ex, cx: &Cx) -> Result<(), String> {
    let Ex::Call { f, args, tys, .. } = e else { return Ok(()) };
    match funcs::find(f) {
        Some(_) => prepare(f, args, tys, cx).map(|_| ()).map_err(Cow::into_owned),
        None => Ok(()),
    }
}

/// Turns constants into what a function needs of them.
fn prepare(f: &str, args: &[Ex], tys: &[Ty], cx: &Cx) -> Result<Prep, Cow<'static, str>> {
    let lit = |i: usize| match args.get(i) {
        Some(Ex::Lit(v)) if !v.is_null() => Some(v),
        _ => None,
    };
    let word = |i: usize| lit(i).and_then(Val::as_str);
    let words = |from: usize| (from..args.len()).map(word).collect::<Option<Vec<_>>>();
    Ok(match f {
        "like" | "rlike" => match words(1) {
            Some(l) => {
                let make = if f == "like" { funcs::wildcard } else { funcs::regexp };
                Prep::Patterns(l.into_iter().map(make).collect::<Result<_, _>>()?)
            }
            None => Prep::None,
        },
        "replace" if !cx.sql => match word(1) {
            Some(p) => {
                let re = regex::RegexBuilder::new(p).size_limit(1 << 20).build();
                Prep::Patterns(vec![re.map_err(|e| format!("invalid regular expression [{p}]: {e}"))?])
            }
            None => Prep::None,
        },
        "is during" => {
            let int = |i: usize| lit(i).and_then(Val::as_int).unwrap_or_default();
            Prep::Spans((1..args.len()).step_by(2).map(|i| (int(i), int(i + 1))).collect())
        }
        "in" if args.len() > 9 && args[1..].iter().all(Ex::is_lit) => {
            let l = (1..args.len()).filter_map(lit);
            Prep::Among(l.cloned().collect(), (1..args.len()).any(|i| lit(i).is_none()))
        }
        "cidr_match" => match words(1) {
            Some(l) => {
                let net =
                    |s: &str| funcs::net(s).ok_or_else(|| format!("'{s}' is not an IP string literal."));
                Prep::Nets(l.into_iter().map(net).collect::<Result<_, _>>()?)
            }
            None => Prep::None,
        },
        "date_format" | "date_parse" if args.len() == 2 => match word(0) {
            Some(p) => {
                let made = match f {
                    "date_format" => crate::dates::to_write(p),
                    _ => crate::dates::joda_to_chrono(p),
                };
                let bad = chrono::format::StrftimeItems::new(&made)
                    .any(|i| matches!(i, chrono::format::Item::Error));
                if bad {
                    return Err(format!("Invalid format: [{p}]").into());
                }
                Prep::Format(made)
            }
            None => Prep::None,
        },
        "date_trunc" => match lit(0) {
            Some(v) => Prep::Step(funcs::Step::of(v)?),
            None => Prep::None,
        },
        "bucket" => {
            let dates = tys.first() == Some(&Ty::Date);
            if args.len() == 2 {
                return match lit(1) {
                    Some(Val::Int(_) | Val::Num(_)) if dates => {
                        Err("a number of buckets needs the start and the end of the range".into())
                    }
                    Some(v) => Ok(Prep::Step(funcs::Step::of(v)?)),
                    None => Err("the size of buckets must be a constant".into()),
                };
            }
            let (Some(n), Some(from), Some(to)) = (lit(1), lit(2), lit(3)) else {
                return Err("the number of buckets and their range must be constants".into());
            };
            let n = n.as_int().filter(|n| (1..=100_000).contains(n));
            let n = n.ok_or("the number of buckets must be between 1 and 100000")?;
            Prep::Step(match (from, to) {
                (Val::Int(a), Val::Int(b)) if a > b => return Err("the range ends before it starts".into()),
                (Val::Int(a), Val::Int(b)) if dates => funcs::Step::dates(n, *a, *b, cx.zone),
                (a, b) => match (a.as_num(), b.as_num()) {
                    (Some(a), Some(b)) => funcs::Step::numbers(n as f64, a, b),
                    _ => return Err("the range must be made of numbers or dates".into()),
                },
            })
        }
        "st_intersects" | "st_disjoint" | "st_within" | "st_contains" => match (lit(0), lit(1)) {
            (_, Some(s)) if !s.is_null() => Prep::Second(Box::new(funcs::asked(s)?)),
            (Some(s), _) if !s.is_null() => Prep::First(Box::new(funcs::asked(s)?)),
            _ => Prep::None,
        },
        _ => Prep::None,
    })
}

/// How a value of a row compares to that of another, for sorting.
fn compare(a: &Val, b: &Val, k: &Key) -> Ordering {
    // Of several values, the one that comes first counts.
    fn first(v: &Val, desc: bool) -> &Val {
        match v {
            Val::Many(l) if desc => l.iter().max_by(|a, b| a.order(b)).unwrap_or(v),
            Val::Many(l) => l.iter().min_by(|a, b| a.order(b)).unwrap_or(v),
            v => v,
        }
    }
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) if k.nulls_first => Ordering::Less,
        (true, false) => Ordering::Greater,
        (false, true) if k.nulls_first => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => {
            let o = first(a, k.desc).order(first(b, k.desc));
            if k.desc {
                o.reverse()
            } else {
                o
            }
        }
    }
}

/// Where a row comes from: the number of the place, the rank and the number of the segment, and the
/// document in it.
pub type Spot = (u32, u32, u32, u32);

/// A row that is kept.
pub struct Line {
    pub vals: Vec<Val>,
    pub spot: Spot,
}

impl Line {
    fn size(&self) -> usize {
        size_of::<Line>() + self.vals.iter().map(Val::size).sum::<usize>()
    }
}

/// The first rows in some order, or in the order in which they come.
pub struct Rows {
    pub lines: Vec<Line>,
    /// The columns of a line.
    pub slots: Vec<Slot>,
    /// Those of them that are read when it is known which rows there will be.
    pub late: Vec<bool>,
    keys: Vec<Key>,
    /// Where the keys are in a line.
    at: Vec<usize>,
    pub limit: usize,
    /// Nothing after this one is needed.
    worst: Option<Vec<Val>>,
}

impl Rows {
    pub fn new(slots: Vec<Slot>, late: Vec<bool>, keys: Vec<Key>, limit: Option<usize>) -> Rows {
        let at = keys.iter().map(|k| slots.iter().position(|s| *s == k.slot).unwrap_or(0)).collect();
        Rows { lines: vec![], slots, late, keys, at, limit: limit.unwrap_or(usize::MAX), worst: None }
    }

    pub fn another(&self) -> Rows {
        Rows::new(self.slots.clone(), self.late.clone(), self.keys.clone(), Some(self.limit))
    }

    pub fn is_sorted(&self) -> bool {
        !self.keys.is_empty()
    }

    /// Whether no more rows are needed.
    pub fn is_full(&self) -> bool {
        self.keys.is_empty() && self.lines.len() >= self.limit
    }

    pub fn add(&mut self, b: &Batch, spot: impl Fn(usize) -> Spot, budget: &Budget) -> Result<()> {
        for i in 0..b.n {
            if self.is_full() || self.limit == 0 {
                break;
            }
            if let Some(w) = &self.worst {
                let mut l = self.keys.iter().zip(w).map(|(k, w)| compare(b.get(k.slot, i), w, k));
                if l.find(|o| o.is_ne()).unwrap_or(Ordering::Greater).is_gt() {
                    continue;
                }
            }
            let one = |(s, late): (&Slot, &bool)| if *late { Val::Null } else { b.get(*s, i).clone() };
            let vals = self.slots.iter().zip(&self.late).map(one).collect();
            self.push(Line { vals, spot: spot(i) }, budget)?;
        }
        Ok(())
    }

    fn push(&mut self, l: Line, budget: &Budget) -> Result<()> {
        budget.take(l.size())?;
        self.lines.push(l);
        // Twice as many as needed, so that not every row has to find its place.
        if !self.keys.is_empty() && self.lines.len() >= self.limit.saturating_mul(2).max(BLOCK) {
            self.cut(budget);
        }
        Ok(())
    }

    /// Keeps only what is needed, in order.
    fn cut(&mut self, budget: &Budget) {
        let (keys, at) = (&self.keys, &self.at);
        if !keys.is_empty() {
            self.lines.sort_by(|a, b| {
                let l = keys.iter().zip(at).map(|(k, i)| compare(&a.vals[*i], &b.vals[*i], k));
                l.into_iter().find(|o| o.is_ne()).unwrap_or_else(|| a.spot.cmp(&b.spot))
            });
        }
        if self.lines.len() > self.limit {
            budget.give(self.lines[self.limit..].iter().map(Line::size).sum());
            self.lines.truncate(self.limit);
        }
        if self.lines.len() == self.limit {
            self.worst = self.lines.last().map(|l| at.iter().map(|i| l.vals[*i].clone()).collect());
        }
    }

    /// Puts what came from several places together.
    pub fn merge(&mut self, l: Vec<Rows>, budget: &Budget) {
        l.into_iter().for_each(|r| self.lines.extend(r.lines));
        self.cut(budget);
    }
}

/// Groups of rows with what is known about them.
#[derive(Default, Serialize, Deserialize)]
pub struct Groups {
    keys: Vec<Vec<Val>>,
    /// As many for each group as there are aggregations.
    states: Vec<State>,
}

/// Finds the group for a row.
pub struct Grouper<'a> {
    keys: &'a [(Slot, Slot)],
    aggs: &'a [AggOf],
    defs: Vec<&'static aggs::Agg>,
    groups: Groups,
    /// Each value of each key gets a number.
    ids: Vec<Ids>,
    /// Groups by the numbers of several keys.
    of: FxHashMap<Vec<u32>, u32>,
}

#[derive(Default)]
struct Ids {
    all: FxHashMap<Val, u32>,
    /// The same texts often come from the same place in memory.
    texts: FxHashMap<usize, (Arc<str>, u32)>,
}

impl Ids {
    fn of(&mut self, v: &Val) -> u32 {
        if let Val::Str(s) = v {
            // The text is kept here, so nothing else can get to be at the same place.
            let at = Arc::as_ptr(s).cast::<u8>() as usize;
            if let Some((_, n)) = self.texts.get(&at) {
                return *n;
            }
            let n = self.find(v);
            if self.texts.len() < 10_000 && !s.is_empty() {
                self.texts.insert(at, (s.clone(), n));
            }
            return n;
        }
        self.find(v)
    }

    fn find(&mut self, v: &Val) -> u32 {
        if let Some(n) = self.all.get(v) {
            return *n;
        }
        let n = self.all.len() as u32;
        self.all.insert(v.clone(), n);
        n
    }
}

impl<'a> Grouper<'a> {
    pub fn new(keys: &'a [(Slot, Slot)], aggs: &'a [AggOf]) -> Grouper<'a> {
        let defs = aggs.iter().filter_map(|a| aggs::find(&a.f)).collect();
        let ids = keys.iter().map(|_| Ids::default()).collect();
        let mut g = Grouper { keys, aggs, defs, groups: Groups::default(), ids, of: FxHashMap::default() };
        if keys.is_empty() {
            // There is one, even without rows.
            g.group(&[], &[]);
        }
        g
    }

    pub fn another(&self) -> Grouper<'a> {
        Grouper::new(self.keys, self.aggs)
    }

    /// The number of a group, given the numbers of its keys. Makes one if there is none.
    fn group(&mut self, ids: &[u32], keys: &[&Val]) -> (usize, usize) {
        let next = self.groups.keys.len();
        let known = match ids {
            // Values have the numbers of their groups then.
            [] if next > 0 => Some(0),
            [one] if (*one as usize) < next => Some(*one),
            [] | [_] => None,
            l => self.of.get(l).copied(),
        };
        if let Some(n) = known {
            return (n as usize, 0);
        }
        if ids.len() > 1 {
            self.of.insert(ids.to_vec(), next as u32);
        }
        self.groups.keys.push(keys.iter().map(|v| (*v).clone()).collect());
        self.groups.states.extend(self.defs.iter().zip(self.aggs).map(|(d, a)| d.start(&a.consts, &a.tys)));
        let size = keys.iter().map(|v| 3 * v.size()).sum::<usize>() + 64;
        (next, size + self.aggs.len() * size_of::<State>())
    }

    pub fn add(&mut self, b: &Batch, budget: &Budget) -> Result<()> {
        let mut to: Vec<(u32, u32)> = Vec::with_capacity(b.n);
        let mut grown = 0;
        let mut ids = vec![0; self.keys.len()];
        for i in 0..b.n {
            let keys: Vec<&Val> = self.keys.iter().map(|k| b.get(k.0, i)).collect();
            if !keys.iter().any(|k| matches!(k, Val::Many(_))) {
                for ((id, k), of) in ids.iter_mut().zip(&keys).zip(&mut self.ids) {
                    *id = of.of(k);
                }
                let (g, more) = self.group(&ids, &keys);
                grown += more;
                to.push((i as u32, g as u32));
                continue;
            }
            // A row with several values is in several groups.
            let mut l: Vec<Vec<&Val>> = vec![vec![]];
            for k in keys {
                let each = if k.is_null() { std::slice::from_ref(k) } else { k.all() };
                let mut seen: Vec<&Val> = Vec::new();
                each.iter().for_each(|v| {
                    if !seen.contains(&v) {
                        seen.push(v);
                    }
                });
                l = l.iter().flat_map(|a| seen.iter().map(move |v| [&a[..], &[*v]].concat())).collect();
                if l.len() > 100_000 {
                    let m = "a row has too many combinations of values to group by";
                    return Err(EsError::new(429, "circuit_breaking_exception", m).into());
                }
            }
            for keys in l {
                for ((id, k), of) in ids.iter_mut().zip(&keys).zip(&mut self.ids) {
                    *id = of.of(k);
                }
                let (g, more) = self.group(&ids, &keys);
                grown += more;
                to.push((i as u32, g as u32));
            }
        }
        let width = self.aggs.len();
        let null = Val::Null;
        for (n, a) in self.aggs.iter().enumerate() {
            for (i, g) in &to {
                let i = *i as usize;
                if a.only.is_some_and(|s| *b.get(s, i) != Val::Bool(true) || b.get(s, i).is_null()) {
                    continue;
                }
                let s = &mut self.groups.states[*g as usize * width + n];
                let one = |k: usize| a.args.get(k).map_or(&null, |s| b.get(*s, i));
                grown += match a.args.len() {
                    0 => s.add(&[]),
                    1 => s.add(&[one(0)]),
                    _ => s.add(&[one(0), one(1)]),
                };
            }
        }
        budget.take(grown)
    }

    /// Counts rows that nobody needs to look at.
    pub fn add_rows(&mut self, n: u64) {
        self.groups.states.iter_mut().for_each(|s| {
            if let State::Rows(m) = s {
                *m += n;
            }
        });
    }

    pub fn done(self) -> Groups {
        self.groups
    }

    pub fn merge(&mut self, o: Groups, budget: &Budget) -> Result<()> {
        let width = self.aggs.len();
        let mut states = o.states.into_iter();
        let mut ids = vec![0; self.keys.len()];
        for k in &o.keys {
            let keys: Vec<&Val> = k.iter().collect();
            for ((id, k), of) in ids.iter_mut().zip(&keys).zip(&mut self.ids) {
                *id = of.of(k);
            }
            let (g, more) = self.group(&ids, &keys);
            budget.take(more)?;
            for n in 0..width {
                if let Some(s) = states.next() {
                    self.groups.states[g * width + n].merge(s);
                }
            }
        }
        Ok(())
    }

    /// A row for each group.
    pub fn finish(self, warned: &mut Warned) -> Batch {
        let g = self.groups;
        let mut b = Batch::new(g.keys.len());
        let mut keys: Vec<Vec<Val>> = self.keys.iter().map(|_| Vec::with_capacity(b.n)).collect();
        for k in g.keys {
            keys.iter_mut().zip(k).for_each(|(l, v)| l.push(v));
        }
        self.keys.iter().zip(keys).for_each(|(k, l)| b.put(k.1, l));
        let mut out: Vec<Vec<Val>> = self.aggs.iter().map(|_| Vec::with_capacity(b.n)).collect();
        for (n, s) in g.states.into_iter().enumerate() {
            let k = n % self.aggs.len();
            let a = &self.aggs[k];
            out[k].push(s.finish(&a.f, &a.consts).unwrap_or_else(|m| {
                warned.add(a.at, m);
                Val::Null
            }));
        }
        self.aggs.iter().zip(out).for_each(|(a, l)| b.put(a.to, l));
        b
    }
}

/// A step that is ready to run.
pub enum Do<'a> {
    Filter(Vec<Code>),
    Eval(Vec<(Slot, Code)>),
    /// The names that are wanted, by their place among all.
    Dissect {
        input: Code,
        d: Dissect,
        outs: Vec<(usize, Slot)>,
    },
    Grok {
        input: Code,
        g: Box<Grok>,
        outs: &'a [(String, Slot, Ty)],
    },
    Expand {
        from: Slot,
        to: Slot,
    },
    Join {
        on: &'a [Slot],
        outs: &'a [Slot],
        rows: FxHashMap<&'a [Val], Vec<&'a [Val]>>,
    },
    Enrich {
        on: Slot,
        outs: &'a [Slot],
        rows: &'a [Vec<Val>],
        find: Finder<'a>,
    },
    Sort(&'a [Key], Option<usize>),
    Limit(usize),
    Stats(&'a [(Slot, Slot)], &'a [AggOf]),
}

/// Finds rows of an enrich policy, see `plan::Find`.
pub enum Finder<'a> {
    Same(FxHashMap<&'a str, Vec<u32>>),
    Around(Box<Reader>, &'a Ranges),
    Shapes(Vec<(u32, Frame, Drawn)>),
}

impl Finder<'_> {
    fn rows(&self, v: &Val, out: &mut BTreeSet<u32>) {
        match self {
            Finder::Same(all) => {
                for v in v.all() {
                    let s = match v {
                        Val::Str(s) => s.clone(),
                        // Times are numbers.
                        Val::Int(n) => n.to_string().into(),
                        Val::Num(f) => decimal(*f).into(),
                        Val::Ip(ip) => ip_text(ip.number()).into(),
                        _ => continue,
                    };
                    out.extend(all.get(&*s).into_iter().flatten());
                }
            }
            Finder::Around(reader, ranges) => {
                let point = |v: &Val| match v {
                    Val::Str(s) => reader.point(&json!(**s)).ok(),
                    Val::Int(n) if reader.is_time() => Some(Reader::time(*n)),
                    Val::Int(n) => reader.point(&json!(n)).ok(),
                    Val::Num(f) => reader.point(&json!(f)).ok(),
                    Val::Ip(ip) => Some(ip.number()),
                    _ => None,
                };
                // One that cannot be read spoils the others.
                let Some(l) = v.all().iter().map(point).collect::<Option<Vec<_>>>() else { return };
                l.into_iter().for_each(|p| ranges.around(p, out));
            }
            Finder::Shapes(all) => {
                let how = Relation::Intersects;
                for to in v.all().iter().filter_map(|v| funcs::asked(v).ok()) {
                    let fits = |(_, f, d): &&(u32, Frame, Drawn)| {
                        to.early(how, f).unwrap_or_else(|| to.answer(how, d))
                    };
                    out.extend(all.iter().filter(fits).map(|s| s.0));
                }
            }
        }
    }
}

impl<'a> Do<'a> {
    pub fn new(s: &'a Step, cx: &Cx) -> Result<Do<'a>> {
        let code = |e: &Ex| Code::new(e, cx).map_err(EsError::parsing);
        Ok(match s {
            Step::Filter(l) => Do::Filter(l.iter().map(code).collect::<Result<_, _>>()?),
            Step::Eval(l) => {
                Do::Eval(l.iter().map(|(s, e)| Ok((*s, code(e)?))).collect::<Result<_, EsError>>()?)
            }
            Step::Dissect { input, pattern, between, outs } => {
                let d = Dissect::new(pattern, between).map_err(EsError::parsing)?;
                let place = |n: &str| d.names().position(|x| x == n);
                let outs = outs.iter().filter_map(|(n, s)| Some((place(n)?, *s))).collect();
                Do::Dissect { input: code(input)?, d, outs }
            }
            Step::Grok { input, pattern, outs } => Do::Grok {
                input: code(input)?,
                g: text::grok(pattern).map_err(EsError::parsing)?.into(),
                outs,
            },
            Step::Expand { from, to } => Do::Expand { from: *from, to: *to },
            Step::Join { on, outs, table, .. } => {
                let mut rows: FxHashMap<&[Val], Vec<&[Val]>> = FxHashMap::default();
                for (k, v) in table {
                    rows.entry(k).or_default().push(v);
                }
                Do::Join { on, outs, rows }
            }
            Step::Enrich { on, outs, find, rows } => {
                let find = match find {
                    Find::Same(l) => {
                        let mut all: FxHashMap<&str, Vec<u32>> = FxHashMap::default();
                        l.iter().for_each(|(k, n)| all.entry(k).or_default().push(*n));
                        Finder::Same(all)
                    }
                    Find::Around(p, r) => Finder::Around(Box::new(p.reader()), r),
                    Find::Shapes(l) => Finder::Shapes(
                        l.iter()
                            .map(|(n, parts, dots)| (*n, Drawn::load(parts, dots)))
                            .map(|(n, d)| (n, Frame::of(d.dots()), d))
                            .collect(),
                    ),
                };
                Do::Enrich { on: *on, outs, rows, find }
            }
            Step::Sort { keys, limit } => Do::Sort(keys, *limit),
            Step::Limit(n) => Do::Limit(*n),
            Step::Stats { keys, aggs } => Do::Stats(keys, aggs),
        })
    }

    /// Does it to some rows. `skip` are conditions that are known to be true. Returns which of the old
    /// rows the new ones are made of, if they are not the same.
    pub fn run(
        &self,
        cx: &Cx,
        b: &mut Batch,
        skip: &[bool],
        warned: &mut Warned,
        budget: &Budget,
    ) -> Result<Option<Vec<usize>>> {
        match self {
            Do::Filter(l) => {
                let mut keep = vec![true; b.n];
                let mut e = Eye { cx, rows: b, args: vec![], warned };
                for (n, c) in l.iter().enumerate() {
                    if skip.get(n) == Some(&true) {
                        continue;
                    }
                    for (i, k) in keep.iter_mut().enumerate().filter(|x| *x.1) {
                        *k = c.truth(&mut e, i) == Some(true);
                    }
                }
                if keep.iter().all(|k| *k) {
                    return Ok(None);
                }
                b.keep(&keep);
                return Ok(Some((0..keep.len()).filter(|i| keep[*i]).collect()));
            }
            Do::Eval(l) => {
                for (s, c) in l {
                    let v = c.all(cx, b, warned);
                    check(&v, budget)?;
                    b.put(*s, v);
                }
            }
            Do::Dissect { input, d, outs } => {
                let got = |s: &str| d.run(s);
                let slots: Vec<Slot> = outs.iter().map(|o| o.1).collect();
                let places: Vec<usize> = outs.iter().map(|o| o.0).collect();
                split(input, cx, b, warned, &slots, |s| {
                    let l = got(s)?;
                    Some(places.iter().map(|i| l[*i].clone()).collect())
                });
            }
            Do::Grok { input, g, outs } => {
                let names: Vec<(&str, Ty)> = outs.iter().map(|o| (o.0.as_str(), o.2)).collect();
                let slots: Vec<Slot> = outs.iter().map(|o| o.1).collect();
                split(input, cx, b, warned, &slots, |s| text::run_grok(g, s, &names));
            }
            Do::Expand { from, to } => {
                let l = b.take(*from);
                let (mut rows, mut out) = (Vec::with_capacity(b.n), Vec::with_capacity(b.n));
                for (i, v) in l.iter().enumerate() {
                    if v.is_null() {
                        rows.push(i);
                        out.push(Val::Null);
                    }
                    rows.extend(v.all().iter().map(|_| i));
                    out.extend(v.all().iter().cloned());
                }
                let same = rows.len() == b.n;
                if !same {
                    b.pick(&rows);
                }
                b.put(*to, out);
                return Ok((!same).then_some(rows));
            }
            Do::Enrich { on, outs, rows, find } => {
                let mut found: Vec<Vec<Val>> = outs.iter().map(|_| Vec::with_capacity(b.n)).collect();
                let mut l = BTreeSet::new();
                for i in 0..b.n {
                    l.clear();
                    find.rows(b.get(*on, i), &mut l);
                    for (n, to) in found.iter_mut().enumerate() {
                        let all = l.iter().filter_map(|r| rows.get(*r as usize));
                        to.push(Val::many(all.flat_map(|r| r[n].all().iter().cloned()).collect()));
                    }
                    if i % 1000 == 999 {
                        budget.halt().check()?;
                    }
                }
                for (s, v) in outs.iter().zip(found) {
                    check(&v, budget)?;
                    b.put(*s, v);
                }
            }
            Do::Join { on, outs, rows: table } => {
                let (mut rows, mut found) = (Vec::with_capacity(b.n), vec![]);
                for i in 0..b.n {
                    let key: Vec<Val> = on.iter().map(|s| b.get(*s, i).clone()).collect();
                    let l = table.get(&key[..]).filter(|_| !key.iter().any(Val::is_null));
                    match l {
                        Some(l) => l.iter().for_each(|r| {
                            rows.push(i);
                            found.push(r.to_vec());
                        }),
                        None => {
                            rows.push(i);
                            found.push(vec![Val::Null; outs.len()]);
                        }
                    }
                    if rows.len() > 1_000_000 {
                        budget.take(MOST)?;
                    }
                }
                let same = rows.len() == b.n;
                if !same {
                    b.pick(&rows);
                }
                for (n, s) in outs.iter().enumerate() {
                    b.put(*s, found.iter_mut().map(|r| std::mem::take(&mut r[n])).collect());
                }
                return Ok((!same).then_some(rows));
            }
            Do::Sort(keys, limit) => {
                let mut l: Vec<usize> = (0..b.n).collect();
                l.sort_by(|x, y| {
                    let mut o = keys.iter().map(|k| compare(b.get(k.slot, *x), b.get(k.slot, *y), k));
                    o.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
                });
                l.truncate(limit.unwrap_or(usize::MAX));
                b.pick(&l);
                return Ok(Some(l));
            }
            Do::Limit(n) => {
                if b.n > *n {
                    let l: Vec<usize> = (0..*n).collect();
                    b.pick(&l);
                    return Ok(Some(l));
                }
            }
            Do::Stats(keys, aggs) => {
                let mut g = Grouper::new(keys, aggs);
                g.add(b, budget)?;
                *b = g.finish(warned);
            }
        }
        Ok(None)
    }
}

/// New texts can be long. Those of one block must not use up the memory.
fn check(l: &[Val], budget: &Budget) -> Result<()> {
    let n = l.iter().map(Val::size).sum::<usize>();
    if n > MOST / 4 {
        budget.take(n)?;
        budget.give(n);
    }
    Ok(())
}

/// Takes texts apart, into several columns.
fn split(
    input: &Code,
    cx: &Cx,
    b: &mut Batch,
    warned: &mut Warned,
    slots: &[Slot],
    f: impl Fn(&str) -> Option<Vec<Val>>,
) {
    let mut out: Vec<Vec<Val>> = slots.iter().map(|_| Vec::with_capacity(b.n)).collect();
    for v in input.all(cx, b, warned) {
        // Of several texts, all results come together.
        let l: Vec<Vec<Val>> = v.all().iter().filter_map(|v| f(v.as_str()?)).collect();
        for (n, o) in out.iter_mut().enumerate() {
            o.push(Val::many(l.iter().flat_map(|r| r[n].all().iter().cloned()).collect()));
        }
    }
    slots.iter().zip(out).for_each(|(s, l)| b.put(*s, l));
}
