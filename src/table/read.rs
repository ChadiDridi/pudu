//! Reads the columns that a plan needs out of documents, and runs the plan on them.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::de::{DeserializeSeed, Deserializer as _, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tantivy::query::{EnableScoring, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{
    BitSet, DocAddress, DocId, DocSet, Score, Searcher, SegmentReader, Term, COLLECT_BLOCK_BUFFER_LEN,
    TERMINATED,
};

use super::funcs::{self, Cx};
use super::plan::{Ex, Field, Plan, Slot, Step};
use super::push;
use super::run::{Batch, Budget, Do, Grouper, Groups, Line, Rows, Spot, Warned, BLOCK};
use super::val::{Ip, Ty, Val};
use crate::columns::Col;
use crate::dates::Zone;
use crate::docs::Failure;
use crate::error::EsError;
use crate::fields::Num;
use crate::geo;
use crate::halt;
use crate::mapping::{Mapping, Seen, Target, SEQ_NO};
use crate::query::{self, Ctx};
use crate::search::{Place, Snapshot};
use crate::storage::{stored, Fields};

/// What one node found.
#[derive(Serialize, Deserialize)]
pub struct Part {
    pub body: Body,
    pub warned: Warned,
    /// Where the last row is, for the next part of a scan.
    pub last: Option<(u32, u32)>,
}

#[derive(Serialize, Deserialize)]
pub enum Body {
    /// The columns that are still needed.
    Rows(Vec<Vec<Val>>),
    Groups(Groups),
}

/// The result, column by column in the order of the plan.
#[derive(Default)]
pub struct Table {
    pub columns: Vec<Vec<Val>>,
    pub rows: usize,
    pub warned: Warned,
    pub last: Option<(u32, u32)>,
}

impl Plan {
    pub fn cx(&self) -> Cx {
        Cx { now: self.now, zone: Zone::parse(&self.zone).unwrap_or(Zone::UTC), sql: self.sql }
    }

    /// The columns that are needed after so many steps, in the order of their numbers.
    fn after(&self, steps: usize) -> Vec<Slot> {
        let mut need: FxHashSet<Slot> = self.out.iter().map(|c| c.slot).collect();
        for s in self.steps[steps..].iter().rev() {
            s.clone().before(&mut need);
        }
        let mut l: Vec<Slot> = need.into_iter().collect();
        l.sort_unstable();
        l
    }
}

/// Where a column of a place comes from.
enum Origin {
    Nothing,
    Same(Val),
    Score,
    Id,
    Source,
    /// Also whether SQL shows it with the digits of a `float`.
    Column(Target, Ty, bool),
    /// Documents that were written once do not have it.
    Version,
    /// The documents themselves have it as it was written, in these fields. Short texts are also in a
    /// column, and places not exactly.
    Doc {
        paths: Vec<String>,
        ty: Ty,
        name: String,
        column: Option<Target>,
        /// What its values mean, if nothing else has them.
        how: Option<Arc<(Mapping, String)>>,
    },
}

fn origin(f: &Field, m: &Mapping, ctx: &Ctx<'_>) -> Origin {
    match f.name.as_str() {
        "_id" => return Origin::Id,
        "_source" => return Origin::Source,
        "_score" => return Origin::Score,
        "_index" => return Origin::Same(Val::str(&m.index)),
        "_index_mode" => return Origin::Same(Val::str("standard")),
        "_tier" => return Origin::Same(Val::str(crate::search::TIER)),
        "_ignored" => return Origin::Nothing,
        "_version" => return Origin::Version,
        // Only asked for by the server itself.
        "_seq_no" => return Origin::Column(Target::Long(SEQ_NO.into()), Ty::Long, false),
        _ => {}
    }
    let target = ctx.resolve(&f.name);
    let real = m.real(&f.name);
    let own = match &target {
        Target::Runtime(b) => Ty::of(b.ty.name()),
        Target::Keyword(p) if p != real => Ty::Keyword,
        _ => Ty::of(m.type_name(real)),
    };
    if f.ty == Ty::Unsupported || own == Ty::Unsupported {
        return Origin::Nothing;
    }
    let paths = || {
        let base = m.parent_field(real).unwrap_or(real).to_string();
        let copied = m.fields.keys().filter(|f| m.copies(f).any(|c| c == real)).cloned();
        std::iter::once(base).chain(copied).collect::<Vec<_>>()
    };
    // Shapes are shown as they are after they were read.
    let unread = m.is_unread(real) || matches!(target, Target::Shape(_));
    let how = unread.then(|| Arc::new((m.alone(real), real.to_string())));
    let doc = |column| Origin::Doc { paths: paths(), ty: own, name: real.into(), column, how };
    match target {
        Target::Runtime(_) | Target::Unmapped => {}
        Target::Text(_) => {}
        _ if unread => return doc(None),
        _ => {}
    }
    match target {
        Target::Text(_) => {
            // A sub-field that has all of it is faster, and Elasticsearch takes that one too.
            if let Some((f, _)) = m.whole_text(real) {
                return doc(Some(Target::Keyword(f.into())));
            }
            let short = m.resolve(&format!("{real}.keyword"));
            doc(Some(short).filter(|t| matches!(t, Target::Keyword(p) if p == real)))
        }
        Target::Geo(_) => doc(Some(target)),
        Target::Unmapped
        | Target::Range(..)
        | Target::Completion(_)
        | Target::Weights(..)
        | Target::Vector(..) => match m.fields.contains_key(real) {
            true => doc(None),
            false => Origin::Nothing,
        },
        t => {
            let float = matches!(m.rules(real).num, Some(Num::Float | Num::Half));
            Origin::Column(t, own, float)
        }
    }
}

/// A field of one segment, ready to be read.
enum Load {
    Nothing,
    Same(Val),
    Score,
    Id,
    Source,
    Column(Box<Cells>),
    Version(Box<Cells>),
    /// Which documents have something, if that is known, and the number of the first path.
    Doc {
        has: Option<BitSet>,
        first: usize,
        count: usize,
        ty: Ty,
        column: Option<Box<Cells>>,
        whole: bool,
        how: Option<Arc<(Mapping, String)>>,
    },
}

struct Cells {
    col: Col,
    ty: Ty,
    /// What was read already, by raw values.
    words: FxHashMap<u64, Val>,
}

/// More different texts are not remembered.
const WORDS: usize = 1 << 16;

impl Cells {
    fn new(r: &SegmentReader, t: &Target, ty: Ty) -> tantivy::Result<Box<Cells>> {
        Ok(Box::new(Cells { col: Col::open(r, t)?, ty, words: FxHashMap::default() }))
    }

    fn read(&mut self, docs: &[DocId]) -> tantivy::Result<Vec<Val>> {
        let mut raw: Vec<(usize, u64)> = Vec::with_capacity(docs.len());
        self.col.each_number(docs, |i, v| raw.push((i, v)));
        let mut out = vec![Val::Null; docs.len()];
        if self.col.is_text() {
            if self.words.len() > WORDS {
                self.words.clear();
            }
            let mut new: Vec<u64> = raw.iter().map(|x| x.1).filter(|v| !self.words.contains_key(v)).collect();
            new.sort_unstable();
            new.dedup();
            for (v, s) in new.iter().zip(self.col.strings(&new)?) {
                self.words.insert(*v, word(s, self.ty));
            }
        }
        let one = |v: u64| match self.ty {
            _ if self.col.is_text() => self.words.get(&v).cloned().unwrap_or_default(),
            Ty::Bool => Val::Bool(v != 0),
            Ty::Point => {
                let (lat, lon) = geo::unpack(self.col.as_i64(v));
                Val::Point(lat, lon)
            }
            Ty::Double => Val::Num(self.col.as_f64(v)),
            // Larger numbers than others can have.
            Ty::Unsigned if matches!(self.col, Col::U(_)) && v > i64::MAX as u64 => Val::Num(v as f64),
            _ => Val::Int(self.col.as_i64(v)),
        };
        let mut k = 0;
        while k < raw.len() {
            let i = raw[k].0;
            let end = raw[k..].iter().position(|x| x.0 != i).map_or(raw.len(), |n| k + n);
            out[i] = match &raw[k..end] {
                [(_, v)] => one(*v),
                l => {
                    let mut l: Vec<Val> = l.iter().map(|x| one(x.1)).collect();
                    l.sort_by(Val::order);
                    Val::many(l)
                }
            };
            k = end;
        }
        Ok(out)
    }
}

fn word(s: String, ty: Ty) -> Val {
    match ty {
        Ty::Ip => Ip::parse(&s).map_or(Val::Null, Val::Ip),
        Ty::Version => Val::Ver(s.into()),
        _ => Val::Str(s.into()),
    }
}

/// Where to read what is in two places.
#[derive(Clone, Copy, PartialEq)]
enum How {
    /// The same for groups, which can be made of several values of a row.
    Groups,
    /// From columns, even if places are not quite where they were.
    Fast,
    /// From columns, if they have the same.
    Same,
    /// As it was written.
    Exact,
}

/// Reads some fields of one segment.
struct Loader<'a> {
    fields: Fields,
    mapping: Arc<Mapping>,
    searcher: &'a Searcher,
    segment: u32,
    reader: &'a SegmentReader,
    origins: &'a FxHashMap<Slot, (Origin, Ty)>,
    open: FxHashMap<Slot, Load>,
    /// What is looked for in documents.
    paths: Vec<String>,
    cx: &'a Cx,
    /// SQL has no lists: take the first of several values, or fail.
    lenient: bool,
    names: &'a [Field],
}

impl Loader<'_> {
    fn open(&mut self, s: Slot) -> tantivy::Result<&mut Load> {
        if !self.open.contains_key(&s) {
            let l = match self.origins.get(&s).map(|o| &o.0) {
                None | Some(Origin::Nothing) => Load::Nothing,
                Some(Origin::Same(v)) => Load::Same(v.clone()),
                Some(Origin::Score) => Load::Score,
                Some(Origin::Id) => Load::Id,
                Some(Origin::Source) => Load::Source,
                Some(Origin::Column(t, ty, _)) => Load::Column(Cells::new(self.reader, t, *ty)?),
                Some(Origin::Version) => {
                    let t = Target::Long(crate::mapping::VERSION.into());
                    Load::Version(Cells::new(self.reader, &t, Ty::Long)?)
                }
                Some(Origin::Doc { paths, ty, name, column, how }) => {
                    let first = self.paths.len();
                    self.paths.extend(paths.iter().cloned());
                    let has = match ty {
                        Ty::Text if how.is_none() => Some(self.having(name)?),
                        _ => None,
                    };
                    let whole = matches!(column, Some(Target::Keyword(f)) if f != name);
                    let mut col = None;
                    if let Some(t) = column {
                        let c = Cells::new(self.reader, t, *ty)?;
                        // Columns have several values in another order.
                        col = (whole || *ty == Ty::Point || !c.col.is_multi()).then_some(c);
                    }
                    Load::Doc {
                        has,
                        first,
                        count: paths.len(),
                        ty: *ty,
                        column: col,
                        whole,
                        how: how.clone(),
                    }
                }
            };
            self.open.insert(s, l);
        }
        Ok(self.open.entry(s).or_insert(Load::Nothing))
    }

    /// The documents with a text field.
    fn having(&self, name: &str) -> tantivy::Result<BitSet> {
        let mut b = BitSet::with_max_value(self.reader.max_doc());
        let inv = self.reader.inverted_index(self.fields.names)?;
        let t = Term::from_field_text(self.fields.names, name);
        if let Some(mut p) = inv.read_postings(&t, IndexRecordOption::Basic)? {
            while p.doc() != TERMINATED {
                b.insert(p.doc());
                p.advance();
            }
        }
        Ok(b)
    }

    fn is_multi(&mut self, s: Slot) -> tantivy::Result<bool> {
        Ok(match self.open(s)? {
            Load::Column(c) => c.col.is_multi(),
            Load::Doc { column: Some(c), ty: Ty::Point, .. } => c.col.is_multi(),
            Load::Doc { .. } => true,
            _ => false,
        })
    }

    /// Adds columns to rows, of which the documents are given.
    fn load(
        &mut self,
        slots: &[Slot],
        docs: &[DocId],
        scores: &[Score],
        how: How,
        b: &mut Batch,
    ) -> Result<()> {
        // Several fields of one document are taken from it at once.
        let mut wanted: Vec<(Slot, Vec<usize>, Vec<Val>)> = Vec::new();
        for s in slots.iter().filter(|s| !b.has(**s)).copied().collect::<Vec<_>>() {
            let n = docs.len();
            let l = match self.open(s)? {
                Load::Nothing => vec![Val::Null; n],
                Load::Same(v) => vec![v.clone(); n],
                Load::Score => {
                    (0..n).map(|i| Val::Num(scores.get(i).map_or(0.0, |s| f64::from(*s)))).collect()
                }
                Load::Column(c) => c.read(docs)?,
                Load::Version(c) => {
                    let l = c.read(docs)?;
                    l.into_iter().map(|v| if v.is_null() { Val::Int(1) } else { v }).collect()
                }
                Load::Id | Load::Source => {
                    wanted.push((s, (0..n).collect(), vec![Val::Null; n]));
                    continue;
                }
                Load::Doc { column: Some(c), ty: Ty::Point, .. }
                    if matches!(how, How::Fast | How::Groups) =>
                {
                    c.read(docs)?
                }
                Load::Doc { has, column, ty, whole, .. } => {
                    let placed = *ty == Ty::Point && column.is_some();
                    let l = match column {
                        Some(c) if how != How::Exact || *whole || *ty == Ty::Point => c.read(docs)?,
                        _ => vec![Val::Null; n],
                    };
                    // The rest is too long for a column, or not there at all.
                    let left = |i: &usize| match placed {
                        true => !l[*i].is_null(),
                        false => l[*i].is_null() && has.as_ref().is_none_or(|h| h.contains(docs[*i])),
                    };
                    wanted.push((s, (0..n).filter(left).collect(), l));
                    continue;
                }
            };
            self.set(s, l, how, b)?;
        }
        if wanted.iter().any(|w| !w.1.is_empty()) {
            let mut at = vec![0; wanted.len()];
            let mut last: Option<(DocId, String, String)> = None;
            for (i, d) in docs.iter().enumerate() {
                let which: Vec<usize> =
                    (0..wanted.len()).filter(|w| wanted[*w].1.get(at[*w]) == Some(&i)).collect();
                if which.is_empty() {
                    continue;
                }
                if last.as_ref().is_none_or(|l| l.0 != *d) {
                    let at = DocAddress::new(self.segment, *d);
                    let (id, src) = stored(self.searcher, &self.fields, &self.mapping, at)?;
                    last = Some((*d, id, src));
                }
                let Some((_, id, src)) = &last else { continue };
                let mut found: Option<Vec<Vec<Value>>> = None;
                for w in which {
                    at[w] += 1;
                    let (s, _, out) = &mut wanted[w];
                    out[i] = match self.open.get(s) {
                        Some(Load::Id) => Val::str(id),
                        Some(Load::Source) if src.is_empty() => Val::Null,
                        Some(Load::Source) => Val::str(src),
                        Some(Load::Doc { first, count, ty, how, .. }) => {
                            let found = match &found {
                                Some(f) => f,
                                None => found.insert(pick(src, &self.paths)?),
                            };
                            let l = found[*first..first + count].iter().flatten();
                            let read = |v| match how {
                                Some(h) => known(h, v, *ty),
                                None => values(v, *ty),
                            };
                            Val::many(l.flat_map(read).collect())
                        }
                        _ => Val::Null,
                    };
                }
            }
        }
        for (s, _, l) in wanted {
            self.set(s, l, how, b)?;
        }
        Ok(())
    }

    fn set(&mut self, s: Slot, mut l: Vec<Val>, how: How, b: &mut Batch) -> Result<()> {
        if let Some((o, to)) = self.origins.get(&s) {
            let from = match o {
                Origin::Column(_, ty, _) | Origin::Doc { ty, .. } => *ty,
                _ => *to,
            };
            // The same field can have another type elsewhere.
            if from != *to && !(from.is_text() && to.is_text()) && !(from.is_whole() && to.is_whole()) {
                for v in &mut l {
                    let one = |v: &Val| funcs::cast(v, from, *to, self.cx).unwrap_or(Val::Null);
                    *v = Val::many(v.all().iter().map(one).collect());
                }
            }
        }
        let float = matches!(self.origins.get(&s), Some((Origin::Column(_, _, true), _)));
        if self.cx.sql && float && matches!(how, How::Same | How::Exact) {
            for v in &mut l {
                let short = |v: &Val| match v {
                    Val::Num(f) => Val::Num(crate::fields::short(*f)),
                    v => v.clone(),
                };
                *v = Val::many(v.all().iter().map(short).collect());
            }
        }
        // Conditions and groups are about each of several values.
        if self.cx.sql && !matches!(how, How::Groups | How::Fast) {
            for v in l.iter_mut().filter(|v| matches!(v, Val::Many(_))) {
                if !self.lenient {
                    let name = self.names.iter().find(|f| f.slot == s).map_or("a field", |f| &f.name);
                    let m = format!(
                        "Arrays (returned by [{name}]) are not supported, [field_multi_value_leniency] takes the first value"
                    );
                    return Err(EsError::bad("invalid_argument_exception", m).into());
                }
                *v = v.all().first().cloned().unwrap_or_default();
            }
        }
        b.put(s, l);
        Ok(())
    }
}

/// The values of a field that is in documents only, by the rules of its mapping, which has nothing
/// else.
fn known(how: &(Mapping, String), v: &Value, ty: Ty) -> Vec<Val> {
    match v {
        // Two numbers are one place.
        Value::Array(l) if ty != Ty::Point || !l.first().is_some_and(Value::is_number) => {
            return l.iter().flat_map(|v| known(how, v, ty)).collect();
        }
        _ => {}
    }
    match how.0.seen(&how.1, v) {
        Seen::Date(ms) => vec![Val::Int(ms)],
        Seen::Point(p) => vec![Val::Point(p.0, p.1)],
        Seen::Shape(s) => vec![Val::str(s.wkt())],
        Seen::Value(v) => values(&v, ty),
        Seen::Nothing | Seen::Ignored => vec![],
    }
}

/// The values of a field of some type, as they are in JSON.
fn values(v: &Value, ty: Ty) -> Vec<Val> {
    match (ty, v) {
        (_, Value::Null) => vec![],
        (Ty::Point, v) => {
            geo::points(v).unwrap_or_default().into_iter().map(|p| Val::Point(p.0, p.1)).collect()
        }
        (_, Value::Array(l)) => l.iter().flat_map(|v| values(v, ty)).collect(),
        (_, Value::Object(_)) => vec![],
        (Ty::Text | Ty::Keyword, Value::String(s)) => vec![Val::str(s)],
        (Ty::Text | Ty::Keyword, v) => vec![Val::str(v.to_string())],
        (_, Value::Bool(b)) => vec![Val::Bool(*b)],
        (Ty::Double, Value::Number(n)) => n.as_f64().map(Val::Num).into_iter().collect(),
        (_, Value::Number(n)) => {
            n.as_i64().map(Val::Int).or_else(|| n.as_f64().map(Val::Num)).into_iter().collect()
        }
        (_, Value::String(s)) => {
            let cx = Cx { now: 0, zone: Zone::UTC, sql: false };
            funcs::cast(&Val::str(s), Ty::Keyword, ty, &cx).into_iter().collect()
        }
    }
}

/// Finds the values at some paths, without keeping anything else of a document.
fn pick(source: &str, paths: &[String]) -> Result<Vec<Vec<Value>>> {
    let mut out = vec![vec![]; paths.len()];
    if source.is_empty() {
        return Ok(out);
    }
    let mut path = String::new();
    let mut de = serde_json::Deserializer::from_str(source);
    de.deserialize_any(Pick { paths, path: &mut path, out: &mut out })?;
    Ok(out)
}

struct Pick<'a> {
    paths: &'a [String],
    path: &'a mut String,
    out: &'a mut Vec<Vec<Value>>,
}

impl<'de> DeserializeSeed<'de> for Pick<'_> {
    type Value = ();

    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

macro_rules! nothing {
    ($($f:ident: $t:ty),*) => {
        $(fn $f<E>(self, _: $t) -> Result<(), E> {
            Ok(())
        })*
    };
}

impl<'de> Visitor<'de> for Pick<'_> {
    type Value = ();

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON")
    }

    nothing!(visit_bool: bool, visit_i64: i64, visit_u64: u64, visit_f64: f64, visit_str: &str);

    fn visit_unit<E>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        while a.next_element_seed(Pick { paths: self.paths, path: self.path, out: self.out })?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<(), A::Error> {
        let len = self.path.len();
        while let Some(k) = a.next_key::<std::borrow::Cow<'de, str>>()? {
            if len > 0 {
                self.path.push('.');
            }
            self.path.push_str(&k);
            let at = &*self.path;
            if self.paths.iter().any(|p| p == at) {
                let v: Value = a.next_value()?;
                for (p, o) in self.paths.iter().zip(self.out.iter_mut()) {
                    if p == at {
                        o.push(v.clone());
                    }
                }
            } else if self.paths.iter().any(|p| p.strip_prefix(at).is_some_and(|r| r.starts_with('.'))) {
                a.next_value_seed(Pick { paths: self.paths, path: self.path, out: self.out })?;
            } else {
                a.next_value::<IgnoredAny>()?;
            }
            self.path.truncate(len);
        }
        Ok(())
    }
}

/// How deep conditions may be nested in a query for an index.
const DEEP: usize = 20;

fn depth(e: &Ex) -> usize {
    match e {
        Ex::Call { args, .. } => 1 + args.iter().map(depth).max().unwrap_or(0),
        Ex::Cast { e, .. } => 1 + depth(e),
        _ => 0,
    }
}

/// Runs the first steps of a plan on what is on this node.
pub fn find(snap: &Snapshot, plan: &Plan, base: &Value) -> Result<Part> {
    let budget = Budget::default();
    let cx = plan.cx();
    let local = plan.local();
    let steps = plan.steps[..local].iter().map(|s| Do::new(s, &cx)).collect::<Result<Vec<_>>>()?;
    let mut warned = Warned::default();
    // What is done to rows one by one, and what puts them together.
    let (before, end) = match steps.split_last() {
        Some((l, b)) if plan.steps[local - 1].is_break() => (b, Some(l)),
        _ => (&steps[..], None),
    };
    let mut done = Gather::new(plan, end, local);
    let known: FxHashSet<Slot> = plan.fields.iter().map(|f| f.slot).collect();
    let mut late = Vec::new();
    if let Gather::Rows(r) = &mut done {
        // A field that nobody looked at yet is read when it is known which rows there will be.
        let mut used = FxHashSet::default();
        let mut remade = false;
        for s in &plan.steps[..before.len()] {
            remade |= matches!(s, Step::Expand { .. } | Step::Join { .. });
            uses(s, &mut used);
        }
        if let Some(Step::Sort { keys, .. }) = plan.steps.get(before.len()) {
            used.extend(keys.iter().map(|k| k.slot));
        }
        let score: Vec<Slot> = plan.fields.iter().filter(|f| f.name == "_score").map(|f| f.slot).collect();
        // Conditions are about places as an index has them.
        let place: Vec<Slot> = plan.fields.iter().filter(|f| f.ty == Ty::Point).map(|f| f.slot).collect();
        for (s, l) in r.slots.iter().zip(&mut r.late) {
            let left = known.contains(s) && !score.contains(s) && (!used.contains(s) || place.contains(s));
            *l = left && r.limit < usize::MAX && !remade;
            if *l {
                late.push(*s);
            }
        }
    }
    let scores = plan.fields.iter().any(|f| f.name == "_score");
    let (only, asked) = query::limits(base);
    let failure = Failure::new(only.is_some());
    let mut origins = BTreeMap::new();
    for p in snap.here() {
        if done.is_full() {
            break;
        }
        if p.searcher.num_docs() == 0 || plan.scan.is_some_and(|s| s.place != p.at as u32) {
            continue;
        }
        let m = p.idx.mapping.read();
        let mut ctx = Ctx::new(p.idx.fields, &m, &p.searcher, &[], plan.now, failure.clone());
        ctx.only = only;
        let from: FxHashMap<Slot, (Origin, Ty)> =
            plan.fields.iter().map(|f| (f.slot, (origin(f, &m, &ctx), f.ty))).collect();
        // What an index can find by itself.
        let conds: &[Ex] = match plan.steps.first() {
            Some(Step::Filter(l)) if !before.is_empty() => l,
            _ => &[],
        };
        let formed: Vec<(Slot, &str)> = plan
            .fields
            .iter()
            .map(|f| (f.slot, m.real(&f.name)))
            .filter(|(_, path)| m.is_normalized(path))
            .collect();
        let form = |slot: Slot, s: &str| {
            formed.iter().find(|f| f.0 == slot).map(|(_, path)| m.keyword_form(path, s.to_string()))
        };
        let own = (!formed.is_empty() && !conds.is_empty())
            .then(|| Step::Filter(conds.iter().map(|c| c.normalized(&form)).collect()));
        let first = own.as_ref().map(|s| Do::new(s, &cx)).transpose()?;
        let conds = match &own {
            Some(Step::Filter(l)) => l,
            _ => conds,
        };
        let name = |s: Slot| plan.fields.iter().find(|f| f.slot == s).map(|f| (f.name.as_str(), f.ty));
        let (mut filter, mut must, mut exact) = (vec![], vec![], vec![]);
        if !asked.is_null() {
            filter.push(asked.clone());
        }
        for c in conds {
            let search = c.is_search();
            let pushed = match search || depth(c) <= DEEP {
                true => push::push(c, &m, &name)?,
                false => None,
            };
            let Some(pushed) = pushed.filter(|p| search || ctx.parse(&p.query).is_ok()) else {
                if search {
                    let e =
                        "functions that search can only be combined with conditions that an index can answer";
                    return Err(EsError::bad("verification_exception", e).into());
                }
                exact.push(None);
                continue;
            };
            if search && scores { &mut must } else { &mut filter }.push(pushed.query);
            // Nothing but an index can answer some of it.
            exact.push(if search { Some(vec![]) } else { pushed.exact });
        }
        let q = match filter.is_empty() && must.is_empty() {
            true => json!({"match_all": {}}),
            false => json!({"bool": {"filter": filter, "must": must}}),
        };
        let q = ctx.visible(ctx.parse(&q)?)?;
        drop(ctx);
        drop(m);
        let scoring = match scores {
            true => EnableScoring::enabled_from_searcher(&p.searcher),
            false => EnableScoring::disabled_from_searcher(&p.searcher),
        };
        let weight = q.weight(scoring)?;
        let job = Job {
            plan,
            cx: &cx,
            before,
            first: first.as_ref(),
            last: end,
            local,
            place: p,
            ranks: p.data().ranks(&p.searcher)?,
            origins: &from,
            weight: &*weight,
            scores,
            exact: &exact,
            budget: &budget,
            rows: p.searcher.segment_readers().iter().map(|_| AtomicUsize::new(0)).collect(),
            want: done.wants(),
        };
        let mut order: Vec<usize> = (0..job.ranks.len()).collect();
        order.sort_by_key(|n| job.ranks[*n]);
        let halt = budget.halt();
        let run = |n: usize| Ok(halt::during(halt, || job.segment(order[n], &done)));
        let found = p.idx.crew.map(order.len(), run)?;
        halt.check()?;
        failure.check()?;
        let mut l = Vec::with_capacity(found.len());
        for f in found {
            let (g, w) = f?;
            warned.extend(w);
            l.push(g);
        }
        done.merge(l, &budget)?;
        if !late.is_empty() {
            origins.insert(p.at as u32, from);
        }
    }
    let mut last = None;
    let body = match done {
        Gather::Rows(r) => {
            last = r.lines.last().map(|l| (l.spot.1, l.spot.3)).filter(|_| plan.scan.is_some());
            let mut lines = r.lines;
            fetch(snap, plan, &cx, &origins, &late, &r.slots, &mut lines)?;
            failure.check()?;
            Body::Rows(lines.into_iter().map(|l| l.vals).collect())
        }
        Gather::Groups(g) => Body::Groups(g.done()),
    };
    Ok(Part { body, warned, last })
}

/// The columns that a step looks at.
fn uses(s: &Step, out: &mut FxHashSet<Slot>) {
    match s {
        Step::Filter(l) => l.iter().for_each(|e| e.uses(out)),
        Step::Eval(l) => l.iter().for_each(|e| e.1.uses(out)),
        Step::Dissect { input, .. } | Step::Grok { input, .. } => input.uses(out),
        Step::Expand { from, .. } => {
            out.insert(*from);
        }
        Step::Join { on, .. } => out.extend(on),
        Step::Enrich { on, .. } => {
            out.insert(*on);
        }
        Step::Sort { keys, .. } => out.extend(keys.iter().map(|k| k.slot)),
        Step::Limit(_) => {}
        Step::Stats { keys, aggs } => {
            out.extend(keys.iter().map(|k| k.0));
            for a in aggs {
                out.extend(a.args.iter().chain(&a.only));
            }
        }
    }
}

/// Reads what was left out of the rows that remained.
fn fetch(
    snap: &Snapshot,
    plan: &Plan,
    cx: &Cx,
    origins: &BTreeMap<u32, FxHashMap<Slot, (Origin, Ty)>>,
    late: &[Slot],
    slots: &[Slot],
    lines: &mut [Line],
) -> Result<()> {
    if late.is_empty() {
        return Ok(());
    }
    let mut order: Vec<usize> = (0..lines.len()).collect();
    order.sort_by_key(|i| lines[*i].spot);
    let same =
        |a: &usize, b: &usize| lines[*a].spot.0 == lines[*b].spot.0 && lines[*a].spot.2 == lines[*b].spot.2;
    let parts: Vec<Vec<usize>> = order.chunk_by(same).map(<[usize]>::to_vec).collect();
    for l in parts {
        let (at, _, segment, _) = lines[l[0]].spot;
        let (Some(p), Some(from)) = (snap.place(at as usize), origins.get(&at)) else { continue };
        let mut loader = Loader {
            fields: p.idx.fields,
            mapping: p.idx.mapping.read(),
            searcher: &p.searcher,
            segment,
            reader: p.searcher.segment_reader(segment),
            origins: from,
            open: FxHashMap::default(),
            paths: vec![],
            cx,
            lenient: plan.lenient,
            names: &plan.fields,
        };
        let docs: Vec<DocId> = l.iter().map(|i| lines[*i].spot.3).collect();
        let mut b = Batch::new(docs.len());
        loader.load(late, &docs, &[], How::Exact, &mut b)?;
        for s in late {
            let Some(n) = slots.iter().position(|x| x == s) else { continue };
            for (i, v) in l.iter().zip(b.take(*s)) {
                lines[*i].vals[n] = v;
            }
        }
    }
    Ok(())
}

/// What is made of the rows.
enum Gather<'a> {
    Rows(Rows),
    Groups(Box<Grouper<'a>>),
}

impl<'a> Gather<'a> {
    fn new(plan: &'a Plan, last: Option<&Do<'a>>, local: usize) -> Gather<'a> {
        let mut slots = plan.after(local);
        let mut rows = |keys: &[super::plan::Key], limit| {
            for k in keys {
                if !slots.contains(&k.slot) {
                    slots.push(k.slot);
                }
            }
            let late = vec![false; slots.len()];
            Gather::Rows(Rows::new(std::mem::take(&mut slots), late, keys.to_vec(), limit))
        };
        match last {
            Some(Do::Stats(keys, aggs)) => Gather::Groups(Grouper::new(keys, aggs).into()),
            Some(Do::Sort(keys, limit)) => rows(keys, *limit),
            Some(Do::Limit(n)) => rows(&[], Some(*n)),
            _ => rows(&[], None),
        }
    }

    /// An empty one like this.
    fn another(&self) -> Gather<'a> {
        match self {
            Gather::Rows(r) => Gather::Rows(r.another()),
            Gather::Groups(g) => Gather::Groups(g.another().into()),
        }
    }

    fn is_full(&self) -> bool {
        matches!(self, Gather::Rows(r) if r.is_full())
    }

    /// How many more rows would be enough.
    fn wants(&self) -> usize {
        match self {
            Gather::Rows(r) if !r.is_sorted() => r.limit.saturating_sub(r.lines.len()),
            _ => usize::MAX,
        }
    }

    fn add(&mut self, b: &Batch, spot: impl Fn(usize) -> Spot, budget: &Budget) -> Result<()> {
        match self {
            Gather::Rows(r) => r.add(b, spot, budget),
            Gather::Groups(g) => g.add(b, budget),
        }
    }

    fn merge(&mut self, l: Vec<Gather<'a>>, budget: &Budget) -> Result<()> {
        match self {
            Gather::Rows(r) => {
                let l = l.into_iter().filter_map(|g| if let Gather::Rows(r) = g { Some(r) } else { None });
                r.merge(l.collect(), budget);
            }
            Gather::Groups(a) => {
                for g in l {
                    if let Gather::Groups(g) = g {
                        a.merge(g.done(), budget)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// What is done in each segment of a place.
struct Job<'a, 'p> {
    plan: &'p Plan,
    cx: &'a Cx,
    before: &'a [Do<'p>],
    /// The first of these, if this index needs its own.
    first: Option<&'a Do<'a>>,
    last: Option<&'a Do<'p>>,
    local: usize,
    place: &'a Place,
    ranks: Vec<u32>,
    origins: &'a FxHashMap<Slot, (Origin, Ty)>,
    weight: &'a dyn Weight,
    scores: bool,
    /// For each of the first conditions, the columns that must not have several values if the index
    /// has checked it already.
    exact: &'a [Option<Vec<Slot>>],
    budget: &'a Budget,
    /// How many rows each segment has found, and how many are needed.
    rows: Vec<AtomicUsize>,
    want: usize,
}

impl<'p> Job<'_, 'p> {
    /// Whether the segments before this one have enough rows.
    fn is_enough(&self, segment: usize) -> bool {
        let before = self.rows.iter().zip(&self.ranks).filter(|(_, r)| **r < self.ranks[segment]);
        let mut n = 0;
        before.map(|(c, _)| c.load(Relaxed)).any(|c| {
            n += c;
            n >= self.want
        })
    }

    fn segment(&self, n: usize, like: &Gather<'p>) -> Result<(Gather<'p>, Warned)> {
        let searcher = &self.place.searcher;
        let reader = searcher.segment_reader(n as u32);
        let mut out = like.another();
        let mut warned = Warned::default();
        let after = self.plan.scan.and_then(|s| s.after);
        if after.is_some_and(|a| self.ranks[n] < a.0) {
            return Ok((out, warned));
        }
        let mut loader = Loader {
            fields: self.place.idx.fields,
            mapping: self.place.idx.mapping.read(),
            searcher,
            segment: n as u32,
            reader,
            origins: self.origins,
            open: FxHashMap::default(),
            paths: vec![],
            cx: self.cx,
            lenient: self.plan.lenient,
            names: &self.plan.fields,
        };
        let mut skip = Vec::with_capacity(self.exact.len());
        for e in self.exact {
            skip.push(match e {
                None => false,
                // One of several values is enough for SQL.
                Some(_) if self.plan.sql => true,
                Some(l) => {
                    let mut multi = false;
                    for s in l {
                        multi |= loader.is_multi(*s)?;
                    }
                    !multi
                }
            });
        }
        // What is only about how many there are, nobody has to look at.
        let sure =
            self.before.is_empty() || self.before.len() == 1 && !skip.is_empty() && skip.iter().all(|s| *s);
        if let (Some(Do::Stats([], aggs)), Gather::Groups(g), true) = (self.last, &mut out, sure) {
            if aggs.iter().all(|a| a.f == "rows" && a.only.is_none()) {
                g.add_rows(self.weight.count(reader)?.into());
                return Ok((out, warned));
            }
        }
        // Which columns each step needs.
        let known = |s: &Slot| self.origins.contains_key(s);
        let mut needs: Vec<Vec<Slot>> = Vec::new();
        for (i, s) in self.plan.steps[..self.local].iter().enumerate() {
            let mut l = FxHashSet::default();
            match s {
                Step::Filter(c) if i == 0 => {
                    let left = c.iter().zip(&skip).filter(|x| !x.1);
                    left.for_each(|(e, _)| e.uses(&mut l));
                }
                s => uses(s, &mut l),
            }
            needs.push(l.into_iter().filter(known).collect());
        }
        let mut rest: Vec<Slot> = Vec::new();
        if let Gather::Rows(r) = &out {
            rest.extend(r.slots.iter().zip(&r.late).filter(|x| !x.1).map(|x| *x.0).filter(known));
        }
        needs.resize(self.before.len() + 1, vec![]);
        let end = needs.len() - 1;
        // Groups are told by places as they were written.
        let is_place = |s: &Slot| self.origins.get(s).is_some_and(|o| o.1 == Ty::Point);
        let written: Vec<Slot> = match self.last {
            Some(Do::Stats(keys, _)) if !self.plan.sql => keys.iter().map(|k| k.0).filter(is_place).collect(),
            _ => vec![],
        };
        needs[end].extend(rest);
        // Before rows are repeated, everything has to be there.
        for i in (0..self.before.len()).rev() {
            if matches!(self.before[i], Do::Expand { .. } | Do::Join { .. }) {
                let later: Vec<Slot> = needs[i + 1..].concat();
                needs[i].extend(later);
            }
        }
        for l in &mut needs {
            l.sort_unstable();
            l.dedup();
        }
        let (spot, rank) = (self.place.at as u32, self.ranks[n]);
        let mut block = |docs: &mut Vec<DocId>, scores: &mut Vec<Score>| -> Result<bool> {
            self.budget.halt().check()?;
            let mut b = Batch::new(docs.len());
            for (i, d) in self.before.iter().enumerate() {
                let d = self.first.filter(|_| i == 0).unwrap_or(d);
                let how = if matches!(d, Do::Filter(_)) { How::Fast } else { How::Same };
                loader.load(&needs[i], docs, scores, how, &mut b)?;
                let skip: &[bool] = if i == 0 { &skip } else { &[] };
                if let Some(rows) = d.run(self.cx, &mut b, skip, &mut warned, self.budget)? {
                    *docs = rows.iter().map(|r| docs[*r]).collect();
                    if self.scores {
                        *scores = rows.iter().map(|r| scores[*r]).collect();
                    }
                }
                if b.n == 0 {
                    break;
                }
                if self.plan.sql && matches!(d, Do::Filter(_)) {
                    // What was enough for a condition may not be shown.
                    b.drop_lists();
                }
            }
            if b.n > 0 {
                loader.load(&written, docs, scores, How::Same, &mut b)?;
                let how = if matches!(out, Gather::Groups(_)) { How::Groups } else { How::Same };
                loader.load(&needs[end], docs, scores, how, &mut b)?;
                out.add(&b, |i| (spot, rank, n as u32, docs[i]), self.budget)?;
                self.rows[n].fetch_add(b.n, Relaxed);
            }
            docs.clear();
            scores.clear();
            Ok(out.is_full() || self.want < usize::MAX && self.is_enough(n))
        };
        // Few rows are found faster in small blocks.
        let size = BLOCK.min(self.want.max(COLLECT_BLOCK_BUFFER_LEN));
        let (mut docs, mut scores) = (Vec::with_capacity(size + 64), Vec::new());
        let mut found = self.weight.scorer(reader, 1.0)?;
        if let Some((_, d)) = after.filter(|a| self.ranks[n] == a.0) {
            if found.doc() <= d {
                found.seek(d + 1);
            }
        }
        let alive = reader.alive_bitset();
        let mut buf = [0; COLLECT_BLOCK_BUFFER_LEN];
        loop {
            if self.scores {
                let d = found.doc();
                if d == TERMINATED {
                    break;
                }
                if alive.is_none_or(|a| a.is_alive(d)) {
                    docs.push(d);
                    scores.push(found.score());
                }
                found.advance();
            } else {
                let n = found.fill_buffer(&mut buf);
                if n == 0 {
                    break;
                }
                match alive {
                    Some(a) => docs.extend(buf[..n].iter().filter(|d| a.is_alive(**d))),
                    None => docs.extend(&buf[..n]),
                }
            }
            if docs.len() >= size && block(&mut docs, &mut scores)? {
                break;
            }
        }
        if !docs.is_empty() {
            block(&mut docs, &mut scores)?;
        }
        Ok((out, warned))
    }
}

/// Runs a plan. `base` is a query that limits what is looked at, see `query::limited`.
pub fn run(snap: Option<&Snapshot>, plan: &Plan, base: &Value) -> Result<Table> {
    let budget = Budget::default();
    let cx = plan.cx();
    let mut warned = Warned::default();
    let mut from = 0;
    let mut end = None;
    let mut b;
    match (&plan.rows, snap) {
        (None, Some(snap)) => {
            let local = plan.local();
            let parts = snap.tables(plan, base)?;
            let last = plan.steps[..local].last().map(|s| Do::new(s, &cx)).transpose()?;
            let last = last.filter(|_| plan.steps[local - 1].is_break());
            let mut slots = vec![];
            if let Gather::Rows(r) = Gather::new(plan, last.as_ref(), local) {
                slots = r.slots;
            }
            let mut rows = Vec::new();
            let mut groups = None;
            if let Some(Do::Stats(keys, aggs)) = &last {
                groups = Some(Grouper::new(keys, aggs));
            }
            let several = parts.len() > 1;
            for p in parts {
                warned.extend(p.warned);
                end = end.max(p.last);
                match (p.body, &mut groups) {
                    (Body::Rows(l), _) => rows.extend(l),
                    (Body::Groups(g), Some(all)) => all.merge(g, &budget)?,
                    _ => {}
                }
            }
            b = match groups {
                Some(g) => g.finish(&mut warned),
                None => Batch::from_rows(&slots, rows),
            };
            // Each part was in order, and had no more than needed.
            if let (Some(d @ (Do::Sort(..) | Do::Limit(_))), true) = (&last, several) {
                d.run(&cx, &mut b, &[], &mut warned, &budget)?;
            }
            from = local;
        }
        (rows, _) => {
            let rows = rows.as_deref().unwrap_or_default();
            b = Batch::new(rows.len());
            let slots: Vec<Slot> = rows.first().map_or(vec![], |r| r.iter().map(|c| c.0).collect());
            for (n, s) in slots.into_iter().enumerate() {
                b.put(s, rows.iter().map(|r| r[n].1.clone()).collect());
            }
        }
    }
    for s in &plan.steps[from..] {
        Do::new(s, &cx)?.run(&cx, &mut b, &[], &mut warned, &budget)?;
    }
    let columns = plan.out.iter().map(|c| b.take(c.slot)).collect();
    Ok(Table { columns, rows: b.n, warned, last: end })
}
