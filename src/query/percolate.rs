//! Queries that are kept in documents, and `percolate`, which finds those that match a document.
//!
//! Next to the field with such a query are two hidden columns: the query itself, and words of which a document has at
//! least one if the query matches it. Only the queries with a word of the document are asked, each on its own, in a
//! small index with nothing but the documents in question.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;
use tantivy::columnar::StrColumn;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{
    BooleanQuery, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer, TermQuery,
};
use tantivy::query::{TermSetQuery, Weight};
use tantivy::schema::{Field, IndexRecordOption, OwnedValue};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

use super::why::{At, Why};
use super::{perr, text, Ctx, Q};
use crate::docs::Failure;
use crate::error::{token, EsError};
use crate::halt::{self, Halt};
use crate::lazy::{Late, Slow, MUCH};
use crate::mapping::{push, Flat, Mapping, Target};
use crate::scan::{Nested, Rescore};
use crate::score::{AnyOf, Bool, Boosted, Combined, Constant, DisMax, Phrase};
use crate::storage::loose::{blank, Loose};

/// What the columns are called, after the name of the field.
const QUERY: &str = "#query";
const NEEDS: &str = "#needs";
/// In place of words, for queries that may match a document whatever is in it.
const ANY: &str = "*";
/// No value of a column may be longer than 65,530 bytes, and its name is a part of that.
const PIECE: usize = 60_000;
/// Queries that need more words than that are always asked.
const MOST_NEEDS: usize = 4096;
/// Longer words are kept as a number that is made of them.
const LONGEST: usize = 256;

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
    let q = ctx.parse(v).map_err(|e| wrong(&bare(&e)))?;
    if let Some(f) = keeping.missing.take() {
        return Err(wrong(&format!("No field mapping can be found for the field with name [{f}]")).into());
    }
    let words = if keeping.open.get() { None } else { needed(&*q) };
    match words.filter(|l| l.len() <= MOST_NEEDS) {
        Some(l) => l.into_iter().for_each(|w| push(&mut out.keyword, &needs, OwnedValue::Str(w))),
        None => push(&mut out.keyword, &needs, OwnedValue::Str(ANY.into())),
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
        // FNV-1a. If two words give the same, a query is asked that would not have to be.
        _ => {
            let add = |h: u64, b: &u8| (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3);
            let _ = write!(out, "#{:016x}", word.iter().fold(0xcbf2_9ce4_8422_2325, add));
        }
    }
    out
}

/// Words of which a document has at least one if it matches a query. `None` if nothing is known about it. What finds
/// nothing in an empty index may do so because patterns stand for no word there, so nothing is known about that either.
fn needed(q: &dyn Query) -> Option<Vec<String>> {
    let any = |l: &[Q]| -> Option<Vec<String>> {
        let l = l.iter().map(|q| needed(&**q)).collect::<Option<Vec<_>>>()?;
        Some(l.concat()).filter(|l| !l.is_empty() && l.len() <= MOST_NEEDS)
    };
    let mut l = if let Some(b) = q.downcast_ref::<Bool>() {
        let musts = b.must.iter().chain(&b.filter);
        let mut l: Vec<_> = musts.clone().filter_map(|q| needed(&**q)).collect();
        if b.least > 0 || musts.count() == 0 {
            l.extend(any(&b.should));
        }
        best(l)?
    } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
        let of = |o: Occur| b.clauses().iter().filter(move |c| c.0 == o).map(|c| &c.1);
        let mut l: Vec<_> = of(Occur::Must).filter_map(|q| needed(&**q)).collect();
        if of(Occur::Must).count() == 0 {
            l.extend(any(&of(Occur::Should).map(|q| q.box_clone()).collect::<Vec<_>>()));
        }
        best(l)?
    } else if let Some(d) = q.downcast_ref::<DisMax>() {
        any(&d.list)?
    } else if let Some(p) = q.downcast_ref::<Phrase>() {
        let one =
            |s: &crate::score::Slot| s.words.iter().map(|(p, w)| marked(&p.term(w))).collect::<Vec<_>>();
        best(p.slots.iter().map(one).filter(|l| !l.is_empty()).collect())?
    } else if let Some(b) = q.downcast_ref::<Boosted>() {
        needed(&*b.0)?
    } else if let Some(c) = q.downcast_ref::<Constant>() {
        needed(&*c.0)?
    } else if let Some(r) = q.downcast_ref::<Rescore>() {
        needed(&*r.inner)?
    } else if let Some(n) = q.downcast_ref::<Nested>() {
        needed(&*n.query)?
    } else if let Some(a) = q.downcast_ref::<AnyOf>() {
        a.words.iter().map(|(w, _)| marked(&a.place.term(w))).collect()
    } else if let Some(c) = q.downcast_ref::<Combined>() {
        c.parts.iter().flat_map(|p| c.words.iter().map(|w| marked(&p.place.term(w)))).collect()
    } else if q.is::<TermQuery>() || q.is::<TermSetQuery>() {
        let mut l = Vec::new();
        q.query_terms(&mut |t, _| l.push(marked(t)));
        l
    } else {
        return None;
    };
    l.sort_unstable();
    l.dedup();
    Some(l).filter(|l| !l.is_empty())
}

fn marked(t: &Term) -> String {
    mark(t.field(), t.serialized_value_bytes())
}

/// Of several that a document needs, the one that the fewest documents will have: that with the fewest words, and with
/// the longest ones.
fn best(l: Vec<Vec<String>>) -> Option<Vec<String>> {
    let much = |l: &Vec<String>| (l.len(), std::cmp::Reverse(l.iter().map(String::len).min()));
    l.into_iter().min_by_key(much)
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
        let needs = needs_of(&loose, self.fields.keyword, &format!("{path}{NEEDS}"))?;
        let name = o.get("name").map(text);
        let (now, failure) = (self.now, self.failure.clone());
        let asking = Arc::new(Asking { name, field: path, list, loose, needs, now, failure });
        self.percolates.borrow_mut().push(asking.clone());
        Ok(Box::new(Percolate(asking)))
    }
}

/// All words of some documents, where the queries that need them say so.
fn needs_of(loose: &Loose, field: Field, column: &str) -> Result<Vec<Term>> {
    let of = |word: &str| {
        let mut t = Term::from_field_json_path(field, column, true);
        t.append_type_and_str(word);
        t
    };
    let mut out = vec![of(ANY)];
    let f = &loose.fields;
    for r in loose.searcher.segment_readers() {
        for field in [f.id, f.names, f.text, f.keyword] {
            let index = r.inverted_index(field)?;
            let mut terms = index.terms().stream()?;
            while terms.advance() {
                out.push(of(&mark(field, terms.key())));
            }
        }
    }
    // In the order of the list that they are looked for in.
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

impl Asking {
    /// How somebody calls it who has several of them.
    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.field)
    }

    /// What reads the queries of a segment.
    pub fn open(&self, r: &SegmentReader) -> tantivy::Result<Queries> {
        Ok(Queries(r.fast_fields().str(&format!("k.{}{QUERY}", self.field))?))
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
        Ok(Some(At { searcher: s, reader, doc }.why(&*q, 1.0)?))
    }

    /// Which of the documents a query finds.
    pub fn found(&self, q: &dyn Query, scores: bool) -> Result<Vec<(usize, Score)>> {
        let s = &self.loose.searcher;
        let how = match scores {
            true => EnableScoring::enabled_from_searcher(s),
            false => EnableScoring::disabled_from_searcher(s),
        };
        let w = q.weight(how)?;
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
    fn best(&self, q: &Value, scores: bool) -> Result<Option<Score>> {
        let q = self.ctx().parse(q)?;
        Ok(self.found(&*q, scores)?.into_iter().map(|x| x.1).reduce(Score::max))
    }
}

/// The queries in a field of the documents of a segment.
pub struct Queries(Option<StrColumn>);

impl Queries {
    pub fn get(&self, d: DocId) -> Result<Option<Value>> {
        let Some(c) = &self.0 else { return Ok(None) };
        let mut l = Vec::new();
        for place in c.ords().values_for_doc(d) {
            let mut s = String::new();
            c.ord_to_str(place, &mut s)?;
            l.push(s);
        }
        l.sort_unstable();
        let all: String = l.iter().filter_map(|s| s.get(5..)).collect();
        Ok(if l.is_empty() { None } else { Some(serde_json::from_str(&all)?) })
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
        let found = self.queries.get(d).and_then(|q| match q {
            Some(q) => self.of.best(&q, self.scores),
            None => Ok(None),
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
