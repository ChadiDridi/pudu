//! Queries that are kept in documents, and `percolate`, which finds those that match a document.
//!
//! Next to the field with such a query are hidden columns: the query itself, and groups of words, of each of which a
//! document has at least one if the query matches it. One group is in the index, where the words of a document find it.
//! Those of which the document has the other groups too are asked, each on its own, in a small index with nothing but
//! the documents in question. If nobody wants to know a score, some need not be asked at all.
//!
//! Numbers have words too. Each stands for all numbers that begin with the same bits.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::fmt::Write as _;
use std::ops::Bound;
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashSet;
use serde_json::Value;
use tantivy::columnar::{Column, MonotonicallyMappableToU64, StrColumn};
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{
    BooleanQuery, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, TermQuery,
};
use tantivy::query::{RangeQuery, TermSetQuery, Weight};
use tantivy::schema::{Field, IndexRecordOption, OwnedValue};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

use super::why::{At, Why};
use super::{perr, text, Ctx, Q};
use crate::docs::Failure;
use crate::error::{token, EsError};
use crate::halt::{self, Halt};
use crate::lazy::{Late, Slow, MUCH};
use crate::mapping::{push, Flat, Mapping, Target};
use crate::profile;
use crate::scan::{Nested, Numbers, Rescore};
use crate::score::{AnyOf, Bool, Boosted, Combined, Constant, DisMax, Every, Phrase};
use crate::sketch::hash_bytes;
use crate::storage::loose::{blank, Loose};

/// What the columns are called, after the name of the field.
const QUERY: &str = "#query";
const NEEDS: &str = "#needs";
const ALSO: &str = "#also";
/// In place of words, for queries that may match a document whatever is in it.
const ANY: &str = "*";
/// No value of a column may be longer than 65,530 bytes, and its name is a part of that.
const PIECE: usize = 60_000;
/// Queries that need more words than that are always asked.
const MOST_NEEDS: usize = 4096;
/// The same for the other groups, which are only there to save time.
const MOST_ALSO: usize = 256;
/// Of these are numbers made: three bits for the group, and the rest of the word.
const GROUP: u32 = 60;
const GROUPS: usize = 7;
/// In place of all that, for queries that match if the document has the words.
const EXACT: i64 = 1;
/// Longer words are kept as a number that is made of them.
const LONGEST: usize = 256;

/// How many are read at once.
const MOST_READ: usize = 256;

/// Queries that cannot be asked about documents that are in no index.
const HOMELESS: [&str; 6] =
    ["has_child", "has_parent", "knn", "percolate", super::slice::SLICE, super::why::ABOUT];

/// What a query that will be kept must not do.
#[derive(Default)]
pub struct Keeping {
    /// A field that it asks about, and that there is not.
    missing: RefCell<Option<String>>,
    /// Whether there is more to it than the words in it say, such as all fields that the index will have.
    open: Cell<bool>,
}

impl Ctx<'_> {
    /// Like `resolve`, for a field that a query names.
    pub fn field(&self, name: &str) -> Target {
        let t = self.resolve(name);
        if matches!(t, Target::Index(_)) {
            // The index can have another name later.
            self.depends();
        }
        if let (Some(k), Target::Unmapped) = (&self.keeping, &t) {
            // Those have a type, but nothing in the index.
            if self.mapping.type_name(self.mapping.real(name)) == "object" {
                k.missing.borrow_mut().get_or_insert_with(|| name.to_string());
            }
        }
        t
    }

    /// Says that a query depends on what is in the index, or on which fields there are.
    pub fn depends(&self) {
        self.keeping.iter().for_each(|k| k.open.set(true));
    }

    /// Refuses what cannot be kept.
    pub(super) fn may_keep(&self, name: &str) -> Result<()> {
        if self.keeping.is_some() && HOMELESS.contains(&name) {
            let m = format!("the [{name}] query is unsupported inside a percolator query");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        Ok(())
    }
}

/// For every other query about a field with queries.
pub fn not_directly<T>() -> Result<T> {
    let m = "Percolator fields are not searchable directly, use a percolate query instead";
    Err(EsError::bad("query_shard_exception", m).into())
}

/// What is wrong, without what kind of mistake it is.
fn bare(e: &anyhow::Error) -> String {
    let m = EsError::of(e).reason;
    m.strip_prefix("failed to create query: ").map_or(m.clone(), str::to_string)
}

/// Adds the query in a field to what goes into the index for a document.
pub fn keep(m: &Mapping, path: &str, v: &Value, out: &mut Flat) -> Result<()> {
    let wrong = |m: &str| EsError::bad("document_parsing_exception", format!("failed to parse: {m}"));
    if !v.is_object() {
        return Err(wrong("[_na] query malformed, must start with start_object").into());
    }
    let (query, needs) = (format!("{path}{QUERY}"), format!("{path}{NEEDS}"));
    if out.keyword.iter().any(|(p, _)| *p == query) {
        return Err(wrong("a document can only contain one percolator query").into());
    }
    let (searcher, fields) = blank(m.analyzed)?;
    let mut ctx = Ctx::new(fields, m, &searcher, &[], 0, Failure::default());
    let keeping = ctx.keeping.insert(Default::default()).clone();
    // What would keep the objects of `nested` fields out says nothing about documents that have none.
    let q = ctx.parse_at(v, 0).map_err(|e| wrong(&bare(&e)))?;
    if let Some(f) = keeping.missing.take() {
        return Err(wrong(&format!("No field mapping can be found for the field with name [{f}]")).into());
    }
    let mut need = if keeping.open.get() { Need::default() } else { needed(&*q) };
    let all = need.groups.len();
    need.groups.retain(|g| g.words.len() <= MOST_NEEDS);
    let found = need.groups.len().min(1);
    match best(&mut need.groups) {
        Some(g) => g.words.into_iter().for_each(|w| push(&mut out.keyword, &needs, OwnedValue::Str(w))),
        None => push(&mut out.keyword, &needs, OwnedValue::Str(ANY.into())),
    }
    let also = format!("{path}{ALSO}");
    need.groups.retain(|g| g.words.len() <= MOST_ALSO);
    need.groups.truncate(GROUPS);
    for (n, g) in (1..).zip(&need.groups) {
        for w in &g.words {
            push(&mut out.number, &also, OwnedValue::I64(n << GROUP | short(w)));
        }
    }
    if need.exact && found + need.groups.len() == all {
        push(&mut out.number, &also, OwnedValue::I64(EXACT));
    }
    let all = v.to_string();
    let mut rest = &all[..];
    for n in 0.. {
        let end = (0..=rest.len().min(PIECE)).rev().find(|i| rest.is_char_boundary(*i)).unwrap_or(0);
        let (piece, more) = rest.split_at(end);
        // The number says where it belongs, whatever order they come back in.
        push(&mut out.keyword, &query, OwnedValue::Str(format!("{n:05}{piece}")));
        rest = more;
        if rest.is_empty() {
            break;
        }
    }
    out.names.push(path.to_string());
    Ok(())
}

/// A word of a field as it is kept.
fn mark(field: Field, word: &[u8]) -> String {
    let mut out = field.field_id().to_string();
    match std::str::from_utf8(word) {
        Ok(s) if s.len() <= LONGEST => out.push_str(s),
        // If two words give the same, a query is asked that would not have to be.
        _ => {
            let _ = write!(out, "#{:016x}", hash_bytes(word));
        }
    }
    out
}

/// A word as a number.
fn short(w: &str) -> i64 {
    (hash_bytes(w.as_bytes()) >> (64 - GROUP)) as i64
}

/// The bits of a number, in the order of the numbers. Large whole ones that are close together have the same.
fn bits(n: f64) -> u64 {
    // There are two of zero.
    let b = (n + 0.0).to_bits();
    if b >> 63 == 1 {
        !b
    } else {
        b | 1 << 63
    }
}

/// The word for all numbers that are the same but for some of the last bits.
fn number(path: &str, bits: u64, without: u32) -> String {
    format!("n{path}\0{without:x} {:x}", bits >> without)
}

/// How many bits are left out.
fn steps() -> impl Iterator<Item = u32> {
    (0..64).step_by(4)
}

/// How many words a range of numbers may need at most, which is why some bits are left out.
const WIDTH: u64 = 8;

/// A range of numbers in a query that will be kept.
#[derive(Clone, Debug)]
pub struct Between(pub Bound<Term>, pub Bound<Term>);

impl Query for Between {
    fn weight(&self, s: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        RangeQuery::new(self.0.clone(), self.1.clone()).weight(s)
    }
}

impl Between {
    fn group(&self) -> Option<Group> {
        let end = |b: &Bound<Term>| match b {
            Bound::Included(t) | Bound::Excluded(t) => {
                // The path, a letter for the type and the value.
                let (rest, v) = t.serialized_value_bytes().split_last_chunk::<8>()?;
                let ((kind, path), v) = (rest.split_last()?, u64::from_be_bytes(*v));
                let n = match kind {
                    b'i' | b'd' => i64::from_u64(v) as f64,
                    b'u' => v as f64,
                    b'f' => f64::from_u64(v),
                    _ => return None,
                };
                let path = std::str::from_utf8(path.strip_suffix(&[0])?).ok()?;
                // That is how names are put together there.
                Some((path.replace('\u{1}', "."), n))
            }
            Bound::Unbounded => None,
        };
        let (lo, hi) = (end(&self.0), end(&self.1));
        let path = lo.as_ref().or(hi.as_ref())?.0.clone();
        let from = bits(lo.map_or(f64::NEG_INFINITY, |b| b.1));
        let to = bits(hi.map_or(f64::INFINITY, |b| b.1));
        let without = steps().find(|s| (to >> s).saturating_sub(from >> s) < WIDTH)?;
        let words = (from >> without..=to >> without).map(|b| number(&path, b << without, without)).collect();
        // With less than the first eleven bits, not even the size is known.
        Some(Group { words, vague: without > 52 }).filter(|g: &Group| !g.words.is_empty())
    }
}

/// Words of which a document has at least one if it matches a query.
#[derive(Clone, Default)]
struct Group {
    words: Vec<String>,
    /// Whether most documents have one.
    vague: bool,
}

/// What is known about a query: a document that it matches has a word of each group. If there is no group, nothing is
/// known.
#[derive(Default)]
struct Need {
    groups: Vec<Group>,
    /// Whether it matches each document that has them. Only true for documents without other ones inside.
    exact: bool,
}

impl Need {
    fn one(words: Vec<String>) -> Need {
        // A word that is not kept as it is could be another one.
        let exact = words.iter().all(|w| !w.contains('#'));
        let groups = if words.is_empty() { vec![] } else { vec![Group { words, vague: false }] };
        Need { exact: exact && !groups.is_empty(), groups }
    }

    /// For a query that needs all of these.
    fn all(l: Vec<Need>) -> Need {
        let exact = l.iter().all(|n| n.exact);
        Need { groups: l.into_iter().flat_map(|n| n.groups).collect(), exact }
    }

    /// For one that needs any of them.
    fn any(l: Vec<Need>) -> Need {
        let exact = !l.is_empty() && l.iter().all(|n| n.exact && n.groups.len() == 1);
        let mut out = Group::default();
        for mut n in l {
            let Some(g) = best(&mut n.groups) else { return Need::default() };
            out.words.extend(g.words);
            out.vague |= g.vague;
        }
        let groups = if out.words.is_empty() { vec![] } else { vec![out] };
        Need { groups, exact }
    }

    fn not_exact(self) -> Need {
        Need { exact: false, ..self }
    }
}

/// What finds nothing in an empty index may do so because patterns stand for no word there, so nothing is known about
/// that.
fn needed(q: &dyn Query) -> Need {
    let each = |l: &[Q]| -> Vec<Need> { l.iter().map(|q| needed(&**q)).collect() };
    let mut need = if let Some(b) = q.downcast_ref::<Bool>() {
        let mut l = each(&b.must);
        l.extend(each(&b.filter));
        let first = l.is_empty();
        if !b.should.is_empty() && (b.least > 0 || first) {
            let any = Need::any(each(&b.should));
            l.push(if b.least > 1 { any.not_exact() } else { any });
        }
        let all = Need::all(l);
        if b.not.is_empty() && !(first && b.should.is_empty()) {
            all
        } else {
            all.not_exact()
        }
    } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
        let of = |o: Occur| b.clauses().iter().filter(move |c| c.0 == o).map(|c| needed(&*c.1));
        let mut l: Vec<_> = of(Occur::Must).collect();
        if l.is_empty() {
            l.push(Need::any(of(Occur::Should).collect()));
        }
        Need::all(l).not_exact()
    } else if let Some(d) = q.downcast_ref::<DisMax>() {
        Need::any(each(&d.list))
    } else if let Some(p) = q.downcast_ref::<Phrase>() {
        let one =
            |s: &crate::score::Slot| Need::one(s.words.iter().map(|(p, w)| marked(&p.term(w))).collect());
        Need::all(p.slots.iter().map(one).collect()).not_exact()
    } else if let Some(b) = q.downcast_ref::<Boosted>() {
        needed(&*b.0)
    } else if let Some(c) = q.downcast_ref::<Constant>() {
        needed(&*c.0)
    } else if let Some(r) = q.downcast_ref::<Rescore>() {
        needed(&*r.inner).not_exact()
    } else if let Some(n) = q.downcast_ref::<Nested>() {
        needed(&*n.query).not_exact()
    } else if let Some(a) = q.downcast_ref::<AnyOf>() {
        Need::one(a.words.iter().map(|(w, _)| marked(&a.place.term(w))).collect())
    } else if let Some(c) = q.downcast_ref::<Combined>() {
        let words = c.parts.iter().flat_map(|p| c.words.iter().map(|w| marked(&p.place.term(w))));
        Need::one(words.collect()).not_exact()
    } else if q.is::<TermQuery>() || q.is::<TermSetQuery>() {
        let mut l = Vec::new();
        q.query_terms(&mut |t, _| l.push(marked(t)));
        Need::one(l)
    } else if let Some(b) = q.downcast_ref::<Between>() {
        Need { groups: b.group().into_iter().collect(), exact: false }
    } else {
        Need { groups: vec![], exact: q.is::<Every>() }
    };
    for g in &mut need.groups {
        g.words.sort_unstable();
        g.words.dedup();
    }
    need
}

fn marked(t: &Term) -> String {
    mark(t.field(), t.serialized_value_bytes())
}

/// Takes the group out that the fewest documents will have: that with the fewest words, and with the longest ones.
fn best(l: &mut Vec<Group>) -> Option<Group> {
    let much = |g: &Group| (g.vague, g.words.len(), std::cmp::Reverse(g.words.iter().map(String::len).min()));
    let n = (0..l.len()).min_by_key(|n| much(&l[*n]))?;
    Some(l.remove(n))
}

/// Some documents, and what it takes to ask the queries in a field about them.
pub struct Asking {
    /// What the request calls it.
    name: Option<String>,
    field: String,
    /// Whether the request has a list of documents, and not just one.
    pub list: bool,
    pub loose: Loose,
    /// The words of the documents in the column of those that queries need.
    needs: Vec<Term>,
    /// The same as numbers, for the other groups.
    also: FxHashSet<i64>,
    pub now: i64,
    failure: Failure,
}

impl Ctx<'_> {
    pub fn percolate(&self, b: &Value) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return perr("[percolate] query malformed, no start_object after query name");
        };
        let bad = |m: String| Err(EsError::bad("x_content_parse_exception", m).into());
        for (k, v) in o {
            let fits = match k.as_str() {
                "field" | "name" | "index" | "id" | "routing" | "preference" => v.is_string(),
                "document" => v.is_object(),
                "documents" => v.is_object() || v.is_array(),
                "version" if v.is_string() && v.as_str().is_none_or(|s| s.parse::<i64>().is_err()) => {
                    return bad("[percolate] failed to parse field [version]".into())
                }
                "version" => v.is_number() || v.is_string(),
                "boost" | "_name" => true,
                _ => return bad(format!("[percolate] unknown field [{k}]")),
            };
            if !fits {
                return bad(format!("[percolate] {k} doesn't support values of type: {}", token(v)));
            }
        }
        let illegal = |m: &str| Err(EsError::bad("illegal_argument_exception", m).into());
        let said: Vec<&str> =
            ["document", "documents", "id"].into_iter().filter(|k| o.contains_key(*k)).collect();
        match said[..] {
            [] => {
                return illegal("Required one of fields [document, documents, id], but none were specified. ")
            }
            [_] => {}
            _ => {
                let l = said.join(", ");
                return illegal(&format!("The following fields are not allowed together: [{l}] "));
            }
        }
        let Some(field) = o.get("field").map(text) else { return illegal("Required [field]") };
        let docs = match (said[0], &o.get(said[0])) {
            ("documents", Some(Value::Array(l))) if l.is_empty() => {
                let m = "Validation Failed: 1: documents is empty;";
                return Err(EsError::bad("action_request_validation_exception", m).into());
            }
            ("documents", Some(Value::Array(l))) if !l.iter().all(Value::is_object) => {
                return bad("[percolate] failed to parse field [documents]".into())
            }
            ("documents", Some(Value::Array(l))) => l.clone(),
            ("id", _) if !o.contains_key("index") => {
                return bad("Failed to build [percolate] after last required field arrived".into())
            }
            // What reads it has put it into the request before, unless it could not.
            ("id", _) => return illegal("[percolate] cannot look for a document of an index here"),
            (_, d) => d.iter().map(|d| (*d).clone()).collect(),
        };
        let list = said[0] == "documents";
        let wrong = |m: String| EsError::bad("query_shard_exception", m);
        let path = match self.resolve(&field) {
            Target::Queries(p) => p,
            Target::Unmapped if self.mapping.type_name(self.mapping.real(&field)) == "object" => {
                return Err(wrong(format!("field [{field}] does not exist")).into())
            }
            _ => {
                let ty = self.typed(&field).1;
                let m = format!("expected field [{field}] to be of type [percolator], but is of type [{ty}]");
                return Err(wrong(m).into());
            }
        };
        let loose = Loose::new(self.mapping, docs)
            .map_err(|e| wrong(format!("failed to create query: {}", bare(&e))))?;
        let words = words_of(&loose)?;
        let column = format!("{path}{NEEDS}");
        let of = |word: &str| {
            let mut t = Term::from_field_json_path(self.fields.keyword, &column, true);
            t.append_type_and_str(word);
            t
        };
        let mut needs: Vec<_> = words.iter().map(|w| of(w)).chain([of(ANY)]).collect();
        // In the order of the list that they are looked for in.
        needs.sort_unstable();
        let also = words.iter().map(|w| short(w)).collect();
        let name = o.get("name").map(text);
        let (now, failure) = (self.now, self.failure.clone());
        let asking = Arc::new(Asking { name, field: path, list, loose, needs, also, now, failure });
        self.percolates.borrow_mut().push(asking.clone());
        Ok(Box::new(Percolate(asking)))
    }
}

/// All words of some documents.
fn words_of(loose: &Loose) -> Result<FxHashSet<String>> {
    let mut out = FxHashSet::default();
    let f = &loose.fields;
    for r in loose.searcher.segment_readers() {
        for field in [f.id, f.names, f.text, f.keyword] {
            let index = r.inverted_index(field)?;
            let mut terms = index.terms().stream()?;
            while terms.advance() {
                out.insert(mark(field, terms.key()));
            }
        }
    }
    for (path, n) in &loose.numbers {
        out.extend(steps().map(|s| number(path, bits(*n), s)));
    }
    Ok(out)
}

impl Asking {
    /// How somebody calls it who has several of them.
    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.field)
    }

    /// What reads the queries of a segment.
    pub fn open(&self, r: &SegmentReader) -> tantivy::Result<Queries> {
        let c = r.fast_fields();
        let texts = c.str(&format!("k.{}{QUERY}", self.field))?;
        Ok(Queries { texts, also: c.column_opt(&format!("n.{}{ALSO}", self.field))? })
    }

    /// The context in which queries are asked about the documents.
    pub fn ctx(&self) -> Ctx<'_> {
        let l = &self.loose;
        let mut c = Ctx::new(l.fields, &l.mapping, &l.searcher, &[], self.now, self.failure.clone());
        c.alone = true;
        c
    }

    /// Why the query in a document counts what it does for the best of the others.
    pub fn why(&self, r: &SegmentReader, d: DocId) -> Result<Option<Why>> {
        let Some(v) = self.open(r)?.get(d)? else { return Ok(None) };
        let mut ctx = self.ctx();
        ctx.tell = true;
        let q = ctx.parse(&v)?;
        let best = self.found(&*q, true)?.into_iter().rev().max_by(|a, b| a.1.total_cmp(&b.1));
        let s = &self.loose.searcher;
        let (Some(doc), Some(reader)) =
            (best.and_then(|b| self.loose.number(b.0)), s.segment_readers().first())
        else {
            return Ok(None);
        };
        Ok(Some(At { searcher: s, reader, doc, numbers: &Numbers::default() }.why(&*q, 1.0)?))
    }

    /// Which of the documents a query finds.
    pub fn found(&self, q: &dyn Query, scores: bool) -> Result<Vec<(usize, Score)>> {
        let s = &self.loose.searcher;
        let how = match scores {
            true => EnableScoring::enabled_from_searcher(s),
            false => EnableScoring::disabled_from_searcher(s),
        };
        let w = profile::silent(|| q.weight(how))?;
        let mut out = Vec::new();
        for r in s.segment_readers() {
            let mut l = w.scorer(r, 1.0)?;
            while l.doc() != TERMINATED {
                if let Some(n) = self.loose.place(l.doc()) {
                    out.push((n, if scores { l.score() } else { 0.0 }));
                }
                l.advance();
            }
        }
        Ok(out)
    }

    /// What the best of the documents counts that a query finds.
    fn best(&self, q: &str, scores: bool) -> Result<Option<Score>> {
        let q = self.ctx().parse(&serde_json::from_str(q)?)?;
        Ok(self.found(&*q, scores)?.into_iter().map(|x| x.1).reduce(Score::max))
    }
}

/// The queries in a field of the documents of a segment.
pub struct Queries {
    texts: Option<StrColumn>,
    also: Option<Column<i64>>,
}

impl Queries {
    pub fn get(&self, d: DocId) -> Result<Option<Value>> {
        let Some(text) = self.texts(&[d])?.pop().filter(|s| !s.is_empty()) else { return Ok(None) };
        Ok(Some(serde_json::from_str(&text)?))
    }

    /// The queries of some documents as they were written, or nothing where there is none. Those next to each other in
    /// the column are read together.
    fn texts(&self, docs: &[DocId]) -> Result<Vec<String>> {
        let mut out = vec![String::new(); docs.len()];
        let Some(c) = &self.texts else { return Ok(out) };
        let mut places: Vec<(u64, usize)> = Vec::with_capacity(docs.len());
        for (n, d) in docs.iter().enumerate() {
            places.extend(c.ords().values_for_doc(*d).map(|place| (place, n)));
        }
        places.sort_unstable();
        let mut each: Vec<u64> = places.iter().map(|p| p.0).collect();
        each.dedup();
        let (mut at, mut next, mut wrong) = (0, each.iter(), false);
        // The pieces of one come in their own order, since they begin with a number.
        c.dictionary().sorted_ords_to_term_cb(&each, |bytes| {
            let place = next.next();
            let piece = std::str::from_utf8(bytes).ok().and_then(|s| s.get(5..));
            wrong |= piece.is_none();
            while places.get(at).is_some_and(|p| Some(&p.0) == place) {
                out[places[at].1].push_str(piece.unwrap_or_default());
                at += 1;
            }
        })?;
        anyhow::ensure!(!wrong && at == places.len(), "a stored query cannot be read");
        Ok(out)
    }
}

/// The documents with a query that matches one of some other documents.
#[derive(Clone)]
pub struct Percolate(pub Arc<Asking>);

impl fmt::Debug for Percolate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let l: Vec<String> = self.0.loose.sources.iter().map(Value::to_string).collect();
        write!(f, "PercolateQuery{{document_sources={{{}}}}}", l.join(", "))
    }
}

impl Query for Percolate {
    fn weight(&self, s: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scores = matches!(s, EnableScoring::Enabled { .. });
        Ok(Box::new(PercolateWeight { of: self.0.clone(), scores, halt: halt::own() }))
    }
}

struct PercolateWeight {
    of: Arc<Asking>,
    scores: bool,
    halt: Arc<Halt>,
}

impl Weight for PercolateWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let Some(first) = self.of.needs.first() else { return Ok(Box::new(EmptyScorer)) };
        let index = r.inverted_index(first.field())?;
        let mut some = Vec::new();
        for t in &self.of.needs {
            let Some(mut p) = index.read_postings(t, IndexRecordOption::Basic)? else { continue };
            while p.doc() != TERMINATED {
                some.push(p.doc());
                p.advance();
            }
        }
        if some.is_empty() {
            return Ok(Box::new(EmptyScorer));
        }
        some.sort_unstable();
        some.dedup();
        Ok(Late::new(Asker {
            queries: self.of.open(r)?,
            of: self.of.clone(),
            some,
            at: 0,
            ready: VecDeque::new(),
            batch: 1,
            alive: r.alive_bitset().cloned(),
            scores: self.scores,
            score: 0.0,
            boost,
            halt: self.halt.clone(),
        }))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("PercolateQuery", 0.0))
    }
}

struct Asker {
    of: Arc<Asking>,
    queries: Queries,
    /// Those with a query that may match, and which of them is the next.
    some: Vec<DocId>,
    at: usize,
    /// The next ones that have to be asked, and what.
    ready: VecDeque<(DocId, String)>,
    /// How many are read at once, which are more and more as long as all of them are asked.
    batch: usize,
    /// Queries of deleted documents are not asked.
    alive: Option<AliveBitSet>,
    scores: bool,
    score: Score,
    boost: Score,
    halt: Arc<Halt>,
}

impl Asker {
    /// The next one with a query that may match, from here on. It never goes back.
    fn next(&mut self, from: DocId) -> DocId {
        let rest = &self.some[self.at..];
        // Most of the time it is one of the next few.
        let few = rest.iter().take(8).position(|d| *d >= from);
        self.at += few.unwrap_or_else(|| rest.partition_point(|d| *d < from));
        self.some.get(self.at).copied().unwrap_or(TERMINATED)
    }

    /// Whether the query of a document may match, going by all words that it needs, and if that is enough to know.
    fn may(&self, d: DocId) -> Option<bool> {
        let (mut asked, mut there, mut exact) = (0u8, 0u8, false);
        for v in self.queries.also.iter().flat_map(|c| c.values_for_doc(d)) {
            match v >> GROUP {
                0 => exact = true,
                n => {
                    asked |= 1 << n;
                    if self.of.also.contains(&(v & ((1 << GROUP) - 1))) {
                        there |= 1 << n;
                    }
                }
            }
        }
        // The words of several documents are not those of one of them.
        (asked == there).then_some(exact && !self.scores && self.of.loose.is_plain())
    }

    /// The text of the query of a document that may match.
    fn text(&mut self, d: DocId) -> Result<String> {
        while let Some((n, s)) = self.ready.pop_front() {
            if n == d {
                return Ok(s);
            }
        }
        let rest = self.some[self.at..].iter().copied();
        let docs: Vec<_> = rest.filter(|n| *n == d || self.may(*n) == Some(false)).take(self.batch).collect();
        self.batch = (2 * self.batch).min(MOST_READ);
        self.ready = docs.iter().copied().zip(self.queries.texts(&docs)?).collect();
        Ok(self.ready.pop_front().map(|x| x.1).unwrap_or_default())
    }
}

/// Ends early if nobody waits any longer, or if something went wrong, which is told in the end.
impl Slow for Asker {
    fn find(&mut self, from: DocId) -> DocId {
        let mut d = self.next(from);
        while d != TERMINATED {
            match self.look(d) {
                Ok(()) => break,
                Err(next) => d = next,
            }
        }
        d
    }

    fn look(&mut self, d: DocId) -> Result<(), DocId> {
        let next = self.next(d);
        if next != d {
            return Err(next);
        }
        if self.halt.is_over() || self.of.failure.is_set() {
            return Err(TERMINATED);
        }
        if self.alive.as_ref().is_some_and(|a| a.is_deleted(d)) {
            return Err(self.next(d + 1));
        }
        match self.may(d) {
            None => return Err(self.next(d + 1)),
            Some(true) => {
                self.score = 0.0;
                return Ok(());
            }
            Some(false) => {}
        }
        let found = self.text(d).and_then(|q| match &*q {
            "" => Ok(None),
            q => self.of.best(q, self.scores),
        });
        match found {
            Ok(Some(s)) => {
                self.score = s;
                Ok(())
            }
            Ok(None) => Err(self.next(d + 1)),
            Err(e) => {
                self.of.failure.set(format!("a query in [{}] failed: {e}", self.of.field));
                Err(TERMINATED)
            }
        }
    }

    fn score(&mut self) -> Score {
        self.score * self.boost
    }

    fn size_hint(&self) -> u32 {
        self.some.len() as u32
    }

    fn cost(&self) -> u64 {
        MUCH + self.some.len() as u64
    }
}
