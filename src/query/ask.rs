//! What queries for words can say, in indices whose texts are cut by analyzers.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::spans::SPANS;
use super::text::{
    at_least, boosted, made_of, too_many, Asked, Blank, Cut, Edits, Form, Fuzzy, How, Maker, MOST_CLAUSES,
};
use super::{text, Accept, Ctx, Q};
use crate::analysis::regexp::{self, Regexp};
use crate::analysis::{Analyzer, Similarity, Token};
use crate::docs::Type;
use crate::error::EsError;
use crate::mapping::{Target, VERSION};
use crate::score::{AnyOf, Bool, Combined, Constant, DisMax, Every, Nothing, Part, Place};
use crate::storage::glob;
use crate::weights::Weights;

/// The options of a query.
pub struct Options<'m> {
    pub query: &'m str,
    pub map: Option<&'m Map<String, Value>>,
}

pub fn wrong<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

pub fn illegal<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("illegal_argument_exception", m).into())
}

/// The field, or a value of it, cannot be asked that way.
pub fn refused<T>(m: impl std::fmt::Display) -> Result<T> {
    Err(EsError::bad("query_shard_exception", format!("failed to create query: {m}")).into())
}

pub fn not_whole<T>(s: &str) -> Result<T> {
    Err(not_a_number(s))
}

pub fn not_a_number(s: &str) -> anyhow::Error {
    EsError::bad("number_format_exception", format!("For input string: \"{s}\"")).into()
}

impl<'m> Options<'m> {
    pub fn new(query: &'m str, map: Option<&'m Map<String, Value>>) -> Options<'m> {
        Options { query, map }
    }

    /// The same as `only`, for queries that complain in another way.
    pub fn fields(&self, known: &[&str]) -> Result<()> {
        let mut l = self.map.into_iter().flat_map(|m| m.keys()).map(|k| k.as_str());
        match l.find(|k| !known.contains(k) && *k != "boost" && *k != "_name") {
            None => self.boost().map(|_| ()),
            Some(k) => {
                let m = format!("[{}] unknown field [{k}]", self.query);
                Err(EsError::bad("x_content_parse_exception", m).into())
            }
        }
    }

    /// Fails for one that the query does not have.
    pub fn only(&self, known: &[&str]) -> Result<()> {
        for k in self.map.into_iter().flat_map(|m| m.keys()) {
            if !known.contains(&k.as_str()) && k != "boost" && k != "_name" {
                return wrong(format!("[{}] query does not support [{k}]", self.query));
            }
        }
        self.boost().map(|_| ())
    }

    pub fn get(&self, k: &str) -> Option<&'m Value> {
        self.map.and_then(|m| m.get(k)).filter(|v| !v.is_null())
    }

    pub fn on(&self, k: &str, usual: bool) -> Result<bool> {
        match self.get(k).map(text).as_deref() {
            None => Ok(usual),
            Some("true") => Ok(true),
            Some("false") => Ok(false),
            Some(s) => illegal(format!("Failed to parse value [{s}] as only [true] or [false] are allowed.")),
        }
    }

    pub fn number(&self, k: &str) -> Result<Option<i64>> {
        let Some(v) = self.get(k) else { return Ok(None) };
        let n = v.as_i64().or_else(|| v.as_f64().map(|n| n as i64)).or_else(|| text(v).trim().parse().ok());
        n.map(Some).ok_or_else(|| not_a_number(&text(v)))
    }

    pub fn real(&self, k: &str) -> Result<Option<f32>> {
        let Some(v) = self.get(k) else { return Ok(None) };
        let n = v.as_f64().map(|n| n as f32).or_else(|| text(v).trim().parse().ok());
        n.map(Some).ok_or_else(|| not_a_number(&text(v)))
    }

    pub fn boost(&self) -> Result<f32> {
        match self.real("boost")? {
            Some(b) if b < 0.0 => illegal(format!(
                "negative [boost] are not allowed in [{}], use a value between 0 and 1 to deboost",
                self.query
            )),
            b => Ok(b.unwrap_or(1.0)),
        }
    }

    pub fn and(&self, k: &str) -> Result<bool> {
        match self.get(k).map(|v| text(v).to_uppercase()).as_deref() {
            None | Some("OR") => Ok(false),
            Some("AND") => Ok(true),
            Some(s) => illegal(format!("No enum constant org.elasticsearch.index.query.Operator.{s}")),
        }
    }

    pub fn fuzzy(&self, edits: Option<Edits>) -> Result<Option<Fuzzy>> {
        let prefix = self.number("prefix_length")?.unwrap_or(0);
        if prefix < 0 {
            return illegal(format!("[{}] requires prefix length to be non-negative.", self.query));
        }
        let expansions = self.number("max_expansions")?.unwrap_or(50);
        if expansions <= 0 {
            return illegal(format!("[{}] requires maxExpansions to be positive.", self.query));
        }
        let swaps = self.on("fuzzy_transpositions", true)?;
        Ok(edits.map(|edits| Fuzzy {
            edits,
            prefix: prefix as usize,
            expansions: expansions as usize,
            swaps,
        }))
    }

    pub fn edits(&self) -> Result<Option<Edits>> {
        self.get("fuzziness").map(Edits::parse).transpose()
    }

    fn zero_terms(&self) -> Result<Blank> {
        match self.get("zero_terms_query").map(text) {
            None => Ok(Blank::Nothing),
            Some(s) if s.eq_ignore_ascii_case("none") => Ok(Blank::Nothing),
            Some(s) if s.eq_ignore_ascii_case("all") => Ok(Blank::All),
            Some(s) => wrong(format!("Unsupported zero_terms_query value [{s}]")),
        }
    }

    fn slop(&self) -> Result<u32> {
        match self.number("slop")? {
            Some(n) if n < 0 => illegal("No negative slop allowed."),
            n => Ok(n.unwrap_or(0).min(u32::MAX.into()) as u32),
        }
    }
}

const WORDS: &[&str] = &[
    "query",
    "operator",
    "analyzer",
    "minimum_should_match",
    "fuzziness",
    "fuzzy_rewrite",
    "prefix_length",
    "max_expansions",
    "fuzzy_transpositions",
    "lenient",
    "zero_terms_query",
    "auto_generate_synonyms_phrase_query",
];

/// What makes scores of the words that a pattern stands for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rewrite {
    /// All count the same.
    Constant,
    /// Each word counts as it does alone.
    Scored,
    /// The same for the first so many of them.
    Top(usize),
    /// So many of them, that all count the same.
    Flat(usize),
    /// So many of them, that count as if all were as rare as the least rare one.
    Blended(usize),
}

impl Rewrite {
    pub fn parse(v: Option<&Value>) -> Result<Option<Rewrite>> {
        let Some(s) = v.map(text) else { return Ok(None) };
        let count = |p: &str| s.strip_prefix(p).and_then(|n| n.parse().ok());
        Ok(Some(match s.as_str() {
            "constant_score" | "constant_score_blended" | "constant_score_boolean" => Rewrite::Constant,
            "scoring_boolean" => Rewrite::Scored,
            _ => match (count("top_terms_blended_freqs_"), count("top_terms_boost_"), count("top_terms_")) {
                (Some(n), ..) => Rewrite::Blended(n),
                (_, Some(n), _) => Rewrite::Flat(n),
                (.., Some(n)) => Rewrite::Top(n),
                _ => return refused(format!("Failed to parse rewrite_method [{s}]")),
            },
        }))
    }
}

/// The types of `multi_match`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Many {
    Best,
    Most,
    Cross,
    Phrase,
    PhrasePrefix,
    BoolPrefix,
}

impl Many {
    pub fn parse(s: &str) -> Result<Many> {
        Ok(match s.to_lowercase().as_str() {
            "best_fields" | "boolean" => Many::Best,
            "most_fields" => Many::Most,
            "cross_fields" => Many::Cross,
            "phrase" => Many::Phrase,
            "phrase_prefix" => Many::PhrasePrefix,
            "bool_prefix" => Many::BoolPrefix,
            _ => {
                let m = format!("failed to parse [multi_match] query type [{s}]. unknown type.");
                return Err(EsError::bad("parse_exception", m).into());
            }
        })
    }

    fn name(self) -> &'static str {
        match self {
            Many::Best => "best_fields",
            Many::Most => "most_fields",
            Many::Cross => "cross_fields",
            Many::Phrase => "phrase",
            Many::PhrasePrefix => "phrase_prefix",
            Many::BoolPrefix => "bool_prefix",
        }
    }

    pub fn tie(self) -> f32 {
        if matches!(self, Many::Most | Many::BoolPrefix) {
            1.0
        } else {
            0.0
        }
    }

    pub fn form(self) -> Form {
        match self {
            Many::Phrase => Form::Phrase,
            Many::PhrasePrefix => Form::PhraseStart,
            Many::BoolPrefix => Form::WordsStart,
            _ => Form::Words,
        }
    }
}

/// A field and how much it counts.
pub type Weighed = (String, f32);

/// `title^3`.
pub fn weighed(s: &str) -> Result<Weighed> {
    match s.split_once('^') {
        None => Ok((s.to_string(), 1.0)),
        Some((f, b)) => match b.trim().parse::<f32>() {
            Ok(b) if b < 0.0 => {
                illegal("negative [boost] are not allowed, use a value between 0 and 1 to deboost")
            }
            Ok(b) => Ok((f.to_string(), b)),
            Err(_) => Err(not_a_number(b)),
        },
    }
}

/// Words that are asked for by what they are like, with `prefix`, `wildcard`, `regexp` or `fuzzy`.
pub struct Sought<'v> {
    pub field: &'v str,
    pub value: String,
    pub fold: bool,
    pub rewrite: Option<Rewrite>,
    /// Which signs a regular expression has.
    pub flags: u8,
    pub fuzzy: Option<Fuzzy>,
}

impl<'v> Sought<'v> {
    pub fn parse(name: &str, b: &'v Value) -> Result<Sought<'v>> {
        let Some(o) = b.as_object() else {
            return wrong(format!("[{name}] query malformed, no start_object after query name"));
        };
        let mut l = o.iter();
        let Some((field, v)) = l.next() else { return illegal("field name is null or empty") };
        if let Some((g, _)) = l.next() {
            let m = format!("[{name}] query doesn't support multiple fields, found [{field}] and [{g}]");
            return wrong(m);
        }
        let m = v.as_object();
        let o = Options::new(name, m);
        o.only(match name {
            "prefix" => &["value", "case_insensitive", "rewrite"],
            "wildcard" => &["value", "wildcard", "case_insensitive", "rewrite"],
            "regexp" => {
                &["value", "flags", "flags_value", "case_insensitive", "rewrite", "max_determinized_states"]
            }
            _ => &["value", "fuzziness", "prefix_length", "max_expansions", "transpositions", "rewrite"],
        })?;
        let value = match m {
            Some(_) => o.get("value").or_else(|| o.get("wildcard").filter(|_| name == "wildcard")),
            None => Some(v).filter(|v| !v.is_null() && !v.is_array()),
        };
        let Some(value) = value.map(text) else { return illegal("value cannot be null") };
        let fold = o.on("case_insensitive", false)?;
        let rewrite = Rewrite::parse(o.get("rewrite"))?;
        let (mut flag, mut fuzzy) = (regexp::ALL, None);
        if name == "regexp" {
            flag = match (o.get("flags"), o.number("flags_value")?) {
                (Some(f), _) => flags(&text(f))?,
                (_, Some(n)) => n as u8,
                _ => regexp::ALL,
            };
        } else if name == "fuzzy" {
            let edits = o.edits()?.unwrap_or(Edits::Auto(3, 6));
            let (prefix, expansions) =
                (o.number("prefix_length")?.unwrap_or(0), o.number("max_expansions")?.unwrap_or(50));
            if prefix < 0 {
                return refused("prefixLength cannot be negative.");
            }
            if expansions <= 0 {
                return refused("maxExpansions must be positive.");
            }
            let swaps = o.on("transpositions", true)?;
            fuzzy = Some(Fuzzy { edits, prefix: prefix as usize, expansions: expansions as usize, swaps });
        }
        Ok(Sought { field, value, fold, rewrite, flags: flag, fuzzy })
    }
}

/// Which words of a field are meant.
pub struct Pattern {
    /// What they start with.
    pub start: String,
    pub shown: String,
    pub accept: Accept,
}

impl<'a> Ctx<'a> {
    /// The queries that are not the same in older indices. None if it is another one.
    pub fn worded(&self, name: &str, b: &Value, depth: usize) -> Result<Option<Q>> {
        Ok(Some(match name {
            "match" => self.match_words(name, b, Form::Words)?,
            "match_phrase" => self.match_words(name, b, Form::Phrase)?,
            "match_phrase_prefix" => self.match_words(name, b, Form::PhraseStart)?,
            "match_bool_prefix" => self.match_words(name, b, Form::WordsStart)?,
            "multi_match" => self.multi_match(b)?,
            "combined_fields" => self.combined_fields(b)?,
            "query_string" => self.query_string(b)?,
            "simple_query_string" => self.simple_query_string(b)?,
            "match_all" => {
                Options::new(name, b.as_object()).only(&[])?;
                Box::new(Every)
            }
            "match_none" => Box::new(Nothing),
            "constant_score" => {
                Options::new(name, b.as_object()).only(&["filter"])?;
                let Some(f) = b.get("filter") else {
                    return wrong("[constant_score] requires a 'filter' element");
                };
                Box::new(Constant(self.parse_at(f, depth + 1)?))
            }
            "dis_max" => {
                let o = Options::new(name, b.as_object());
                o.only(&["queries", "tie_breaker"])?;
                let list = self.list(b.get("queries"), depth)?;
                if b.get("queries").is_some_and(Value::is_array) && list.is_empty() {
                    return wrong("[_na] query malformed, must start with start_object");
                }
                if list.is_empty() {
                    return wrong("[dis_max] requires 'queries' field with at least one clause");
                }
                Box::new(DisMax { list, tie: o.real("tie_breaker")?.unwrap_or(0.0) })
            }
            "bool" => self.bool_of(b, depth)?,
            "prefix" | "wildcard" | "regexp" | "fuzzy" => self.of_words(name, b)?,
            "intervals" => self.intervals(b)?,
            "more_like_this" => self.more_like_this(b)?,
            _ if SPANS.contains(&name) => self.spanned(name, b, depth)?,
            _ => return Ok(None),
        }))
    }

    /// `match` and its relatives in one field.
    fn match_words(&self, name: &str, b: &Value, form: Form) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return wrong(format!("[{name}] query malformed, no start_object after query name"));
        };
        let mut l = o.iter().filter(|(k, _)| *k != "_name" || o.len() == 1);
        let Some((f, v)) = l.next().filter(|(_, v)| !v.is_null()) else {
            return wrong("No text specified for text query");
        };
        if let Some((g, _)) = l.next() {
            return wrong(format!("[{name}] query doesn't support multiple fields, found [{f}] and [{g}]"));
        }
        let (query, m) = match v {
            Value::Object(m) => (m.get("query"), Some(m)),
            Value::Array(_) => return illegal("Expected text but found START_ARRAY"),
            v => (Some(v), None),
        };
        let o = Options::new(name, m);
        o.only(match form {
            Form::Words => WORDS,
            Form::Phrase => &["query", "analyzer", "slop", "zero_terms_query"],
            Form::PhraseStart => &["query", "analyzer", "slop", "zero_terms_query", "max_expansions"],
            Form::WordsStart => &[
                "query",
                "analyzer",
                "operator",
                "minimum_should_match",
                "fuzziness",
                "prefix_length",
                "max_expansions",
                "fuzzy_transpositions",
                "fuzzy_rewrite",
            ],
        })?;
        let v = match query {
            None => return wrong("No text specified for text query"),
            Some(Value::Null) => return wrong(format!("[{name}] unknown token [VALUE_NULL] after [query]")),
            Some(Value::Array(_)) => {
                return wrong(format!("[{name}] unknown token [START_ARRAY] after [query]"))
            }
            Some(Value::Object(_)) => {
                return wrong(format!("[{name}] unknown token [START_OBJECT] after [query]"))
            }
            Some(v) => v,
        };
        let how = self.how(&o, form)?;
        let lenient = o.on("lenient", false)?;
        let q = match lenient {
            // Then it is a text, which for a date is not the same as a number.
            true => self.forgiving(true).search_or_none(f, &json!(text(v)), &how),
            false => self.search_text(f, v, &how),
        }?;
        Ok(or_blank(q, how.blank))
    }

    /// The options that queries for words have in common.
    fn how(&self, o: &Options, form: Form) -> Result<How> {
        let fuzzy = match form {
            Form::PhraseStart => {
                if o.number("max_expansions")?.is_some_and(|n| n < 0) {
                    return illegal("No negative maxExpansions allowed.");
                }
                None
            }
            _ => o.fuzzy(o.edits()?)?,
        };
        Rewrite::parse(o.get("fuzzy_rewrite").filter(|_| fuzzy.is_some()))?;
        Ok(How {
            form,
            and: o.and("operator")?,
            least: o.get("minimum_should_match").map(text),
            analyzer: o.get("analyzer").map(|a| self.analyzer_named(&text(a), o.query)).transpose()?,
            quote: None,
            slop: o.slop()?,
            fuzzy,
            expansions: o.number("max_expansions")?.unwrap_or(50) as usize,
            phrases: o.on("auto_generate_synonyms_phrase_query", true)?,
            blank: o.zero_terms()?,
        })
    }

    /// Finds nothing where there is something wrong, if that is what was asked for.
    pub fn search_or_none(&self, f: &str, v: &Value, how: &How) -> Result<Option<Q>> {
        match self.search_text(f, v, how) {
            Err(_) if self.lenient => Ok(Some(Box::new(Nothing))),
            q => q,
        }
    }

    fn multi_match(&self, b: &Value) -> Result<Q> {
        let o = Options::new("multi_match", b.as_object());
        let known = [WORDS, &["fields", "type", "slop", "tie_breaker"]].concat();
        o.only(&known)?;
        let query = match b.get("query") {
            None => return wrong("No text specified for multi_match query"),
            Some(Value::Null | Value::Array(_) | Value::Object(_)) => {
                return wrong("[multi_match] query does not support [query]");
            }
            Some(v) => v,
        };
        let kind = o.get("type").map(|t| Many::parse(&text(t))).transpose()?.unwrap_or(Many::Best);
        if o.get("fuzziness").is_some() && matches!(kind, Many::Cross | Many::Phrase | Many::PhrasePrefix) {
            return wrong(format!("Fuzziness not allowed for type [{}]", kind.name()));
        }
        if o.get("slop").is_some() && kind == Many::BoolPrefix {
            return wrong("[slop] not allowed for type [bool_prefix]");
        }
        let fields = match b.get("fields") {
            None | Some(Value::Null) => self.usual()?,
            Some(Value::Array(a)) if a.is_empty() => self.usual()?,
            Some(Value::Array(a)) => a.iter().map(|f| weighed(&text(f))).collect::<Result<_>>()?,
            Some(Value::Object(_)) => return wrong("[multi_match] query does not support [fields]"),
            Some(f) => vec![weighed(&text(f))?],
        };
        let lenient = o.on("lenient", fields.iter().any(|f| f.0 == "*"))?;
        let fields = self.weighed_fields(fields)?;
        let how = self.how(&o, kind.form())?;
        let tie = o.real("tie_breaker")?.unwrap_or(kind.tie());
        let ctx = self.forgiving(lenient);
        let query = json!(text(query));
        Ok(or_blank(ctx.many(&fields, &query, kind, tie, &how)?, how.blank))
    }

    /// Looks for a text in several fields. None if there are no words in it and that means nothing.
    pub fn many(&self, fields: &[Weighed], v: &Value, kind: Many, tie: f32, how: &How) -> Result<Option<Q>> {
        if fields.is_empty() {
            return Ok(Some(Box::new(Nothing)));
        }
        let mut l = match kind {
            Many::Cross => self.crossing(fields, v, tie, how)?,
            _ => {
                let mut l: Vec<Q> = Vec::with_capacity(fields.len());
                for (f, boost) in fields {
                    let q = self.search_or_none(f, v, how)?.or_else(|| how.blank.query());
                    l.extend(q.map(|q| boosted(q, *boost)));
                }
                l
            }
        };
        Ok(match l.len() {
            0 => None,
            1 => l.pop(),
            _ => Some(Box::new(DisMax { list: l, tie })),
        })
    }

    /// Looks for each word in all of the fields that are cut the same way, as if they were one.
    fn crossing(&self, fields: &[Weighed], v: &Value, tie: f32, how: &How) -> Result<Vec<Q>> {
        type Group = (Option<Arc<Analyzer>>, Vec<(Asked, f32)>);
        let mut groups: Vec<Group> = Vec::new();
        for (f, boost) in fields {
            let a = self.asked(f);
            if matches!(a.of, Target::Unmapped) {
                continue;
            }
            let cutter = match self.cutter(&a, how) {
                None => {
                    self.rules(&a.of).normalizer.is_some().then(|| self.mapping.analyzer_of(f).ok()).flatten()
                }
                c => c,
            };
            let same = |g: &&mut Group| match (&g.0, &cutter) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
            match groups.iter_mut().find(same) {
                Some(g) => g.1.push((a, *boost)),
                None => groups.push((cutter, vec![(a, *boost)])),
            }
        }
        let mut out = Vec::new();
        for (cutter, l) in groups {
            if let [(a, boost)] = &l[..] {
                let q = self.search_or_none(&a.name, v, how)?.or_else(|| how.blank.query());
                out.extend(q.map(|q| boosted(q, *boost)));
                continue;
            }
            let q = match cutter {
                None => Some(self.blend(&l, &[&text(v)], tie)?),
                Some(c) => {
                    let blender = Blender { ctx: self, fields: &l, tie };
                    made_of(&Cut::new(&c, &text(v))?, how, &blender)?
                }
            };
            out.extend(q.or_else(|| how.blank.query()));
        }
        Ok(out)
    }

    /// Words that count in each field as if they were as rare as in the one where they are the least rare.
    fn blend(&self, fields: &[(Asked, f32)], words: &[&str], tie: f32) -> Result<Q> {
        let mut others: Vec<Q> = Vec::new();
        let mut list: Vec<(Arc<Place>, String, f32)> = Vec::new();
        for (a, boost) in fields {
            for w in words {
                let q = match self.term(&a.name, &json!(w)) {
                    Err(_) if self.lenient => Box::new(Nothing) as Q,
                    q => q?,
                };
                match q.downcast_ref::<AnyOf>() {
                    Some(q) => list.push((q.place.clone(), q.words[0].0.clone(), *boost)),
                    None => others.push(boosted(q, *boost)),
                }
            }
        }
        if !list.is_empty() {
            let docs = self.blended(&list)?;
            let one = |((place, w, boost), docs): ((Arc<Place>, String, f32), _)| {
                boosted(Box::new(AnyOf { place, words: vec![(w, 1.0)], docs }), boost)
            };
            let mut l: Vec<Q> = list.into_iter().zip(docs).map(one).collect();
            others.push(if l.len() == 1 { l.remove(0) } else { Box::new(DisMax { list: l, tie }) });
        }
        Ok(if others.len() == 1 { others.remove(0) } else { Box::new(DisMax { list: others, tie }) })
    }

    /// In how many documents each of these words is said to be. Fields where they are more often come first.
    fn blended(&self, list: &[(Arc<Place>, String, f32)]) -> Result<Vec<Option<u64>>> {
        if list.len() < 2 {
            return Ok(vec![None; list.len()]);
        }
        let mut most: u64 = self.searcher.segment_readers().iter().map(|r| u64::from(r.max_doc())).sum();
        let mut docs = Vec::with_capacity(list.len());
        for (place, w, _) in list {
            let n = place.docs(self.searcher, w)?;
            if n > 0 {
                most = most.min(place.totals(self.searcher)?.words);
            }
            docs.push(n);
        }
        let mut order: Vec<usize> = (0..docs.len()).collect();
        order.sort_by_key(|i| std::cmp::Reverse(docs[*i]));
        let mut last = docs[order[0]];
        let mut n = last.min(most);
        let mut out = vec![None; docs.len()];
        for i in order {
            if docs[i] == 0 {
                break;
            }
            n += u64::from(docs[i] < last);
            out[i] = Some(n.min(most));
            last = docs[i];
        }
        Ok(out)
    }

    fn combined_fields(&self, b: &Value) -> Result<Q> {
        let o = Options::new("combined_fields", b.as_object());
        o.fields(&[
            "query",
            "fields",
            "operator",
            "minimum_should_match",
            "zero_terms_query",
            "auto_generate_synonyms_phrase_query",
        ])?;
        let Some(query) = o.get("query").map(text) else {
            return illegal("Required [query]");
        };
        let list = b.get("fields").and_then(Value::as_array).cloned().unwrap_or_default();
        let mut fields: Vec<Weighed> = Vec::new();
        for f in &list {
            let (f, much) = weighed(&text(f))?;
            if much < 1.0 {
                let m = "[combined_fields] failed to parse field [fields]";
                return Err(EsError::bad("x_content_parse_exception", m).into());
            }
            fields.push((f, much));
        }
        if fields.is_empty() {
            return refused("In [combined_fields] query, at least one field must be provided");
        }
        let how = self.how(&o, Form::Words)?;
        let (mut parts, mut cutter): (Vec<Part>, Option<Arc<Analyzer>>) = (vec![], None);
        for (f, much) in self.weighed_fields(fields)? {
            let a = self.asked(&f);
            let place = match (a.place, &a.of) {
                (_, Target::Unmapped) => continue,
                (Some(p), Target::Text(_)) => p,
                _ => {
                    let ty = self.typed(&f).1;
                    return refused(format!(
                        "Field [{f}] of type [{ty}] does not support [combined_fields] queries"
                    ));
                }
            };
            let Some(t) = place.text() else { continue };
            if cutter.as_ref().is_some_and(|c| !Arc::ptr_eq(c, &t.search)) {
                return refused("All fields in [combined_fields] query must have the same search analyzer");
            }
            cutter = Some(t.search.clone());
            if t.similarity != Similarity::default() {
                return refused("[combined_fields] queries cannot be used with per-field similarities");
            }
            parts.push(Part { place, much });
        }
        let Some(cutter) = cutter else { return Ok(Box::new(Nothing)) };
        let q = made_of(&Cut::new(&cutter, &query)?, &how, &Together { ctx: self, parts })?;
        Ok(or_blank(q, how.blank))
    }

    /// Where a text is looked for if no fields are named.
    pub fn usual(&self) -> Result<Vec<Weighed>> {
        self.mapping.usual.iter().map(|f| weighed(f)).collect()
    }

    /// The fields that patterns stand for. One that is named more than once counts more.
    pub fn weighed_fields(&self, l: Vec<Weighed>) -> Result<Vec<Weighed>> {
        let mut out = indexmap::IndexMap::<String, f32>::new();
        let mut add = |f: &str, much: f32| {
            let real = self.mapping.real(f);
            let f = if out.contains_key(real) { real } else { f };
            *out.entry(f.to_string()).or_insert(1.0) *= much;
        };
        for (f, much) in &l {
            if !f.contains('*') {
                add(f, *much);
                continue;
            }
            self.depends();
            for name in self.names() {
                if f == "*" || glob(f, &name) {
                    add(&name, *much);
                }
            }
        }
        if out.len() > MOST_CLAUSES {
            return illegal(format!(
                "field expansion matches too many fields, limit: {MOST_CLAUSES}, got: {}",
                out.len()
            ));
        }
        Ok(out.into_iter().collect())
    }

    /// The names of the fields that can be searched for a text.
    fn names(&self) -> Vec<String> {
        let m = self.mapping;
        let own = m.fields.keys().chain(m.aliases().map(|(a, _)| a)).cloned();
        let more = m
            .fields
            .iter()
            .filter(|(_, t)| matches!(t, crate::mapping::FieldType::Text { keyword: Some(_) }));
        let mut l: Vec<String> = own.chain(more.map(|(f, _)| format!("{f}.keyword"))).collect();
        l.extend(self.runtime.iter().map(|r| r.name.clone()).chain(m.runtime.keys().cloned()));
        l.extend(m.join.iter().flat_map(|j| j.columns()));
        l.sort_unstable();
        l.dedup();
        l.retain(|f| {
            let t = self.resolve(f);
            !matches!(
                t,
                Target::Geo(_)
                    | Target::Shape(_)
                    | Target::Vector(..)
                    | Target::Weights(_, Weights::One)
                    | Target::Queries(_)
                    | Target::Unmapped
            ) && self.searchable(f, &t).is_ok()
        });
        l
    }

    fn bool_of(&self, b: &Value, depth: usize) -> Result<Q> {
        let o = Options::new("bool", b.as_object());
        o.fields(&["must", "filter", "should", "must_not", "minimum_should_match", "adjust_pure_negative"])?;
        // If several have the same name, the last one in this order has it.
        let mut q = Bool {
            must: self.list(b.get("must"), depth)?,
            not: self.left_out(b.get("must_not"), depth)?,
            should: self.list(b.get("should"), depth)?,
            filter: self.list(b.get("filter"), depth)?,
            ..Bool::default()
        };
        let parts = q.must.len() + q.filter.len() + q.should.len() + q.not.len();
        if parts == 0 {
            return Ok(Box::new(Every));
        }
        if parts > MOST_CLAUSES {
            return Err(too_many(MOST_CLAUSES));
        }
        if q.must.len() + q.filter.len() + q.should.len() == 0 && o.on("adjust_pure_negative", true)? {
            q.filter.push(Box::new(Every));
            // There is nothing that `minimum_should_match` could be about.
            return Ok(Box::new(q));
        }
        at_least(Box::new(q), o.get("minimum_should_match").map(text).as_deref())
    }

    /// Documents with a value that is this one if capital letters are taken for small ones. As in Lucene that is
    /// only done for the letters of ASCII.
    pub fn in_any_case(&self, f: &str, v: &Value) -> Result<Q> {
        let (a, v) = (self.asked(f), text(v));
        if let Some(q) = self.same_everywhere(f, &v, true) {
            return Ok(q);
        }
        self.searchable(f, &a.of)?;
        match &a.of {
            Target::Text(_) | Target::Keyword(_) | Target::Version(_) | Target::Unmapped => {}
            Target::Runtime(b) if b.ty == Type::Text => {}
            Target::Bool(_) => return Ok(Box::new(Constant(self.term(f, &json!(v))?))),
            _ => {
                let which = self.which_is(f);
                return self.unable(
                    f,
                    format!("[{f}] field {which}, does not support case insensitive term queries"),
                );
            }
        }
        let folded = self.mapping_form(&a, &v);
        self.pattern(&a, "", v, Arc::new(move |w| w.eq_ignore_ascii_case(&folded)))
    }

    /// Queries for words that are like something.
    pub fn of_words(&self, name: &str, b: &Value) -> Result<Q> {
        let s = Sought::parse(name, b)?;
        let a = self.asked(s.field);
        if name != "fuzzy" {
            self.patterned(&a, name)?;
        }
        self.searchable(s.field, &a.of)?;
        match (name, &s.fuzzy) {
            ("prefix", _) => self.start_as(&a, &s.value, s.fold, s.rewrite),
            ("wildcard", _) => self.wildcard_of(&a, &s.value, s.fold, s.rewrite),
            (_, Some(f)) => match s.rewrite {
                Some(Rewrite::Constant) => Ok(Box::new(Constant(self.like(&a, &s.value, f)?))),
                _ => self.like(&a, &s.value, f),
            },
            _ => self.regexp_of(&a, &s.value, s.flags, s.fold, s.rewrite),
        }
    }

    /// Fails for a field in which words cannot be compared with a pattern.
    pub fn patterned(&self, a: &Asked, name: &str) -> Result<()> {
        let texts = match &a.of {
            // Elasticsearch has no patterns for addresses.
            Target::Text(_)
            | Target::Keyword(_)
            | Target::Version(_)
            | Target::Index(_)
            | Target::Unmapped
            | Target::Ip(_) => true,
            Target::Runtime(b) => b.ty == Type::Text,
            _ => false,
        };
        if !texts || ["_id", "_source", VERSION].contains(&&*a.name) {
            return self.no_patterns(&a.name, name);
        }
        self.searchable(&a.name, &a.of)
    }

    pub fn wildcard_of(&self, a: &Asked, p: &str, fold: bool, rewrite: Option<Rewrite>) -> Result<Q> {
        if let Some(q) = self.same_everywhere(&a.name, p, fold) {
            return Ok(q);
        }
        self.counted(a, self.wildcard_form(a, p, fold)?, rewrite)
    }

    pub fn wildcard_form(&self, a: &Asked, p: &str, fold: bool) -> Result<Pattern> {
        // What is done to the values is done to what is between the signs as well.
        let p = match &a.of {
            Target::Keyword(k) if self.mapping.is_normalized(k) => {
                formed(p, |s| self.mapping.keyword_form(k, s.to_string()))
            }
            _ => p.to_string(),
        };
        if fold {
            let (re, _) = super::wildcard(&p.to_ascii_lowercase(), false)?;
            let accept = Arc::new(move |w: &str| re.is_match(&w.to_ascii_lowercase()));
            return Ok(Pattern { start: String::new(), shown: p, accept });
        }
        let (re, start) = super::wildcard(&p, false)?;
        Ok(Pattern { start, shown: p, accept: Arc::new(move |w| re.is_match(w)) })
    }

    pub fn regexp_of(
        &self,
        a: &Asked,
        p: &str,
        flags: u8,
        fold: bool,
        rewrite: Option<Rewrite>,
    ) -> Result<Q> {
        self.counted(a, self.regexp_form(a, p, flags, fold)?, rewrite)
    }

    pub fn regexp_form(&self, a: &Asked, p: &str, flags: u8, fold: bool) -> Result<Pattern> {
        const MOST: usize = 1000;
        if p.chars().count() > MOST {
            let m = format!(
                "The length of regex [{}] used in the Regexp Query request has exceeded the allowed maximum of [{MOST}]. \
                 This maximum can be set by changing the [index.max_regex_length] index level setting.",
                p.chars().count()
            );
            return refused(m);
        }
        let p = self.mapping_form(a, p);
        let re = Regexp::new(&p, flags, fold).or_else(refused)?;
        let start = if fold { String::new() } else { re.prefix.clone() };
        Ok(Pattern { start, shown: format!("/{p}/"), accept: Arc::new(move |w| re.is_match(w)) })
    }

    /// The first so many words that a pattern accepts.
    pub fn words_like(&self, place: &Place, p: &Pattern, most: usize) -> Result<BTreeSet<String>> {
        let mut words = BTreeSet::new();
        self.each_word(place, &p.start, usize::MAX, |w| {
            if (p.accept)(w) {
                words.insert(w.to_string());
                if words.len() > most {
                    words.pop_last();
                }
            }
        })?;
        Ok(words)
    }

    /// Documents with a word that a pattern accepts, and what that counts.
    pub fn counted(&self, a: &Asked, p: Pattern, r: Option<Rewrite>) -> Result<Q> {
        let most = match (r, &a.place) {
            (None | Some(Rewrite::Constant), _) | (_, None) => {
                return self.pattern(a, &p.start, p.shown, p.accept);
            }
            (Some(Rewrite::Scored), _) => usize::MAX,
            (Some(Rewrite::Top(n) | Rewrite::Flat(n) | Rewrite::Blended(n)), _) => n,
        };
        let place = a.place.clone().expect("it was looked at above");
        let words = self.words_like(&place, &p, most.min(MOST_CLAUSES))?;
        if most == usize::MAX && words.len() >= MOST_CLAUSES {
            return Err(too_many(MOST_CLAUSES));
        }
        let mut docs = None;
        if let Some(Rewrite::Blended(_)) = r {
            for w in &words {
                docs = docs.max(Some(place.docs(self.searcher, w)?));
            }
        }
        let one = |w: String| -> Q {
            let q = Box::new(AnyOf { place: place.clone(), words: vec![(w, 1.0)], docs });
            if matches!(r, Some(Rewrite::Flat(_))) {
                Box::new(Constant(q))
            } else {
                q
            }
        };
        Ok(Box::new(Bool { should: words.into_iter().map(one).collect(), whole: true, ..Bool::default() }))
    }
}

fn or_blank(q: Option<Q>, blank: Blank) -> Q {
    q.or_else(|| blank.query()).unwrap_or_else(|| Box::new(Nothing))
}

/// Changes what is between the signs of a pattern with `*` and `?`.
pub fn formed(p: &str, f: impl Fn(&str) -> String) -> String {
    let (mut out, mut part, mut l) = (String::new(), String::new(), p.chars());
    while let Some(c) = l.next() {
        match c {
            '*' | '?' => {
                out.push_str(&f(&std::mem::take(&mut part)));
                out.push(c);
            }
            '\\' => {
                out.push_str(&f(&std::mem::take(&mut part)));
                out.push(c);
                out.extend(l.next());
            }
            c => part.push(c),
        }
    }
    out.push_str(&f(&part));
    out
}

/// The flags of a regular expression.
pub fn flags(s: &str) -> Result<u8> {
    let mut out = 0;
    for f in s.split('|').filter(|f| !f.is_empty()) {
        out |= match f.to_uppercase().as_str() {
            "INTERSECTION" => regexp::INTERSECTION,
            "COMPLEMENT" => regexp::COMPLEMENT,
            "EMPTY" => regexp::EMPTY,
            "ANYSTRING" => regexp::ANYSTRING,
            "INTERVAL" => regexp::INTERVAL,
            "NONE" => 0,
            "ALL" => regexp::ALL,
            f => return illegal(format!("Unknown regexp flag [{f}]")),
        };
    }
    Ok(out)
}

/// Finds words in several fields as if they were one.
struct Blender<'c, 'a> {
    ctx: &'c Ctx<'a>,
    fields: &'c [(Asked, f32)],
    tie: f32,
}

impl Maker for Blender<'_, '_> {
    fn word(&self, word: &str, _: bool) -> Result<Q> {
        self.ctx.blend(self.fields, &[word], self.tie)
    }

    fn same(&self, words: &[&str]) -> Result<Q> {
        self.ctx.blend(self.fields, words, self.tie)
    }

    fn phrase(&self, words: &[Token], _: bool) -> Result<Q> {
        if let [w] = words {
            return self.word(&w.text, false);
        }
        // Elasticsearch asks one of the fields whether it has places, and fails if another one has none.
        let mut scored = self.fields.iter().filter(|(a, _)| !a.flat).peekable();
        if scored.peek().is_none() || !scored.all(|(a, _)| a.placed()) {
            let must = words.iter().map(|w| self.word(&w.text, false)).collect::<Result<_>>()?;
            return Ok(Box::new(Bool { must, ..Bool::default() }));
        }
        let one = |(a, boost): &(Asked, f32)| Ok(boosted(self.ctx.quoted(a, words, 0, 0)?, *boost));
        let list = self.fields.iter().map(one).collect::<Result<_>>()?;
        Ok(Box::new(DisMax { list, tie: self.tie }))
    }
}

/// Finds words in several texts as if these were one text.
struct Together<'c, 'a> {
    ctx: &'c Ctx<'a>,
    parts: Vec<Part>,
}

impl Maker for Together<'_, '_> {
    fn word(&self, word: &str, _: bool) -> Result<Q> {
        self.same(&[word])
    }

    fn same(&self, words: &[&str]) -> Result<Q> {
        let words = words.iter().map(|w| w.to_string()).collect();
        Ok(Box::new(Combined { parts: self.parts.clone(), words }))
    }

    fn phrase(&self, words: &[Token], _: bool) -> Result<Q> {
        if let [w] = words {
            return self.word(&w.text, false);
        }
        let one =
            |p: &Part| Ok(boosted(self.ctx.quoted(&self.ctx.asked(&p.place.path), words, 0, 0)?, p.much));
        let should = self.parts.iter().map(one).collect::<Result<_>>()?;
        Ok(Box::new(Bool { should, ..Bool::default() }))
    }
}
