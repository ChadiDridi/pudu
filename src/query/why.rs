//! Says why a document counts as much as it does: `explain`. The order of the parts and what is said about each of
//! them follow the `explain` methods of the queries in Apache Lucene (Apache License 2.0).

use std::fmt::{self, Write};
use std::ops::Bound;
use std::sync::Arc;

use serde_json::{json, Value};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, DisjunctionMaxQuery, EmptyQuery, EnableScoring,
    ExistsQuery, FuzzyTermQuery, Occur, PhrasePrefixQuery, PhraseQuery, Query, RangeQuery, TermQuery,
    TermSetQuery, Weight,
};
use tantivy::{DocId, DocSet, Score, Searcher, SeekDangerResult, SegmentReader, Term};

use super::percolate::Percolate;
use super::{term_word, Edges, End, Found, MultiTerm, Told};
use crate::analysis::Similarity;
use crate::fields;
use crate::halt;
use crate::lazy;
use crate::mapping::CHILD;
use crate::profile;
use crate::scan::{Join, Level, Nested, Numbers, Picks, Rescore, Scan};
use crate::score::covering::Covering;
use crate::score::feature::{Feature, Function, Weighted};
use crate::score::{
    frequency, gathered, length, rarity, rounded, AnyOf, Bool, Boosted, Combined, Constant, DisMax, Every,
    Intervals, Joined, Nothing, Phrase, Place, Spans, Totals, Q,
};
use crate::storage;

/// More of a text about a query is not shown.
const LONGEST: usize = 4000;

/// What is said if the score of the query does not matter.
const ALONE: &str = "function score, instead of that of the query:";

/// The query that asks about one document.
pub const ABOUT: &str = "pudu_about";

/// What a document counts, and why.
pub struct Why {
    pub matched: bool,
    value: Much,
    text: String,
    parts: Vec<Why>,
}

#[derive(Clone, Copy)]
enum Much {
    Real(Score),
    Whole(u64),
}

impl Why {
    pub fn yes(value: Score, text: impl Into<String>, parts: Vec<Why>) -> Why {
        Why { matched: true, value: Much::Real(value), text: text.into(), parts }
    }

    pub fn no(text: impl Into<String>, parts: Vec<Why>) -> Why {
        Why { matched: false, value: Much::Real(0.0), text: text.into(), parts }
    }

    fn whole(n: u64, text: &str) -> Why {
        Why { matched: true, value: Much::Whole(n), text: text.into(), parts: vec![] }
    }

    pub fn real(value: Score, text: &str) -> Why {
        Why::yes(value, text, vec![])
    }

    /// The same with what it counts that a vector is close, given what both count together.
    pub fn with_vectors(self, all: Score) -> Why {
        let close = |x| Why::real(x, "within top k documents");
        if !self.matched {
            return close(all);
        }
        // What the difference was before both were added, as far as that can be told.
        let rest = all - self.value();
        let short = format!("{rest:.6}").parse().unwrap_or(rest);
        match if self.value() + short == all { short } else { rest } {
            rest if rest <= all.abs() * Score::EPSILON => self,
            rest => Why::yes(all, "sum of:", vec![self, close(rest)]),
        }
    }

    pub fn value(&self) -> Score {
        match self.value {
            Much::Real(x) => x,
            Much::Whole(n) => n as Score,
        }
    }

    pub fn json(&self) -> Value {
        let value = match self.value {
            Much::Real(x) => fields::score_of(x),
            Much::Whole(n) => json!(n),
        };
        let parts: Vec<Value> = self.parts.iter().map(Why::json).collect();
        json!({"value": value, "description": self.text, "details": parts})
    }
}

/// How a query is written, which can be long.
struct Short(String);

impl Write for Short {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let free = LONGEST.saturating_sub(self.0.len());
        if s.len() <= free {
            self.0.push_str(s);
            return Ok(());
        }
        let end = (0..=free).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
        self.0.push_str(&s[..end]);
        self.0.push('…');
        Err(fmt::Error)
    }
}

pub fn shown(q: &dyn Query) -> String {
    let mut s = Short(String::new());
    // The only error is that there is more.
    let _ = write!(s, "{q:?}");
    s.0
}

/// What Lucene calls such a query, and how it writes it.
pub fn named(q: &dyn Query) -> (String, String) {
    let mut s = Short(String::new());
    let _ = put(q, &mut s);
    (kind(q), s.0)
}

/// Writes a query, also those of Tantivy and those that only leave something out, which `explain` says nothing about.
fn put(q: &dyn Query, s: &mut Short) -> fmt::Result {
    if let Some(a) = q.downcast_ref::<About>() {
        put(&*a.only, s)
    } else if let Some(b) = q.downcast_ref::<Bool>() {
        let least = if b.least == 0 { None } else { Some(b.least) };
        put_all(
            [("+", refs(&b.must)), ("-", refs(&b.not)), ("", refs(&b.should)), ("#", refs(&b.filter))],
            least,
            s,
        )
    } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
        let of = |o: Occur| b.clauses().iter().filter(move |c| c.0 == o).map(|c| &*c.1).collect();
        let least = Some(b.get_minimum_number_should_match()).filter(|n| *n > 1);
        put_all(
            [("+", of(Occur::Must)), ("-", of(Occur::MustNot)), ("", of(Occur::Should)), ("#", vec![])],
            least,
            s,
        )
    } else if let Some(b) = q.downcast_ref::<Boosted>() {
        s.write_str("(")?;
        put(&*b.0, s)?;
        write!(s, ")^{:?}", b.1)
    } else if let Some(c) = q.downcast_ref::<Constant>() {
        s.write_str("ConstantScore(")?;
        put(&*c.0, s)?;
        s.write_str(")")
    } else if let Some(n) = q.downcast_ref::<Nested>() {
        s.write_str("ToParentBlockJoinQuery (")?;
        put(&*n.query, s)?;
        s.write_str(")")
    } else if let Some((r, t)) = q.downcast_ref::<Rescore>().and_then(|r| Some((r, r.told.as_ref()?))) {
        s.write_str(&t.around.0)?;
        put(&*r.inner, s)?;
        s.write_str(&t.around.1)
    } else if let Some(t) = q.downcast_ref::<TermQuery>() {
        put_term(t.term(), s)
    } else if q.is::<AllQuery>() {
        put(&Every, s)
    } else {
        write!(s, "{q:?}")
    }
}

fn refs(l: &[Q]) -> Vec<&dyn Query> {
    l.iter().map(|q| &**q).collect()
}

fn put_all(parts: [(&str, Vec<&dyn Query>); 4], least: Option<usize>, s: &mut Short) -> fmt::Result {
    s.write_str(if least.is_some() { "(" } else { "" })?;
    let all = parts.into_iter().flat_map(|(sign, l)| l.into_iter().map(move |q| (sign, q)));
    for (n, (sign, q)) in all.enumerate() {
        let inner = q.is::<Bool>() || q.is::<BooleanQuery>();
        write!(s, "{}{sign}{}", if n > 0 { " " } else { "" }, if inner { "(" } else { "" })?;
        put(q, s)?;
        s.write_str(if inner { ")" } else { "" })?;
    }
    least.map_or(Ok(()), |n| write!(s, ")~{n}"))
}

/// A word that Tantivy looks for itself, which may be about fields and not in one of them.
fn put_term(t: &Term, s: &mut Short) -> fmt::Result {
    let f = storage::fields();
    let word = || t.value().as_str().unwrap_or("?").to_string();
    match t.field() {
        x if x == f.id => write!(s, "_id:{}", word()),
        x if x == f.names => match word().strip_prefix(CHILD) {
            Some("") => s.write_str("_nested_path:*"),
            Some(path) => write!(s, "_nested_path:{path}"),
            None => write!(s, "FieldExistsQuery [field={}]", word()),
        },
        _ => {
            let b = t.serialized_value_bytes();
            let path = b.split(|b| *b == 0).next().map(String::from_utf8_lossy).unwrap_or_default();
            let word = number(t).map(|n| n.to_string()).or_else(|| term_word(t).map(str::to_string));
            write!(s, "{}:{}", path.replace('\u{1}', "."), word.unwrap_or_default())
        }
    }
}

/// Queries that Lucene does not have are called what others say about them.
fn kind(q: &dyn Query) -> String {
    let name = if let Some(s) = q.downcast_ref::<Said>() {
        return match s.query.is::<Scan>() || s.query.is::<Rescore>() {
            true => called(&s.text).unwrap_or_else(|| kind(&*s.query)),
            false => kind(&*s.query),
        };
    } else if let Some(a) = q.downcast_ref::<About>() {
        return kind(&*a.only);
    } else if let Some(r) = q.downcast_ref::<Rescore>() {
        let own = r.told.as_ref().and_then(|t| called(&t.around.0));
        return own.unwrap_or_else(|| match r.picks {
            Picks::ByDoc => kind(&*r.inner),
            _ => "FunctionScoreQuery".into(),
        });
    } else if let Some(s) = q.downcast_ref::<Scan>() {
        return camel(s.name);
    } else if let Some(s) = q.downcast_ref::<Spans>() {
        return called(&shown(s)).unwrap_or_else(|| "SpanTermQuery".into());
    } else if let Some(a) = q.downcast_ref::<AnyOf>() {
        if a.words.len() == 1 {
            "TermQuery"
        } else {
            "SynonymQuery"
        }
    } else if q.is::<Bool>() || q.is::<BooleanQuery>() {
        "BooleanQuery"
    } else if q.is::<TermQuery>() {
        "TermQuery"
    } else if q.is::<Every>() || q.is::<AllQuery>() {
        "MatchAllDocsQuery"
    } else if q.is::<Nothing>() || q.is::<Never>() || q.is::<EmptyQuery>() {
        "MatchNoDocsQuery"
    } else if q.is::<Boosted>() || q.is::<BoostQuery>() {
        "BoostQuery"
    } else if q.is::<Constant>() || q.is::<ConstScoreQuery>() {
        "ConstantScoreQuery"
    } else if q.is::<DisMax>() || q.is::<DisjunctionMaxQuery>() {
        "DisjunctionMaxQuery"
    } else if q.is::<Phrase>() || q.is::<PhraseQuery>() {
        "PhraseQuery"
    } else if q.is::<PhrasePrefixQuery>() {
        "MultiPhrasePrefixQuery"
    } else if q.is::<RangeQuery>() || q.is::<Edges>() {
        "PointRangeQuery"
    } else if q.is::<MultiTerm>() || q.is::<Told>() || q.is::<TermSetQuery>() {
        "MultiTermQueryConstantScoreBlendedWrapper"
    } else if q.is::<FuzzyTermQuery>() {
        "FuzzyQuery"
    } else if q.is::<ExistsQuery>() {
        "FieldExistsQuery"
    } else if q.is::<Combined>() {
        "CombinedFieldQuery"
    } else if q.is::<Intervals>() {
        "IntervalQuery"
    } else if q.is::<Nested>() {
        "ESToParentBlockJoinQuery"
    } else if q.is::<Joined>() {
        "LateParsingQuery"
    } else if q.is::<Covering>() {
        "CoveringQuery"
    } else if q.is::<Percolate>() {
        "PercolateQuery"
    } else if q.is::<Feature>() {
        "FeatureQuery"
    } else if q.is::<Weighted>() {
        "SparseVectorQuery"
    } else if q.is::<Found>() {
        "KnnScoreDocQuery"
    } else {
        "Query"
    };
    name.into()
}

/// The name in front of what a query is made of, such as `script(...)`.
fn called(text: &str) -> Option<String> {
    let name = text.split(['(', '{', '[']).next()?.trim();
    let whole = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == ' ';
    (!name.is_empty() && name.len() < text.len() && name.chars().all(whole)).then(|| camel(name))
}

/// `geo_distance` is `GeoDistanceQuery`.
fn camel(name: &str) -> String {
    let word = |w: &str| {
        let mut c = w.chars();
        c.next().map(|first| first.to_ascii_uppercase().to_string() + c.as_str()).unwrap_or_default()
    };
    let all: String = name.split(['_', ' ']).map(word).collect();
    if all.ends_with("Query") {
        all
    } else {
        all + "Query"
    }
}

pub fn cut(text: String) -> String {
    if text.len() <= LONGEST {
        return text;
    }
    let mut s = Short(String::new());
    let _ = s.write_str(&text);
    s.0
}

/// A query for which Lucene has no short way to write it.
pub fn written(name: &str, b: &Value) -> String {
    cut(format!("{name}({b})"))
}

/// The values from one to another, where numbers without an end go on to the last one there is.
pub fn range(field: &str, lo: &Bound<Term>, hi: &Bound<Term>) -> String {
    let real = [lo, hi].iter().any(|b| match b {
        Bound::Included(t) | Bound::Excluded(t) => number(t).is_some_and(|n| n.is_f64()),
        Bound::Unbounded => false,
    });
    let whole = [lo, hi].iter().any(|b| match b {
        Bound::Included(t) | Bound::Excluded(t) => number(t).is_some_and(|n| n.is_i64()),
        Bound::Unbounded => false,
    });
    let end = |b: &Bound<Term>, step: i64| match b {
        Bound::Included(t) | Bound::Excluded(t) => {
            let open = matches!(b, Bound::Excluded(_));
            match number(t) {
                // The next one belongs to it.
                Some(n) if open && n.is_i64() => {
                    (n.as_i64().unwrap_or(0).saturating_add(step).to_string(), false)
                }
                Some(n) if n.is_f64() => (format!("{:?}", n.as_f64().unwrap_or(0.0)), open),
                Some(n) => (n.to_string(), open),
                None => (super::term_word(t).unwrap_or("?").to_string(), open),
            }
        }
        Bound::Unbounded if real => ((if step > 0 { "-Infinity" } else { "Infinity" }).to_string(), false),
        Bound::Unbounded if whole => ((if step > 0 { i64::MIN } else { i64::MAX }).to_string(), false),
        Bound::Unbounded => ("*".to_string(), false),
    };
    let ((lo, open), (hi, close)) = (end(lo, 1), end(hi, -1));
    cut(format!("{field}:{}{lo} TO {hi}{}", if open { '{' } else { '[' }, if close { '}' } else { ']' }))
}

fn number(t: &Term) -> Option<Value> {
    let b = t.serialized_value_bytes();
    let end = b.iter().position(|b| *b == 0)?;
    let v = || Some(u64::from_be_bytes(b.get(end + 2..)?.try_into().ok()?));
    match b.get(end + 1)? {
        b'i' => Some(json!(tantivy::u64_to_i64(v()?))),
        b'f' => Some(json!(tantivy::u64_to_f64(v()?))),
        _ => None,
    }
}

/// The same for bounds as they were given.
pub fn between(field: &str, lo: &End, hi: &End) -> String {
    let end = |e: &End| e.as_ref().map_or(("*".to_string(), true), |(v, incl)| (super::text(v), *incl));
    let ((lo, from), (hi, to)) = (end(lo), end(hi));
    cut(format!("{field}:{}{lo} TO {hi}{}", if from { '[' } else { '{' }, if to { ']' } else { '}' }))
}

/// What several functions make of a score, given their weights, how they are put together, how that goes together with
/// the score, and the most it can be.
pub fn functions(l: Vec<(Why, f64)>, how: (&str, &str), max: Score) -> (String, Vec<Why>) {
    let weights: f64 = l.iter().map(|x| x.1).sum();
    let mut parts: Vec<Why> = l.into_iter().map(|x| x.0).collect();
    let values = || parts.iter().map(|w| f64::from(w.value()));
    let value = match how.0 {
        _ if parts.is_empty() => 1.0,
        "sum" => values().sum::<f64>(),
        "avg" => values().sum::<f64>() / if weights > 0.0 { weights } else { 1.0 },
        "max" => values().fold(f64::MIN, f64::max),
        "min" => values().fold(f64::MAX, f64::min),
        "first" => values().next().unwrap_or(1.0),
        _ => values().product(),
    } as Score;
    let one = match parts.len() {
        0 => Why::real(1.0, "No function matched"),
        1 if parts[0].text != "function score, product of:" => parts.remove(0),
        _ => Why::yes(value, format!("function score, score mode [{}]", how.0), parts),
    };
    let most = Why::yes(value.min(max), "min of:", vec![one, Why::real(max, "maxBoost")]);
    let text = match how.1 {
        "replace" => ALONE,
        "sum" => "function score, sum of:",
        "avg" => "function score, avg of:",
        "max" => "function score, max of:",
        "min" => "function score, min of:",
        _ => "function score, product of:",
    };
    (text.into(), vec![most])
}

/// A query that is written the way Lucene does it. It is only made where somebody will read that.
pub struct Said {
    pub query: Q,
    pub text: String,
}

impl Clone for Said {
    fn clone(&self) -> Self {
        Said { query: self.query.box_clone(), text: self.text.clone() }
    }
}

impl fmt::Debug for Said {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl Query for Said {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        profile::same(&*self.query, scoring)
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

/// A query about fewer documents than it would find, of which it says nothing.
pub struct About {
    /// What it finds.
    pub only: Q,
    pub query: Q,
    /// Whether that is one document, of which it is asked what the query does with it.
    pub one: bool,
}

/// Whether documents are found that the query may not match.
pub fn is_about_one(q: &dyn Query) -> bool {
    q.downcast_ref::<About>().is_some_and(|a| a.one || is_about_one(&*a.query))
}

impl Clone for About {
    fn clone(&self) -> Self {
        About { only: self.only.box_clone(), query: self.query.box_clone(), one: self.one }
    }
}

impl fmt::Debug for About {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.query.fmt(f)
    }
}

impl Query for About {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        profile::same(&*self.only, scoring)
    }
}

/// No document at all, and why.
#[derive(Clone)]
pub struct Never(pub String);

impl fmt::Debug for Never {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MatchNoDocsQuery(\"{}\")", self.0)
    }
}

impl Query for Never {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Nothing.weight(scoring)
    }
}

/// How often words are in a document, in a field with a certain length.
struct Counted<'a> {
    place: &'a Place,
    totals: Totals,
    /// In how many documents each of the words is.
    docs: Vec<u64>,
    freq: f32,
    /// What is said about that number.
    called: String,
    length: u32,
}

impl Counted<'_> {
    fn why(self, value: Score, boost: Score) -> Why {
        let (k1, b) = match self.place.similarity() {
            Similarity::Boolean => {
                let own = Why::real(boost, "boost, query boost");
                return Why::yes(value, "score(BooleanWeight), computed from:", vec![own]);
            }
            Similarity::Bm25 { k1, b, .. } => (k1, b),
        };
        let one = |n: &u64| {
            let parts = vec![
                Why::whole(*n, "n, number of documents containing term"),
                Why::whole(self.totals.docs, "N, total number of documents with field"),
            ];
            let text = "idf, computed as log(1 + (N - n + 0.5) / (n + 0.5)) from:";
            Why::yes(rarity(*n, self.totals.docs), text, parts)
        };
        let mut rare: Vec<Why> = self.docs.iter().map(one).collect();
        let rare = match rare.len() {
            1 => rare.remove(0),
            _ => {
                let sum = rare.iter().map(|w| f64::from(w.value())).sum::<f64>();
                Why::yes(sum as f32, "idf, sum of:", rare)
            }
        };
        let average = (self.totals.words as f64 / self.totals.docs as f64) as f32;
        let byte = rounded(self.length);
        let dl = length(byte) as f32;
        let about = if byte > 39 { "dl, length of field (approximate)" } else { "dl, length of field" };
        let share = 1.0 / (k1 * ((1.0 - b) + b * dl / average));
        let often = Why::yes(
            1.0 - 1.0 / (1.0 + self.freq * share),
            "tf, computed as freq / (freq + k1 * (1 - b + b * dl / avgdl)) from:",
            vec![
                Why::real(self.freq, &self.called),
                Why::real(k1, "k1, term saturation parameter"),
                Why::real(b, "b, length normalization parameter"),
                Why::real(dl, about),
                Why::real(average, "avgdl, average length of field"),
            ],
        );
        let boost = boost * self.place.more(k1);
        let mut parts = Vec::new();
        if boost != 1.0 {
            parts.push(Why::real(boost, "boost"));
        }
        parts.extend([rare, often]);
        Why::yes(value, format!("score(freq={:?}), computed as boost * idf * tf from:", self.freq), parts)
    }
}

/// The parts of a query that is made of others.
struct Clauses {
    must: Vec<Q>,
    not: Vec<Q>,
    should: Vec<Q>,
    filter: Vec<Q>,
    least: usize,
}

/// One document of a segment.
pub struct At<'a> {
    pub searcher: &'a Searcher,
    pub reader: &'a SegmentReader,
    pub doc: DocId,
    /// What documents are called in the texts.
    pub numbers: &'a Numbers,
}

/// How much something counts, unless it is as usual.
fn power(boost: Score) -> String {
    if boost == 1.0 {
        String::new()
    } else {
        format!("^{boost:?}")
    }
}

impl At<'_> {
    fn score(&self, q: &dyn Query, boost: Score) -> tantivy::Result<Option<Score>> {
        let w = q.weight(EnableScoring::enabled_from_searcher(self.searcher))?;
        let mut s = w.scorer(self.reader, boost)?;
        let there = s.seek_danger(self.doc) == SeekDangerResult::Found;
        Ok(there.then(|| s.score()))
    }

    /// Everything counts the same.
    fn flat(&self, q: &dyn Query, text: String, boost: Score) -> tantivy::Result<Why> {
        Ok(match self.score(q, boost)? {
            Some(s) => Why::yes(s, format!("{text}{}", power(s)), vec![]),
            None => Why::no(format!("{text} doesn't match id {}", self.numbers.of(self.doc)), vec![]),
        })
    }

    pub fn why(&self, q: &dyn Query, boost: Score) -> tantivy::Result<Why> {
        halt::check().map_err(|e| tantivy::TantivyError::InternalError(e.to_string()))?;
        if let Some(q) = q.downcast_ref::<Boosted>() {
            self.why(&*q.0, boost * q.1)
        } else if let Some(q) = q.downcast_ref::<About>() {
            self.why(&*q.query, boost)
        } else if let Some(q) = q.downcast_ref::<AnyOf>() {
            self.any_of(q, boost)
        } else if let Some(q) = q.downcast_ref::<Combined>() {
            self.combined(q, boost)
        } else if let Some(p) = q.downcast_ref::<Phrase>() {
            self.phrase(q, &p.place, p.words().collect(), "no matching terms", boost)
        } else if let Some(s) = q.downcast_ref::<Spans>() {
            self.phrase(q, &s.place, s.words(), "no matching term", boost)
        } else if let Some(i) = q.downcast_ref::<Intervals>() {
            self.intervals(i, boost)
        } else if let Some(b) = q.downcast_ref::<Bool>() {
            self.bool(b, boost)
        } else if let Some(d) = q.downcast_ref::<DisMax>() {
            self.best(d, boost)
        } else if let Some(c) = q.downcast_ref::<Covering>() {
            self.covering(c, boost)
        } else if let Some(n) = q.downcast_ref::<Nested>() {
            self.nested(n, boost)
        } else if let Some(p) = q.downcast_ref::<Percolate>() {
            match self.score(q, boost)? {
                Some(s) => {
                    let why = p.0.why(self.reader, self.doc);
                    let why = why.map_err(|e| tantivy::TantivyError::InternalError(e.to_string()))?;
                    Ok(Why::yes(s, "PercolateQuery", why.into_iter().collect()))
                }
                None => Ok(Why::no("PercolateQuery", vec![])),
            }
        } else if let Some(j) = q.downcast_ref::<Joined>() {
            let v = j.value_of(self.reader, self.doc)?.unwrap_or_default();
            Ok(match self.score(q, boost)? {
                Some(s) => Why::yes(s, format!("A match, join value {v}"), vec![]),
                None => Why::no(format!("Not a match, join value {v}"), vec![]),
            })
        } else if let Some(f) = q.downcast_ref::<Feature>() {
            self.feature(f, boost)
        } else if let Some(w) = q.downcast_ref::<Weighted>() {
            self.why(&*w.settled(self.searcher)?, boost)
        } else if let Some(r) = q.downcast_ref::<Rescore>() {
            self.judged(r, boost)
        } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
            let of = |o: Occur| b.clauses().iter().filter(|c| c.0 == o).map(|c| c.1.box_clone()).collect();
            let c = Clauses {
                must: of(Occur::Must),
                not: of(Occur::MustNot),
                should: of(Occur::Should),
                filter: vec![],
                least: b.get_minimum_number_should_match(),
            };
            self.clauses(q, c, boost)
        } else if q.is::<Every>()
            || q.is::<Said>()
            || q.is::<MultiTerm>()
            || q.is::<Constant>()
            || q.is::<Told>()
        {
            self.flat(q, shown(q), boost)
        } else if let Some(n) = q.downcast_ref::<Never>().filter(|n| !n.0.is_empty()) {
            Ok(Why::no(&*n.0, vec![]))
        } else if q.is::<Nothing>() || q.is::<Never>() || q.is::<EmptyQuery>() {
            Ok(Why::no("no document can match", vec![]))
        } else if q.is::<Found>() {
            Ok(match self.score(q, boost)? {
                Some(s) => Why::yes(s, "within top k documents", vec![]),
                None => Why::no("not in top k documents", vec![]),
            })
        } else {
            Ok(match self.score(q, boost)? {
                Some(s) => Why::yes(s, shown(q), vec![]),
                None => {
                    Why::no(format!("{} doesn't match id {}", shown(q), self.numbers.of(self.doc)), vec![])
                }
            })
        }
    }

    fn weight(&self, q: &dyn Query, counted: Counted<'_>, value: Score, boost: Score) -> Why {
        let text =
            format!("weight({} in {}) [PerFieldSimilarity], result of:", shown(q), self.numbers.of(self.doc));
        Why::yes(value, text, vec![counted.why(value, boost)])
    }

    fn any_of(&self, q: &AnyOf, boost: Score) -> tantivy::Result<Why> {
        let Some(value) = self.score(q, boost)? else { return Ok(Why::no("no matching term", vec![])) };
        let mut most = 0;
        for (w, _) in &q.words {
            most = most.max(q.place.docs(self.searcher, w)?);
        }
        let freq = q.frequency(self.reader, self.doc)?;
        let called = match &q.words[..] {
            [_] => "freq, occurrences of term within document".to_string(),
            _ => format!("termFreq={freq:?}"),
        };
        let counted = Counted {
            place: &q.place,
            totals: q.place.totals(self.searcher)?,
            docs: vec![q.docs.unwrap_or(most)],
            freq,
            called,
            length: q.place.length(self.reader, self.doc)?,
        };
        Ok(self.weight(q, counted, value, boost))
    }

    fn combined(&self, q: &Combined, boost: Score) -> tantivy::Result<Why> {
        let (Some(value), Some(told)) =
            (self.score(q, boost)?, q.told(self.searcher, self.reader, self.doc)?)
        else {
            return Ok(Why::no("no matching terms", vec![]));
        };
        let counted = Counted {
            place: &q.parts[0].place,
            totals: told.totals,
            docs: vec![told.docs],
            freq: told.freq,
            called: format!("termFreq={:?}", told.freq),
            length: told.length,
        };
        let text = format!("weight({} in {}), result of:", shown(q), self.numbers.of(self.doc));
        Ok(Why::yes(value, text, vec![counted.why(value, boost)]))
    }

    /// Words that have to be at certain places.
    fn phrase(
        &self,
        q: &dyn Query,
        place: &Arc<Place>,
        words: Vec<(&Arc<Place>, &str)>,
        none: &str,
        boost: Score,
    ) -> tantivy::Result<Why> {
        let Some(value) = self.score(q, boost)? else { return Ok(Why::no(none, vec![])) };
        let mut docs = Vec::new();
        for (p, w) in words {
            docs.push(p.docs(self.searcher, w)?);
        }
        docs.retain(|n| *n > 0);
        let freq = frequency(q, self.reader, self.doc)?;
        let counted = Counted {
            place,
            totals: place.totals(self.searcher)?,
            docs,
            freq,
            called: format!("phraseFreq={freq:?}"),
            length: place.length(self.reader, self.doc)?,
        };
        Ok(self.weight(q, counted, value, boost))
    }

    fn intervals(&self, q: &Intervals, boost: Score) -> tantivy::Result<Why> {
        let Some(value) = self.score(q, boost)? else {
            return Ok(Why::no("no matching intervals", vec![]));
        };
        let freq = frequency(q, self.reader, self.doc)?;
        let parts = vec![
            Why::real(boost, "w, weight of this function"),
            Why::real(1.0, "k, pivot feature value that would give a score contribution equal to w/2"),
            Why::real(freq, &format!("S, the sloppy frequency of the interval query {}", shown(q))),
        ];
        let text = "Saturation function on interval frequency, computed as w * S / (S + k) from:";
        Ok(Why::yes(value, text, parts))
    }

    fn feature(&self, q: &Feature, boost: Score) -> tantivy::Result<Why> {
        let ((field, word), f) = (q.names(), q.settled(self.searcher)?);
        let s = match q.weight_in(self.reader, self.doc)? {
            Ok(s) => s,
            Err(why) => {
                let text = format!(
                    "weight({} in {}) [{f}]. Feature {word} {why}.",
                    shown(q),
                    self.numbers.of(self.doc)
                );
                return Ok(Why::no(text, vec![]));
            }
        };
        const HALF: &str = "k, pivot feature value that would give a score contribution equal to w/2";
        const STEEP: &str =
            "a, exponent, higher values make the function grow slower before k and faster after k";
        let (name, formula, more) = match f {
            Function::Linear => ("Linear", "w * S", vec![]),
            Function::Log(a) => ("Log", "w * log(a + S)", vec![Why::real(a, "a, scaling factor")]),
            Function::Saturation(k) => {
                ("Saturation", "w * S / (S + k)", vec![Why::real(k.unwrap_or(1.0), HALF)])
            }
            Function::Sigmoid(k, a) => {
                ("Sigmoid", "w * S^a / (S^a + k^a)", vec![Why::real(k, HALF), Why::real(a, STEEP)])
            }
        };
        let mut parts = vec![Why::real(boost, "w, weight of this function")];
        parts.extend(more);
        parts.push(Why::real(s, "S, feature value"));
        let text = format!(
            "{name} function on the {field} field for the {word} feature, computed as {formula} from:"
        );
        Ok(Why::yes(f.of(s, boost), text, parts))
    }

    fn bool(&self, b: &Bool, boost: Score) -> tantivy::Result<Why> {
        if let Some(q) = b.only() {
            return self.why(&**q, boost);
        }
        let copies = |l: &[Q]| l.iter().map(|q| q.box_clone()).collect::<Vec<_>>();
        if let ([], [], [], [q], 0) = (&b.must[..], &b.should[..], &b.not[..], &b.filter[..], b.least) {
            return self.flat(&Constant(q.box_clone()), format!("ConstantScore({})", shown(&**q)), 0.0);
        }
        let c = Clauses {
            must: gathered(&b.must, false),
            not: copies(&b.not),
            should: if b.least < 2 { gathered(&b.should, true) } else { copies(&b.should) },
            filter: copies(&b.filter),
            least: b.least,
        };
        self.clauses(b, c, boost)
    }

    fn clauses(&self, q: &dyn Query, c: Clauses, boost: Score) -> tantivy::Result<Why> {
        let (mut parts, mut failed, mut matches, mut optional) = (Vec::new(), false, 0, 0);
        let missing =
            |q: &Q, w: Why| Why::no(format!("no match on required clause ({})", shown(&**q)), vec![w]);
        for q in &c.must {
            let w = self.why(&**q, boost)?;
            matches += usize::from(w.matched);
            failed |= !w.matched;
            parts.push(if w.matched { w } else { missing(q, w) });
        }
        for q in &c.not {
            let w = self.why(&**q, 1.0)?;
            if w.matched {
                failed = true;
                parts.push(Why::no(format!("match on prohibited clause ({})", shown(&**q)), vec![w]));
            }
        }
        for q in &c.should {
            let w = self.why(&**q, boost)?;
            if w.matched {
                (matches, optional) = (matches + 1, optional + 1);
                parts.push(w);
            }
        }
        for q in &c.filter {
            let w = self.why(&**q, 1.0)?;
            matches += usize::from(w.matched);
            failed |= !w.matched;
            parts.push(match w.matched {
                true => {
                    let l = vec![Why::real(0.0, "# clause"), w];
                    Why::yes(0.0, "match on required clause, product of:", l)
                }
                false => missing(q, w),
            });
        }
        if failed {
            return Ok(Why::no("Failure to meet condition(s) of required/prohibited clause(s)", parts));
        }
        if matches == 0 {
            return Ok(Why::no("No matching clauses", parts));
        }
        if optional < c.least {
            let text = format!("Failure to match minimum number of optional clauses: {}", c.least);
            return Ok(Why::no(text, parts));
        }
        Ok(match self.score(q, boost)? {
            Some(s) => Why::yes(s, "sum of:", parts),
            None => Why::no("No matching clauses", parts),
        })
    }

    fn best(&self, d: &DisMax, boost: Score) -> tantivy::Result<Why> {
        if let [q] = &d.list[..] {
            return self.why(&**q, boost);
        }
        if d.tie == 1.0 {
            let should = d.list.iter().map(|q| q.box_clone()).collect();
            return self.bool(&Bool { should, ..Bool::default() }, boost);
        }
        let l = d.list.iter().map(|q| self.why(&**q, boost)).collect::<tantivy::Result<Vec<_>>>()?;
        let Some(value) = self.score(d, boost)? else { return Ok(Why::no("No matching clause", l)) };
        let text = match d.tie {
            0.0 => "max of:".to_string(),
            tie => format!("max plus {tie:?} times others of:"),
        };
        Ok(Why::yes(value, text, l.into_iter().filter(|w| w.matched).collect()))
    }

    fn covering(&self, c: &Covering, boost: Score) -> tantivy::Result<Why> {
        let l = c.list.iter().map(|q| self.why(&**q, boost)).collect::<tantivy::Result<Vec<_>>>()?;
        let n = l.iter().filter(|w| w.matched).count();
        let needed = (c.least)(self.reader)?(self.doc);
        let needed = needed.map_or_else(|| "an unknown number of".to_string(), |n| n.max(1).to_string());
        let text = format!("{n} matches for {needed} required matches");
        Ok(match self.score(c, boost)? {
            Some(s) => Why::yes(s, format!("{text}, sum of:"), l),
            None => Why::no(text, l),
        })
    }

    fn nested(&self, n: &Nested, boost: Score) -> tantivy::Result<Why> {
        let Some(value) = self.score(n, boost)? else { return Ok(Why::no("Not a match", vec![])) };
        let around = Level::open(self.reader, n.names, n.around.as_deref())?;
        let own = Level::open(self.reader, n.names, Some(&n.path))?;
        let first = around.start(self.doc);
        let (mut count, mut best): (usize, Option<(DocId, Score)>) = (0, None);
        let w = n.query.weight(EnableScoring::enabled_from_searcher(self.searcher))?;
        let mut s = w.scorer(self.reader, boost)?;
        lazy::among(
            &mut *s,
            first,
            self.doc,
            |d| own.contains(d),
            |d, s| {
                let x = s.score();
                count += 1;
                if best.is_none_or(|b| x > b.1) {
                    best = Some((d, x));
                }
            },
        );
        let mode = match n.join {
            Join::Avg => "Avg",
            Join::Sum => "Total",
            Join::Max => "Max",
            Join::Min => "Min",
            Join::None => "None",
        };
        let best = best.filter(|_| !matches!(n.join, Join::None));
        let (from, to) = (self.numbers.of(first), self.numbers.of(self.doc).saturating_sub(1));
        let text = format!(
            "Score based on {count} child docs in range from {from} to {to}, using score mode {mode}"
        );
        let inner = match best {
            Some((doc, _)) => vec![At { doc, ..*self }.why(&*n.query, boost)?],
            None => vec![],
        };
        Ok(Why::yes(value, text, inner))
    }

    /// The score comes from a function of it, which nobody else knows.
    fn judged(&self, r: &Rescore, boost: Score) -> tantivy::Result<Why> {
        let inner = self.why(&*r.inner, if r.under { boost } else { 1.0 })?;
        if !inner.matched {
            return Ok(inner);
        }
        let told = r.told.as_ref().map(|t| (t.tells)(self.reader, self.doc, inner.value())).transpose()?;
        let (text, more) = told.unwrap_or_else(|| ("function score, computed from:".into(), vec![]));
        let mut parts = if text == ALONE { vec![] } else { vec![inner] };
        parts.extend(more);
        Ok(match self.score(r, boost)? {
            Some(s) => Why::yes(s, text, parts),
            None => {
                let least = r.told.as_ref().and_then(|t| t.min).unwrap_or(0.0);
                Why::no(format!("Score value is too low, expected at least {least:?}"), parts)
            }
        })
    }
}
