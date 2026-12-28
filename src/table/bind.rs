//! Finds out what the names in a query mean, which types everything has, and makes a plan of it.

use std::collections::BTreeMap;

use rustc_hash::FxHashMap;

use super::aggs;
use super::ast::{Cmd, Kind, Named, Node, Order, Query, Span};
use super::funcs::{self, Cx};
use super::plan::{AggOf, Column, Ex, Field, Find, Key, Plan, Slot, Step};
use super::push::SEARCHES;
use super::run::{self, Code};
use super::val::{Ty, Val};
use crate::dates;
use crate::enrich::Points;
use crate::error::EsError;
use crate::mapping::Span as Ends;
use crate::storage::glob;

type Res<T> = Result<T, EsError>;

/// More rows than this are never returned at once.
pub const MOST: usize = 10_000;
const DEFAULT: usize = 1000;
const COLUMNS: usize = 10_000;
/// How many levels an expression has, with those of what its names stand for.
const DEEP: usize = 400;

/// A field of some indices, with the names of the indices for each type it has.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    pub types: BTreeMap<String, Vec<String>>,
}

/// Rows of another index: those that are the same in some columns, and the rest of each.
pub struct Other {
    /// The types of the first ones.
    pub on: Vec<Ty>,
    pub columns: Vec<(String, Ty)>,
    pub rows: Vec<(Vec<Val>, Vec<Val>)>,
}

/// What the query is about.
pub trait World {
    fn fields(&self, indices: &str) -> Res<BTreeMap<String, Seen>>;
    /// Reads an index, by the values of some fields.
    fn other(&self, index: &str, on: &[String]) -> Res<Other>;
    fn policy(&self, name: &str) -> Res<Policy>;
    /// All that a policy copied of some fields.
    fn copied(&self, policy: &Policy, fields: &[(String, Ty)]) -> Res<(Find, Vec<Vec<Val>>)>;
}

/// What an enrich policy looks for, and what it adds.
pub struct Policy {
    pub name: String,
    pub field: String,
    /// What the ranges are made of that it looks into.
    pub points: Option<Points>,
    pub columns: Vec<(String, Ty)>,
}

impl Policy {
    /// Whether it looks for shapes.
    pub fn is_geo(&self) -> bool {
        self.points.as_ref().is_some_and(|p| p.ty == "geo_shape")
    }
}

const METADATA: [(&str, Ty); 8] = [
    ("_index", Ty::Keyword),
    ("_id", Ty::Keyword),
    ("_version", Ty::Long),
    ("_source", Ty::Source),
    ("_score", Ty::Double),
    ("_ignored", Ty::Keyword),
    ("_index_mode", Ty::Keyword),
    ("_tier", Ty::Keyword),
];

/// What can be used of the groups while they are put together.
#[derive(Default)]
struct Groups {
    by: Vec<(Named, Slot, Ty)>,
    aggs: Vec<AggOf>,
    tys: Vec<Ty>,
    only: Option<Slot>,
}

struct Binder<'a> {
    q: &'a Query,
    world: &'a dyn World,
    cx: &'a Cx,
    plan: Plan,
    cols: Vec<Column>,
    /// Fields with several types can only be used after a conversion.
    seen: BTreeMap<String, Seen>,
    next: Slot,
    /// How many columns and commands there were.
    made: usize,
    groups: Option<Groups>,
    warnings: &'a mut Vec<String>,
    /// Whether nothing was done yet that an index does not know about.
    fresh: bool,
    /// See `Column::label`.
    labels: BTreeMap<Slot, String>,
    /// See `Cmd::Known`.
    aliases: FxHashMap<String, Option<Node>>,
    /// Those of them that are computed already.
    bound: BTreeMap<String, (Ex, Ty)>,
    tables: Vec<String>,
    /// The numbers of the places in the plan.
    at: FxHashMap<(usize, usize), u32>,
    /// How many expressions are being looked at, each a part of the one before.
    deep: usize,
}

pub fn bind(q: &Query, world: &dyn World, cx: &Cx, zone: &str, warnings: &mut Vec<String>) -> Res<Plan> {
    let plan =
        Plan { sql: q.sql, now: cx.now, zone: zone.into(), text: q.text.clone(), ..Default::default() };
    let mut b = Binder {
        q,
        world,
        cx,
        plan,
        cols: vec![],
        seen: BTreeMap::new(),
        next: 0,
        made: 0,
        groups: None,
        warnings,
        fresh: true,
        labels: BTreeMap::new(),
        aliases: FxHashMap::default(),
        bound: BTreeMap::new(),
        tables: vec![],
        at: FxHashMap::default(),
        deep: 0,
    };
    for c in &q.cmds {
        b.command(c)?;
    }
    if !q.sql {
        // More are asked for with a limit, and not by accident.
        let limited = q.cmds.iter().any(|c| matches!(c, Cmd::Limit(_)));
        if !limited {
            b.warnings.push(format!("No limit defined, adding default limit of [{DEFAULT}]"));
        }
        b.plan.steps.push(Step::Limit(if limited { MOST } else { DEFAULT }));
    }
    b.plan.out = b.cols;
    b.plan.tidy();
    Ok(b.plan)
}

/// Whether two parts of a query say the same.
pub fn same(a: &Node, b: &Node) -> bool {
    match (&a.kind, &b.kind) {
        (Kind::Lit(a, t), Kind::Lit(b, u)) => a == b && t == u,
        (Kind::Name(a), Kind::Name(b)) => a == b,
        (Kind::Call(a, l), Kind::Call(b, m)) => {
            a == b && l.len() == m.len() && l.iter().zip(m).all(|(a, b)| same(a, b))
        }
        (Kind::Cast(a, t), Kind::Cast(b, u)) => t == u && same(a, b),
        (Kind::Typed(a, t), Kind::Typed(b, u)) => t == u && same(a, b),
        (Kind::Star, Kind::Star) => true,
        _ => false,
    }
}

fn nth(i: usize, n: usize) -> &'static str {
    match i {
        _ if n == 1 => "",
        0 => "first ",
        1 => "second ",
        2 => "third ",
        3 => "fourth ",
        _ => "one ",
    }
}

/// What to say about names that somebody may have meant.
pub fn hint(l: &[&str]) -> String {
    match l {
        [] => String::new(),
        [one] => format!(", did you mean [{one}]?"),
        l => format!(", did you mean any of [{}]?", l.join(", ")),
    }
}

/// Names that look like another one.
pub fn similar<'a>(name: &str, all: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    fn distance(a: &str, b: &str) -> usize {
        let b: Vec<char> = b.chars().collect();
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, x) in a.chars().enumerate() {
            let mut before = row[0];
            row[0] = i + 1;
            for (j, y) in b.iter().enumerate() {
                let cost = before + usize::from(x != *y);
                before = row[j + 1];
                row[j + 1] = cost.min(row[j] + 1).min(before + 1);
            }
        }
        row[b.len()]
    }
    // At least half of it has to be the same.
    let near = |(d, a): &(usize, &str)| d * 2 <= name.chars().count().max(a.chars().count());
    let mut l: Vec<(usize, &str)> = all.map(|a| (distance(name, a), a)).filter(near).collect();
    l.sort_by_key(|x| x.0);
    l.into_iter().map(|x| x.1).take(5).collect()
}

impl Binder<'_> {
    fn wrong(&self, at: Span, m: impl std::fmt::Display) -> EsError {
        let (l, c) = self.q.place(at);
        EsError::bad("verification_exception", format!("Found 1 problem\nline {l}:{c}: {m}"))
    }

    fn fail<T>(&self, at: Span, m: impl std::fmt::Display) -> Res<T> {
        Err(self.wrong(at, m))
    }

    fn slot(&mut self) -> Slot {
        self.next += 1;
        self.next - 1
    }

    fn at(&mut self, s: Span) -> u32 {
        let places = &mut self.plan.places;
        *self.at.entry((s.start, s.end)).or_insert_with(|| {
            places.push(s);
            places.len() as u32 - 1
        })
    }

    /// Puts a column at the end. One with the same name is replaced.
    fn put(&mut self, name: &str, ty: Ty, slot: Slot) {
        self.cols.retain(|c| c.name != name);
        let label = self.labels.get(&slot).cloned();
        self.cols.push(Column { label, ..Column::new(name, ty, slot) });
    }

    fn command(&mut self, c: &Cmd) -> Res<()> {
        let new = match c {
            Cmd::Row(l) | Cmd::Eval(l) | Cmd::Select(l) => l.len(),
            Cmd::Stats { aggs, by } => aggs.len() + by.len(),
            Cmd::Sort(l) => l.len(),
            Cmd::Keep(l) | Cmd::Drop(l) => l.len(),
            Cmd::Rename(l) => l.len(),
            _ => 1,
        };
        self.made += new;
        if self.made > COLUMNS {
            let m = format!("a query cannot have more than {COLUMNS} columns and commands");
            return Err(EsError::bad("verification_exception", m));
        }
        match c {
            Cmd::From { indices, metadata, at } => self.from(indices, metadata, *at)?,
            Cmd::Row(l) => {
                self.plan.rows = Some(vec![vec![]]);
                self.eval(l)?;
            }
            Cmd::Info => {
                let l = [("version", env!("CARGO_PKG_VERSION")), ("date", ""), ("hash", "")];
                let mut row = Vec::new();
                for (n, v) in l {
                    let s = self.slot();
                    row.push((s, Val::str(v)));
                    self.put(n, Ty::Keyword, s);
                }
                self.plan.rows = Some(vec![row]);
            }
            Cmd::Where(n) => {
                let (e, ty) = self.expr(n)?;
                if !matches!(ty, Ty::Bool | Ty::Null) {
                    let text = self.q.text(n.at);
                    return self.fail(
                        n.at,
                        format!(
                            "Condition expression needs to be boolean, found [{}] for [{text}]",
                            ty.name()
                        ),
                    );
                }
                let l = match e {
                    Ex::Call { f, args, .. } if f == "and" => args,
                    e => vec![e],
                };
                if let (Some(_), false) = (l.iter().find(|e| e.is_search()), self.fresh) {
                    return self.fail(n.at, "functions that search can only be used right after FROM");
                }
                self.plan.steps.push(Step::Filter(l));
            }
            Cmd::Eval(l) => self.eval(l)?,
            Cmd::Stats { aggs, by } => self.stats(aggs, by)?,
            Cmd::Keep(l) => {
                // Names win over patterns, and patterns over the star.
                let mut out: Vec<(Column, u8)> = Vec::new();
                for (p, at) in l {
                    let found = self.matching(p, *at)?;
                    let rank = if p == "*" { 3 } else { 1 + u8::from(is_pattern(p)) };
                    for c in found {
                        match out.iter().position(|(o, _)| o.name == c.name) {
                            Some(n) if out[n].1 < rank => continue,
                            Some(n) => {
                                out.remove(n);
                            }
                            None => {}
                        }
                        out.push((c, rank));
                    }
                }
                self.cols = out.into_iter().map(|x| x.0).collect();
            }
            Cmd::Drop(l) => {
                for (p, at) in l {
                    let found = self.matching(p, *at)?;
                    self.cols.retain(|c| !found.iter().any(|f| f.name == c.name));
                }
            }
            Cmd::Rename(l) => {
                for (from, to, at) in l {
                    let Some(n) = self.cols.iter().position(|c| c.name == *from) else {
                        return self.unknown(from, *at);
                    };
                    if from != to {
                        self.cols[n].name = to.clone();
                        let slot = self.cols[n].slot;
                        self.cols.retain(|c| c.name != *to || c.slot == slot);
                    }
                }
            }
            Cmd::Sort(l) => self.sort(l)?,
            Cmd::Limit(n) => {
                self.fresh = false;
                self.plan.steps.push(Step::Limit(*n));
            }
            Cmd::Expand(name, at) => {
                let c = self.column(name, *at)?;
                let to = self.slot();
                self.plan.steps.push(Step::Expand { from: c.slot, to });
                self.cols.iter_mut().filter(|x| x.name == *name).for_each(|x| x.slot = to);
            }
            Cmd::Dissect { input, pattern, between, at } => {
                let e = self.input(input, "Dissect")?;
                let d = match super::text::Dissect::new(pattern, between) {
                    Ok(d) => d,
                    Err(e) => {
                        return self.fail(*at, format!("Invalid pattern for dissect: [{pattern}]: {e}"))
                    }
                };
                let mut outs = Vec::new();
                for n in d.names() {
                    let s = self.slot();
                    outs.push((n.to_string(), s));
                    self.put(n, Ty::Keyword, s);
                }
                let (pattern, between) = (pattern.clone(), between.clone());
                self.plan.steps.push(Step::Dissect { input: e, pattern, between, outs });
            }
            Cmd::Grok { input, pattern, at } => {
                let e = self.input(input, "Grok")?;
                let names = match super::text::grok_names(pattern) {
                    Ok(l) => l,
                    Err(e) => return self.fail(*at, format!("Invalid grok pattern [{pattern}]: [{e}]")),
                };
                let mut outs = Vec::new();
                for (n, ty) in names {
                    let s = self.slot();
                    self.put(&n, ty, s);
                    outs.push((n, s, ty));
                }
                self.plan.steps.push(Step::Grok { input: e, pattern: pattern.clone(), outs });
            }
            Cmd::Lookup { index, on, at } => {
                let mut cols = Vec::new();
                for (n, at) in on {
                    cols.push(self.column(n, *at)?);
                }
                let names: Vec<String> = on.iter().map(|x| x.0.clone()).collect();
                let other = self.world.other(index, &names).or_else(|e| {
                    if e.status == 403 {
                        Err(e)
                    } else {
                        self.fail(*at, e.reason)
                    }
                })?;
                for (c, t) in cols.iter().zip(&other.on) {
                    if c.ty == Ty::Unsupported || c.ty.with(*t).is_none() {
                        let (n, a, b) = (&c.name, c.ty.name(), t.name());
                        return self.fail(*at, format!("JOIN left field [{n}] of type [{a}] is incompatible with right field [{n}] of type [{b}]"));
                    }
                }
                self.join(cols.iter().map(|c| c.slot).collect(), other);
            }
            Cmd::Enrich { policy, on, with, at } => self.enrich(policy, on.as_ref(), with, *at)?,
            Cmd::Known { aliases, tables } => {
                self.aliases.clear();
                for a in aliases {
                    self.aliases.entry(a.name.clone()).or_insert_with(|| Some(a.node.clone()));
                }
                self.bound.clear();
                self.tables = tables.clone();
            }
            Cmd::Select(l) => self.select(l)?,
        }
        Ok(())
    }

    fn enrich(
        &mut self,
        (name, at): &(String, Span),
        on: Option<&(String, Span)>,
        with: &[(String, String)],
        whole: Span,
    ) -> Res<()> {
        let told = |e: EsError, at: Span| if e.status == 403 { e } else { self.wrong(at, e.reason) };
        let policy = self.world.policy(name).map_err(|e| told(e, *at))?;
        let (on, at) = on.map_or((policy.field.as_str(), whole), |o| (o.0.as_str(), o.1));
        let on = self.column(on, at)?;
        let allowed =
            [Ty::Keyword, Ty::Text, Ty::Ip, Ty::Long, Ty::Int, Ty::Double, Ty::Date].contains(&on.ty);
        let is_fit = on.ty.is_text()
            || match policy.points.as_ref().map(|p| p.span()) {
                None => true,
                Some(Ends::Date) => on.ty == Ty::Date,
                Some(Ends::Ip) => on.ty == Ty::Ip,
                Some(Ends::Long) => on.ty.is_whole(),
                Some(Ends::Double) => on.ty.is_number(),
            };
        let is_place = matches!(on.ty, Ty::Point | Ty::Shape);
        if policy.is_geo() && !is_place {
            let m = format!(
                "Unsupported type [{}] for enrich matching field [{}]; only [geo_point, geo_shape] allowed for \
                 type [geo_match]",
                on.ty.name(),
                on.name
            );
            return self.fail(at, m);
        }
        if !allowed && !policy.is_geo() {
            let (ty, kind) = (on.ty.name(), if policy.points.is_some() { "range" } else { "match" });
            return self.fail(
                at,
                format!(
                    "Unsupported type [{ty}] for enrich matching field [{}]; only [keyword, text, ip, long, \
                     integer, float, double, datetime] allowed for type [{kind}]",
                    on.name
                ),
            );
        }
        if !is_fit && !policy.is_geo() {
            let of = policy.points.as_ref().map_or("", |p| p.ty.trim_end_matches("_range"));
            let ty = on.ty.name();
            return self.fail(
                at,
                format!("ENRICH range and input types are incompatible: range[{of}], input[{ty}]"),
            );
        }
        let mut fields = Vec::new();
        let mut names = Vec::new();
        for (name, there) in with {
            let Some(c) = policy.columns.iter().find(|c| c.0 == *there) else {
                let hint = hint(&similar(there, policy.columns.iter().map(|c| c.0.as_str())));
                let m = format!("Enrich field [{there}] not found in enrich policy [{}]{hint}", policy.name);
                return self.fail(whole, m);
            };
            names.push(name.clone());
            fields.push(c.clone());
        }
        if with.is_empty() {
            fields = policy.columns.clone();
            names = fields.iter().map(|f| f.0.clone()).collect();
        }
        let (find, rows) = self.world.copied(&policy, &fields).map_err(|e| told(e, whole))?;
        let on = on.slot;
        let mut outs = Vec::new();
        for (name, (_, ty)) in names.iter().zip(&fields) {
            let s = self.slot();
            outs.push(s);
            self.put(name, *ty, s);
        }
        self.plan.steps.push(Step::Enrich { on, outs, find, rows });
        Ok(())
    }

    fn join(&mut self, on: Vec<Slot>, other: Other) {
        let mut outs = Vec::new();
        for (name, ty) in &other.columns {
            let s = self.slot();
            outs.push(s);
            self.put(name, *ty, s);
        }
        self.plan.steps.push(Step::Join { on, outs, table: other.rows, one: false });
    }

    fn from(&mut self, indices: &str, metadata: &[String], at: Span) -> Res<()> {
        self.seen = self.world.fields(indices)?;
        for (name, s) in &self.seen {
            let mut l = s.types.keys().map(|t| Ty::of(t));
            let first = l.next().unwrap_or(Ty::Unsupported);
            // Several types are none, but a text is a text.
            let ty = if l.all(|t| t == first) { first } else { Ty::Unsupported };
            let slot = self.next;
            self.next += 1;
            self.plan.fields.push(Field { slot, name: name.clone(), ty });
            let mut c = Column::new(name, ty, slot);
            if let (true, Some(t), 1) = (self.q.sql && ty != Ty::Date, s.types.keys().next(), s.types.len()) {
                self.labels.insert(slot, t.clone());
                c.label = Some(t.clone());
            }
            self.cols.push(c);
        }
        for m in metadata {
            let Some((name, ty)) = METADATA.iter().find(|x| x.0 == m) else {
                return self.fail(at, format!("unsupported metadata field [{m}]"));
            };
            let slot = self.slot();
            self.plan.fields.push(Field { slot, name: (*name).into(), ty: *ty });
            self.put(name, *ty, slot);
        }
        Ok(())
    }

    fn unknown<T>(&self, name: &str, at: Span) -> Res<T> {
        let l = similar(name, self.cols.iter().map(|c| c.name.as_str()));
        self.fail(at, format!("Unknown column [{name}]{}", hint(&l)))
    }

    fn column(&self, name: &str, at: Span) -> Res<Column> {
        match self.known(name) {
            Some(c) => Ok(c.clone()),
            None => self.unknown(name, at),
        }
    }

    fn known(&self, name: &str) -> Option<&Column> {
        let find = |n: &str| self.cols.iter().find(|c| c.name == n);
        let short = |t: &String| name.strip_prefix(t.as_str())?.strip_prefix('.');
        find(name).or_else(|| self.tables.iter().filter_map(short).find_map(find))
    }

    /// Remembers what SQL calls the type of a column.
    fn label(&mut self, n: &Node, slot: Slot) {
        if let Kind::Typed(_, l) = &n.kind {
            self.labels.insert(slot, (*l).into());
        }
    }

    fn matching(&self, p: &str, at: Span) -> Res<Vec<Column>> {
        if !is_pattern(p) {
            return self.column(&p.replace("\\*", "*"), at).map(|c| vec![c]);
        }
        let l: Vec<_> = self.cols.iter().filter(|c| glob(p, &c.name)).cloned().collect();
        if l.is_empty() && p != "*" {
            return self.fail(at, format!("No matches found for pattern [{p}]"));
        }
        Ok(l)
    }

    fn input(&mut self, n: &Node, what: &str) -> Res<Ex> {
        let (e, ty) = self.expr(n)?;
        if !ty.is_text() {
            let text = self.q.text(n.at);
            return self.fail(
                n.at,
                format!(
                    "{what} only supports KEYWORD or TEXT values, found expression [{text}] type [{}]",
                    ty.name()
                ),
            );
        }
        Ok(e)
    }

    fn eval(&mut self, l: &[Named]) -> Res<()> {
        for n in l {
            let (e, ty) = self.expr(&n.node)?;
            if ty.is_span() {
                let text = self.q.text(n.node.at);
                return self.fail(
                    n.node.at,
                    format!(
                        "EVAL does not support type [{}] as the return data type of expression [{text}]",
                        ty.name()
                    ),
                );
            }
            let s = self.keep(e);
            self.put(&n.name, ty, s);
        }
        Ok(())
    }

    /// The column that has the result of an expression.
    fn keep(&mut self, e: Ex) -> Slot {
        if let Ex::Col(s) = e {
            return s;
        }
        let s = self.slot();
        self.plan.steps.push(Step::Eval(vec![(s, e)]));
        s
    }

    fn sort(&mut self, l: &[Order]) -> Res<()> {
        let mut keys = Vec::new();
        for o in l {
            let (e, ty) = self.expr(&o.node)?;
            if matches!(ty, Ty::Unsupported | Ty::Source | Ty::Point | Ty::Shape) {
                return self.fail(o.node.at, format!("cannot sort on {}", ty.name()));
            }
            // A constant sorts nothing.
            if !e.is_lit() {
                keys.push(Key { slot: self.keep(e), desc: o.desc, nulls_first: o.nulls_first });
            }
        }
        if !keys.is_empty() {
            self.plan.steps.push(Step::Sort { keys, limit: None });
        }
        Ok(())
    }

    fn stats(&mut self, aggs: &[Named], by: &[Named]) -> Res<()> {
        let mut g = Groups::default();
        let mut keys = Vec::new();
        for n in by {
            let (e, ty) = self.expr(&n.node)?;
            let is_place = matches!(ty, Ty::Point | Ty::Shape);
            if matches!(ty, Ty::Unsupported | Ty::Source) || ty.is_span() || is_place && self.cx.sql {
                return self.fail(
                    n.node.at,
                    format!(
                        "cannot group by on [{}] type for grouping [{}]",
                        ty.name(),
                        self.q.text(n.node.at)
                    ),
                );
            }
            let from = self.keep(e);
            let to = self.slot();
            if let Some(l) = self.labels.get(&from).cloned() {
                self.labels.insert(to, l);
            }
            self.label(&n.node, to);
            keys.push((from, to));
            g.by.push((n.clone(), to, if self.q.sql { ty.plain() } else { ty }));
        }
        self.groups = Some(g);
        let mut out = Vec::new();
        for n in aggs {
            let (e, ty) = self.expr(&n.node)?;
            out.push((n, e, ty));
        }
        let g = self.groups.take().unwrap_or_default();
        self.plan.steps.push(Step::Stats { keys, aggs: g.aggs });
        self.fresh = false;
        self.cols.clear();
        self.seen.clear();
        self.bound.clear();
        for (n, e, ty) in out {
            let s = self.keep(e);
            self.label(&n.node, s);
            self.put(&n.name, ty, s);
        }
        for (n, s, ty) in g.by {
            self.put(&n.name, ty, s);
        }
        Ok(())
    }

    fn select(&mut self, l: &[Named]) -> Res<()> {
        let mut out: Vec<Column> = Vec::new();
        for n in l {
            if let Kind::Name(p) = &n.node.kind {
                if p.contains('*') {
                    // Another way to index a field is no column of its own.
                    let sub = |c: &Column| {
                        let l = c.name.match_indices('.').map(|x| &c.name[..x.0]);
                        l.into_iter().any(|p| self.cols.iter().any(|c| c.name == p))
                    };
                    let bare = self.tables.iter().any(|t| p.strip_prefix(t.as_str()) == Some(".*"));
                    let fits = |c: &&Column| {
                        !METADATA.iter().any(|m| m.0 == c.name)
                            && c.ty != Ty::Unsupported
                            && !sub(c)
                            && (p == "*" || bare || glob(p, &c.name))
                    };
                    let found: Vec<Column> = self.cols.iter().filter(fits).cloned().collect();
                    if found.is_empty() && p != "*" {
                        return self.fail(n.node.at, format!("Cannot determine columns for [{p}]"));
                    }
                    out.extend(found);
                    continue;
                }
            }
            let (e, ty) = self.expr(&n.node)?;
            let slot = self.keep(e);
            // The same field may be there twice, once as another type.
            let known = self.labels.get(&slot).cloned();
            let label = match &n.node.kind {
                Kind::Typed(_, l) => Some(l.to_string()),
                _ => known.clone(),
            };
            if known.is_none() {
                self.label(&n.node, slot);
            }
            out.push(Column { label, ..Column::new(&n.name, ty, slot) });
        }
        self.cols = out;
        Ok(())
    }

    fn all(&mut self, l: &[Node]) -> Res<(Vec<Ex>, Vec<Ty>)> {
        let mut out = (Vec::with_capacity(l.len()), Vec::with_capacity(l.len()));
        for n in l {
            let (e, t) = self.expr(n)?;
            out.0.push(e);
            out.1.push(t);
        }
        Ok(out)
    }

    /// Each expression goes through here, and so does what a name stands for. The parser cannot tell how
    /// deep that is.
    fn expr(&mut self, n: &Node) -> Res<(Ex, Ty)> {
        if self.deep >= DEEP {
            return self.fail(n.at, "the query is nested too deeply");
        }
        self.deep += 1;
        let r = self.resolved(n);
        self.deep -= 1;
        r
    }

    fn resolved(&mut self, n: &Node) -> Res<(Ex, Ty)> {
        if let Some(g) = &self.groups {
            if let Some((_, s, ty)) = g.by.iter().find(|(b, ..)| same(&b.node, n)) {
                return Ok((Ex::Col(*s), *ty));
            }
        }
        match &n.kind {
            Kind::Lit(v, ty) => Ok((Ex::Lit(v.clone()), *ty)),
            Kind::Name(name) => {
                if let Some(g) = &self.groups {
                    if let Some((_, s, ty)) = g.by.iter().find(|(b, ..)| b.name == *name) {
                        return Ok((Ex::Col(*s), *ty));
                    }
                    self.column(name, n.at)?;
                    if self.q.sql {
                        let keys: Vec<&str> = g.by.iter().map(|b| self.q.text(b.0.node.at)).collect();
                        let m = match &keys[..] {
                            [] => format!("Cannot use non-grouped column [{name}], there is no GROUP BY"),
                            l => {
                                format!("Cannot use non-grouped column [{name}], expected [{}]", l.join(", "))
                            }
                        };
                        return self.fail(n.at, m);
                    }
                    return self.fail(
                        n.at,
                        format!("column [{name}] must appear in the STATS BY clause or be used in an aggregate function"),
                    );
                }
                if self.known(name).is_none() {
                    if let Some(r) = self.bound.get(name) {
                        return Ok(r.clone());
                    }
                    // While it is looked at, it is not there: it is not made of itself.
                    if let Some(a) = self.aliases.get_mut(name).and_then(Option::take) {
                        let r = self.expr(&a);
                        // Computed once, however often it is used.
                        let r = r.map(|(e, ty)| match e {
                            Ex::Lit(_) => (e, ty),
                            e => {
                                let slot = self.keep(e);
                                self.label(&a, slot);
                                (Ex::Col(slot), ty)
                            }
                        });
                        self.aliases.insert(name.clone(), Some(a));
                        self.bound.insert(name.clone(), r.clone()?);
                        return r;
                    }
                }
                let c = self.column(name, n.at)?;
                if c.ty == Ty::Unsupported {
                    return self.unusable(name, n.at);
                }
                Ok((Ex::Col(c.slot), c.ty))
            }
            Kind::Star => self.fail(n.at, "[*] is only allowed in COUNT(*)"),
            Kind::Cast(e, to) => self.cast(e, *to, n.at),
            Kind::Typed(e, l) => {
                let (e, ty) = self.expr(e)?;
                Ok((e, if *l == "integer" { Ty::Int } else { ty }))
            }
            Kind::Only(agg, cond) => {
                let Some(g) = self.groups.take() else {
                    return self.fail(n.at, "WHERE needs an aggregation before it");
                };
                let r = self.expr(cond);
                self.groups = Some(g);
                let (e, ty) = r?;
                if !matches!(ty, Ty::Bool | Ty::Null) {
                    return self.fail(
                        cond.at,
                        format!("Condition expression needs to be boolean, found [{}]", ty.name()),
                    );
                }
                let s = self.keep(e);
                let set = |b: &mut Self, s| {
                    if let Some(g) = &mut b.groups {
                        g.only = s;
                    }
                };
                set(self, Some(s));
                let r = self.expr(agg);
                set(self, None);
                r
            }
            Kind::Call(f, args) => self.call(f, args, n),
        }
    }

    /// Why a field of no or several types cannot be used.
    fn unusable<T>(&self, name: &str, at: Span) -> Res<T> {
        let Some(s) = self.seen.get(name) else {
            return self.fail(at, format!("Cannot use field [{name}] with unsupported type"));
        };
        if s.types.len() == 1 {
            let t = s.types.keys().next().map_or("", String::as_str);
            return self.fail(at, format!("Cannot use field [{name}] with unsupported type [{t}]"));
        }
        let l: Vec<String> = s
            .types
            .iter()
            .map(|(t, i)| {
                let more =
                    if i.len() > 3 { format!(" and [{}] other indices", i.len() - 3) } else { String::new() };
                format!("[{t}] in [{}]{more}", i.iter().take(3).cloned().collect::<Vec<_>>().join(", "))
            })
            .collect();
        self.fail(
            at,
            format!(
                "Cannot use field [{name}] due to ambiguities being mapped as [{}] incompatible types: {}",
                l.len(),
                l.join(", ")
            ),
        )
    }

    fn cast(&mut self, e: &Node, to: Ty, at: Span) -> Res<(Ex, Ty)> {
        // A field with several types is converted from each of them where it is read.
        if let (Kind::Name(name), None) = (&e.kind, &self.groups) {
            let c = self.column(name, e.at)?;
            let types = self.seen.get(name).filter(|s| c.ty == Ty::Unsupported && s.types.len() > 1);
            if types.is_some_and(|s| s.types.keys().all(|t| funcs::can_cast(Ty::of(t), to, self.q.sql))) {
                let known = self.plan.fields.iter().find(|f| f.name == *name && f.ty == to).map(|f| f.slot);
                let slot = match known {
                    Some(s) => s,
                    None => {
                        let slot = self.slot();
                        self.plan.fields.push(Field { slot, name: name.clone(), ty: to });
                        slot
                    }
                };
                return Ok((Ex::Col(slot), to));
            }
        }
        let (e, from) = self.expr(e)?;
        if from == to {
            return Ok((e, to));
        }
        if !funcs::can_cast(from, to, self.q.sql) {
            let text = self.q.text(at);
            return self.fail(
                at,
                format!(
                    "argument of [{text}] must be convertible to [{}], found type [{}]",
                    to.name(),
                    from.name()
                ),
            );
        }
        let at = self.at(at);
        self.fold(Ex::Cast { e: e.into(), from, to, at }, to)
    }

    /// What is only about constants can be computed now.
    fn fold(&mut self, e: Ex, ty: Ty) -> Res<(Ex, Ty)> {
        let lit = match &e {
            Ex::Call { f, args, .. } => {
                args.iter().all(Ex::is_lit) && f != "random" && !SEARCHES.contains(&f.as_str())
            }
            Ex::Cast { e, .. } => e.is_lit(),
            _ => false,
        };
        // What cannot be computed is said here, once, and not for every row.
        let failed = |m: String| {
            let at = if let Ex::Call { at, .. } | Ex::Cast { at, .. } = &e { *at } else { 0 };
            let (l, c, _) = self.plan.place(at);
            EsError::bad("verification_exception", format!("Found 1 problem\nline {l}:{c}: {m}"))
        };
        // Its parts have been here before.
        run::check_constants(&e, self.cx).map_err(failed)?;
        if !lit {
            return Ok((e, ty));
        }
        let code = Code::new(&e, self.cx).map_err(failed)?;
        let mut found = Vec::new();
        let v = code.one(self.cx, &mut |at, m| found.push((at, m)));
        if let (true, Some((at, m))) = (self.q.sql, found.first()) {
            let (l, c, _) = self.plan.place(*at);
            return Err(EsError::bad(
                "verification_exception",
                format!("Found 1 problem\nline {l}:{c}: {m}"),
            ));
        }
        for (at, m) in found {
            self.warnings.extend(warn(&self.plan, at, &m));
        }
        Ok((Ex::Lit(v), ty))
    }

    /// Texts that stand for a date, an address and so on where one is needed.
    fn literal(&self, v: &Val, to: Ty) -> Option<Val> {
        v.as_str()?;
        if to.is_text() || !funcs::can_cast(Ty::Keyword, to, false) {
            return None;
        }
        if to == Ty::Bool
            && !v.as_str().is_some_and(|s| matches!(s.to_ascii_lowercase().as_str(), "true" | "false"))
        {
            return None;
        }
        funcs::cast(v, Ty::Keyword, to, self.cx).ok()
    }

    fn call(&mut self, f: &str, args: &[Node], n: &Node) -> Res<(Ex, Ty)> {
        if let Some(to) = converts(f, args.len()) {
            return self.cast(&args[0], to, n.at);
        }
        if aggs::find(f).is_some() || matches!(f, "present" | "absent") {
            return self.aggregate(f, args, n);
        }
        if SEARCHES.contains(&f) {
            return self.search(f, args, n);
        }
        if f == "is during" {
            return self.during(args, n);
        }
        let text = self.q.text(n.at).to_string();
        let (mut l, mut tys) = self.all(args)?;
        let at = self.at(n.at);
        let ty = match f {
            "and" | "or" => {
                if let Some(i) = tys.iter().position(|t| !matches!(t, Ty::Bool | Ty::Null)) {
                    let (t, one) = (tys[i].name(), self.q.text(args[i].at));
                    return self.fail(
                        args[i].at,
                        format!(
                            "{}argument of [{text}] must be [boolean], found value [{one}] type [{t}]",
                            nth(i, 2)
                        ),
                    );
                }
                Ty::Bool
            }
            "case" | "coalesce" => {
                if l.is_empty() || f == "case" && l.len() < 2 {
                    return self.fail(n.at, format!("error building [{f}]: expects at least two arguments"));
                }
                let count = l.len();
                let is_value = |i: usize| f == "coalesce" || i % 2 == 1 || i + 1 == count;
                let mut out = Ty::Null;
                for i in 0..l.len() {
                    if !is_value(i) {
                        if !matches!(tys[i], Ty::Bool | Ty::Null) {
                            let (t, one) = (tys[i].name(), self.q.text(args[i].at));
                            return self.fail(args[i].at, format!("{}argument of [{text}] must be [boolean], found value [{one}] type [{t}]", nth(i, 9)));
                        }
                        continue;
                    }
                    out = match out.with(tys[i]) {
                        Some(t) => t.plain(),
                        None => {
                            let (t, one) = (tys[i].name(), self.q.text(args[i].at));
                            return self.fail(
                                args[i].at,
                                format!(
                                    "{}argument of [{text}] must be [{}], found value [{one}] type [{t}]",
                                    nth(i, 9),
                                    out.name()
                                ),
                            );
                        }
                    };
                }
                // Whole numbers become decimals among those.
                for i in 0..l.len() {
                    if is_value(i) && out == Ty::Double && tys[i].is_whole() && tys[i] != Ty::Null {
                        l[i] = Ex::Cast { e: Box::new(l[i].clone()), from: tys[i], to: out, at };
                    }
                }
                out
            }
            _ => {
                // In SQL, what is after a day is after all of it.
                let whole = |k: usize| {
                    self.q.sql && matches!((f, k), (">" | "<=", 1) | ("<" | ">=", 0) | ("is between", 2))
                };
                let Some(fun) = funcs::find(f) else {
                    let l =
                        similar(f, funcs::ALL.iter().map(|f| f.name).chain(aggs::ALL.iter().map(|a| a.name)));
                    let hint =
                        if l.is_empty() { String::new() } else { format!(", did you mean [{}]?", l[0]) };
                    return self.fail(n.at, format!("Unknown function [{f}]{hint}"));
                };
                let (min, max) = fun.count;
                if !(min..=max).contains(&l.len()) {
                    let want = match (min, max) {
                        (0, 0) => "does not take any arguments".to_string(),
                        (1, 1) => "expects exactly one argument".into(),
                        (a, b) if a == b => format!("expects exactly {a} arguments"),
                        (a, usize::MAX) => format!("expects at least {a} arguments"),
                        (a, b) => format!("expects {a} to {b} arguments"),
                    };
                    return self.fail(n.at, format!("error building [{f}]: {want}"));
                }
                let ty = loop {
                    let (i, what) = match (fun.ty)(&tys) {
                        Ok(t) => break t,
                        Err(e) => e,
                    };
                    // Maybe a text stands for something else, that of the other side first.
                    let mut to: Vec<Ty> = tys.iter().copied().filter(|t| !t.is_text()).collect();
                    if !self.q.sql {
                        to.retain(|t| !t.is_number());
                    }
                    to.extend([Ty::Date, Ty::Period, Ty::Duration, Ty::Ip, Ty::Version, Ty::Bool]);
                    let fits = |k: usize| {
                        let Ex::Lit(v) = &l[k] else { return None };
                        to.iter().find_map(|to| {
                            let v = match v.as_str().filter(|_| *to == Ty::Date && whole(k)) {
                                Some(s) => {
                                    Val::Int(dates::parse_math_in(s, self.cx.now, true, self.cx.zone)?)
                                }
                                None => self.literal(v, *to)?,
                            };
                            let mut t = tys.clone();
                            t[k] = *to;
                            match (fun.ty)(&t) {
                                Ok(_) => Some((v, *to)),
                                // The next one may have the same problem.
                                Err((j, _)) if j > i => Some((v, *to)),
                                Err(_) => None,
                            }
                        })
                    };
                    let others = if f == "in" { 1 } else { l.len() };
                    let found = std::iter::once(i).chain(0..others).filter(|k| *k < l.len());
                    match found.into_iter().find_map(|k| Some((k, fits(k)?))) {
                        Some((k, (v, t))) => {
                            l[k] = Ex::Lit(v);
                            tys[k] = t;
                            // The rest of a long list at once, as far as it can be.
                            for j in if f == "in" && k > 0 { k + 1..l.len() } else { 0..0 } {
                                if let (Ex::Lit(v), true) = (&l[j], tys[j].is_text()) {
                                    if let Some(v) = self.literal(v, t) {
                                        l[j] = Ex::Lit(v);
                                        tys[j] = t;
                                    }
                                }
                            }
                        }
                        None if i >= args.len() => return self.fail(n.at, format!("[{text}] needs {what}")),
                        None => {
                            let (t, one) = (tys[i].name(), self.q.text(args[i].at));
                            return self.fail(
                                n.at,
                                format!(
                                    "{}argument of [{text}] must be [{what}], found value [{one}] type [{t}]",
                                    nth(i, l.len())
                                ),
                            );
                        }
                    }
                };
                if self.q.sql && f == "bucket" && tys[0].is_whole() && tys[0] != Ty::Null {
                    // Of whole numbers, they are whole numbers too.
                    let e = Ex::Call { f: f.into(), args: l, ty, tys: tys.clone(), at };
                    return self.fold(Ex::Cast { e: e.into(), from: ty, to: tys[0], at }, tys[0]);
                }
                if f == "bucket" && l.len() == 4 && tys[0] == Ty::Date {
                    for k in 2..4 {
                        if let Ex::Lit(v) = &l[k] {
                            if let Some(v) = self.literal(v, Ty::Date) {
                                l[k] = Ex::Lit(v);
                                tys[k] = Ty::Date;
                            }
                        }
                    }
                }
                ty
            }
        };
        self.fold(Ex::Call { f: f.into(), args: l, ty, tys, at }, ty)
    }

    /// Whether a date is within one of several days, hours and so on, which are written as texts. For
    /// anything else it is the same as `IN`.
    fn during(&mut self, args: &[Node], n: &Node) -> Res<(Ex, Ty)> {
        let (x, ty) = self.expr(&args[0])?;
        let mut l = Vec::new();
        for a in &args[1..] {
            let span = match self.expr(a)? {
                _ if ty != Ty::Date => None,
                (Ex::Lit(Val::Null), _) => continue,
                (Ex::Lit(Val::Int(i)), Ty::Date) => Some((i, i)),
                (Ex::Lit(Val::Str(s)), _) => {
                    let to = |up| dates::parse_math_in(&s, self.cx.now, up, self.cx.zone);
                    to(false).zip(to(true))
                }
                _ => None,
            };
            match span {
                Some(s) => l.push(s),
                None => return self.call("in", args, n),
            }
        }
        l.sort_unstable();
        l.dedup_by(|b, a| {
            let more = b.0 <= a.1;
            if more {
                a.1 = a.1.max(b.1);
            }
            more
        });
        let ends = l.into_iter().flat_map(|(a, b)| [Ex::Lit(Val::Int(a)), Ex::Lit(Val::Int(b))]);
        let args: Vec<Ex> = std::iter::once(x).chain(ends).collect();
        let (tys, at) = (vec![Ty::Date; args.len()], self.at(n.at));
        self.fold(Ex::Call { f: "is during".into(), args, ty: Ty::Bool, tys, at }, Ty::Bool)
    }

    fn search(&mut self, f: &str, args: &[Node], n: &Node) -> Res<(Ex, Ty)> {
        let text = self.q.text(n.at).to_string();
        if self.groups.is_some() || self.plan.rows.is_some() {
            return self.fail(n.at, format!("[{text}] can only be used in WHERE right after FROM"));
        }
        let mut l = Vec::new();
        let fields = usize::from(!matches!(f, "qstr" | "kql" | "query"));
        if args.len() <= fields {
            return self.fail(n.at, format!("error building [{f}]: expects {} arguments", fields + 1));
        }
        for (i, a) in args.iter().enumerate() {
            match &a.kind {
                Kind::Name(name) if i < fields => {
                    let c = self.column(name, a.at)?;
                    let own = self.plan.fields.iter().find(|x| x.slot == c.slot);
                    let Some(own) = own.map(|f| f.name.clone()) else {
                        return self.fail(a.at, format!("[{text}] cannot operate on [{name}], which is not a field from an index mapping"));
                    };
                    l.push(Ex::Lit(Val::str(own)));
                }
                // Several fields, with weights.
                Kind::Lit(Val::Str(s), _) if f == "match_sql" && i < fields => {
                    l.push(Ex::Lit(Val::Str(s.clone())))
                }
                // Options have their name before them.
                Kind::Name(o) if o.starts_with('{') => l.push(Ex::Lit(Val::str(o))),
                _ if i < fields => {
                    return self.fail(a.at, format!("first argument of [{text}] must be a field"));
                }
                _ => {
                    let (e, ty) = self.expr(a)?;
                    match e {
                        Ex::Lit(Val::Null) => {
                            return self.fail(a.at, format!("argument of [{text}] cannot be null"))
                        }
                        // As it would be in JSON.
                        Ex::Lit(v) if ty == Ty::Date => l.push(Ex::Lit(Val::str(v.text(ty, self.cx.zone)))),
                        Ex::Lit(v) => l.push(Ex::Lit(v)),
                        _ => return self.fail(a.at, format!("argument of [{text}] must be a constant")),
                    }
                }
            }
        }
        let at = self.at(n.at);
        Ok((Ex::Call { f: f.into(), args: l, ty: Ty::Bool, tys: vec![], at }, Ty::Bool))
    }

    fn aggregate(&mut self, f: &str, args: &[Node], n: &Node) -> Res<(Ex, Ty)> {
        let text = self.q.text(n.at).to_string();
        let Some(g) = self.groups.take() else {
            return self.fail(n.at, format!("aggregate function [{text}] not allowed outside STATS command"));
        };
        let r = self.aggregate_in(f, args, n, &text, g.only);
        self.groups = Some(g);
        let (mut a, ty) = r?;
        let Some(g) = &mut self.groups else { return self.fail(n.at, "no groups") };
        let known = g
            .aggs
            .iter()
            .position(|b| (&b.f, &b.args, &b.consts, b.only) == (&a.f, &a.args, &a.consts, a.only));
        if let Some(k) = known {
            return Ok((Ex::Col(g.aggs[k].to), g.tys[k]));
        }
        a.to = self.next;
        self.next += 1;
        let to = a.to;
        if let ("min" | "max" | "first" | "last", Some(l)) =
            (f, a.args.first().and_then(|s| self.labels.get(s)))
        {
            let l = l.clone();
            self.labels.insert(to, l);
        }
        g.aggs.push(a);
        g.tys.push(ty);
        Ok((Ex::Col(to), ty))
    }

    fn aggregate_in(
        &mut self,
        f: &str,
        args: &[Node],
        n: &Node,
        text: &str,
        only: Option<Slot>,
    ) -> Res<(AggOf, Ty)> {
        let at = self.at(n.at);
        let none =
            |f: &str| AggOf { f: f.into(), args: vec![], tys: vec![], consts: vec![], only, to: 0, at };
        if f == "count" && (args.is_empty() || matches!(args[0].kind, Kind::Star)) {
            return Ok((none("rows"), Ty::Long));
        }
        let Some(def) = aggs::find(f) else { return self.fail(n.at, format!("Unknown function [{f}]")) };
        let (l, tys) = self.all(args)?;
        if f == "count" && l.first().is_some_and(|e| matches!(e, Ex::Lit(v) if !v.is_null())) {
            return Ok((none("rows"), Ty::Long));
        }
        let (f, def) = match aggs::find("count_rows").filter(|_| f == "count" && self.q.sql) {
            Some(rows) => ("count_rows", rows),
            None => (f, def),
        };
        let consts = l.len().saturating_sub(def.args);
        if l.len() < def.args || !(def.consts.0..=def.consts.1).contains(&consts) {
            return self.fail(n.at, format!("error building [{f}]: wrong number of arguments in [{text}]"));
        }
        let ty = match (def.ty)(&tys) {
            Ok(t) => t,
            Err((i, what)) => {
                let (t, one) = (tys[i].name(), self.q.text(args[i].at));
                return self.fail(
                    n.at,
                    format!(
                        "{}argument of [{text}] must be [{what}], found value [{one}] type [{t}]",
                        nth(i, l.len())
                    ),
                );
            }
        };
        let mut out = none(f);
        for (i, e) in l.into_iter().enumerate() {
            if i < def.args {
                out.args.push(self.keep(e));
                continue;
            }
            match e {
                Ex::Lit(v) if !v.is_null() => out.consts.push(v),
                _ => {
                    return self.fail(
                        args[i].at,
                        format!("{}argument of [{text}] must be a constant", nth(i, args.len())),
                    )
                }
            }
        }
        out.tys = tys[..def.args].to_vec();
        Ok((out, ty))
    }
}

fn is_pattern(p: &str) -> bool {
    p.replace("\\*", "").contains('*')
}

/// Functions that make another type of something.
fn converts(f: &str, n: usize) -> Option<Ty> {
    if n != 1 {
        return None;
    }
    Some(match f.strip_prefix("to_")? {
        "string" | "str" => Ty::Keyword,
        "integer" | "int" => Ty::Int,
        "long" => Ty::Long,
        "unsigned_long" | "ulong" | "ul" => Ty::Unsigned,
        "double" | "dbl" => Ty::Double,
        "boolean" | "bool" => Ty::Bool,
        "datetime" | "dt" | "date_nanos" | "datenanos" => Ty::Date,
        "ip" => Ty::Ip,
        "version" | "ver" => Ty::Version,
        "geopoint" => Ty::Point,
        "geoshape" => Ty::Shape,
        "dateperiod" => Ty::Period,
        "timeduration" => Ty::Duration,
        _ => return None,
    })
}

/// How a problem with one of the values is told, in two parts like Elasticsearch does.
pub fn warn(plan: &Plan, at: u32, m: &str) -> [String; 2] {
    let (l, c, t) = plan.place(at);
    // Some look for the names that Java has for these.
    let math = ["overflow", "by zero", "finite", "negative", "Log of"].iter().any(|w| m.contains(w));
    let kind = if math { "ArithmeticException" } else { "IllegalArgumentException" };
    [
        format!("Line {l}:{c}: evaluation of [{t}] failed, treating result as null. Only first 20 failures recorded."),
        format!("Line {l}:{c}: java.lang.{kind}: {m}"),
    ]
}
