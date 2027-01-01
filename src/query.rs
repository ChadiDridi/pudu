//! Elasticsearch query DSL to Tantivy queries.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::ops::Bound;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::postings::BlockSegmentPostings;
use tantivy::query::{
    AllQuery, BitSetDocSet, BooleanQuery, BoostQuery, ConstScoreQuery, ConstScorer, DisjunctionMaxQuery,
    EmptyQuery, EnableScoring, ExistsQuery, Explanation, FuzzyTermQuery, Occur, PhrasePrefixQuery,
    PhraseQuery, Query, RangeQuery, Scorer, TermQuery, TermSetQuery, Weight,
};
use tantivy::schema::{Field, IndexRecordOption, OwnedValue};
use tantivy::{BitSet, DocId, Score, Searcher, SegmentReader, Term};

use crate::columns::Col;
use crate::dates::{self, Fine, Zone};
use crate::docs::{self, Calc, Decay, DocHost, Env, Failure, Program, Runtime, Type};
use crate::entry;
use crate::error::{token, EsError};
use crate::fields::{self, Moment, Rules};
use crate::formats::DateFormat;
use crate::lazy::{self, Sift};
use crate::mapping::{Mapping, Span, Target, CHILD, OWN, VERSION};
use crate::profile::{self, Part};
use crate::qstring::{self, Ast, Leaf};
use crate::scan::{
    Check, Found, Join, Judge, Judged, Level, Nested, Numbers, Open, OpenJudge, Picks, Rescore, Scan,
};
use crate::score::{Bool, Boosted, Constant, Every, Nothing};
use crate::search::{Request, MAX_WINDOW};
use crate::storage::{analyzer, glob, Fields};
use crate::vector;
use crate::version::Version;
use crate::weights::Weights;
use crate::{geo, shape};
use edges::Edges;
use why::Why;

mod ask;
mod edges;
mod intervals;
pub mod kin;
pub mod marks;
pub mod percolate;
pub mod shapes;
pub mod similar;
pub mod slice;
mod spans;
mod special;
mod strings;
mod text;
mod weights;
pub mod why;

pub use ask::flags;
pub use kin::Kin;
pub use similar::in_java;
pub use text::Edits;

type Q = Box<dyn Query>;

#[derive(Clone)]
pub struct Ctx<'a> {
    pub fields: Fields,
    pub mapping: &'a Mapping,
    pub searcher: &'a Searcher,
    pub now: i64,
    /// For dates in a `query_string` that have none.
    zone: Zone,
    /// Runtime fields of the request. The mapping can have some as well.
    runtime: &'a [Arc<Runtime>],
    failure: Failure,
    env: OnceCell<Arc<Env>>,
    /// The `nested` field whose objects are looked at.
    pub path: Option<String>,
    /// Queries with `inner_hits`.
    pub inner: Rc<RefCell<Vec<Inner>>>,
    /// Queries that have a name.
    pub names: Rc<RefCell<Vec<(String, Q)>>>,
    /// What of each index may be seen, see `limited`.
    pub only: Option<&'a Value>,
    /// Look only at fields as they were stored.
    stored: bool,
    /// What a field cannot have is not found, where it is an error otherwise.
    lenient: bool,
    /// Whether somebody will read how the queries are written.
    pub tell: bool,
    /// How many words patterns may still stand for where the places of each have to be read.
    left: Rc<Cell<usize>>,
    /// Set while a query is looked at that will be kept in a document.
    keeping: Option<Rc<percolate::Keeping>>,
    /// Whether the documents are in no index, see `percolate`.
    pub alone: bool,
    /// Every `percolate`, unless what it finds is left out.
    pub percolates: Rc<RefCell<Vec<Arc<percolate::Asking>>>>,
    /// Whether filters inside of other queries get a clock.
    pub timed: bool,
    /// How many vectors were compared with one that was asked for.
    pub compared: Rc<Cell<u64>>,
}

/// The only key of a query that says which documents of which index may be seen.
const ONLY: &str = "pudu_only";
/// The same if some of these indices are left out. Nodes before 0.15 would not find anything in the others then, so it
/// has a name that they do not know.
const SOME: &str = "pudu_some";
/// What may be seen of all indices that are not named in the limits. This is only there if that is everything.
const REST: &str = "*";

/// A query for those who do not see everything. For each index there is the filter for its documents,
/// or `null` if all of them may be seen. Of others, nothing is. It has to be the outermost query.
pub fn limited(query: Value, sights: &Value) -> Value {
    json!({ONLY: {"indices": sights, "query": query}})
}

/// What `limited` or `leave_out` made.
fn outer(q: &Value) -> Option<&Value> {
    let o = q.as_object()?;
    o.get(SOME).or_else(|| o.get(ONLY))
}

/// Remembers something in there.
fn remember(q: &mut Value, k: &str, v: Value) {
    let name = if q.get(SOME).is_some() { SOME } else { ONLY };
    q[name][k] = v;
}

/// Whether a node of another version refused what `leave_out` made.
pub fn is_unknown(e: &EsError) -> bool {
    e.reason.contains(SOME)
}

/// The parts of what `limited` made: what may be seen, and the query. What is broken shows nothing.
pub fn limits(q: &Value) -> (Option<&Value>, &Value) {
    match outer(q) {
        Some(o) => (Some(&o["indices"]), &o["query"]),
        None => (None, q),
    }
}

/// The same query without some of the indices. They do not even have to understand it.
pub fn leave_out<'a>(q: &Value, gone: impl Iterator<Item = &'a str>) -> Value {
    let (only, inner) = limits(q);
    let mut l = match only {
        Some(o) => o.as_object().cloned().unwrap_or_default(),
        None => Map::from_iter([(REST.to_string(), Value::Null)]),
    };
    l.extend(gone.map(|n| (n.to_string(), json!(false))));
    let mut out = json!({SOME: {"indices": l, "query": inner}});
    for k in ["none", "open"] {
        if let Some(v) = outer(q).and_then(|o| o.get(k)) {
            remember(&mut out, k, v.clone());
        }
    }
    out
}

/// The indices that `leave_out` left out.
pub fn left_out(q: &Value) -> impl Iterator<Item = &str> {
    let l = limits(q).0.and_then(Value::as_object).into_iter().flatten();
    l.filter(|(_, v)| **v == Value::Bool(false)).map(|(n, _)| n.as_str())
}

/// Whether an index is among them, given what `limits` has.
pub fn is_left_out(only: Option<&Value>, index: &str) -> bool {
    only.and_then(|o| o.get(index)) == Some(&Value::Bool(false))
}

/// Whether there are limits because somebody may not see everything.
pub fn hides(only: Option<&Value>) -> bool {
    only.is_some_and(|o| o.get(REST).is_none())
}

/// Remembers in what `limited` made that there was no query, which is not the same as one for everything if a search
/// asks for suggestions.
pub fn without_query(q: &mut Value) {
    remember(q, "none", json!(true));
}

/// Remembers in what `limited` made the indices of which the asker could see everything, if they used another name for
/// them. What suggestions tell about the words of these is no secret then.
pub fn with_open(q: &mut Value, open: Vec<String>) {
    remember(q, "open", json!(open));
}

/// A query with the limits that another one has.
pub fn within(q: Value, other: Option<&Value>) -> Value {
    let Some(mut out) = other.filter(|o| outer(o).is_some()).cloned() else { return q };
    remember(&mut out, "query", q);
    let name = if out.get(SOME).is_some() { SOME } else { ONLY };
    out[name].as_object_mut().into_iter().for_each(|o| drop(o.shift_remove("none")));
    out
}

/// The indices that `with_open` remembered.
pub fn opened(q: &Value) -> Vec<String> {
    let l = outer(q).and_then(|o| o["open"].as_array());
    l.into_iter().flatten().filter_map(|i| i.as_str().map(str::to_string)).collect()
}

/// Whether a search has no query of its own.
pub fn has_none(q: Option<&Value>) -> bool {
    match q {
        None | Some(Value::Null) => true,
        Some(q) => outer(q).is_some_and(|o| o.get("none") == Some(&json!(true))),
    }
}

/// What a query says about `inner_hits`.
fn inner_hits<'v>(name: &str, b: &'v Value) -> Result<Option<&'v Value>> {
    match b.get("inner_hits") {
        Some(v @ Value::Object(_)) => Ok(Some(v)),
        None | Some(Value::Null | Value::Array(_)) => Ok(None),
        Some(_) => perr(format!("[{name}] query does not support [inner_hits]")),
    }
}

/// What is shown with a hit.
pub enum Inside {
    /// The objects of a `nested` field.
    Objects(String),
    /// Its parent or its children.
    Kin(Box<Kin>),
}

/// Asks for objects inside of a hit, or for its parent or children, that matched.
pub struct Inner {
    pub name: String,
    pub of: Inside,
    pub request: Arc<Request>,
    pub query: Q,
    /// Those asked for inside of its query.
    pub inner: Vec<Inner>,
    /// Those inside of its query that have a name.
    pub names: Vec<(String, Q)>,
}

fn perr<T>(msg: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(msg).into())
}

/// Why a `terms` query cannot take its values from a document. Those that can have become plain ones
/// before.
fn no_lookup(o: &Map<String, Value>) -> anyhow::Error {
    let wrong = |m: String| EsError::bad("x_content_parse_exception", m).into();
    let keys = ["index", "id", "path"];
    for (k, v) in o {
        if !keys.contains(&k.as_str()) && k != "routing" {
            return wrong(format!("[terms_lookup] unknown field [{k}]"));
        }
        if !v.is_string() {
            return wrong(format!("[terms_lookup] {k} doesn't support values of type: {}", token(v)));
        }
    }
    let missing: Vec<&str> = keys.into_iter().filter(|k| !o.contains_key(*k)).collect();
    let m = match missing[..] {
        [] => "[terms] values can be looked up by the queries of a search, but not here".to_string(),
        _ => format!("Required [{}]", missing.join(", ")),
    };
    EsError::bad("illegal_argument_exception", m).into()
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        v => v.to_string(),
    }
}

fn is_true(v: Option<&Value>) -> bool {
    matches!(v, Some(Value::Bool(true))) || v.and_then(Value::as_str) == Some("true")
}

fn all() -> Q {
    Box::new(AllQuery)
}

/// Whether a query looks for words that are like the ones in it.
fn looks_around(name: &str, b: &Value) -> bool {
    let says = |k: &str| b.to_string().contains(k);
    match name {
        "fuzzy"
        | "match_phrase_prefix"
        | "match_bool_prefix"
        | "span_multi"
        | "intervals"
        | "more_like_this"
        | "query_string"
        | "simple_query_string" => true,
        "match" => says("fuzziness"),
        "multi_match" => says("fuzziness") || says("prefix"),
        _ if spans::SPANS.contains(&name) => says("span_multi"),
        _ => false,
    }
}

fn none() -> Q {
    Box::new(EmptyQuery)
}

fn any(mut v: Vec<Q>) -> Q {
    match v.len() {
        0 => none(),
        1 => v.pop().unwrap(),
        _ => boolean(v.into_iter().map(|q| (Occur::Should, q)).collect()),
    }
}

fn every(mut v: Vec<Q>) -> Q {
    match v.len() {
        0 => all(),
        1 => v.pop().unwrap(),
        _ => boolean(v.into_iter().map(|q| (Occur::Must, q)).collect()),
    }
}

fn not(q: Q) -> Q {
    boolean(vec![(Occur::Must, all()), (Occur::MustNot, q)])
}

/// Several queries as one. That of Tantivy asks slow ones about more documents than it has to.
pub fn boolean(l: Vec<(Occur, Q)>) -> Q {
    if !l.iter().any(|q| lazy::slow(&*q.1)) {
        return Box::new(BooleanQuery::new(l));
    }
    let mut b = Bool::default();
    for (o, q) in l {
        match o {
            Occur::Must => b.must.push(q),
            Occur::Should => b.should.push(q),
            Occur::MustNot => b.not.push(q),
        }
    }
    Box::new(b)
}

type FieldBody<'a> = (&'a str, &'a Value, Option<&'a Map<String, Value>>);

/// `{field: value}` or `{field: {key: value, ...}}`.
fn field_body<'a>(name: &str, v: &'a Value, key: &str) -> Result<FieldBody<'a>> {
    // Alone, each of the two is the name of a field.
    let o = v.as_object().map(|o| {
        o.iter().filter(|(k, _)| o.len() == 1 || *k != "boost" && *k != "_name").collect::<Vec<_>>()
    });
    match o.as_deref() {
        Some([(f, Value::Object(m))]) => match m.get(key) {
            Some(x) => Ok((f, x, Some(m))),
            None => perr(format!("[{name}] query for field [{f}] has no [{key}]")),
        },
        Some([(f, x)]) if !x.is_array() && !x.is_null() => Ok((f, x, None)),
        _ => perr(format!("[{name}] query malformed, expected exactly one field")),
    }
}

/// Refuses to look for a value of what every document has, but nobody can look for.
fn not_a_word(f: &str) -> Result<()> {
    if ["_source", VERSION].contains(&f) {
        let m = format!("The {f} field is not searchable");
        return Err(EsError::bad("query_shard_exception", m).into());
    }
    Ok(())
}

/// Queries with a field as their key.
const NAMES_FIELD: [&str; 16] = [
    "match",
    "match_phrase",
    "match_phrase_prefix",
    "match_bool_prefix",
    "term",
    "terms",
    "prefix",
    "wildcard",
    "regexp",
    "fuzzy",
    "range",
    "intervals",
    "span_term",
    "terms_set",
    "weighted_tokens",
    "text_expansion",
];

/// Fails on options that would change the result if they were ignored.
fn only(name: &str, m: Option<&Map<String, Value>>, known: &[&str]) -> Result<()> {
    const HARMLESS: [&str; 6] = ["boost", "_name", "rewrite", "analyzer", "lenient", "max_expansions"];
    for k in m.into_iter().flat_map(|m| m.keys()) {
        if !known.contains(&k.as_str()) && !HARMLESS.contains(&k.as_str()) {
            return perr(format!("[{name}] query does not support [{k}]"));
        }
    }
    Ok(())
}

fn json_term(f: Field, path: &str) -> Term {
    Term::from_field_json_path(f, path, true)
}

pub fn str_term(f: Field, path: &str, v: &str) -> Term {
    let mut t = json_term(f, path);
    t.append_type_and_str(v);
    t
}

/// The term for a word of a text, or for all of a keyword.
pub fn word_term(f: &Fields, t: &Target, word: &str) -> Option<Term> {
    match t {
        Target::Keyword(p) | Target::Version(p) | Target::Ip(p) => Some(str_term(f.keyword, p, word)),
        Target::Text(p) => Some(str_term(f.text, p, word)),
        _ => None,
    }
}

/// The string in a term of a JSON field: `path \0 type value`.
pub fn term_word(t: &Term) -> Option<&str> {
    let b = t.serialized_value_bytes();
    let end = b.iter().position(|&b| b == 0)?;
    std::str::from_utf8(b.get(end + 2..)?).ok()
}

/// A number the way Tantivy compares it.
enum Num {
    I(i64),
    F(f64),
}

fn num(s: &str) -> Option<Num> {
    s.parse().map(Num::I).ok().or_else(|| s.parse::<f64>().ok().filter(|f| f.is_finite()).map(Num::F))
}

fn num_term(f: Field, path: &str, n: &Num) -> Term {
    let mut t = json_term(f, path);
    match n {
        Num::I(i) => t.append_type_and_fast_value(*i),
        Num::F(x) => t.append_type_and_fast_value(*x),
    }
    t
}

/// Turns a `*`/`?` pattern into an anchored regex, and the literal text it starts with.
pub fn wildcard(p: &str, ignore_case: bool) -> Result<(regex::Regex, String)> {
    let mut re = String::from(if ignore_case { "(?is)^" } else { "(?s)^" });
    let mut prefix = String::new();
    let mut literal = !ignore_case;
    let mut it = p.chars();
    while let Some(c) = it.next() {
        match c {
            '*' | '?' => {
                re.push_str(if c == '*' { ".*" } else { "." });
                literal = false;
            }
            c => {
                let c = if c == '\\' { it.next().unwrap_or('\\') } else { c };
                re.push_str(&regex::escape(c.encode_utf8(&mut [0; 4])));
                if literal {
                    prefix.push(c);
                }
            }
        }
    }
    re.push('$');
    let re = regex::RegexBuilder::new(&re).size_limit(1 << 20).build();
    Ok((re.map_err(|_| EsError::parsing("wildcard pattern is too large"))?, prefix))
}

/// `1`, `-1`, `75%` of `n` clauses.
fn min_should(v: &Value, n: usize) -> Result<usize> {
    let s = text(v);
    let n = n as i64;
    let r = match s.strip_suffix('%') {
        Some(p) => p.parse::<i64>().ok().map(|p| if p < 0 { n - n * -p / 100 } else { n * p / 100 }),
        None => s.parse::<i64>().ok().map(|x| if x < 0 { n + x } else { x }),
    };
    match r {
        Some(r) => Ok(r.max(0) as usize),
        None => perr(format!("minimum_should_match [{s}] is not supported")),
    }
}

/// What can be asked about the objects that matched.
pub const INNER_HITS: [&str; 13] = [
    "from",
    "size",
    "sort",
    "_source",
    "highlight",
    "fields",
    "docvalue_fields",
    "script_fields",
    "version",
    "seq_no_primary_term",
    "stored_fields",
    "explain",
    "track_scores",
];

/// What is common to `function_score` and `script_score`: turns a number into a score.
fn as_score(v: f64) -> Option<Score> {
    (v.is_finite() && v >= 0.0).then_some(v as Score)
}

/// Whether the range `a..=b` relates to `lo..=hi` in the way asked for.
type Fits<T> = fn(T, T, T, T) -> bool;

/// A bound and whether it belongs to the range.
type End = Option<(Value, bool)>;

/// Something is wrong with a value of a query.
fn failed<T>(m: String) -> Result<T> {
    Err(EsError::bad("query_shard_exception", format!("failed to create query: {m}")).into())
}

fn truth(s: &str) -> Result<bool> {
    match s {
        "true" => Ok(true),
        "false" => Ok(false),
        s => failed(format!("Can't parse boolean value [{s}], expected [true] or [false]")),
    }
}

fn relation<T: PartialOrd>(how: &str) -> Result<Fits<T>> {
    Ok(match how {
        "INTERSECTS" => |a, b, lo, hi| a <= hi && b >= lo,
        "WITHIN" => |a, b, lo, hi| a >= lo && b <= hi,
        "CONTAINS" => |a, b, lo, hi| a <= lo && b >= hi,
        r => return perr(format!("[range] query does not support relation [{r}]")),
    })
}

/// Checks the ranges of a document, whose ends are in two columns.
fn pairs<T: Copy + 'static>(
    from: Col,
    to: Col,
    get: impl Fn(&Col, u64) -> T + 'static,
    fits: impl Fn(T, T) -> bool + 'static,
) -> Check {
    let (mut l, mut h) = (Vec::new(), Vec::new());
    Box::new(move |d| {
        l.clear();
        h.clear();
        from.each_number(&[d], |_, v| l.push(v));
        to.each_number(&[d], |_, v| h.push(v));
        l.iter().zip(&h).any(|(a, b)| fits(get(&from, *a), get(&to, *b))).then_some(1.0)
    })
}

/// How far a value of a column is from an origin.
type Distance = Arc<dyn Fn(&Col, u64) -> f64 + Send + Sync>;
type Function = Box<dyn FnMut(DocId, Score) -> f64>;
type OpenFunction = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<Function> + Send + Sync>;
/// Whether functions can be asked about a document.
pub type Known = Box<dyn Fn(DocId) -> bool>;
pub type OpenKnown = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<Known> + Send + Sync>;

impl<'a> Ctx<'a> {
    pub fn new(
        fields: Fields,
        mapping: &'a Mapping,
        searcher: &'a Searcher,
        runtime: &'a [Arc<Runtime>],
        now: i64,
        failure: Failure,
    ) -> Ctx<'a> {
        Ctx {
            fields,
            mapping,
            searcher,
            now,
            zone: Zone::UTC,
            runtime,
            failure,
            env: OnceCell::new(),
            path: None,
            inner: Rc::default(),
            names: Rc::default(),
            only: None,
            stored: false,
            lenient: false,
            tell: false,
            timed: false,
            left: Rc::new(Cell::new(text::MOST_CLAUSES)),
            keeping: None,
            alone: false,
            percolates: Rc::default(),
            compared: Rc::default(),
        }
    }

    /// What the limits say about this index.
    fn limit(&self) -> Option<&'a Value> {
        let only = self.only?;
        only.get(&self.mapping.index).or_else(|| only.get(REST))
    }

    /// What may be seen of this index. `None` if that is everything.
    fn sight(&self) -> Result<Option<Q>> {
        if self.only.is_none() {
            return Ok(None);
        }
        let ctx = Ctx {
            // Neither a field that the request makes up nor one that somebody added to the mapping may take
            // the place of a real one here.
            runtime: &[],
            stored: true,
            lenient: false,
            tell: false,
            timed: false,
            env: OnceCell::new(),
            zone: Zone::UTC,
            path: None,
            inner: Rc::default(),
            names: Rc::default(),
            percolates: Rc::default(),
            only: None,
            // It can be about fields that are hidden from those that it is for.
            mapping: self.mapping.veil.as_ref().map_or(self.mapping, |v| &v.whole),
            ..self.clone()
        };
        match self.limit() {
            Some(Value::Null) => Ok(None),
            Some(Value::Object(o)) if o.is_empty() => Ok(None),
            None | Some(Value::Bool(false)) => Ok(Some(none())),
            Some(f) => ctx.parse(f).map(Some),
        }
    }

    /// Whether there may be documents in this index that must not be seen.
    pub fn is_limited(&self) -> bool {
        self.only.is_some() && self.limit() != Some(&Value::Null)
    }

    /// Whether it may be told how long something takes here, and how often it is done. Both would say how many documents
    /// there are that must not be seen. Hidden objects are documents as well.
    pub fn may_measure(&self) -> bool {
        !self.is_limited() && self.mapping.hidden_objects().is_empty()
    }

    /// What may be seen of whole documents, where a mistake in the filter was or will be told elsewhere.
    fn seen(&self) -> Option<Q> {
        self.only.filter(|_| self.path.is_none())?;
        self.sight().unwrap_or_else(|_| Some(none()))
    }

    /// Leaves out what may not be seen. Changes no scores.
    pub fn visible(&self, q: Q) -> Result<Q> {
        Ok(match self.sight()? {
            Some(f) => {
                // Not a `BooleanQuery`: what matches every document counts nothing in there.
                self.fewer(q, |q| Box::new(Bool { must: vec![q], filter: vec![f], ..Bool::default() }))
            }
            None => q,
        })
    }

    /// Leaves out some of what a query finds. Whoever asks for its reasons does not read about that.
    fn fewer(&self, q: Q, with: impl FnOnce(Q) -> Q) -> Q {
        let query = self.tell.then(|| q.box_clone());
        let only = with(q);
        match query {
            Some(query) => Box::new(why::About { only, query, one: false }),
            None => only,
        }
    }

    /// The same for the objects at a path.
    pub fn inside(&self, path: Option<String>) -> Ctx<'a> {
        Ctx { path, ..self.clone() }
    }

    /// What scripts need. Copies the mapping, so only if there are any.
    pub fn env(&self) -> Arc<Env> {
        let new = || {
            let mut m = self.mapping.clone();
            if self.stored {
                m.only_own_runtime();
            }
            for r in self.runtime {
                m.runtime.insert(r.name.clone(), r.clone());
            }
            Arc::new(Env {
                mapping: Arc::new(m),
                fields: self.fields,
                now: self.now,
                failure: self.failure.clone(),
            })
        };
        self.env.get_or_init(new).clone()
    }

    pub fn resolve(&self, name: &str) -> Target {
        let own = self.runtime.iter().find(|r| r.name == name);
        // What the mapping of a field says about its values belongs to it.
        let seen = |_: &&Arc<docs::Runtime>| !self.stored || self.mapping.is_computed(name);
        match own.or_else(|| self.mapping.runtime.get(name).filter(seen)) {
            Some(r) => Target::Runtime(Arc::new(docs::Bound::runtime(r, self.env(), self.stored))),
            None => self.mapping.resolve(name),
        }
    }

    /// Like `resolve`, for what needs the values of the field document by document.
    pub fn column(&self, name: &str) -> Target {
        match self.resolve(name) {
            Target::Text(_) => self.mapping.column(name),
            t => t,
        }
    }

    /// The type of a field, to say that something cannot be asked of it, and whether it is a runtime field.
    fn typed(&self, name: &str) -> (bool, String) {
        let own = self.runtime.iter().find(|r| r.name == name);
        let runtime =
            own.or_else(|| self.mapping.runtime.get(name).filter(|_| !self.mapping.is_computed(name)));
        match runtime {
            Some(r) => (true, r.def["type"].as_str().unwrap_or(r.ty.name()).to_string()),
            None if OWN.contains(&name) => (false, name.into()),
            None => (false, self.mapping.type_name(self.mapping.real(name)).to_string()),
        }
    }

    /// Fails for a field whose words cannot be compared with a pattern.
    pub fn no_patterns<T>(&self, name: &str, what: &str) -> Result<T> {
        let kinds = if what == "regexp" { "keyword and text" } else { "keyword, text and wildcard" };
        let which = self.which_is(name);
        self.unable(name, format!("Can only use {what} queries on {kinds} fields - not on [{name}] {which}"))
    }

    /// Fails for a field of the wrong type.
    fn unable<T>(&self, name: &str, m: String) -> Result<T> {
        match self.typed(name).0 {
            true => ask::refused(m),
            false => Err(EsError::bad("query_shard_exception", m).into()),
        }
    }

    /// The same as words.
    pub fn which_is(&self, name: &str) -> String {
        match self.typed(name) {
            (true, ty) => format!("which is a runtime field of type [{ty}]"),
            (_, ty) => format!("which is of type [{ty}]"),
        }
    }

    /// A whole query: whole documents, not the objects of `nested` fields.
    pub fn parse(&self, v: &Value) -> Result<Q> {
        let q = self.parse_at(v, 0)?;
        Ok(if self.path.is_none() { self.whole(q) } else { q })
    }

    /// Leaves out the objects of `nested` fields.
    pub fn whole(&self, q: Q) -> Q {
        if !self.mapping.has_nested() {
            return q;
        }
        let t = Term::from_field_text(self.fields.names, CHILD);
        let child = Box::new(TermQuery::new(t, IndexRecordOption::Basic));
        self.fewer(q, |q| boolean(vec![(Occur::Must, q), (Occur::MustNot, child)]))
    }

    fn parse_at(&self, v: &Value, depth: usize) -> Result<Q> {
        if depth > 30 {
            return perr("query is nested too deeply");
        }
        let Some(o) = v.as_object() else {
            return perr("[_na] query malformed, must be an object");
        };
        if o.is_empty() {
            // Up to version 0.16 that was a query for everything.
            return match entry::level() {
                0..9 => Ok(all()),
                _ => {
                    Err(EsError::bad("illegal_argument_exception", "query malformed, empty clause found")
                        .into())
                }
            };
        }
        if o.len() > 1 {
            return perr("query malformed, expected one query type, use [bool] to combine several");
        }
        let (name, b) = o.iter().next().unwrap();
        let q = self.boosted(name, b, self.one(name, b, depth)?)?;
        self.named(name, b, || q.box_clone())?;
        Ok(q)
    }

    /// Remembers a query if it has a name.
    fn named(&self, name: &str, b: &Value, q: impl FnOnce() -> Q) -> Result<()> {
        let field = NAMES_FIELD.contains(&name);
        let own = match (b.get("_name"), b.as_object()) {
            // Alone it is the name of a field, where a query names one.
            (Some(_), Some(o)) if field && o.len() == 1 => None,
            (None, Some(o)) if field => o.values().next().and_then(|v| v.get("_name")),
            (v, _) => v,
        };
        match own {
            None => {}
            Some(v @ (Value::Null | Value::Array(_) | Value::Object(_))) => {
                return perr(format!("[{name}] unknown token [{}] after [_name]", token(v)))
            }
            Some(v) => self.names.borrow_mut().push((text(v), q())),
        }
        Ok(())
    }

    /// The query with its `boost`.
    fn boosted(&self, name: &str, b: &Value, q: Q) -> Result<Q> {
        // It counts what the stored query says, as in Elasticsearch.
        if name == "percolate" {
            return Ok(q);
        }
        let field = NAMES_FIELD.contains(&name) && b.as_object().is_some_and(|b| b.len() == 1);
        let own = b.get("boost").filter(|_| !field);
        let boost = own.or_else(|| b.as_object()?.values().next()?.get("boost"));
        let boost = match boost {
            None | Some(Value::Null) => return Ok(q),
            Some(v) => v.as_str().map_or_else(|| v.as_f64(), |s| s.trim().parse().ok()),
        };
        match boost {
            Some(1.0) => Ok(q),
            Some(x) if x >= 0.0 => Ok(Box::new(Boosted(q, x as f32))),
            Some(_) => {
                let m = format!(
                    "negative [boost] are not allowed in [{name}], use a value between 0 and 1 to deboost"
                );
                Err(EsError::bad("illegal_argument_exception", m).into())
            }
            None => Err(ask::not_a_number(&b.get("boost").map(text).unwrap_or_default())),
        }
    }

    /// Queries whose documents are left out, so that nothing about these is ever shown.
    fn left_out(&self, v: Option<&Value>, depth: usize) -> Result<Vec<Q>> {
        Ctx { percolates: Rc::default(), ..self.clone() }.list(v, depth)
    }

    fn list(&self, v: Option<&Value>, depth: usize) -> Result<Vec<Q>> {
        match v {
            None => Ok(vec![]),
            Some(Value::Array(a)) => a.iter().map(|q| self.parse_at(q, depth + 1)).collect(),
            Some(q) => Ok(vec![self.parse_at(q, depth + 1)?]),
        }
    }

    /// The query with the text that Lucene has for it, if somebody will read that.
    fn said(&self, query: Q, text: impl FnOnce() -> String) -> Q {
        if self.tell {
            Box::new(why::Said { query, text: text() })
        } else {
            query
        }
    }

    fn one(&self, name: &str, b: &Value, depth: usize) -> Result<Q> {
        self.may_keep(name)?;
        let q = self.one_of(name, b, depth)?;
        if !self.tell {
            return Ok(q);
        }
        if q.is::<AllQuery>() {
            return Ok(Box::new(Every));
        }
        if q.is::<EmptyQuery>() || q.is::<Nothing>() {
            return Ok(Box::new(why::Never(self.why_none(name, b))));
        }
        Ok(match name {
            "script" | "distance_feature" => self.said(q, || why::written(name, b)),
            _ if name.starts_with("geo_") => self.said(q, || why::written(name, b)),
            // They would say which words there are, also in documents that may not be seen.
            _ if self.hides() && looks_around(name, b) => self.said(q, || why::written(name, b)),
            _ => q,
        })
    }

    /// Whether there are documents that may not be seen.
    fn hides(&self) -> bool {
        self.is_limited()
    }

    /// Why a query finds nothing, if that is known.
    fn why_none(&self, name: &str, b: &Value) -> String {
        if name == "match_none" {
            return "User requested \"match_none\" query.".into();
        }
        let of = b.as_object().into_iter().flatten().map(|(k, _)| k.as_str());
        let mut fields = of.filter(|k| !matches!(*k, "boost" | "_name"));
        let f = match (name, fields.next(), fields.next()) {
            ("exists", ..) => b["field"].as_str(),
            (_, Some(f), None) => Some(f),
            _ => None,
        };
        match f.filter(|f| matches!(self.resolve(f), Target::Unmapped)) {
            Some(f) => format!("unmapped fields [{f}]"),
            None => String::new(),
        }
    }

    fn one_of(&self, name: &str, b: &Value, depth: usize) -> Result<Q> {
        if self.mapping.analyzed {
            if let Some(q) = self.worded(name, b, depth)? {
                return Ok(q);
            }
        }
        match name {
            slice::SLICE => self.slice(b),
            "percolate" => self.percolate(b),
            why::ABOUT => {
                let (only, query) = (self.term("_id", &b["id"])?, self.parse_at(&b["query"], depth + 1)?);
                Ok(Box::new(why::About { only, query, one: true }))
            }
            "match_all" => Ok(all()),
            "match_none" => Ok(none()),
            "bool" => self.bool(b, depth),
            "constant_score" => {
                let Some(f) = b.get("filter") else {
                    return perr("[constant_score] requires a [filter]");
                };
                Ok(Box::new(Constant(self.parse_at(f, depth + 1)?)))
            }
            "dis_max" => {
                let tie = b.get("tie_breaker").and_then(Value::as_f64).unwrap_or(0.0);
                Ok(Box::new(DisjunctionMaxQuery::with_tie_breaker(
                    self.list(b.get("queries"), depth)?,
                    tie as f32,
                )))
            }
            "term" => {
                if b.as_object().is_some_and(|o| o.values().any(Value::is_array)) {
                    return perr("[term] query does not support array of values");
                }
                let (f, v, m) = field_body(name, b, "value")?;
                only(name, m, &["value", "case_insensitive"])?;
                if self.mapping.analyzed && is_true(m.and_then(|m| m.get("case_insensitive"))) {
                    return self.in_any_case(f, v);
                }
                let whole = matches!(self.resolve(f), Target::Bool(_));
                if is_true(m.and_then(|m| m.get("case_insensitive"))) && !whole {
                    if let Some(q) = self.same_everywhere(f, &text(v), true) {
                        return Ok(q);
                    }
                    let re = format!("(?i)^{}$", regex::escape(&text(v)));
                    return self.matching(f, "", regex::Regex::new(&re)?);
                }
                self.term(f, v)
            }
            "terms" => {
                if !b.is_object() {
                    return perr("[terms] query malformed, no start_object after query name");
                }
                let all = b.as_object().into_iter().flatten();
                let o: Vec<_> = all.filter(|(k, v)| {
                    (*k != "boost" && *k != "_name") || v.is_array() || v.is_object()
                }).collect();
                if let Some((f, _)) = o.iter().find(|(_, v)| !matches!(v, Value::Array(_) | Value::Object(_) | Value::Null)) {
                    return perr(format!("[terms] query does not support [{f}]"));
                }
                let (f, vals) = match o[..] {
                    [(f, Value::Array(l))] => (f, l),
                    [(_, Value::Object(o))] => return Err(no_lookup(o)),
                    [(f, _)] => return perr(format!("[terms] unknown token [VALUE_NULL] after [{f}]")),
                    [] => {
                        return perr(
                            "[terms] query requires a field name, followed by array of terms or a document \
                             lookup specification",
                        )
                    }
                    _ => return perr("[terms] query does not support multiple fields"),
                };
                if vals.iter().any(Value::is_null) {
                    return perr("No value specified for terms query");
                }
                if vals.iter().any(Value::is_array) {
                    return perr(format!("[terms] unknown token [START_ARRAY] after [{f}]"));
                }
                self.terms(f, vals)
            }
            "ids" => {
                let vals = b.get("values").and_then(Value::as_array).cloned().unwrap_or_default();
                self.terms("_id", &vals)
            }
            "range" => {
                let o: Vec<_> = b.as_object().into_iter().flatten().filter(|(k, _)| *k != "boost").collect();
                let [(f, Value::Object(m))] = o[..] else {
                    return perr("[range] query requires one field");
                };
                only(
                    name,
                    Some(m),
                    &["gt", "gte", "lt", "lte", "format", "time_zone", "from", "to", "relation"],
                )?;
                let get = |incl: &str, excl: &str| match (m.get(incl), m.get(excl)) {
                    (Some(v), _) if !v.is_null() => Some((v.clone(), true)),
                    (_, Some(v)) if !v.is_null() => Some((v.clone(), false)),
                    _ => None,
                };
                let format = match m.get("format").and_then(Value::as_str).map(DateFormat::parse) {
                    None => None,
                    // In the language of the field.
                    Some(Ok(d)) => Some(match &self.rules(&self.resolve(f)).date {
                        Some(own) => d.speaking(own.names()),
                        None => d,
                    }),
                    Some(Err(m)) => return Err(EsError::bad("illegal_argument_exception", m).into()),
                };
                let format = format.as_ref();
                let tz = match m.get("time_zone").and_then(Value::as_str) {
                    None => Zone::UTC,
                    Some(z) => match Zone::parse(z) {
                        Some(o) => o,
                        None => return perr(format!("unknown time_zone [{z}]")),
                    },
                };
                let (lo, hi) = (get("gte", "gt").or(get("from", "")), get("lte", "lt").or(get("to", "")));
                let of = self.field(f);
                if let Target::Range(p, s) = &of {
                    let how = m.get("relation").map_or("INTERSECTS".into(), text).to_uppercase();
                    return self.ranges(&of, (p, *s), (lo, hi), &how, format, tz);
                }
                self.range(f, lo, hi, format, tz)
            }
            "exists" => match b.get("field").and_then(Value::as_str) {
                Some(f) => self.exists(f),
                None => perr("[exists] must be provided with a [field]"),
            },
            "match" => {
                let (f, v, m) = field_body(name, b, "query")?;
                only(
                    name,
                    m,
                    &[
                        "query",
                        "operator",
                        "minimum_should_match",
                        "fuzziness",
                        "zero_terms_query",
                        "prefix_length",
                        "fuzzy_transpositions",
                        "auto_generate_synonyms_phrase_query",
                    ],
                )?;
                match is_true(m.and_then(|m| m.get("lenient"))) {
                    // Then it is a text, which for a date is not the same as a number.
                    true => self.forgiving(true).or_none(self.do_match(f, &json!(text(v)), m)),
                    false => self.do_match(f, v, m),
                }
            }
            "match_phrase" => {
                let (f, v, m) = field_body(name, b, "query")?;
                only(name, m, &["query", "slop", "zero_terms_query"])?;
                let slop = m.and_then(|m| m.get("slop")).and_then(Value::as_u64).unwrap_or(0);
                self.phrase(f, v, slop as u32)
            }
            "match_phrase_prefix" | "match_bool_prefix" => {
                let (f, v, m) = field_body(name, b, "query")?;
                only(name, m, &["query"])?;
                self.phrase_prefix(f, v)
            }
            "multi_match" => {
                let Some(q) = &b.get("query").map(|q| json!(text(q))) else {
                    return perr("[multi_match] requires a [query]");
                };
                only(
                    name,
                    b.as_object(),
                    &[
                        "query",
                        "fields",
                        "type",
                        "operator",
                        "minimum_should_match",
                        "fuzziness",
                        "slop",
                        "tie_breaker",
                    ],
                )?;
                let fields: Vec<String> = match b.get("fields") {
                    Some(Value::Array(a)) => a.iter().map(text).collect(),
                    Some(v) => vec![text(v)],
                    None => self.mapping.usual.clone(),
                };
                let ty = b.get("type").and_then(Value::as_str).unwrap_or("best_fields");
                let lenient = match b.get("lenient") {
                    None => fields.iter().any(|f| f == "*" || f.starts_with("*^")),
                    l => is_true(l),
                };
                let ctx = self.forgiving(lenient);
                let mut qs = Vec::new();
                for f in fields {
                    let (f, boost) = match f.split_once('^') {
                        Some((f, b)) => (f.to_string(), b.parse::<f32>().unwrap_or(1.0)),
                        None => (f, 1.0),
                    };
                    for f in self.expand(&f) {
                        let sub = match ty {
                            "phrase" => {
                                self.phrase(&f, q, b.get("slop").and_then(Value::as_u64).unwrap_or(0) as u32)
                            }
                            "phrase_prefix" | "bool_prefix" => self.phrase_prefix(&f, q),
                            "best_fields" | "most_fields" | "cross_fields" => {
                                self.do_match(&f, q, b.as_object())
                            }
                            t => return perr(format!("[multi_match] query does not support type [{t}]")),
                        };
                        let s = ctx.or_none(sub)?;
                        qs.push(if boost != 1.0 { Box::new(BoostQuery::new(s, boost)) } else { s });
                    }
                }
                if qs.is_empty() {
                    return Ok(none());
                }
                let tie = b.get("tie_breaker").and_then(Value::as_f64).unwrap_or(0.0) as f32;
                Ok(if ty == "most_fields" {
                    any(qs)
                } else {
                    Box::new(DisjunctionMaxQuery::with_tie_breaker(qs, tie))
                })
            }
            "prefix" => {
                let (f, v, m) = field_body(name, b, "value")?;
                only(name, m, &["value", "case_insensitive"])?;
                let mut v = text(v);
                if self.rules(&self.resolve(f)).lowercase {
                    v = v.to_lowercase();
                }
                let ci = is_true(m.and_then(|m| m.get("case_insensitive")));
                if let Some(q) = self.same_everywhere(f, &format!("{v}*"), ci) {
                    return Ok(q);
                }
                let re =
                    regex::Regex::new(&format!("{}^{}", if ci { "(?i)" } else { "" }, regex::escape(&v)))?;
                self.matching(f, if ci { "" } else { &v }, re)
            }
            "wildcard" => {
                let (f, v, m) = field_body(
                    name,
                    b,
                    if b.to_string().contains("\"wildcard\":") { "wildcard" } else { "value" },
                )?;
                only(name, m, &["value", "wildcard", "case_insensitive"])?;
                self.wildcard(f, &text(v), is_true(m.and_then(|m| m.get("case_insensitive"))))
            }
            "regexp" => {
                let (f, v, m) = field_body(name, b, "value")?;
                only(name, m, &["value", "flags", "case_insensitive", "max_determinized_states"])?;
                self.regexp(f, &text(v), is_true(m.and_then(|m| m.get("case_insensitive"))))
            }
            "fuzzy" => {
                let (f, v, m) = field_body(name, b, "value")?;
                only(name, m, &["value", "fuzziness", "prefix_length", "transpositions"])?;
                let v = text(v);
                let d = distance(m.and_then(|m| m.get("fuzziness")), &v);
                self.fuzzy(f, &v, d)
            }
            "query_string" | "simple_query_string" => {
                let Some(q) = b.get("query").map(text) else {
                    return perr(format!("[{name}] must have a [query]"));
                };
                only(
                    name,
                    b.as_object(),
                    &[
                        "query",
                        "default_field",
                        "fields",
                        "default_operator",
                        "analyze_wildcard",
                        "allow_leading_wildcard",
                        "time_zone",
                        "flags",
                        "type",
                        "tie_breaker",
                        "auto_generate_synonyms_phrase_query",
                    ],
                )?;
                let and = b.get("default_operator").is_some_and(|o| text(o).eq_ignore_ascii_case("and"));
                let fields: Option<Vec<String>> = match (b.get("fields"), b.get("default_field")) {
                    (Some(Value::Array(a)), _) => Some(
                        a.iter().map(|f| text(f).split('^').next().unwrap_or_default().to_string()).collect(),
                    ),
                    (_, Some(f)) if text(f) != "*" => Some(vec![text(f)]),
                    (None, None) if self.mapping.usual != ["*"] => Some(
                        self.mapping.usual.iter().map(|f| f.split('^').next().unwrap_or_default().into()).collect(),
                    ),
                    _ => None,
                };
                let zone = match b.get("time_zone").map(text) {
                    None => self.zone,
                    Some(z) => match Zone::parse(&z) {
                        Some(z) => z,
                        None => return perr(format!("unknown time_zone [{z}]")),
                    },
                };
                let lenient = match b.get("lenient") {
                    None => {
                        self.mapping.lenient || fields.as_ref().is_none_or(|l| l.iter().any(|f| f == "*"))
                    }
                    l => is_true(l),
                };
                let zoned = Ctx { zone, lenient, ..self.clone() };
                if name.starts_with("simple") {
                    return zoned.ast(&qstring::parse_simple(&q, and), fields.as_deref());
                }
                match qstring::parse(&q, and) {
                    Ok(ast) => zoned.ast(&ast, fields.as_deref()),
                    Err(e) => Err(EsError::bad("query_shard_exception", e.to_string()).into()),
                }
            }
            "nested" => self.nested(b, depth),
            "has_child" | "has_parent" => self.kin(name, b, depth),
            "parent_id" => self.parent_id(b),
            "pinned" => self.pinned(b, depth),
            "terms_set" => self.terms_set(b, depth),
            "rank_feature" => self.rank_feature(b),
            "sparse_vector" => self.sparse_vector(b),
            "weighted_tokens" | "text_expansion" => self.weighted_tokens(name, b),
            "script" => {
                only(name, b.as_object(), &["script"])?;
                let p = Program::new(&b["script"])?;
                let env = self.env();
                Ok(self.scan("script", move |r| {
                    let h = DocHost::new(env.clone(), r, Some(&p));
                    Ok(Box::new(move |d| match h.run(d)? {
                        crate::script::V::Bool(true) => Some(1.0),
                        _ => None,
                    }))
                }))
            }
            "script_score" => {
                only(name, b.as_object(), &["query", "script", "min_score"])?;
                let q = self.parse_at(b.get("query").unwrap_or(&json!({"match_all": {}})), depth + 1)?;
                let f = self.script_function(&b["script"])?;
                let failure = self.failure.clone();
                let (names, hidden) = (self.fields.names, self.mapping.hidden_objects());
                let judge = move |r: &SegmentReader| {
                    let (mut f, failure) = (f(r)?, failure.clone());
                    let numbers = Numbers::open(r, names, &hidden)?;
                    Ok(Box::new(move |d, s| {
                        let v = f(d, s);
                        if as_score(v).is_none() {
                            let d = numbers.of(d);
                            failure.set(format!("script_score script returned an invalid score [{v}] for doc [{d}]. Must be a non-negative score!"));
                        }
                        as_score(v)
                    }) as Judge)
                };
                let min = b.get("min_score").and_then(Value::as_f64);
                let text = why::cut(format!("script score function, computed with script: {}", b["script"]));
                let after = || why::cut(format!(", script: {})", b["script"]));
                let told = self.judged("script_score (", after, min, move |_, _, _| Ok((text.clone(), vec![])));
                Ok(self.rescore(q, min, Arc::new(judge), false, told))
            }
            "function_score" => self.function_score(b, depth),
            "boosting" => {
                only(name, b.as_object(), &["positive", "negative", "negative_boost"])?;
                let (Some(p), Some(n), Some(x)) =
                    (b.get("positive"), b.get("negative"), b["negative_boost"].as_f64())
                else {
                    return perr("[boosting] query requires 'positive', 'negative' and 'negative_boost'");
                };
                let positive = self.parse_at(p, depth + 1)?;
                let negative = self.parse_at(n, depth + 1)?;
                let shown = if self.tell { why::shown(&*negative) } else { String::new() };
                let after = || format!(", scored by boost(({shown})^{x:?}))");
                let (set, asks) = self.asks(&negative)?;
                let (own, text) = (set.clone(), format!("matched boosting query ({shown})"));
                let told = self.judged("FunctionScoreQuery(", after, None, move |r, d, _| {
                    let part = own.open(r)?.contains(d).then(|| Why::real(x as f32, &text));
                    Ok(("product of:".into(), part.into_iter().collect()))
                });
                let told = told.map(|t| Judged { asks, ..t });
                let judge = move |r: &SegmentReader| {
                    let set = set.open(r)?;
                    Ok(Box::new(move |d, s| Some(if set.contains(d) { s * x as f32 } else { s })) as Judge)
                };
                Ok(self.rescore(positive, None, Arc::new(judge), false, told))
            }
            "distance_feature" => {
                only(name, b.as_object(), &["field", "origin", "pivot"])?;
                let f = text(&b["field"]);
                let col = self.mapping.exact(self.resolve(&f));
                let bad =
                    || perr(format!("[distance_feature] cannot use [origin] or [pivot] on field [{f}]"));
                let (dist, pivot): (Distance, f64) = match &col {
                    Target::Date(_) => {
                        let o = self.date(&col, &json!(text(&b["origin"])), true, None, Zone::UTC)?;
                        let Some(p) = dates::parse_duration(&text(&b["pivot"])) else { return bad() };
                        (Arc::new(move |c, v| (c.as_i64(v) - o).abs() as f64), p as f64)
                    }
                    Target::Nanos(_) => {
                        let at = self.moment(true, None, Zone::UTC);
                        let o = self.rules(&col).fine_time(&json!(text(&b["origin"])), &at).or_else(perr)?.ns();
                        let Some(p) = dates::parse_nanos(&text(&b["pivot"])) else { return bad() };
                        (Arc::new(move |c, v| (c.as_i64(v) - o).abs() as f64), p as f64)
                    }
                    Target::Geo(_) => {
                        let (Some(o), Some(p)) = (geo::point(&b["origin"]), geo::length(&b["pivot"])) else {
                            return bad();
                        };
                        (Arc::new(move |_, v| geo::distance(o, geo::unpack(v as i64))), p)
                    }
                    Target::Unmapped => return bad(),
                    _ => {
                        let ty = self.mapping.type_name(self.mapping.real(&f));
                        let m = format!("Illegal data type of [{ty}]![distance_feature] query can only be run on a date, date_nanos or geo_point field type!");
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                };
                Ok(self.scan("distance_feature", move |r| {
                    let (c, dist) = (Col::open(r, &col)?, dist.clone());
                    Ok(Box::new(move |d| {
                        let mut best: Option<f64> = None;
                        c.each(&[d], |_, v| best = Some(best.unwrap_or(f64::MAX).min(dist(&c, v))));
                        best.map(|x| (pivot / (pivot + x)) as f32)
                    }))
                }))
            }
            "geo_distance" => {
                const KNOWN: [&str; 5] =
                    ["distance", "distance_type", "validation_method", "ignore_unmapped", "unit"];
                let (f, v) = self.geo_field(name, b, &KNOWN)?;
                let unit = b.get("unit").and_then(Value::as_str).and_then(geo::unit).unwrap_or(1.0);
                let len =
                    geo::length(&b["distance"]).map(|d| if b["distance"].is_number() { d * unit } else { d });
                match (geo::point(v), len) {
                    (Some(p), Some(d)) => {
                        self.within(f, geo::Shape::Circle(p, d), is_true(b.get("ignore_unmapped")))
                    }
                    _ => perr("[geo_distance] requires a [distance] and a point"),
                }
            }
            "geo_bounding_box" => {
                let (f, v) = self.geo_field(name, b, &["type", "validation_method", "ignore_unmapped"])?;
                self.within(f, geo::Shape::bounds(v)?, is_true(b.get("ignore_unmapped")))
            }
            "geo_grid" => {
                let (f, v) = self.geo_field(name, b, &["ignore_unmapped"])?;
                match v.as_object().map(|o| o.iter().collect::<Vec<_>>()).as_deref() {
                    Some([(grid, key)]) => {
                        self.within(f, geo::Shape::cell(grid, &text(key))?, is_true(b.get("ignore_unmapped")))
                    }
                    _ => perr(
                        "failed to parse [geo_grid] query. It needs one of [geohash], [geotile], [geohex]",
                    ),
                }
            }
            "geo_polygon" => {
                let (f, v) = self.geo_field(name, b, &["validation_method", "ignore_unmapped"])?;
                self.within(f, geo::Shape::polygon(&v["points"])?, is_true(b.get("ignore_unmapped")))
            }
            "geo_shape" => self.geo_shape(b),
            "knn" => {
                only(name, b.as_object(), &KNN)?;
                let k = b.get("k").or_else(|| b.get("num_candidates")).and_then(Value::as_u64).unwrap_or(10);
                let l = self.nearest(b, k as usize, depth)?;
                Ok(Box::new(self.found(l)))
            }
            "wrapper" => {
                use base64::Engine;
                let b = base64::engine::general_purpose::STANDARD.decode(text(&b["query"]));
                match b.ok().and_then(|b| serde_json::from_slice(&b).ok()) {
                    Some(q) => self.parse_at(&q, depth + 1),
                    None => perr("[wrapper] needs a query in base64"),
                }
            }
            "span_gap" => perr("[span_gap] can only be one of the [clauses] of [span_near]"),
            other if matches!(other, "intervals" | "more_like_this") || spans::SPANS.contains(&other) => perr(format!(
                "[{other}] needs an index that was made by version 0.10.0 or later. Copy this one with _reindex."
            )),
            other => perr(format!("unknown query [{other}]")),
        }
    }

    fn scan(
        &self,
        name: &'static str,
        open: impl Fn(&SegmentReader) -> tantivy::Result<Check> + Send + Sync + 'static,
    ) -> Q {
        if let Some(inner) = self.seen() {
            // Scripts must not get to see others: their errors would tell something about them.
            let judge = move |r: &SegmentReader| {
                let mut check = open(r)?;
                Ok(Box::new(move |d, _| check(d)) as Judge)
            };
            let q = Rescore { inner, judge: Arc::new(judge), picks: Picks::ByDoc, under: false, told: None };
            return self.said(Box::new(q), || format!("Scan({name})"));
        }
        let Some(known) = self.known(false) else {
            return Box::new(Scan { name, open: Arc::new(open) });
        };
        let open = move |r: &SegmentReader| {
            let (known, mut check) = (known(r)?, open(r)?);
            Ok(Box::new(move |d| if known(d) { check(d) } else { None }) as Check)
        };
        Box::new(Scan { name, open: Arc::new(open) })
    }

    /// How a function is explained, if somebody will read that.
    fn judged(
        &self,
        before: &str,
        after: impl FnOnce() -> String,
        min: Option<f64>,
        tells: impl Fn(&SegmentReader, DocId, Score) -> tantivy::Result<(String, Vec<Why>)>
            + Send
            + Sync
            + 'static,
    ) -> Option<Judged> {
        let around = || (before.to_string(), after());
        self.tell.then(|| Judged { around: around(), tells: Box::new(tells), min, asks: vec![] })
    }

    fn rescore(&self, inner: Q, min: Option<f64>, judge: OpenJudge, under: bool, told: Option<Judged>) -> Q {
        // Other queries next to this one can lead to documents that are left out only later.
        let inner = match self.seen() {
            Some(_) => self.visible(inner).unwrap_or_else(|_| none()),
            None => inner,
        };
        let picks = if min.is_some() { Picks::ByScore } else { Picks::All };
        let judge: OpenJudge = match (self.known(false), min) {
            (None, None) => judge,
            (known, min) => Arc::new(move |r| {
                let mut j = judge(r)?;
                let known = known.as_ref().map(|k| k(r)).transpose()?;
                Ok(Box::new(move |d, s| {
                    if known.as_ref().is_some_and(|k| !k(d)) {
                        return None;
                    }
                    j(d, s).filter(|s| min.is_none_or(|min| f64::from(*s) >= min))
                }) as Judge)
            }),
        };
        Box::new(Rescore { inner, judge, picks, under, told: told.map(Arc::new) })
    }

    /// Which documents functions can be asked about. It is nobody's business what they make of one that is of
    /// another level, or that may not be seen: their mistakes would tell something about it. `None` means all.
    ///
    /// Unless `strict`, whole documents that may not be seen are left out by whoever asks.
    pub fn known(&self, strict: bool) -> Option<OpenKnown> {
        let level = self.mapping.has_nested().then(|| (self.fields.names, self.path.clone()));
        let seen = match self.sight() {
            Ok(q) if strict || self.path.is_some() => q.map(|q| self.sets(&q)),
            Ok(_) => None,
            Err(e) => Some(Err(e)),
        };
        // A mistake in the filter was or will be told elsewhere.
        let seen = match seen {
            Some(Err(_)) => Some(Sift::new(&Nothing, self.searcher).ok()?),
            s => s.and_then(Result::ok),
        };
        if level.is_none() && seen.is_none() {
            return None;
        }
        Some(Arc::new(move |r| {
            let seen = seen.as_ref().map(|s| s.open(r)).transpose()?;
            let open = |path: Option<&str>| level.as_ref().map(|l| Level::open(r, l.0, path)).transpose();
            let own = open(level.as_ref().and_then(|l| l.1.as_deref()))?;
            let whole = if seen.is_some() { open(None)? } else { None };
            let max = r.max_doc();
            Ok(Box::new(move |d| {
                own.as_ref().is_none_or(|l| l.contains(d))
                    && seen.as_ref().is_none_or(|s| {
                        let d = whole.as_ref().map_or(Some(d), |l| l.around(d, max));
                        d.is_some_and(|d| s.contains(d))
                    })
            }) as Known)
        }))
    }

    /// Which documents of a segment a query matches.
    fn sets(&self, q: &Q) -> Result<Sift> {
        Ok(Sift::new(&**q, self.searcher)?)
    }

    /// The same for a query inside of another one, with the clocks that the other one has to take.
    fn asks(&self, q: &Q) -> Result<(Sift, Vec<Arc<Part>>)> {
        if !self.timed {
            return Ok((self.sets(q)?, vec![]));
        }
        let (set, parts) = profile::apart(|| self.sets(q));
        Ok((set?, parts))
    }

    /// The field and what is said about it, among options of the query.
    fn geo_field<'v>(&self, name: &str, b: &'v Value, options: &[&str]) -> Result<(&'v str, &'v Value)> {
        let l: Vec<_> = b
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| !options.contains(&k.as_str()) && *k != "boost" && *k != "_name")
            .collect();
        match l[..] {
            [(f, v)] => Ok((f, v)),
            _ => perr(format!("[{name}] query requires one field")),
        }
    }

    fn within(&self, f: &str, shape: geo::Shape, unmapped: bool) -> Result<Q> {
        let t = self.resolve(f);
        match &t {
            Target::Geo(_) => {}
            Target::Runtime(b) if b.ty == Type::Geo => {}
            Target::Shape(_) => {
                let cell = match &shape {
                    geo::Shape::Hash(len, c) => shape::cell(shape::Grid::Hash, *len, *c),
                    geo::Shape::Tile(z, (x, y)) => {
                        shape::cell(shape::Grid::Tile, *z, u64::from(*x) << 32 | u64::from(*y))
                    }
                    _ => None,
                };
                let s = match (cell, shapes::area(&shape)) {
                    (Some(d), _) => shape::Asked::drawn(&d),
                    (_, Some(s)) => shape::Asked::new(&s).map_err(EsError::parsing)?,
                    _ => {
                        let m = format!("field [{f}] is not a geo_point field");
                        return Err(EsError::bad("query_shard_exception", m).into());
                    }
                };
                return self.related(f, t, s, shape::Relation::Intersects, 1.0);
            }
            Target::Unmapped if unmapped => return Ok(none()),
            Target::Unmapped => {
                return Err(
                    EsError::bad("query_shard_exception", format!("failed to find geo field [{f}]")).into()
                )
            }
            _ => return perr(format!("Field [{f}] is not of type [geo_point]")),
        }
        let shape = Arc::new(shape);
        Ok(self.scan("geo", move |r| {
            let (c, shape) = (Col::open(r, &t)?, shape.clone());
            Ok(Box::new(move |d| {
                let mut hit = false;
                c.each(&[d], |_, v| hit = hit || shape.contains(geo::unpack(v as i64)));
                hit.then_some(1.0)
            }))
        }))
    }

    /// Documents of which a computed value is accepted.
    fn computed(
        &self,
        b: Arc<docs::Bound>,
        accept: impl Fn(&Calc, u64) -> bool + Send + Sync + 'static,
    ) -> Q {
        let accept = Arc::new(accept);
        self.scan("runtime", move |r| {
            let (c, accept) = (Calc::open(&b, r)?, accept.clone());
            Ok(Box::new(move |d| {
                let mut hit = false;
                c.each(d, &mut |v| hit = hit || accept(&c, v));
                hit.then_some(1.0)
            }))
        })
    }

    /// What `inner_hits` ask for, and under which name.
    fn shown_inside(&self, o: &Value, usual: &str) -> Result<(String, Arc<Request>)> {
        let mut o = o.as_object().cloned().unwrap_or_default();
        o.remove("ignore_unmapped");
        let name = o.remove("name").map_or_else(|| usual.to_string(), |n| text(&n));
        o.entry("size").or_insert(json!(3));
        if let Some(k) = o.keys().find(|k| !INNER_HITS.contains(&k.as_str())) {
            return perr(format!("[inner_hits] does not support [{k}]"));
        }
        let mut request = Request::parse(&Value::Object(o))?;
        // Who asks for no fields still wants to know which ones these are.
        request.bare = false;
        request.within(MAX_WINDOW)?;
        if self.inner.borrow().iter().any(|i| i.name == name) {
            let m = format!("[inner_hits] already contains an entry for key [{name}]");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        Ok((name, Arc::new(request)))
    }

    fn nested(&self, b: &Value, depth: usize) -> Result<Q> {
        only("nested", b.as_object(), &["path", "query", "score_mode", "ignore_unmapped", "inner_hits"])?;
        let path = text(&b["path"]);
        if !self.mapping.is_nested(&path) {
            if is_true(b.get("ignore_unmapped")) {
                return Ok(none());
            }
            let m = format!("[nested] failed to find nested object under path [{path}]");
            return Err(EsError::bad("query_shard_exception", m).into());
        }
        let Some(q) = b.get("query") else { return perr("[nested] requires a 'query' field") };
        let join = match b.get("score_mode").and_then(Value::as_str).unwrap_or("avg") {
            "avg" => Join::Avg,
            "sum" => Join::Sum,
            "max" => Join::Max,
            "min" => Join::Min,
            "none" => Join::None,
            m => return perr(format!("[nested] query does not support score_mode [{m}]")),
        };
        let mut objects = self.inside(Some(path.clone()));
        // Those inside of it are shown with its own. Without these they are not, as in Elasticsearch.
        objects.inner = Rc::default();
        objects.names = Rc::default();
        let query = objects.parse_at(q, depth + 1)?;
        if let Some(o) = inner_hits("nested", b)? {
            let (name, request) = self.shown_inside(o, &path)?;
            let (inner, names) = (objects.inner.take(), objects.names.take());
            let of = Inside::Objects(path.clone());
            self.inner.borrow_mut().push(Inner { name, of, request, query: query.box_clone(), inner, names });
        }
        Ok(Box::new(Nested { names: self.fields.names, path, around: self.path.clone(), query, join }))
    }

    fn script_function(&self, script: &Value) -> Result<OpenFunction> {
        let (p, env) = (Program::new(script)?, self.env());
        Ok(Arc::new(move |r| {
            let h = DocHost::new(env.clone(), r, Some(&p));
            Ok(Box::new(move |d, s| {
                h.score.set(s.into());
                match h.run(d) {
                    Some(v) => v.num().unwrap_or(f64::NAN),
                    // The failure is reported, the score does not matter any more.
                    None => 0.0,
                }
            }))
        }))
    }

    fn function_score(&self, b: &Value, depth: usize) -> Result<Q> {
        const FUNCTIONS: [&str; 7] =
            ["weight", "random_score", "field_value_factor", "script_score", "gauss", "exp", "linear"];
        const OPTIONS: [&str; 6] =
            ["query", "functions", "score_mode", "boost_mode", "max_boost", "min_score"];
        only("function_score", b.as_object(), &[&OPTIONS[..], &FUNCTIONS].concat())?;
        let q = self.parse_at(b.get("query").unwrap_or(&json!({"match_all": {}})), depth + 1)?;
        let own = json!([b]);
        let list = b.get("functions").unwrap_or(&own).as_array().cloned().unwrap_or_default();
        let mut functions = Vec::new();
        let (mut names, mut asks) = (Vec::new(), Vec::new());
        for f in &list {
            let o = f.as_object().cloned().unwrap_or_default();
            if f.get("filter").is_some() || !std::ptr::eq(b, f) && b.get("functions").is_some() {
                only("function_score", Some(&o), &[&["filter"][..], &FUNCTIONS].concat())?;
            }
            let kind = o.iter().find(|(k, _)| FUNCTIONS[1..].contains(&k.as_str()));
            let weight = o.get("weight").and_then(Value::as_f64);
            let run: Option<OpenFunction> = match kind {
                Some((k, v)) => Some(self.function(k, v)?),
                None if weight.is_some() => None,
                None if b.get("functions").is_none() => continue,
                None => return perr("an entry in functions list is missing a function."),
            };
            let filter = match f.get("filter") {
                Some(q) => {
                    let (set, l) = self.asks(&self.parse_at(q, depth + 1)?)?;
                    asks.extend(l);
                    Some(set)
                }
                None => None,
            };
            functions.push((filter, run, weight));
            if self.tell {
                let named = kind.map(|(k, v)| why::written(k, v));
                names.push((f.get("filter").map(|q| why::cut(q.to_string())), named));
            }
        }
        let functions = Arc::new(functions);
        let mode = |k: &str, d: &str| b.get(k).and_then(Value::as_str).unwrap_or(d).to_string();
        let (score_mode, boost_mode) = (mode("score_mode", "multiply"), mode("boost_mode", "multiply"));
        if !["multiply", "sum", "avg", "first", "max", "min"].contains(&score_mode.as_str())
            || !["multiply", "replace", "sum", "avg", "max", "min"].contains(&boost_mode.as_str())
        {
            return perr(format!("illegal score_mode [{score_mode}] or boost_mode [{boost_mode}]"));
        }
        let max = b.get("max_boost").and_then(Value::as_f64).unwrap_or(f64::MAX);
        let min = b.get("min_score").and_then(Value::as_f64);
        let after = || {
            let one =
                |n: &(Option<String>, Option<String>)| format!("{{{}}}", n.1.as_deref().unwrap_or("weight"));
            why::cut(format!(", functions: [{}])", names.iter().map(one).collect::<String>()))
        };
        let after = after();
        let told = {
            let (functions, how) = (functions.clone(), (score_mode.clone(), boost_mode.clone()));
            self.judged(
                "function score (",
                || after,
                min,
                move |r, d, s| {
                    let mut parts = Vec::new();
                    for ((filter, run, weight), (only, name)) in functions.iter().zip(&names) {
                        if let Some(f) = filter {
                            if !f.open(r)?.contains(d) {
                                continue;
                            }
                        }
                        let v = run.as_ref().map(|f| f(r)).transpose()?.map_or(1.0, |mut f| f(d, s)) as f32;
                        let text = name.as_deref().unwrap_or("constant score 1.0 - no function provided");
                        let mut one = Why::real(v, text);
                        if let Some(w) = weight {
                            let v = (f64::from(v) * w) as f32;
                            one = Why::yes(v, "product of:", vec![one, Why::real(*w as f32, "weight")]);
                        }
                        if let Some(q) = only {
                            let own = Why::real(1.0, &format!("match filter: {q}"));
                            one = Why::yes(one.value(), "function score, product of:", vec![own, one]);
                        }
                        parts.push((one, weight.unwrap_or(1.0)));
                    }
                    Ok(why::functions(parts, (&how.0, &how.1), max.min(f64::from(f32::MAX)) as f32))
                },
            )
        };
        let told = told.map(|t| Judged { asks, ..t });
        let failure = self.failure.clone();
        let (field, hidden) = (self.fields.names, self.mapping.hidden_objects());
        let judge = move |r: &SegmentReader| {
            let numbers = Numbers::open(r, field, &hidden)?;
            let mut open = Vec::new();
            for (filter, run, weight) in functions.iter() {
                let set = filter.as_ref().map(|f| f.open(r)).transpose()?;
                open.push((set, run.as_ref().map(|f| f(r)).transpose()?, *weight));
            }
            let (score_mode, boost_mode, failure) = (score_mode.clone(), boost_mode.clone(), failure.clone());
            Ok(Box::new(move |d, s| {
                let mut all: Option<f64> = None;
                let mut weights = 0.0;
                for (set, run, weight) in &mut open {
                    if set.as_ref().is_some_and(|b| !b.contains(d)) {
                        continue;
                    }
                    let w = weight.unwrap_or(1.0);
                    let v = run.as_mut().map_or(1.0, |f| f(d, s)) * w;
                    weights += w;
                    all = Some(match (all, score_mode.as_str()) {
                        (None, _) => v,
                        (Some(a), "sum" | "avg") => a + v,
                        (Some(a), "max") => a.max(v),
                        (Some(a), "min") => a.min(v),
                        (Some(a), "first") => a,
                        (Some(a), _) => a * v,
                    });
                }
                let f = match all {
                    Some(a) if score_mode == "avg" && weights > 0.0 => a / weights,
                    Some(a) => a,
                    None => 1.0,
                };
                let (f, q) = (f.min(max), f64::from(s));
                let v = match boost_mode.as_str() {
                    "replace" => f,
                    "sum" => q + f,
                    "avg" => (q + f) / 2.0,
                    "max" => q.max(f),
                    "min" => q.min(f),
                    _ => q * f,
                };
                if as_score(v).is_none() {
                    let d = numbers.of(d);
                    failure.set(format!("function score query returned an invalid score: {v} for doc: {d}"));
                }
                as_score(v)
            }) as Judge)
        };
        Ok(self.rescore(q, min, Arc::new(judge), true, told))
    }

    fn function(&self, kind: &str, b: &Value) -> Result<OpenFunction> {
        match kind {
            "script_score" => return self.script_function(&b["script"]),
            "random_score" => {
                only(kind, b.as_object(), &["seed", "field"])?;
                let seed = b.get("seed").filter(|s| !s.is_null());
                match seed {
                    Some(Value::Number(n)) if n.as_i64().is_none() => {
                        return perr("random_score seed must be an int, long or string, not 'VALUE_NUMBER'")
                    }
                    None | Some(Value::Number(_) | Value::String(_)) => {}
                    Some(s) => {
                        let m = "random_score seed must be an int/long or string, not";
                        return perr(format!("{m} '{}'", token(s)));
                    }
                }
                // Without a seed, it is different each time anyway.
                let t = match b.get("field").filter(|f| !f.is_null() && seed.is_some()) {
                    Some(f @ (Value::Array(_) | Value::Object(_))) => {
                        return perr(format!("[random_score] unknown token [{}] after [field]", token(f)))
                    }
                    Some(f) => {
                        let (f, bare) = (text(f), self.mapping.fields.is_empty());
                        let t = self.column(&f);
                        if matches!(t, Target::Unmapped) && !bare && !OWN.contains(&&*f) {
                            let m = "and cannot be used as a source of random numbers.";
                            return failed(format!("Field [{f}] is not mapped on this index {m}"));
                        }
                        self.sorts(Some(&f), &t)?;
                        Some(t)
                    }
                    None => None,
                };
                let seed = match seed {
                    Some(s) => crate::sketch::hash_bytes(text(s).as_bytes()),
                    None => crate::entry::random(),
                };
                let (names, hidden) = (self.fields.names, self.mapping.hidden_objects());
                return Ok(Arc::new(move |r| {
                    let numbers = Numbers::open(r, names, &hidden)?;
                    let c = Col::open(r, t.as_ref().unwrap_or(&Target::Unmapped))?;
                    let base = crate::sketch::hash_bytes(r.segment_id().uuid_string().as_bytes());
                    // With a field, only its values count: they stay the same when segments are merged.
                    let by_field = t.is_some();
                    Ok(Box::new(move |d, _| {
                        let mut n = if by_field { 0 } else { base ^ u64::from(numbers.of(d)) };
                        c.each(&[d], |_, v| {
                            n = if c.is_text() {
                                crate::sketch::hash_bytes(c.string(v).as_bytes())
                            } else {
                                v
                            }
                        });
                        docs::random(seed, n)
                    }))
                }));
            }
            "field_value_factor" => {
                only(kind, b.as_object(), &["field", "factor", "modifier", "missing"])?;
                let f = text(&b["field"]);
                let (t, missing) = (self.resolve(&f), b.get("missing").and_then(Value::as_f64));
                let factor = b.get("factor").and_then(Value::as_f64).unwrap_or(1.0);
                let modify: fn(f64) -> f64 = match b.get("modifier").and_then(Value::as_str).unwrap_or("none")
                {
                    "none" => |v| v,
                    "log" => f64::log10,
                    "log1p" => |v| (v + 1.0).log10(),
                    "log2p" => |v| (v + 2.0).log10(),
                    "ln" => f64::ln,
                    "ln1p" => f64::ln_1p,
                    "ln2p" => |v| (v + 1.0).ln_1p(),
                    "square" => |v| v * v,
                    "sqrt" => f64::sqrt,
                    "reciprocal" => |v| 1.0 / v,
                    m => return perr(format!("Illegal modifier: {m}")),
                };
                let failure = self.failure.clone();
                return Ok(Arc::new(move |r| {
                    let (c, f, failure) = (Col::open(r, &t)?, f.clone(), failure.clone());
                    Ok(Box::new(move |d, _| {
                        let mut v = None;
                        c.each(&[d], |_, x| v = v.or(Some(c.as_f64(x))));
                        match v.or(missing) {
                            Some(v) => modify(v * factor),
                            None => {
                                failure.set(format!("Missing value for field [{f}]"));
                                0.0
                            }
                        }
                    }))
                }));
            }
            _ => {}
        }
        let shape = match kind {
            "linear" => Decay::Linear,
            "exp" => Decay::Exp,
            _ => Decay::Gauss,
        };
        let mode = b.get("multi_value_mode").and_then(Value::as_str).unwrap_or("min").to_string();
        let (f, o) = self.geo_field(kind, b, &["multi_value_mode"])?;
        only(kind, o.as_object(), &["origin", "scale", "offset", "decay"])?;
        let t = self.resolve(f);
        let decay = o.get("decay").and_then(Value::as_f64).unwrap_or(0.5);
        if decay <= 0.0 || decay >= 1.0 {
            return perr("decay must be in the range (0..1)");
        }
        let zero = json!(0);
        let (scale, offset) = (&o["scale"], o.get("offset").unwrap_or(&zero));
        let bad =
            || EsError::parsing(format!("[{kind}] cannot use its [origin], [scale] or [offset] on [{f}]"));
        let (dist, scale, offset): (Distance, _, _) = match &t {
            Target::Date(_) => {
                let from = match o.get("origin") {
                    Some(v) => self.date(&t, &json!(text(v)), false, None, Zone::UTC)?,
                    None => self.now,
                };
                let span = |v: &Value| match v.as_f64() {
                    Some(n) => Some(n),
                    None => dates::parse_duration(&text(v)).map(|n| n as f64),
                };
                let dist = move |c: &Col, v: u64| (c.as_i64(v) - from).abs() as f64;
                (Arc::new(dist), span(scale).ok_or_else(bad)?, span(offset).ok_or_else(bad)?)
            }
            Target::Geo(_) => {
                let from = geo::point(&o["origin"]).ok_or_else(bad)?;
                let dist = move |_: &Col, v: u64| geo::distance(from, geo::unpack(v as i64));
                (Arc::new(dist), geo::length(scale).ok_or_else(bad)?, geo::length(offset).ok_or_else(bad)?)
            }
            Target::Long(_) | Target::Double(_) | Target::Runtime(_) => {
                let n = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok()).ok_or_else(bad);
                let from = n(&o["origin"])?;
                (Arc::new(move |c: &Col, v: u64| (c.as_f64(v) - from).abs()), n(scale)?, n(offset)?)
            }
            _ => return perr(format!("field [{f}] is of a type that [{kind}] does not support")),
        };
        if scale <= 0.0 {
            return perr("scale must be > 0.0");
        }
        Ok(Arc::new(move |r| {
            let (c, dist, mode) = (Col::open(r, &t)?, dist.clone(), mode.clone());
            Ok(Box::new(move |d, _| {
                let (mut n, mut all) = (0.0, None);
                c.each_number(&[d], |_, v| {
                    let x = dist(&c, v);
                    n += 1.0;
                    all = Some(match (all, mode.as_str()) {
                        (None, _) => x,
                        (Some(a), "max") => f64::max(a, x),
                        (Some(a), "sum" | "avg") => a + x,
                        (Some(a), _) => f64::min(a, x),
                    });
                });
                match all {
                    // A document without a value is as good as one at the origin.
                    None => 1.0,
                    Some(a) => shape.at(if mode == "avg" { a / n } else { a }, scale, offset, decay),
                }
            }))
        }))
    }

    /// The documents whose vectors are closest to one: segment, document and score, best first.
    pub fn nearest(&self, b: &Value, k: usize, depth: usize) -> Result<Vec<(u32, DocId, Score)>> {
        let f = text(&b["field"]);
        let Target::Vector(path, kind) = self.resolve(&f) else {
            if matches!(self.resolve(&f), Target::Unmapped) {
                return Ok(vec![]);
            }
            let m = "failed to create query: [knn] queries are only supported on [dense_vector] fields";
            return Err(EsError::bad("query_shard_exception", m).into());
        };
        let q = vector::Query::new(vector::parse(&b["query_vector"]).map_err(|e| {
            let m = format!("[knn] failed to parse field [query_vector]: {e}");
            EsError::bad("x_content_parse_exception", m)
        })?);
        if kind.dims != 0 && q.v.len() != kind.dims {
            return failed(format!(
                "The query vector has a different number of dimensions [{}] than the document vectors [{}].",
                q.v.len(),
                kind.dims
            ));
        }
        let k = k.clamp(1, 10_000);
        let wide = b.get("num_candidates").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut filters: Vec<Q> = match b.get("filter") {
            Some(Value::Array(a)) => a.iter().map(|q| self.parse_at(q, depth + 1)).collect::<Result<_>>()?,
            Some(q) => vec![self.parse_at(q, depth + 1)?],
            None => vec![],
        };
        if let Some(f) = self.sight()? {
            if self.path.is_some() {
                let m = "[knn] inside of [nested] is not possible for those who do not see all documents";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            filters.push(f);
        }
        let filter = if filters.is_empty() { None } else { Some(self.sets(&every(filters))?) };
        let limit = b.get("similarity").and_then(Value::as_f64).map(|s| kind.limit(s as f32));
        // In objects of a nested field, the best of them stands for the document.
        let own = self.mapping.nested_around(&path).pop();
        let join = own.is_some() && self.path != own;
        // Scores from 8-bit numbers are close, but not exact: look at a few more.
        let keep = if kind.exact || join { k } else { wide.clamp(2 * k + 10, 10_000.max(2 * k)) };
        let mut top: std::collections::BinaryHeap<
            std::cmp::Reverse<(Ranked, u32, std::cmp::Reverse<DocId>)>,
        > = Default::default();
        // Those that are equally close come in the order in which they were written.
        let ranks = crate::storage::ranks(self.searcher)?;
        for (n, r) in self.searcher.segment_readers().iter().enumerate() {
            let Col::I(c) = Col::open(r, &Target::Vector(path.clone(), kind.clone()))? else { continue };
            let mut vectors = vector::Reader::new(c, &kind);
            let set = filter.as_ref().map(|f| f.open(r)).transpose()?;
            let level =
                if join { Some(Level::open(r, self.fields.names, self.path.as_deref())?) } else { None };
            let mut last: Option<(DocId, Score)> = None;
            let mut offer = |d: DocId, s: Score| {
                if limit.is_some_and(|l| s < l) {
                    return;
                }
                let e = std::cmp::Reverse((Ranked(s), u32::MAX - ranks[n], std::cmp::Reverse(d)));
                if top.len() < keep {
                    top.push(e);
                } else if top.peek().is_some_and(|w| e < *w) {
                    top.pop();
                    top.push(e);
                }
            };
            let mut compared = 0;
            for d in 0..r.max_doc() {
                if r.is_deleted(d) {
                    continue;
                }
                let at = match &level {
                    Some(l) => match last {
                        Some((p, _)) if p > d => p,
                        _ => match l.around(d, r.max_doc()) {
                            Some(p) => p,
                            None => break,
                        },
                    },
                    None => d,
                };
                if set.as_ref().is_some_and(|s| !s.contains(at)) {
                    continue;
                }
                let Some((v, norm)) = vectors.get(d) else { continue };
                let s = kind.score(&q, v, norm);
                compared += 1;
                if level.is_none() {
                    offer(d, s);
                } else if let Some((p, best)) = &mut last {
                    if *p == at {
                        *best = best.max(s);
                    } else {
                        offer(*p, *best);
                        last = Some((at, s));
                    }
                } else {
                    last = Some((at, s));
                }
            }
            self.compared.set(self.compared.get() + compared);
            if let Some((p, s)) = last {
                offer(p, s);
            }
        }
        let segment = |rank| ranks.iter().position(|r| *r == rank).unwrap_or(0) as u32;
        let mut out: Vec<(u32, DocId, Score)> =
            top.into_iter().map(|e| (segment(u32::MAX - e.0 .1), e.0 .2 .0, e.0 .0 .0)).collect();
        if !kind.exact && !join && self.path.is_none() {
            for (seg, d, s) in &mut out {
                let at = tantivy::DocAddress::new(*seg, *d);
                let (_, src) = crate::storage::stored(self.searcher, self.mapping, at)?;
                let mut v = crate::search::source_of(&src)?;
                let direct = v.get_mut(&path).map(Value::take);
                let v = direct.unwrap_or_else(|| path.split('.').fold(v, |mut v, k| v[k].take()));
                if let Ok(v) = vector::parse(&v) {
                    *s = kind.score(&q, &v, vector::length(&v));
                }
            }
            out.retain(|x| limit.is_none_or(|l| x.2 >= l));
        }
        let place = |x: &(u32, DocId, Score)| (ranks[x.0 as usize], x.1);
        out.sort_by(|a, b| b.2.total_cmp(&a.2).then(place(a).cmp(&place(b))));
        out.truncate(k);
        Ok(out)
    }

    /// A query for documents that are known already.
    pub fn found(&self, mut l: Vec<(u32, DocId, Score)>) -> Found {
        l.sort_unstable_by_key(|x| (x.0, x.1));
        let mut out: Vec<(tantivy::index::SegmentId, Vec<(DocId, Score)>)> = Vec::new();
        for (seg, d, s) in l {
            let id = self.searcher.segment_reader(seg).segment_id();
            match out.last_mut() {
                Some((i, l)) if *i == id => l.push((d, s)),
                _ => out.push((id, vec![(d, s)])),
            }
        }
        Found(Arc::new(out))
    }

    fn bool(&self, b: &Value, depth: usize) -> Result<Q> {
        only(
            "bool",
            b.as_object(),
            &["must", "filter", "should", "must_not", "minimum_should_match", "adjust_pure_negative"],
        )?;
        // If several have the same name, the last one in this order has it.
        let mut must = self.list(b.get("must"), depth)?;
        let must_not = self.list(b.get("must_not"), depth)?;
        let should = self.list(b.get("should"), depth)?;
        let mut filter = self.list(b.get("filter"), depth)?;
        // Looking at each document is slow, so do that only for those the rest matches.
        let mut scans: Vec<(Open, bool)> = Vec::new();
        for (l, scored) in [(&mut filter, false), (&mut must, true)] {
            for q in std::mem::take(l) {
                match q.downcast_ref::<Scan>() {
                    Some(s) => scans.push((s.open.clone(), scored)),
                    None => l.push(q),
                }
            }
        }
        if must.is_empty() && filter.is_empty() {
            // Unless nothing else is required.
            match scans.pop() {
                Some((open, true)) => must.push(Box::new(Scan { name: "scan", open })),
                Some((open, false)) => filter.push(Box::new(Scan { name: "scan", open })),
                None => {}
            }
        }
        let required = !must.is_empty() || !filter.is_empty();
        let min = match b.get("minimum_should_match") {
            Some(v) => min_should(v, should.len())?,
            None => usize::from(!required && !should.is_empty()),
        };
        if min > should.len() {
            return Ok(none());
        }
        let mut c: Vec<(Occur, Q)> = Vec::new();
        if !required && min == 0 {
            c.push((
                Occur::Must,
                Box::new(ConstScoreQuery::new(all(), if should.is_empty() { 1.0 } else { 0.0 })),
            ));
        }
        c.extend(must.into_iter().map(|q| (Occur::Must, q)));
        c.extend(
            filter.into_iter().map(|q| (Occur::Must, Box::new(Boosted(Box::new(Constant(q)), 0.0)) as Q)),
        );
        c.extend(must_not.into_iter().map(|q| (Occur::MustNot, q)));
        if min > 0 && min < should.len() || min == 0 {
            if min > 1 {
                c.push((
                    Occur::Must,
                    Box::new(BooleanQuery::with_minimum_required_clauses(
                        should.into_iter().map(|q| (Occur::Should, q)).collect(),
                        min,
                    )),
                ));
            } else if min == 1 {
                c.push((Occur::Must, any(should)));
            } else {
                c.extend(should.into_iter().map(|q| (Occur::Should, q)));
            }
        } else {
            c.extend(should.into_iter().map(|q| (Occur::Must, q)));
        }
        let q: Q = if c.len() == 1 && c[0].0 == Occur::Must { c.pop().unwrap().1 } else { boolean(c) };
        if scans.is_empty() {
            return Ok(q);
        }
        let judge = move |r: &SegmentReader| {
            let mut l = Vec::new();
            for (open, scored) in &scans {
                l.push((open(r)?, *scored));
            }
            Ok(Box::new(move |d, mut s| {
                for (check, scored) in &mut l {
                    let x = check(d)?;
                    s += if *scored { x } else { 0.0 };
                }
                Some(s)
            }) as Judge)
        };
        Ok(Box::new(Rescore {
            inner: q,
            judge: Arc::new(judge),
            picks: Picks::ByDoc,
            under: false,
            told: None,
        }))
    }

    /// Field names matching a pattern. Plain names are returned as they are.
    fn expand(&self, f: &str) -> Vec<String> {
        if !f.contains('*') {
            return vec![f.to_string()];
        }
        if f == "*" {
            return self.default_fields();
        }
        let usable =
            |k: &&String| !matches!(self.resolve(k), Target::Geo(_) | Target::Shape(_) | Target::Vector(..));
        self.mapping.fields.keys().filter(|k| glob(f, k)).filter(usable).cloned().collect()
    }

    fn forgiving(&self, lenient: bool) -> Ctx<'a> {
        Ctx { lenient: self.lenient || lenient, ..self.clone() }
    }

    fn or_none(&self, q: Result<Q>) -> Result<Q> {
        q.or_else(|e| if self.lenient { Ok(none()) } else { Err(e) })
    }

    /// Where words with no field name are searched.
    fn default_fields(&self) -> Vec<String> {
        let usable = |k: &&String| {
            matches!(
                self.resolve(k),
                Target::Text(_) | Target::Keyword(_) | Target::Version(_) | Target::Ip(_) | Target::Long(_)
            )
        };
        let all: Vec<String> = self.mapping.fields.keys().filter(usable).cloned().collect();
        if all.len() <= 200 {
            return all;
        }
        // Huge mappings come from templates that list every field of every module.
        let main: Vec<String> =
            all.iter().filter(|f| matches!(self.resolve(f), Target::Text(_))).take(200).cloned().collect();
        if main.is_empty() {
            all.into_iter().take(200).collect()
        } else {
            main
        }
    }

    /// What the parameters of a field say about its values, or the type of what a script computes.
    pub fn rules<'t>(&'t self, t: &'t Target) -> &'t Rules {
        match t {
            Target::Runtime(b) => &b.rules,
            Target::Keyword(p) => self.mapping.keyword_rules(p),
            Target::Text(p)
            | Target::Version(p)
            | Target::Bool(p)
            | Target::Long(p)
            | Target::Double(p)
            | Target::Date(p)
            | Target::Nanos(p)
            | Target::Ip(p)
            | Target::Geo(p)
            | Target::Shape(p)
            | Target::Completion(p)
            | Target::Weights(p, _)
            | Target::Range(p, _) => self.mapping.rules(p),
            Target::Vector(..)
            | Target::Words(..)
            | Target::Queries(_)
            | Target::Index(_)
            | Target::Unmapped => Rules::plain(),
        }
    }

    /// Fails for a field that can be found in no way.
    fn searchable(&self, f: &str, t: &Target) -> Result<()> {
        if let (Target::Unmapped, "binary") = (t, self.mapping.type_name(self.mapping.real(f))) {
            let m =
                format!("failed to create query: Field [{f}] of type [binary] does not support searching");
            return Err(EsError::bad("query_shard_exception", m).into());
        }
        let r = self.rules(t);
        let why = match t {
            Target::Text(_) if !r.index => "",
            Target::Text(_) => return Ok(()),
            _ if !r.index && !r.columns => " nor has doc values",
            _ => return Ok(()),
        };
        let m = format!("failed to create query: Cannot search on field [{f}] since it is not indexed{why}.");
        Err(EsError::bad("query_shard_exception", m).into())
    }

    /// Whether a field can be sorted and aggregated on, or why not.
    pub fn sorts(&self, name: Option<&str>, t: &Target) -> Result<()> {
        let binary =
            || name.filter(|f| OWN.contains(f) || self.mapping.type_name(self.mapping.real(f)) == "binary");
        // The name says more than what it stands for, where the field is a keyword inside a text.
        let name = match t {
            Target::Runtime(_) | Target::Index(_) => None,
            Target::Unmapped => binary(),
            _ => name,
        };
        let r = name.map_or(Ok(()), |f| self.mapping.sorts(f));
        r.map_err(|m| EsError::bad("illegal_argument_exception", m).into())
    }

    /// The time that a date in a query means.
    fn date(&self, t: &Target, v: &Value, up: bool, format: Option<&DateFormat>, zone: Zone) -> Result<i64> {
        self.rules(t).time(v, &self.moment(up, format, zone)).or_else(perr)
    }

    fn moment<'t>(&self, up: bool, format: Option<&'t DateFormat>, zone: Zone) -> Moment<'t> {
        let exactly = self.mapping.reject_malformed;
        Moment { now: self.now, up, zone, format, exactly, counted: true }
    }

    /// The dates of a field from one to another, both included. The milliseconds find them, and only those in the
    /// first and in the last one have to be looked at more closely.
    fn moments(&self, f: &str, path: String, from: Option<Fine>, to: Option<Fine>, fixed: bool) -> Q {
        let end = |t: Option<Fine>, of: fn(Fine) -> i64| {
            let term = |t| Bound::Included(num_term(self.fields.number, &path, &Num::I(of(t))));
            t.map_or(Bound::Unbounded, term)
        };
        let text = || why::range(f, &end(from, Fine::ns), &end(to, Fine::ns));
        let inner = self.between(end(from, |t| t.ms), end(to, |t| t.ms), fixed);
        if from.is_none_or(|t| t.rest == 0) && to.is_none_or(|t| t.rest == Fine::LAST) {
            return self.said(inner, text);
        }
        let q = Edges { inner, path: path.clone(), from, to };
        self.said(Box::new(q), text)
    }

    fn number(&self, path: &str, v: &OwnedValue) -> Term {
        let mut t = json_term(self.fields.number, path);
        match v {
            OwnedValue::I64(i) => t.append_type_and_fast_value(*i),
            OwnedValue::U64(u) => t.append_type_and_fast_value(*u),
            OwnedValue::F64(f) => t.append_type_and_fast_value(*f),
            _ => {}
        }
        t
    }

    fn between(&self, lo: Bound<Term>, hi: Bound<Term>, fixed: bool) -> Q {
        match self.keeping.is_some() && fixed {
            true => Box::new(percolate::Between(lo, hi)),
            false => Box::new(RangeQuery::new(lo, hi)),
        }
    }

    fn boolean(&self, path: &str, b: bool) -> Q {
        let mut t = json_term(self.fields.keyword, path);
        t.append_type_and_fast_value(b);
        Box::new(TermQuery::new(t, IndexRecordOption::Basic))
    }

    fn term(&self, f: &str, v: &Value) -> Result<Q> {
        let fs = &self.fields;
        let s = &*text(v);
        if f == "_id" {
            let q = Box::new(TermQuery::new(Term::from_field_text(fs.id, s), IndexRecordOption::Basic));
            let q = self.said(q, || format!("_id:({s})"));
            return Ok(if self.mapping.analyzed { Box::new(Constant(q)) } else { q });
        }
        not_a_word(f)?;
        let t = self.field(f);
        self.searchable(f, &t)?;
        only_texts(&t, v)?;
        let same = || Some((v.clone(), true));
        if self.mapping.analyzed {
            if let Some(q) = self.exactly(f, &t, s)? {
                return Ok(q);
            }
        }
        Ok(match &t {
            Target::Version(p) => {
                Box::new(TermQuery::new(str_term(fs.keyword, p, s), IndexRecordOption::Basic))
            }
            Target::Keyword(p) => {
                let s = if self.rules(&t).lowercase { &s.to_lowercase() } else { s };
                Box::new(TermQuery::new(str_term(fs.keyword, p, s), IndexRecordOption::Basic))
            }
            Target::Text(p) | Target::Words(p, _) => {
                Box::new(TermQuery::new(str_term(fs.text, p, s), IndexRecordOption::WithFreqs))
            }
            Target::Bool(p) => self.boolean(p, truth(s)?),
            Target::Long(p) | Target::Double(p) => {
                let n = match self.rules(&t).num {
                    Some(n) => n.same(s).or_else(failed)?.map(|v| self.number(p, &v)),
                    None => match num(s) {
                        Some(n) => Some(num_term(fs.number, p, &n)),
                        None => return failed(format!("For input string: \"{s}\"")),
                    },
                };
                match n {
                    Some(t) => {
                        let (lo, hi) = (Bound::Included(t.clone()), Bound::Included(t));
                        let q = self.between(lo.clone(), hi.clone(), true);
                        self.said(q, || why::range(f, &lo, &hi))
                    }
                    None => none(),
                }
            }
            Target::Date(_) | Target::Nanos(_) => return self.range(f, same(), same(), None, Zone::UTC),
            Target::Ip(p) => {
                if let Some((net, bits)) = s.split_once('/') {
                    let net = fields::ip(&json!(net)).or_else(failed)?;
                    let most = if net.is_ipv4() { 32 } else { 128 };
                    let Some(bits) = bits.parse::<u32>().ok().filter(|b| *b <= most) else {
                        return failed(format!("Illegal prefix length [{bits}] in [{s}]. Must be 0-32 for IPv4 ranges, 0-128 for IPv6 ranges"));
                    };
                    let free = most - bits;
                    let cut = move |ip| ip_num(ip).checked_shr(free).unwrap_or(0);
                    return Ok(self.multi(fs.keyword, p, "", move |s| {
                        s.parse().is_ok_and(|ip| cut(ip) == cut(net))
                    }));
                }
                let ip = fields::ip(&json!(s)).or_else(failed)?;
                let term = |s: String| -> Box<dyn Query> {
                    let q = Box::new(TermQuery::new(str_term(fs.keyword, p, &s), IndexRecordOption::Basic));
                    let q = self.said(q, || format!("{f}:[{s} TO {s}]"));
                    if self.mapping.analyzed { Box::new(Constant(q)) } else { q }
                };
                match ip {
                    // Older indices have these as they were written.
                    std::net::IpAddr::V4(v4) if !self.mapping.modern => {
                        any(vec![term(ip.to_string()), term(v4.to_ipv6_mapped().to_string())])
                    }
                    _ => term(ip.to_string()),
                }
            }
            Target::Runtime(b) => match b.ty {
                Type::Text => {
                    let v = s.to_string();
                    self.computed(b.clone(), move |c, x| c.text(x) == v)
                }
                Type::Bool => {
                    let v = u64::from(truth(s)?);
                    self.computed(b.clone(), move |_, x| x == v)
                }
                Type::Geo => return perr(format!("[term] cannot be used on the geo field [{f}]")),
                Type::Date => return self.range(f, same(), same(), None, Zone::UTC),
                Type::Long | Type::Double => {
                    let n = b.rules.num.unwrap_or(fields::Num::Double);
                    match n.same(s).or_else(failed)? {
                        Some(OwnedValue::I64(i)) => self.computed(b.clone(), move |_, x| x as i64 == i),
                        Some(OwnedValue::F64(v)) => {
                            self.computed(b.clone(), move |_, x| f64::from_bits(x) == v)
                        }
                        _ => none(),
                    }
                }
            },
            Target::Geo(_) | Target::Shape(_) => {
                return Err(EsError::bad(
                    "query_shard_exception",
                    format!("Geometry fields do not support exact searching, use dedicated geometry queries instead: [{f}]"),
                )
                .into())
            }
            Target::Range(p, span) => {
                return self.ranges(&t, (p, *span), (same(), same()), "INTERSECTS", None, Zone::UTC)
            }
            Target::Vector(..) => {
                return perr(format!("Field [{f}] of type [dense_vector] doesn't support term queries"))
            }
            Target::Weights(p, w) => return self.with_weight(p, *w, s),
            Target::Queries(_) => return percolate::not_directly(),
            Target::Index(_) => self.same_everywhere(f, s, false).unwrap_or_else(none),
            Target::Completion(_) | Target::Unmapped => none(),
        })
    }

    /// The name of the index, and what is the same in all of its documents, is compared with a
    /// pattern. Only `*` has a meaning in it, even in a `wildcard` query.
    fn same_everywhere(&self, f: &str, pattern: &str, ci: bool) -> Option<Q> {
        let Target::Index(name) = self.resolve(f) else { return None };
        let fits = match ci {
            true => glob(&pattern.to_lowercase(), &name.to_lowercase()),
            false => glob(pattern, &name),
        };
        Some(if fits { all() } else { none() })
    }

    fn terms(&self, f: &str, vals: &[Value]) -> Result<Q> {
        not_a_word(f)?;
        let of = self.field(f);
        self.searchable(f, &of)?;
        vals.iter().try_for_each(|v| only_texts(&of, v))?;
        let lowercase = self.rules(&of).lowercase;
        let t = |v: &Value| match (f, &of) {
            ("_id", _) => Some(Term::from_field_text(self.fields.id, &text(v))),
            (_, Target::Keyword(p)) if self.mapping.analyzed => {
                Some(str_term(self.fields.keyword, p, &self.mapping.keyword_form(p, text(v))))
            }
            (_, Target::Keyword(p)) if lowercase => {
                Some(str_term(self.fields.keyword, p, &text(v).to_lowercase()))
            }
            (_, Target::Keyword(p) | Target::Version(p)) => Some(str_term(self.fields.keyword, p, &text(v))),
            (_, Target::Text(p)) => Some(str_term(self.fields.text, p, &text(v))),
            _ => None,
        };
        let all = |open, close| {
            let mut l: Vec<String> = vals.iter().map(text).collect();
            l.sort_unstable();
            why::cut(format!("{f}:{open}{}{close}", l.join(" ")))
        };
        if vals.iter().all(|v| t(v).is_some()) {
            let q = Box::new(TermSetQuery::new(vals.iter().filter_map(t)));
            return Ok(self.said(q, || all('(', ')')));
        }
        if let Target::Runtime(b) = of {
            if b.ty == Type::Text {
                let set: HashSet<String> = vals.iter().map(text).collect();
                return Ok(self.computed(b, move |c, x| set.contains(&c.text(x))));
            }
        }
        let q = any(vals.iter().map(|v| self.term(f, v)).collect::<Result<_>>()?);
        // Which of them it is does not matter.
        Ok(if self.mapping.analyzed { self.said(Box::new(Constant(q)), || all('{', '}')) } else { q })
    }

    fn range(&self, f: &str, lo: End, hi: End, format: Option<&DateFormat>, tz: Zone) -> Result<Q> {
        if lo.is_none() && hi.is_none() {
            return self.exists(f);
        }
        if ["_id", "_source", VERSION].contains(&f) {
            return ask::refused(format!("Field [{f}] of type [{f}] does not support range queries"));
        }
        let of = self.field(f);
        self.searchable(f, &of)?;
        // Not something that is another day tomorrow.
        let moves = |b: &End| b.as_ref().is_some_and(|(v, _)| v.as_str().is_some_and(|s| s.contains("now")));
        let fixed = !moves(&lo) && !moves(&hi);
        let fs = &self.fields;
        let time = |b: End, upper: bool| -> Result<Option<(i64, bool)>> {
            // What is left out of a bound that does not belong to the range counts the other way.
            let read = |(v, incl)| Ok((self.date(&of, &v, upper == incl, format, tz)?, incl));
            b.map(read).transpose()
        };
        // The texts that are in the range.
        let within = |lo: End, hi: End, lowercase: bool| {
            let of =
                move |b: End| b.map(|(v, i)| (if lowercase { text(&v).to_lowercase() } else { text(&v) }, i));
            let (lo, hi) = (of(lo), of(hi));
            move |v: &str| {
                lo.as_ref().is_none_or(|(b, incl)| v > &**b || (*incl && v == b))
                    && hi.as_ref().is_none_or(|(b, incl)| v < &**b || (*incl && v == b))
            }
        };
        let bound = |b: Option<(Term, bool)>| match b {
            None => Bound::Unbounded,
            Some((t, true)) => Bound::Included(t),
            Some((t, false)) => Bound::Excluded(t),
        };
        let numbers = |n: fields::Num, lo: End, hi: End| -> Result<Option<(fields::Edge, fields::Edge)>> {
            let edge = |b: End, upper| match b {
                None => Ok(Some(None)),
                Some((v, incl)) => match n.edge(&text(&v), incl, upper) {
                    Ok(None) => Ok(None),
                    Ok(e) => Ok(Some(e)),
                    Err(m) => failed(m),
                },
            };
            Ok(edge(lo, false)?.zip(edge(hi, true)?))
        };
        let (lo, hi) = match &of {
            Target::Unmapped => return Ok(none()),
            Target::Queries(_) => {
                let m = format!(
                    "failed to create query: Field [{f}] of type [percolator] does not support range queries"
                );
                return Err(EsError::bad("query_shard_exception", m).into());
            }
            Target::Index(_) if f == "_index" => {
                return perr("Field [_index] does not support [range] queries")
            }
            Target::Index(v) => return Ok(if within(lo, hi, false)(v) { all() } else { none() }),
            Target::Date(p) | Target::Nanos(p) => {
                if let Target::Nanos(p) = self.mapping.exact(of.clone()) {
                    // What is after the last one there is, or before the first.
                    let mut beyond = false;
                    let mut end = |b: End, upper: bool| -> Result<Option<Fine>> {
                        let Some((v, incl)) = b else { return Ok(None) };
                        let at = self.moment(upper == incl, format, tz);
                        let t = self.rules(&of).fine_time(&v, &at).or_else(perr)?;
                        if incl {
                            return Ok(Some(t));
                        }
                        let next = t.ns().checked_add(if upper { -1 } else { 1 });
                        beyond |= next.is_none();
                        Ok(next.map(Fine::of))
                    };
                    let (from, to) = (end(lo, false)?, end(hi, true)?);
                    if beyond {
                        return Ok(none());
                    }
                    return Ok(self.moments(f, p, from, to, fixed));
                }
                let i =
                    |b: Option<(i64, bool)>| b.map(|(ms, incl)| (num_term(fs.number, p, &Num::I(ms)), incl));
                (bound(i(time(lo, false)?)), bound(i(time(hi, true)?)))
            }
            Target::Long(p) | Target::Double(p) => match self.rules(&of).num {
                Some(n) => {
                    let Some((lo, hi)) = numbers(n, lo, hi)? else { return Ok(none()) };
                    let term = |e: fields::Edge| bound(e.map(|(v, incl)| (self.number(p, &v), incl)));
                    (term(lo), term(hi))
                }
                None => {
                    // Tantivy needs both bounds to have the same type.
                    let float = [&lo, &hi]
                        .iter()
                        .any(|b| b.as_ref().is_some_and(|b| matches!(num(&text(&b.0)), Some(Num::F(_)))));
                    let term = |b: End| -> Result<Bound<Term>> {
                        let Some((v, incl)) = b else { return Ok(Bound::Unbounded) };
                        let n = match num(&text(&v)) {
                            Some(Num::I(i)) if float => Num::F(i as f64),
                            Some(n) => n,
                            None => return failed(format!("For input string: \"{}\"", text(&v))),
                        };
                        Ok(bound(Some((num_term(fs.number, p, &n), incl))))
                    };
                    (term(lo)?, term(hi)?)
                }
            },
            Target::Keyword(p) => {
                let lowercase = self.rules(&of).lowercase;
                let term = |b: End| {
                    bound(b.map(|(v, incl)| {
                        let v = match text(&v) {
                            v if self.mapping.analyzed => self.mapping.keyword_form(p, v),
                            v if lowercase => v.to_lowercase(),
                            v => v,
                        };
                        (str_term(fs.keyword, p, &v), incl)
                    }))
                };
                if self.mapping.analyzed {
                    let form = |b: &End| {
                        let (v, incl) = b.as_ref()?;
                        Some((json!(self.mapping.keyword_form(p, text(v))), *incl))
                    };
                    let accept = Arc::new(within(form(&lo), form(&hi), false));
                    let (lo, hi) = (term(lo), term(hi));
                    let query = Box::new(RangeQuery::new(lo.clone(), hi.clone()));
                    let query = self.said(query, || why::range(f, &lo, &hi));
                    let base = str_term(fs.keyword, p, "").serialized_value_bytes().to_vec();
                    return Ok(Box::new(Told { query, base, accept }));
                }
                (term(lo), term(hi))
            }
            Target::Version(p) => {
                let version = |b: &End| -> Result<Option<(Version, bool)>> {
                    let Some((v, incl)) = b else { return Ok(None) };
                    only_texts(&of, v)?;
                    Ok(Some((Version(text(v)), *incl)))
                };
                let said = if self.tell { why::between(f, &lo, &hi) } else { String::new() };
                let (lo, hi) = (version(&lo)?, version(&hi)?);
                let q = self.multi(fs.keyword, p, "", move |s| {
                    let c = |b: &Version| crate::version::order(s, &b.0);
                    lo.as_ref().is_none_or(|(b, incl)| c(b).is_gt() || *incl && c(b).is_eq())
                        && hi.as_ref().is_none_or(|(b, incl)| c(b).is_lt() || *incl && c(b).is_eq())
                });
                return Ok(self.said(q, || said));
            }
            Target::Text(p) | Target::Words(p, _) => {
                let text = if self.tell { why::between(f, &lo, &hi) } else { String::new() };
                return Ok(self.said(self.multi(fs.text, p, "", within(lo, hi, false)), || text));
            }
            Target::Bool(_) | Target::Runtime(_) if self.is_bool(&of) => {
                let end = |b: End| -> Result<Option<(bool, bool)>> {
                    b.map(|(v, incl)| Ok((truth(&text(&v))?, incl))).transpose()
                };
                let (lo, hi) = (end(lo)?, end(hi)?);
                let shown =
                    |e: Option<(bool, bool)>| e.map(|(v, incl)| (json!(if v { "T" } else { "F" }), incl));
                let said = if self.tell { why::between(f, &shown(lo), &shown(hi)) } else { String::new() };
                let fits = move |v: bool| {
                    lo.is_none_or(|(b, incl)| v & !b || (incl && v == b))
                        && hi.is_none_or(|(b, incl)| !v & b || (incl && v == b))
                };
                return Ok(match &of {
                    Target::Bool(p) => {
                        let l = [false, true].into_iter().filter(|v| fits(*v)).map(|v| self.boolean(p, v));
                        // How rare a value is does not count in a range.
                        self.said(Box::new(ConstScoreQuery::new(any(l.collect()), 1.0)), || said)
                    }
                    Target::Runtime(b) => self.computed(b.clone(), move |_, x| fits(x == 1)),
                    _ => none(),
                });
            }
            Target::Ip(p) => {
                let ip = |b: End| -> Result<Option<(u128, bool)>> {
                    let read = |(v, incl)| Ok((ip_num(fields::ip(&v).or_else(failed)?), incl));
                    b.map(read).transpose()
                };
                let text = if self.tell { why::between(f, &lo, &hi) } else { String::new() };
                let (lo, hi) = (ip(lo)?, ip(hi)?);
                let q = self.multi(fs.keyword, p, "", move |s| {
                    s.parse().is_ok_and(|x| {
                        let x = ip_num(x);
                        lo.is_none_or(|(b, incl)| x > b || (incl && x == b))
                            && hi.is_none_or(|(b, incl)| x < b || (incl && x == b))
                    })
                });
                return Ok(self.said(q, || text));
            }
            Target::Runtime(b) => {
                let b = b.clone();
                let whole = |e: fields::Edge| match e {
                    Some((OwnedValue::I64(i), incl)) => Some((i, incl)),
                    _ => None,
                };
                let real = |e: fields::Edge| match e {
                    Some((OwnedValue::F64(f), incl)) => Some((f, incl)),
                    _ => None,
                };
                match b.ty {
                    Type::Text => {
                        let fits = within(lo, hi, false);
                        return Ok(self.computed(b, move |c, x| fits(&c.text(x))));
                    }
                    Type::Date | Type::Long => {
                        let (lo, hi) = if b.ty == Type::Date {
                            (time(lo, false)?, time(hi, true)?)
                        } else {
                            let Some((lo, hi)) = numbers(fields::Num::Long, lo, hi)? else {
                                return Ok(none());
                            };
                            (whole(lo), whole(hi))
                        };
                        return Ok(self.computed(b, move |_, x| {
                            let v = x as i64;
                            lo.is_none_or(|(b, incl)| v > b || (incl && v == b))
                                && hi.is_none_or(|(b, incl)| v < b || (incl && v == b))
                        }));
                    }
                    Type::Double => {
                        let Some((lo, hi)) = numbers(fields::Num::Double, lo, hi)? else { return Ok(none()) };
                        let (lo, hi) = (real(lo), real(hi));
                        return Ok(self.computed(b, move |_, x| {
                            let v = f64::from_bits(x);
                            lo.is_none_or(|(b, incl)| v > b || (incl && v == b))
                                && hi.is_none_or(|(b, incl)| v < b || (incl && v == b))
                        }));
                    }
                    _ => {
                        return perr(format!("[range] queries are not supported on the type of field [{f}]"))
                    }
                }
            }
            Target::Range(p, s) => return self.ranges(&of, (p, *s), (lo, hi), "INTERSECTS", format, tz),
            Target::Completion(_) | Target::Weights(..) | Target::Shape(_) => {
                let ty = self.mapping.type_name(self.mapping.real(f));
                let m = format!(
                    "failed to create query: Field [{f}] of type [{ty}] does not support range queries"
                );
                return Err(EsError::bad("query_shard_exception", m).into());
            }
            Target::Bool(_) | Target::Geo(_) | Target::Vector(..) => {
                return perr(format!("[range] queries are not supported on the type of field [{f}]"))
            }
        };
        let q = self.between(lo.clone(), hi.clone(), fixed);
        Ok(self.said(q, || why::range(f, &lo, &hi)))
    }

    fn is_bool(&self, t: &Target) -> bool {
        match t {
            Target::Bool(_) => true,
            Target::Runtime(b) => b.ty == Type::Bool,
            _ => false,
        }
    }

    /// Fields that hold ranges. Of several in a document, one has to fit.
    fn ranges(
        &self,
        of: &Target,
        at: (&str, Span),
        (lo, hi): (End, End),
        how: &str,
        format: Option<&DateFormat>,
        tz: Zone,
    ) -> Result<Q> {
        let text = self.tell.then(|| why::between(at.0, &lo, &hi));
        Ok(self.said(self.in_ranges(of, at, (lo, hi), how, format, tz)?, || text.unwrap_or_default()))
    }

    fn in_ranges(
        &self,
        of: &Target,
        (p, span): (&str, Span),
        (lo, hi): (End, End),
        how: &str,
        format: Option<&DateFormat>,
        tz: Zone,
    ) -> Result<Q> {
        self.searchable(p, of)?;
        if span == Span::Ip {
            let end = |b: End, upper: bool| -> Result<u128> {
                let Some((v, incl)) = b else { return Ok(if upper { u128::MAX } else { 0 }) };
                let ip = ip_num(fields::ip(&v).or_else(failed)?);
                Ok(match (incl, upper) {
                    (true, _) => ip,
                    (_, true) => ip.saturating_sub(1),
                    (_, false) => ip.saturating_add(1),
                })
            };
            let (lo, hi) = (end(lo, false)?, end(hi, true)?);
            let fits = relation(how)?;
            let ends = ["gte", "lte"].map(|k| Target::Keyword(format!("{p}.{k}")));
            return Ok(self.scan("ranges", move |r| {
                let (from, to) = (Col::open(r, &ends[0])?, Col::open(r, &ends[1])?);
                let ip = |c: &Col, v| c.string(v).parse().map_or(0, ip_num);
                Ok(pairs(from, to, ip, move |a, b| fits(a, b, lo, hi)))
            }));
        }
        let num = self.rules(of).num;
        // A step to the next value where the bound itself does not belong to the range.
        let end = |b: End, upper: bool| -> Result<f64> {
            let step = if upper { -1 } else { 1 };
            Ok(match (b, span) {
                // The same as where an open range of a document ends.
                (None, Span::Double) => f64::MAX * -f64::from(step),
                (None, _) => (if upper { i64::MAX } else { i64::MIN }) as f64,
                (Some((v, incl)), Span::Date) => {
                    // Numbers are read like texts here, so that 2024 is a year.
                    let ms = self.date(of, &json!(text(&v)), upper == incl, format, tz)?;
                    (if incl { ms } else { ms + i64::from(step) }) as f64
                }
                (Some((v, incl)), _) => {
                    let x = match num {
                        Some(n) => n.part(&text(&v)).or_else(failed)?,
                        None => match text(&v).parse::<f64>() {
                            Ok(x) => x,
                            Err(_) => return failed(format!("For input string: \"{}\"", text(&v))),
                        },
                    };
                    match (incl, span, upper) {
                        (true, ..) => x,
                        (_, Span::Double, _) if num == Some(fields::Num::Float) => {
                            let x = x as f32;
                            f64::from(if upper { x.next_down() } else { x.next_up() })
                        }
                        (_, Span::Double, true) => x.next_down(),
                        (_, Span::Double, false) => x.next_up(),
                        _ => x + f64::from(step),
                    }
                }
            })
        };
        let (lo, hi) = (end(lo, false)?, end(hi, true)?);
        let fits = relation(how)?;
        let ends = ["gte", "lte"].map(|k| Target::Double(format!("{p}.{k}")));
        Ok(self.scan("ranges", move |r| {
            let (from, to) = (Col::open(r, &ends[0])?, Col::open(r, &ends[1])?);
            Ok(pairs(from, to, |c: &Col, v| c.as_f64(v), move |a, b| fits(a, b, lo, hi)))
        }))
    }

    fn exists(&self, f: &str) -> Result<Q> {
        let q = self.exists_in(f)?;
        Ok(match self.resolve(f) {
            Target::Unmapped | Target::Index(_) => q,
            _ if f == "_id" => q,
            _ => self.said(q, || format!("ConstantScore(FieldExistsQuery [field={f}])")),
        })
    }

    fn exists_in(&self, f: &str) -> Result<Q> {
        match f {
            "_id" | VERSION => return Ok(all()),
            "_field_names" => return ask::refused("Cannot run exists query on _field_names"),
            _ => {}
        }
        // The parts of a field are there if the field is, unless nothing is known about them but their words.
        let f = self.mapping.measured(f).unwrap_or(f);
        Ok(match self.resolve(f) {
            Target::Weights(_, Weights::Many) => {
                return failed("[rank_features] fields do not support [exists] queries".into())
            }
            Target::Text(p)
            | Target::Completion(p)
            | Target::Words(p, _)
            | Target::Weights(p, _)
            | Target::Queries(p) => Box::new(Constant(Box::new(TermQuery::new(
                Term::from_field_text(self.fields.names, &p),
                IndexRecordOption::Basic,
            )))),
            Target::Keyword(p) | Target::Version(p) | Target::Bool(p) | Target::Ip(p) => {
                Box::new(ExistsQuery::new(format!("k.{p}"), false))
            }
            Target::Long(p)
            | Target::Double(p)
            | Target::Date(p)
            | Target::Nanos(p)
            | Target::Geo(p)
            | Target::Shape(p)
            | Target::Vector(p, _) => Box::new(ExistsQuery::new(format!("n.{p}"), false)),
            Target::Range(p, s) => {
                let at = if s == Span::Ip { "k" } else { "n" };
                Box::new(ExistsQuery::new(format!("{at}.{p}.gte"), false))
            }
            Target::Runtime(b) => self.computed(b, |_, _| true),
            Target::Index(_) => all(),
            Target::Unmapped => {
                // An object exists when one of its fields does.
                let pre = format!("{f}.");
                let subs = self.mapping.fields.keys().filter(|k| k.starts_with(&pre));
                any(subs.map(|k| self.exists(k)).collect::<Result<_>>()?)
            }
        })
    }

    /// Splits text the way it was indexed. Each whitespace-separated word is one unit, and a word
    /// that makes several tokens (`192.168.1.1`) has to match them in sequence.
    fn words(&self, path: &str, s: &str) -> Vec<Vec<Term>> {
        let mut a = analyzer();
        let mut out = Vec::new();
        for w in s.split_whitespace() {
            let mut st = a.token_stream(w);
            let mut v = Vec::new();
            while st.advance() {
                v.push(str_term(self.fields.text, path, &st.token().text));
            }
            if !v.is_empty() {
                out.push(v);
            }
        }
        out
    }

    fn do_match(&self, f: &str, v: &Value, m: Option<&Map<String, Value>>) -> Result<Q> {
        let of = self.resolve(f);
        let Target::Text(p) = &of else {
            if !self.rules(&of).split {
                return self.term(f, v);
            }
            let words = text(v);
            let words =
                words.split_whitespace().map(|w| self.term(f, &json!(w))).collect::<Result<Vec<_>>>()?;
            let every =
                m.and_then(|m| m.get("operator")).is_some_and(|o| text(o).eq_ignore_ascii_case("and"));
            return Ok(match words.len() {
                0 => none(),
                _ if every => {
                    Box::new(BooleanQuery::new(words.into_iter().map(|q| (Occur::Must, q)).collect()))
                }
                _ => any(words),
            });
        };
        self.searchable(f, &of)?;
        let opt = |k: &str| m.and_then(|m| m.get(k)).filter(|v| !v.is_null());
        let fuzz = opt("fuzziness");
        let units: Vec<Q> = self
            .words(p, &text(v))
            .into_iter()
            .map(|mut w| -> Q {
                if w.len() > 1 {
                    return Box::new(PhraseQuery::new(w));
                }
                let t = w.pop().unwrap();
                let word = term_word(&t).map(str::to_string);
                match distance(fuzz, word.as_deref().unwrap_or("")) {
                    d if fuzz.is_some() && d > 0 => Box::new(FuzzyTermQuery::new(t, d, true)),
                    _ => Box::new(TermQuery::new(t, IndexRecordOption::WithFreqs)),
                }
            })
            .collect();
        if units.is_empty() {
            return Ok(if opt("zero_terms_query").and_then(Value::as_str) == Some("all") {
                all()
            } else {
                none()
            });
        }
        if opt("operator").is_some_and(|o| text(o).eq_ignore_ascii_case("and")) {
            return Ok(every(units));
        }
        match opt("minimum_should_match") {
            Some(v) => {
                let n = min_should(v, units.len())?.clamp(1, units.len());
                let c = units.into_iter().map(|q| (Occur::Should, q)).collect();
                Ok(Box::new(BooleanQuery::with_minimum_required_clauses(c, n)))
            }
            None => Ok(any(units)),
        }
    }

    fn phrase(&self, f: &str, v: &Value, slop: u32) -> Result<Q> {
        let of = self.resolve(f);
        let Target::Text(p) = &of else {
            return self.term(f, v);
        };
        self.searchable(f, &of)?;
        let mut w = self.words(p, &text(v)).concat();
        Ok(match w.len() {
            0 => none(),
            1 => Box::new(TermQuery::new(w.pop().unwrap(), IndexRecordOption::WithFreqs)),
            _ => {
                let mut q = PhraseQuery::new(w);
                q.set_slop(slop);
                Box::new(q)
            }
        })
    }

    fn phrase_prefix(&self, f: &str, v: &Value) -> Result<Q> {
        let (of, s) = (self.resolve(f), &*text(v));
        let Target::Text(p) = &of else {
            return self.matching(f, s, regex::Regex::new(&format!("^{}", regex::escape(s)))?);
        };
        self.searchable(f, &of)?;
        let w = self.words(p, s).concat();
        Ok(match &w[..] {
            [] => none(),
            [t] => self.multi(self.fields.text, p, term_word(t).unwrap_or_default(), |_| true),
            _ => Box::new(PhrasePrefixQuery::new(w)),
        })
    }

    fn wildcard(&self, f: &str, p: &str, ci: bool) -> Result<Q> {
        if let Some(q) = self.same_everywhere(f, p, ci) {
            return Ok(q);
        }
        let lower = self.rules(&self.resolve(f)).lowercase;
        let (re, prefix) = if lower { wildcard(&p.to_lowercase(), ci) } else { wildcard(p, ci) }?;
        self.matching(f, &prefix, re)
    }

    fn regexp(&self, f: &str, p: &str, ci: bool) -> Result<Q> {
        let p = if self.rules(&self.resolve(f)).lowercase { &p.to_lowercase() } else { p };
        let re =
            regex::RegexBuilder::new(&format!("^(?:{p})$")).case_insensitive(ci).size_limit(1 << 20).build();
        match re {
            Ok(re) => self.matching(f, "", re),
            Err(e) => perr(format!("invalid regular expression [{p}]: {e}")),
        }
    }

    fn fuzzy(&self, f: &str, v: &str, d: u8) -> Result<Q> {
        let of = self.resolve(f);
        self.searchable(f, &of)?;
        let t = match &of {
            Target::Text(p) => str_term(self.fields.text, p, v),
            Target::Keyword(p) if self.rules(&of).lowercase => {
                str_term(self.fields.keyword, p, &v.to_lowercase())
            }
            Target::Keyword(p) | Target::Version(p) => str_term(self.fields.keyword, p, v),
            Target::Unmapped => return Ok(none()),
            Target::Index(name) if f != "_index" => {
                return Ok(if edits(name, v) <= d.into() { all() } else { none() })
            }
            _ => {
                let ty = self.mapping.type_name(f);
                return perr(format!("Can only use fuzzy queries on keyword and text fields - not on [{f}] which is of type [{ty}]"));
            }
        };
        Ok(Box::new(FuzzyTermQuery::new(t, d, true)))
    }

    /// Documents with a term that starts with `prefix` and matches `re`.
    fn matching(&self, f: &str, prefix: &str, re: regex::Regex) -> Result<Q> {
        let of = self.resolve(f);
        self.searchable(f, &of)?;
        let (field, path) = match of {
            Target::Text(p) => (self.fields.text, p),
            Target::Keyword(p) | Target::Version(p) | Target::Ip(p) => (self.fields.keyword, p),
            Target::Unmapped => return Ok(none()),
            Target::Index(name) => return Ok(if re.is_match(&name) { all() } else { none() }),
            Target::Runtime(b) if b.ty == Type::Text => {
                return Ok(self.computed(b, move |c, x| re.is_match(&c.text(x))))
            }
            t => return perr(format!("Can only use wildcard, prefix and regexp queries on keyword and text fields, not on [{f}] which is {t:?}")),
        };
        Ok(self.multi(field, &path, prefix, move |s| re.is_match(s)))
    }

    fn multi(
        &self,
        field: Field,
        path: &str,
        prefix: &str,
        accept: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> Q {
        let mut t = json_term(field, path);
        t.append_type_and_str("");
        let base = t.serialized_value_bytes().to_vec();
        let shown = format!("{path}:{prefix}*");
        Box::new(MultiTerm { field, base, prefix: prefix.to_string(), accept: Arc::new(accept), shown })
    }

    fn ast(&self, a: &Ast, fields: Option<&[String]>) -> Result<Q> {
        let list = |v: &[Ast]| v.iter().map(|a| self.ast(a, fields)).collect::<Result<Vec<_>>>();
        Ok(match a {
            Ast::All => all(),
            Ast::And(v) => every(list(v)?),
            Ast::Or(v) => any(list(v)?),
            Ast::Not(a) => not(self.ast(a, fields)?),
            Ast::Mixed(must, should, no) => {
                let mut c: Vec<(Occur, Q)> = list(must)?.into_iter().map(|q| (Occur::Must, q)).collect();
                if must.is_empty() {
                    c.push((Occur::Must, if should.is_empty() { all() } else { any(list(should)?) }));
                } else {
                    c.extend(list(should)?.into_iter().map(|q| (Occur::Should, q)));
                }
                c.extend(list(no)?.into_iter().map(|q| (Occur::MustNot, q)));
                boolean(c)
            }
            Ast::Leaf(Some(f), leaf) if f.contains('*') => {
                let l = self.expand(f);
                any(l.iter().map(|f| self.or_none(self.leaf(f, leaf))).collect::<Result<_>>()?)
            }
            Ast::Leaf(Some(f), leaf) => self.or_none(self.leaf(f, leaf))?,
            Ast::Leaf(None, leaf) => {
                let fields: Vec<String> = match fields {
                    Some(f) => f.iter().flat_map(|f| self.expand(f)).collect(),
                    None => self.default_fields(),
                };
                any(fields.iter().map(|f| self.or_none(self.leaf(f, leaf))).collect::<Result<_>>()?)
            }
        })
    }

    fn leaf(&self, f: &str, l: &Leaf) -> Result<Q> {
        match l {
            Leaf::Term(s) => self.do_match(f, &json!(s), None),
            Leaf::Phrase(s, slop) => self.phrase(f, &json!(s), *slop),
            // Words are stored in lowercase. The query of that name does not care, but this does.
            Leaf::Wildcard(p) if matches!(self.resolve(f), Target::Text(_)) => {
                self.wildcard(f, &p.to_lowercase(), false)
            }
            Leaf::Wildcard(p) => self.wildcard(f, p, false),
            Leaf::Regex(p) => self.regexp(f, p, false),
            Leaf::Fuzzy(s, d) if matches!(self.resolve(f), Target::Text(_)) => {
                self.fuzzy(f, &s.to_lowercase(), *d)
            }
            Leaf::Fuzzy(s, d) => self.fuzzy(f, s, *d),
            Leaf::Range(lo, hi) => {
                let words = matches!(self.resolve(f), Target::Text(_));
                let end = |b: &Option<(String, bool)>| {
                    b.as_ref()
                        .map(|(s, incl)| (json!(if words { s.to_lowercase() } else { s.clone() }), *incl))
                };
                self.range(f, end(lo), end(hi), None, self.zone)
            }
            Leaf::Exists => self.exists(f),
        }
    }
}

/// Options of a `knn` search.
pub const KNN: [&str; 7] =
    ["field", "query_vector", "k", "num_candidates", "filter", "similarity", "inner_hits"];

/// Scores in order.
#[derive(Clone, Copy, PartialEq)]
struct Ranked(Score);

impl Eq for Ranked {}

impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&o.0)
    }
}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

/// How many characters have to be added, taken away, replaced or swapped to get from one to the other.
fn edits(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    // The last three rows are enough.
    let (mut old, mut last) = (vec![0; b.len() + 1], (0..=b.len()).collect::<Vec<_>>());
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let same = usize::from(a[i - 1] != b[j - 1]);
            row[j] = (last[j] + 1).min(row[j - 1] + 1).min(last[j - 1] + same);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(old[j - 2] + 1);
            }
        }
        (old, last) = (last, row);
    }
    last[b.len()]
}

/// `AUTO` depends on the length of the word, like in Elasticsearch.
fn distance(v: Option<&Value>, word: &str) -> u8 {
    match v.unwrap_or(&json!("AUTO")) {
        Value::Number(n) => n.as_u64().unwrap_or(0).min(2) as u8,
        Value::String(s) if s.parse::<u8>().is_ok() => s.parse::<u8>().unwrap().min(2),
        _ => match word.chars().count() {
            0..=2 => 0,
            3..=5 => 1,
            _ => 2,
        },
    }
}

/// Fails for numbers where Elasticsearch wants the text of a version.
fn only_texts(t: &Target, v: &Value) -> Result<()> {
    if !matches!(t, Target::Version(_)) || v.is_string() {
        return Ok(());
    }
    let class = match v {
        Value::Bool(_) => "Boolean",
        v if v.is_f64() => "Double",
        v if v.as_i64().is_some_and(|i| i32::try_from(i).is_ok()) => "Integer",
        _ => "Long",
    };
    let m =
        format!("failed to create query: Illegal value type: class java.lang.{class}, value: {}", text(v));
    Err(EsError::bad("query_shard_exception", m).into())
}

pub fn ip_num(ip: std::net::IpAddr) -> u128 {
    match ip {
        std::net::IpAddr::V4(a) => a.to_ipv6_mapped().to_bits(),
        std::net::IpAddr::V6(a) => a.to_bits(),
    }
}

pub fn ip_text(n: u128) -> String {
    let ip = std::net::Ipv6Addr::from_bits(n);
    ip.to_ipv4_mapped().map_or_else(|| ip.to_string(), |a| a.to_string())
}

pub fn in_net(ip: std::net::IpAddr, net: std::net::IpAddr, bits: u8) -> bool {
    if ip.is_ipv4() != net.is_ipv4() {
        return false;
    }
    let bits = u32::from(bits) + if net.is_ipv4() { 96 } else { 0 };
    let shift = 128u32.saturating_sub(bits);
    shift >= 128 || ip_num(ip) >> shift == ip_num(net) >> shift
}

type Accept = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// A query of which it is known what words it finds, to highlight them.
struct Told {
    query: Q,
    /// Dictionary key of the empty string at the path of the field.
    base: Vec<u8>,
    accept: Accept,
}

impl Clone for Told {
    fn clone(&self) -> Self {
        Told { query: self.query.box_clone(), base: self.base.clone(), accept: self.accept.clone() }
    }
}

impl std::fmt::Debug for Told {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.query.fmt(f)
    }
}

impl Query for Told {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        self.query.weight(scoring)
    }
}

/// Matches documents having any term of a JSON path that a predicate accepts.
#[derive(Clone)]
struct MultiTerm {
    field: Field,
    /// Dictionary key of the empty string at that path.
    base: Vec<u8>,
    prefix: String,
    accept: Accept,
    /// How it is written in an explanation.
    shown: String,
}

impl std::fmt::Debug for MultiTerm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.shown)
    }
}

impl Query for MultiTerm {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for MultiTerm {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut bits = BitSet::with_max_value(reader.max_doc());
        let inv = reader.inverted_index(self.field)?;
        let start = [&self.base[..], self.prefix.as_bytes()].concat();
        let mut s = inv.terms().range().ge(&start).into_stream()?;
        while s.advance() {
            if !s.key().starts_with(&start) {
                break;
            }
            let Ok(word) = std::str::from_utf8(&s.key()[self.base.len()..]) else {
                continue;
            };
            if !(self.accept)(word) {
                continue;
            }
            let mut p: BlockSegmentPostings =
                inv.read_block_postings_from_terminfo(s.value(), IndexRecordOption::Basic)?;
            while !p.docs().is_empty() {
                for &d in p.docs() {
                    bits.insert(d);
                }
                p.advance();
            }
        }
        Ok(Box::new(ConstScorer::new(BitSetDocSet::from(bits), boost)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("MultiTerm", 1.0))
    }
}
