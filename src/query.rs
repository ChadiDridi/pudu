//! Elasticsearch query DSL to Tantivy queries.

use std::ops::Bound;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::postings::BlockSegmentPostings;
use tantivy::query::{
    AllQuery, BitSetDocSet, BooleanQuery, BoostQuery, ConstScoreQuery, ConstScorer, DisjunctionMaxQuery,
    EmptyQuery, EnableScoring, ExistsQuery, Explanation, FuzzyTermQuery, Occur, PhrasePrefixQuery,
    PhraseQuery, Query, RangeQuery, Scorer, TermQuery, TermSetQuery, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{BitSet, DocId, Score, SegmentReader, Term};

use crate::dates::{self, Zone};
use crate::error::EsError;
use crate::mapping::{Mapping, Target};
use crate::qstring::{self, Ast, Leaf};
use crate::storage::{analyzer, glob, Fields};

type Q = Box<dyn Query>;

pub struct Ctx<'a> {
    pub fields: Fields,
    pub mapping: &'a Mapping,
    pub now: i64,
    /// For dates in a `query_string` that have none.
    pub zone: Zone,
}

fn perr<T>(msg: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(msg).into())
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

fn none() -> Q {
    Box::new(EmptyQuery)
}

fn any(mut v: Vec<Q>) -> Q {
    match v.len() {
        0 => none(),
        1 => v.pop().unwrap(),
        _ => Box::new(BooleanQuery::union(v)),
    }
}

fn every(mut v: Vec<Q>) -> Q {
    match v.len() {
        0 => all(),
        1 => v.pop().unwrap(),
        _ => Box::new(BooleanQuery::intersection(v)),
    }
}

fn not(q: Q) -> Q {
    Box::new(BooleanQuery::new(vec![(Occur::Must, all()), (Occur::MustNot, q)]))
}

type FieldBody<'a> = (&'a str, &'a Value, Option<&'a Map<String, Value>>);

/// `{field: value}` or `{field: {key: value, ...}}`.
fn field_body<'a>(name: &str, v: &'a Value, key: &str) -> Result<FieldBody<'a>> {
    let o =
        v.as_object().map(|o| o.iter().filter(|(k, _)| *k != "boost" && *k != "_name").collect::<Vec<_>>());
    match o.as_deref() {
        Some([(f, Value::Object(m))]) => match m.get(key) {
            Some(x) => Ok((f, x, Some(m))),
            None => perr(format!("[{name}] query for field [{f}] has no [{key}]")),
        },
        Some([(f, x)]) if !x.is_array() && !x.is_null() => Ok((f, x, None)),
        _ => perr(format!("[{name}] query malformed, expected exactly one field")),
    }
}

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

fn str_term(f: Field, path: &str, v: &str) -> Term {
    let mut t = json_term(f, path);
    t.append_type_and_str(v);
    t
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
fn wildcard(p: &str, ignore_case: bool) -> Result<(regex::Regex, String)> {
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

impl Ctx<'_> {
    pub fn parse(&self, v: &Value) -> Result<Q> {
        self.parse_at(v, 0)
    }

    fn parse_at(&self, v: &Value, depth: usize) -> Result<Q> {
        if depth > 30 {
            return perr("query is nested too deeply");
        }
        let Some(o) = v.as_object() else {
            return perr("[_na] query malformed, must be an object");
        };
        if o.is_empty() {
            return Ok(all());
        }
        if o.len() > 1 {
            return perr("query malformed, expected one query type, use [bool] to combine several");
        }
        let (name, b) = o.iter().next().unwrap();
        let q = self.one(name, b, depth)?;
        let boost = b.get("boost").or_else(|| b.as_object()?.values().next()?.get("boost"));
        Ok(match boost.and_then(Value::as_f64) {
            Some(x) if x != 1.0 && x >= 0.0 => Box::new(BoostQuery::new(q, x as f32)),
            _ => q,
        })
    }

    fn list(&self, v: Option<&Value>, depth: usize) -> Result<Vec<Q>> {
        match v {
            None => Ok(vec![]),
            Some(Value::Array(a)) => a.iter().map(|q| self.parse_at(q, depth + 1)).collect(),
            Some(q) => Ok(vec![self.parse_at(q, depth + 1)?]),
        }
    }

    fn one(&self, name: &str, b: &Value, depth: usize) -> Result<Q> {
        match name {
            "match_all" => Ok(all()),
            "match_none" => Ok(none()),
            "bool" => self.bool(b, depth),
            "constant_score" => {
                let Some(f) = b.get("filter") else {
                    return perr("[constant_score] requires a [filter]");
                };
                Ok(Box::new(ConstScoreQuery::new(self.parse_at(f, depth + 1)?, 1.0)))
            }
            "dis_max" => {
                let tie = b.get("tie_breaker").and_then(Value::as_f64).unwrap_or(0.0);
                Ok(Box::new(DisjunctionMaxQuery::with_tie_breaker(
                    self.list(b.get("queries"), depth)?,
                    tie as f32,
                )))
            }
            "term" => {
                let (f, v, m) = field_body(name, b, "value")?;
                only(name, m, &["value", "case_insensitive"])?;
                if is_true(m.and_then(|m| m.get("case_insensitive"))) {
                    let re = format!("(?i)^{}$", regex::escape(&text(v)));
                    return self.matching(f, "", regex::Regex::new(&re)?);
                }
                self.term(f, &text(v))
            }
            "terms" => {
                let o: Vec<_> = b
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(k, _)| *k != "boost" && *k != "_name")
                    .collect();
                let [(f, Value::Array(vals))] = o[..] else {
                    return perr("[terms] query requires one field with an array of values");
                };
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
                    (Some(v), _) if !v.is_null() => Some((text(v), true)),
                    (_, Some(v)) if !v.is_null() => Some((text(v), false)),
                    _ => None,
                };
                let secs = m.get("format").and_then(Value::as_str) == Some("epoch_second");
                let tz = match m.get("time_zone").and_then(Value::as_str) {
                    None => Zone::UTC,
                    Some(z) => match Zone::parse(z) {
                        Some(o) => o,
                        None => return perr(format!("unknown time_zone [{z}]")),
                    },
                };
                self.range(
                    f,
                    get("gte", "gt").or(get("from", "")),
                    get("lte", "lt").or(get("to", "")),
                    secs,
                    tz,
                )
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
                self.do_match(f, &text(v), m)
            }
            "match_phrase" => {
                let (f, v, m) = field_body(name, b, "query")?;
                only(name, m, &["query", "slop", "zero_terms_query"])?;
                let slop = m.and_then(|m| m.get("slop")).and_then(Value::as_u64).unwrap_or(0);
                self.phrase(f, &text(v), slop as u32)
            }
            "match_phrase_prefix" | "match_bool_prefix" => {
                let (f, v, m) = field_body(name, b, "query")?;
                only(name, m, &["query"])?;
                self.phrase_prefix(f, &text(v))
            }
            "multi_match" => {
                let Some(q) = b.get("query").map(text) else {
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
                    None => vec!["*".into()],
                };
                let ty = b.get("type").and_then(Value::as_str).unwrap_or("best_fields");
                let mut qs = Vec::new();
                for f in fields {
                    let (f, boost) = match f.split_once('^') {
                        Some((f, b)) => (f.to_string(), b.parse::<f32>().unwrap_or(1.0)),
                        None => (f, 1.0),
                    };
                    for f in self.expand(&f) {
                        let sub = match ty {
                            "phrase" => {
                                self.phrase(&f, &q, b.get("slop").and_then(Value::as_u64).unwrap_or(0) as u32)
                            }
                            "phrase_prefix" | "bool_prefix" => self.phrase_prefix(&f, &q),
                            "best_fields" | "most_fields" | "cross_fields" => {
                                self.do_match(&f, &q, b.as_object())
                            }
                            t => return perr(format!("[multi_match] query does not support type [{t}]")),
                        };
                        match sub {
                            Ok(s) if boost != 1.0 => qs.push(Box::new(BoostQuery::new(s, boost)) as Q),
                            Ok(s) => qs.push(s),
                            // Searching for "abc" in several fields skips the numeric ones.
                            Err(_) => {}
                        }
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
                let v = text(v);
                let ci = is_true(m.and_then(|m| m.get("case_insensitive")));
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
                    _ => None,
                };
                let zone = match b.get("time_zone").map(text) {
                    None => self.zone,
                    Some(z) => match Zone::parse(&z) {
                        Some(z) => z,
                        None => return perr(format!("unknown time_zone [{z}]")),
                    },
                };
                let zoned = Ctx { zone, ..*self };
                if name.starts_with("simple") {
                    return self.ast(&qstring::parse_simple(&q, and), fields.as_deref());
                }
                match qstring::parse(&q, and) {
                    Ok(ast) => zoned.ast(&ast, fields.as_deref()),
                    Err(e) => Err(EsError::bad("query_shard_exception", e.to_string()).into()),
                }
            }
            other => perr(format!("unknown query [{other}]")),
        }
    }

    fn bool(&self, b: &Value, depth: usize) -> Result<Q> {
        only(
            "bool",
            b.as_object(),
            &["must", "filter", "should", "must_not", "minimum_should_match", "adjust_pure_negative"],
        )?;
        let must = self.list(b.get("must"), depth)?;
        let filter = self.list(b.get("filter"), depth)?;
        let should = self.list(b.get("should"), depth)?;
        let must_not = self.list(b.get("must_not"), depth)?;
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
        c.extend(filter.into_iter().map(|q| (Occur::Must, Box::new(ConstScoreQuery::new(q, 0.0)) as Q)));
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
        if c.len() == 1 && c[0].0 == Occur::Must {
            return Ok(c.pop().unwrap().1);
        }
        Ok(Box::new(BooleanQuery::new(c)))
    }

    /// Field names matching a pattern. Plain names are returned as they are.
    fn expand(&self, f: &str) -> Vec<String> {
        if !f.contains('*') {
            return vec![f.to_string()];
        }
        if f == "*" {
            return self.default_fields();
        }
        self.mapping.fields.keys().filter(|k| glob(f, k)).cloned().collect()
    }

    /// Where words with no field name are searched.
    fn default_fields(&self) -> Vec<String> {
        let usable = |k: &&String| {
            matches!(
                self.mapping.resolve(k),
                Target::Text(_) | Target::Keyword(_) | Target::Ip(_) | Target::Long(_)
            )
        };
        let all: Vec<String> = self.mapping.fields.keys().filter(usable).cloned().collect();
        if all.len() <= 200 {
            return all;
        }
        // Huge mappings come from templates that list every field of every module.
        let main: Vec<String> = all
            .iter()
            .filter(|f| matches!(self.mapping.resolve(f), Target::Text(_)))
            .take(200)
            .cloned()
            .collect();
        if main.is_empty() {
            all.into_iter().take(200).collect()
        } else {
            main
        }
    }

    fn date(&self, s: &str, round_up: bool, secs: bool, tz: Zone) -> Result<i64> {
        if secs {
            if let Ok(n) = s.parse::<i64>() {
                return Ok(n * 1000);
            }
        }
        match dates::parse_math_in(s, self.now, round_up, tz) {
            Some(ms) => Ok(ms),
            None => perr(format!("failed to parse date field [{s}]")),
        }
    }

    fn term(&self, f: &str, v: &str) -> Result<Q> {
        let fs = &self.fields;
        if f == "_id" {
            return Ok(Box::new(TermQuery::new(Term::from_field_text(fs.id, v), IndexRecordOption::Basic)));
        }
        Ok(match self.mapping.resolve(f) {
            Target::Keyword(p) => {
                Box::new(TermQuery::new(str_term(fs.keyword, &p, v), IndexRecordOption::Basic))
            }
            Target::Text(p) => {
                Box::new(TermQuery::new(str_term(fs.text, &p, v), IndexRecordOption::WithFreqs))
            }
            Target::Bool(p) => {
                let b = match v {
                    "true" => true,
                    "false" | "" => false,
                    _ => return perr(format!("Can't parse boolean value [{v}], expected [true] or [false]")),
                };
                let mut t = json_term(fs.keyword, &p);
                t.append_type_and_fast_value(b);
                Box::new(TermQuery::new(t, IndexRecordOption::Basic))
            }
            Target::Long(p) | Target::Double(p) => {
                let Some(n) = num(v) else {
                    return perr(format!("failed to create query: For input string: \"{v}\""));
                };
                let t = num_term(fs.number, &p, &n);
                Box::new(RangeQuery::new(Bound::Included(t.clone()), Bound::Included(t)))
            }
            Target::Date(_) => {
                let b = Some((v.to_string(), true));
                return self.range(f, b.clone(), b, false, Zone::UTC);
            }
            Target::Ip(p) => {
                if let Some((net, bits)) = v.split_once('/') {
                    let (Ok(net), Ok(bits)) = (net.parse::<std::net::IpAddr>(), bits.parse::<u8>()) else {
                        return perr(format!("'{v}' is not an IP string literal."));
                    };
                    return Ok(self.multi(fs.keyword, &p, "", move |s| {
                        s.parse().is_ok_and(|ip| in_net(ip, net, bits))
                    }));
                }
                let Ok(ip) = v.parse::<std::net::IpAddr>() else {
                    return perr(format!("'{v}' is not an IP string literal."));
                };
                Box::new(TermQuery::new(str_term(fs.keyword, &p, &ip.to_string()), IndexRecordOption::Basic))
            }
            Target::Unmapped => none(),
        })
    }

    fn terms(&self, f: &str, vals: &[Value]) -> Result<Q> {
        let t = |v: &Value| match (f, self.mapping.resolve(f)) {
            ("_id", _) => Some(Term::from_field_text(self.fields.id, &text(v))),
            (_, Target::Keyword(p)) => Some(str_term(self.fields.keyword, &p, &text(v))),
            (_, Target::Text(p)) => Some(str_term(self.fields.text, &p, &text(v))),
            _ => None,
        };
        if vals.iter().all(|v| t(v).is_some()) {
            return Ok(Box::new(TermSetQuery::new(vals.iter().filter_map(t))));
        }
        Ok(any(vals.iter().map(|v| self.term(f, &text(v))).collect::<Result<_>>()?))
    }

    fn range(
        &self,
        f: &str,
        lo: Option<(String, bool)>,
        hi: Option<(String, bool)>,
        secs: bool,
        tz: Zone,
    ) -> Result<Q> {
        if lo.is_none() && hi.is_none() {
            return self.exists(f);
        }
        let fs = &self.fields;
        let bound = |b: Option<(String, bool)>, t: &dyn Fn(&str) -> Result<Term>| -> Result<Bound<Term>> {
            Ok(match b {
                None => Bound::Unbounded,
                Some((v, true)) => Bound::Included(t(&v)?),
                Some((v, false)) => Bound::Excluded(t(&v)?),
            })
        };
        let (lo, hi) = match self.mapping.resolve(f) {
            Target::Unmapped => return Ok(none()),
            Target::Date(p) => {
                let i = |ms| num_term(fs.number, &p, &Num::I(ms));
                let lo = match lo {
                    None => Bound::Unbounded,
                    Some((v, true)) => Bound::Included(i(self.date(&v, false, secs, tz)?)),
                    Some((v, false)) => Bound::Excluded(i(self.date(&v, true, secs, tz)?)),
                };
                let hi = match hi {
                    None => Bound::Unbounded,
                    Some((v, true)) => Bound::Included(i(self.date(&v, true, secs, tz)?)),
                    Some((v, false)) => Bound::Excluded(i(self.date(&v, false, secs, tz)?)),
                };
                (lo, hi)
            }
            Target::Long(p) | Target::Double(p) => {
                // Tantivy needs both bounds to have the same type.
                let float = [&lo, &hi]
                    .iter()
                    .any(|b| b.as_ref().is_some_and(|b| matches!(num(&b.0), Some(Num::F(_)))));
                let t = |v: &str| match num(v) {
                    Some(Num::I(i)) if float => Ok(num_term(fs.number, &p, &Num::F(i as f64))),
                    Some(n) => Ok(num_term(fs.number, &p, &n)),
                    None => perr(format!("For input string: \"{v}\"")),
                };
                (bound(lo, &t)?, bound(hi, &t)?)
            }
            Target::Keyword(p) => {
                let t = |v: &str| Ok(str_term(fs.keyword, &p, v));
                (bound(lo, &t)?, bound(hi, &t)?)
            }
            Target::Ip(p) => {
                let ip = |b: Option<(String, bool)>| match b {
                    None => Ok(None),
                    Some((v, incl)) => match v.parse::<std::net::IpAddr>() {
                        Ok(ip) => Ok(Some((ip_num(ip), incl))),
                        Err(_) => perr(format!("'{v}' is not an IP string literal.")),
                    },
                };
                let (lo, hi) = (ip(lo)?, ip(hi)?);
                return Ok(self.multi(fs.keyword, &p, "", move |s| {
                    s.parse().is_ok_and(|x| {
                        let x = ip_num(x);
                        lo.is_none_or(|(b, incl)| x > b || (incl && x == b))
                            && hi.is_none_or(|(b, incl)| x < b || (incl && x == b))
                    })
                }));
            }
            Target::Text(_) | Target::Bool(_) => {
                return perr(format!(
                    "[range] queries are not supported on field [{f}], which is text or boolean"
                ))
            }
        };
        Ok(Box::new(RangeQuery::new(lo, hi)))
    }

    fn exists(&self, f: &str) -> Result<Q> {
        if f == "_id" {
            return Ok(all());
        }
        Ok(match self.mapping.resolve(f) {
            Target::Text(p) => Box::new(TermQuery::new(
                Term::from_field_text(self.fields.names, &p),
                IndexRecordOption::Basic,
            )),
            Target::Keyword(p) | Target::Bool(p) | Target::Ip(p) => {
                Box::new(ExistsQuery::new(format!("k.{p}"), false))
            }
            Target::Long(p) | Target::Double(p) | Target::Date(p) => {
                Box::new(ExistsQuery::new(format!("n.{p}"), false))
            }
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

    fn do_match(&self, f: &str, s: &str, m: Option<&Map<String, Value>>) -> Result<Q> {
        let Target::Text(p) = self.mapping.resolve(f) else {
            return self.term(f, s);
        };
        let opt = |k: &str| m.and_then(|m| m.get(k)).filter(|v| !v.is_null());
        let fuzz = opt("fuzziness");
        let units: Vec<Q> = self
            .words(&p, s)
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

    fn phrase(&self, f: &str, s: &str, slop: u32) -> Result<Q> {
        let Target::Text(p) = self.mapping.resolve(f) else {
            return self.term(f, s);
        };
        let mut w = self.words(&p, s).concat();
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

    fn phrase_prefix(&self, f: &str, s: &str) -> Result<Q> {
        let Target::Text(p) = self.mapping.resolve(f) else {
            return self.matching(f, s, regex::Regex::new(&format!("^{}", regex::escape(s)))?);
        };
        let w = self.words(&p, s).concat();
        Ok(match &w[..] {
            [] => none(),
            [t] => self.multi(self.fields.text, &p, term_word(t).unwrap_or_default(), |_| true),
            _ => Box::new(PhrasePrefixQuery::new(w)),
        })
    }

    fn wildcard(&self, f: &str, p: &str, ci: bool) -> Result<Q> {
        // Indexed words are lowercase, so on text fields the pattern has to be too.
        let p =
            if matches!(self.mapping.resolve(f), Target::Text(_)) { p.to_lowercase() } else { p.to_string() };
        let (re, prefix) = wildcard(&p, ci)?;
        self.matching(f, &prefix, re)
    }

    fn regexp(&self, f: &str, p: &str, ci: bool) -> Result<Q> {
        let re =
            regex::RegexBuilder::new(&format!("^(?:{p})$")).case_insensitive(ci).size_limit(1 << 20).build();
        match re {
            Ok(re) => self.matching(f, "", re),
            Err(e) => perr(format!("invalid regular expression [{p}]: {e}")),
        }
    }

    fn fuzzy(&self, f: &str, v: &str, d: u8) -> Result<Q> {
        let t = match self.mapping.resolve(f) {
            Target::Text(p) => str_term(self.fields.text, &p, &v.to_lowercase()),
            Target::Keyword(p) => str_term(self.fields.keyword, &p, v),
            _ => return self.term(f, v),
        };
        Ok(Box::new(FuzzyTermQuery::new(t, d, true)))
    }

    /// Documents with a term that starts with `prefix` and matches `re`.
    fn matching(&self, f: &str, prefix: &str, re: regex::Regex) -> Result<Q> {
        let (field, path) = match self.mapping.resolve(f) {
            Target::Text(p) => (self.fields.text, p),
            Target::Keyword(p) | Target::Ip(p) => (self.fields.keyword, p),
            Target::Unmapped => return Ok(none()),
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
        Box::new(MultiTerm { field, base, prefix: prefix.to_string(), accept: Arc::new(accept) })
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
                Box::new(BooleanQuery::new(c))
            }
            Ast::Leaf(Some(f), leaf) if f.contains('*') => {
                any(self.expand(f).iter().filter_map(|f| self.leaf(f, leaf).ok()).collect())
            }
            Ast::Leaf(Some(f), leaf) => self.leaf(f, leaf)?,
            Ast::Leaf(None, leaf) => {
                let fields: Vec<String> = match fields {
                    Some(f) => f.iter().flat_map(|f| self.expand(f)).collect(),
                    None => self.default_fields(),
                };
                any(fields.iter().filter_map(|f| self.leaf(f, leaf).ok()).collect())
            }
        })
    }

    fn leaf(&self, f: &str, l: &Leaf) -> Result<Q> {
        match l {
            Leaf::Term(s) => self.do_match(f, s, None),
            Leaf::Phrase(s, slop) => self.phrase(f, s, *slop),
            Leaf::Wildcard(p) => self.wildcard(f, p, false),
            Leaf::Regex(p) => self.regexp(f, p, false),
            Leaf::Fuzzy(s, d) => self.fuzzy(f, s, *d),
            Leaf::Range(lo, hi) => self.range(f, lo.clone(), hi.clone(), false, self.zone),
            Leaf::Exists => self.exists(f),
        }
    }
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

fn ip_num(ip: std::net::IpAddr) -> u128 {
    match ip {
        std::net::IpAddr::V4(a) => a.to_ipv6_mapped().to_bits(),
        std::net::IpAddr::V6(a) => a.to_bits(),
    }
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

/// Matches documents having any term of a JSON path that a predicate accepts.
#[derive(Clone)]
struct MultiTerm {
    field: Field,
    /// Dictionary key of the empty string at that path.
    base: Vec<u8>,
    prefix: String,
    accept: Accept,
}

impl std::fmt::Debug for MultiTerm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MultiTerm({:?})", self.prefix)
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
