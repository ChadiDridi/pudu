//! `more_like_this`: the words of texts and documents that say most about them, and what has those. Which
//! ones are taken, and how much they count, follows `MoreLikeThis` of Apache Lucene, down to the order in
//! which Java goes through a map, because that decides between words that are equally rare.
//!
//! Documents are read before a query gets here, by `api::lookup`, which puts their words beside them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::schema::OwnedValue;

use super::ask::{illegal, refused, wrong, Options};
use super::text::{boosted, least_of};
use super::{Ctx, Q};
use crate::analysis::{Analyzer, END};
use crate::error::{token, EsError};
use crate::mapping::{Flat, Mapping, Target, IGNORED, METADATA};
use crate::score::{AnyOf, Bool, Heap, Nothing};
use crate::storage::glob;

/// The key with the words of a document: by index, field and word how often it has them. An index without
/// a name stands for all.
pub const WORDS: &str = "_words";
/// How many words of one text are looked at.
const MOST_READ: usize = 5000;

/// How often each word is in each field.
type Counts = BTreeMap<String, BTreeMap<String, u64>>;

/// A document that others should be like, or not.
#[derive(Default)]
pub struct Item {
    pub index: Option<String>,
    pub id: Option<String>,
    /// One that is not in any index.
    pub doc: Option<Value>,
    pub fields: Vec<String>,
    /// Analyzers in place of those of the fields.
    pub analyzers: Map<String, Value>,
    pub routing: Option<String>,
    pub version: Option<u64>,
}

fn broken<T>(m: impl std::fmt::Display) -> Result<T> {
    let m = format!("failed to parse More Like This item. {m}");
    Err(EsError::bad("parse_exception", m).into())
}

fn told(v: &Value) -> Result<String> {
    match v {
        Value::Null | Value::Array(_) | Value::Object(_) => {
            illegal(format!("Expected text but found {}", token(v)))
        }
        v => Ok(super::text(v)),
    }
}

impl Item {
    pub fn parse(o: &Map<String, Value>) -> Result<Item> {
        let mut i = Item::default();
        for (k, v) in o {
            match k.as_str() {
                "_index" => i.index = Some(told(v)?),
                "_id" => i.id = Some(told(v)?),
                "doc" => i.doc = Some(v.clone()),
                "fields" => match v {
                    Value::Array(l) => i.fields = l.iter().map(told).collect::<Result<_>>()?,
                    _ => return broken("field [fields] must be an array"),
                },
                "per_field_analyzer" => match v {
                    Value::Object(o) => i.analyzers = o.clone(),
                    _ => return illegal("[per_field_analyzer] needs an object with the names of analyzers"),
                },
                "routing" => i.routing = Some(told(v)?),
                "version" => match v.as_u64().or_else(|| v.as_str()?.parse().ok()) {
                    Some(n) => i.version = Some(n),
                    None => return illegal(format!("[version] needs a number, not [{v}]")),
                },
                "version_type" => {
                    let s = told(v)?;
                    if !["internal", "external", "external_gte"].contains(&s.as_str()) {
                        return illegal(format!("No version type match [{s}]"));
                    }
                }
                _ => return broken(format!("unknown field [{k}]")),
            }
        }
        match (&i.id, &i.doc) {
            (Some(_), Some(_)) => broken("either [id] or [doc] can be specified, but not both!"),
            (None, None) => broken("neither [id] nor [doc] is specified!"),
            _ => Ok(i),
        }
    }

    /// The words of a document in the fields that count. `None` if it cannot be read, which is as if it was
    /// not there.
    pub fn words(&self, m: &Mapping, doc: &Value) -> Option<Value> {
        let mut m = m.clone();
        let mut flat = Flat::default();
        m.flatten(doc.as_object()?, &mut flat).ok()?;
        for (_, a) in &self.analyzers {
            m.analysis.analyzer(a.as_str()?)?;
        }
        let fields: Vec<&str> = self.fields.iter().map(|f| m.real(f)).collect();
        let mut out = BTreeMap::new();
        self.count(&m, &flat, &fields, &mut out);
        Some(json!(out))
    }

    fn count(&self, m: &Mapping, flat: &Flat, fields: &[&str], out: &mut Counts) {
        let texts = flat.text.iter().map(|(p, v)| (p, v, true));
        for (path, v, cut) in texts.chain(flat.keyword.iter().map(|(p, v)| (p, v, false))) {
            let ty = m.type_name(path);
            // A text can have its values beside it.
            let (name, ty) = match ty {
                "text" if !cut => (format!("{path}.keyword"), "keyword"),
                ty => (path.clone(), ty),
            };
            let known = matches!(ty, "text" | "keyword" | "match_only_text" | "search_as_you_type");
            if !known || !m.rules(path).index {
                continue;
            }
            let field = m.text_field(path);
            if cut && ty == "search_as_you_type" {
                for (part, field) in &field.parts {
                    self.add(m, format!("{path}.{part}"), v, Some(&field.index), fields, out);
                }
            }
            self.add(m, name, v, cut.then_some(&field.index), fields, out);
        }
        if fields.is_empty() || fields.iter().any(|f| glob(f, IGNORED)) {
            for path in &flat.ignored {
                *out.entry(IGNORED.into()).or_default().entry(path.clone()).or_default() += 1;
            }
        }
        // Of one that is in an index, all is taken from its source.
        if self.doc.is_none() {
            flat.children.iter().for_each(|c| self.count(m, c, fields, out));
        }
    }

    /// The words of one field.
    fn add(
        &self,
        m: &Mapping,
        name: String,
        v: &OwnedValue,
        cut: Option<&Arc<Analyzer>>,
        fields: &[&str],
        out: &mut Counts,
    ) {
        if !fields.is_empty() && !fields.iter().any(|f| *f == name || glob(f, &name)) {
            return;
        }
        let own = self.analyzers.get(&name).and_then(Value::as_str).and_then(|a| m.analysis.analyzer(a));
        let cut = own.as_ref().or(cut);
        let words = out.entry(name).or_default();
        let mut add = |v: &OwnedValue| {
            let OwnedValue::Str(s) = v else { return };
            match cut {
                None => *words.entry(s.clone()).or_default() += 1,
                Some(a) => a.each(s, |t| {
                    if t.kind != END {
                        *words.entry(t.text.clone()).or_default() += 1;
                    }
                }),
            }
        };
        match v {
            OwnedValue::Array(l) => l.iter().for_each(&mut add),
            v => add(v),
        }
    }
}

/// Words and how often they are there, in the order in which they were found.
#[derive(Default)]
struct Found {
    list: Vec<(String, u64)>,
    at: HashMap<String, usize>,
}

impl Found {
    fn add(&mut self, word: &str, n: u64) {
        match self.at.get(word) {
            Some(i) => self.list[*i].1 += n,
            None => {
                self.at.insert(word.to_string(), self.list.len());
                self.list.push((word.to_string(), n));
            }
        }
    }
}

/// Puts a list in the order in which a `HashMap` of Java has these names.
pub fn in_java<T>(list: &mut [T], name: impl Fn(&T) -> &str) {
    let mut size = 16u32;
    while list.len() as f64 > f64::from(size) * 0.75 {
        size *= 2;
    }
    list.sort_by_cached_key(|x| {
        let h = name(x).encode_utf16().fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c.into()));
        (h ^ (h >> 16)) & (size - 1)
    });
}

/// What a query says about the words it wants.
struct Taste {
    fields: Vec<String>,
    most: usize,
    freq: i64,
    docs: (i64, i64),
    len: (i64, i64),
    stop: HashSet<String>,
    skip: HashSet<(String, String)>,
    boost: f32,
    least: String,
}

impl Taste {
    fn noise(&self, field: &str, word: &str) -> bool {
        let n = word.encode_utf16().count() as i64;
        let (min, max) = self.len;
        min > 0 && n < min
            || max > 0 && n > max
            || self.stop.contains(word)
            || !self.skip.is_empty() && self.skip.contains(&(field.to_string(), word.to_string()))
    }
}

const UNKNOWN: &str =
    "[more_like_this] query cannot infer the field to analyze the free text, you should update the \
     [index.query.default_field] index setting to a field that exists in the mapping or set the [fields] \
     option in the query.";

/// The type of a field, whose place in the index is known.
fn kind<'m>(m: &'m Mapping, name: &'m str, at: &Target) -> &'m str {
    match at {
        // The text beside it has no definition for that.
        Target::Keyword(p) if p != m.real(name) => "keyword",
        Target::Runtime(_) => "runtime",
        _ => m.type_name(m.real(name)),
    }
}

impl Ctx<'_> {
    pub fn more_like_this(&self, b: &Value) -> Result<Q> {
        let name = "more_like_this";
        let Some(o) = b.as_object() else {
            return wrong(format!("[{name}] query malformed, no start_object after query name"));
        };
        self.depends();
        let known = [
            "max_query_terms",
            "min_term_freq",
            "min_doc_freq",
            "max_doc_freq",
            "min_word_length",
            "max_word_length",
            "analyzer",
            "minimum_should_match",
            "boost_terms",
            "include",
            "fail_on_unsupported_field",
            "boost",
            "_name",
        ];
        for (k, v) in o.iter().filter(|(_, v)| !v.is_null()) {
            let fits = match k.as_str() {
                "like" | "unlike" => true,
                "fields" | "stop_words" => v.is_array(),
                k => known.contains(&k) && !v.is_array() && !v.is_object(),
            };
            if !fits {
                return wrong(format!("[mlt] query does not support [{k}]"));
            }
        }
        let said = Options::new(name, Some(o));
        said.boost()?;
        let texts = |k: &str| -> Option<Result<Vec<String>>> {
            Some(said.get(k)?.as_array()?.iter().map(told).collect())
        };
        let (mut like, mut unlike) = (Side::default(), Side::default());
        like.read(said.get("like"))?;
        unlike.read(said.get("unlike"))?;
        if like.texts.is_empty() && like.items.is_empty() {
            return wrong("more_like_this requires 'like' to be specified");
        }
        let asked: Option<Vec<String>> = texts("fields").transpose()?;
        if asked.as_ref().is_some_and(Vec::is_empty) {
            return wrong("more_like_this requires 'fields' to be non-empty");
        }
        let n = |k: &str, usual: i64| said.number(k).map(|n| n.unwrap_or(usual));
        let most = n("max_query_terms", 25)?;
        if most <= 0 {
            return illegal("requires 'maxQueryTerms' to be greater than 0");
        }
        let include = said.on("include", false)?;
        let strict = said.on("fail_on_unsupported_field", true)?;
        let mut taste = Taste {
            fields: vec![],
            most: most as usize,
            freq: n("min_term_freq", 2)?,
            docs: (n("min_doc_freq", 5)?, n("max_doc_freq", i32::MAX.into())?),
            len: (n("min_word_length", 0)?, n("max_word_length", 0)?),
            stop: texts("stop_words").transpose()?.unwrap_or_default().into_iter().collect(),
            skip: HashSet::new(),
            boost: said.real("boost_terms")?.unwrap_or(0.0),
            least: said.get("minimum_should_match").map_or_else(|| "30%".into(), super::text),
        };
        if taste.boost < 0.0 {
            return illegal(format!("boost must be a positive float, got {:?}", taste.boost));
        }
        match asked {
            Some(l) => {
                for f in &l {
                    let fits = match self.resolve(f) {
                        // One that is not there has no words, which is not an error.
                        Target::Unmapped if f.starts_with('_') => !METADATA.contains(&f.as_str()),
                        Target::Unmapped => {
                            matches!(self.mapping.type_name(self.mapping.real(f)), "object" | "nested")
                        }
                        t => matches!(kind(self.mapping, f, &t), "text" | "keyword"),
                    };
                    if !fits {
                        if strict {
                            return refused(format!(
                                "more_like_this only supports text/keyword fields: [{f}]"
                            ));
                        }
                        continue;
                    }
                    taste.fields.push(self.mapping.real(f).to_string());
                }
                if taste.fields.is_empty() {
                    return Ok(Box::new(Nothing));
                }
            }
            None if like.texts.is_empty() && unlike.texts.is_empty() => {}
            None => match self.mapping.usual.first() {
                None => return Ok(Box::new(Nothing)),
                Some(f) if self.asked(f).place.is_none() => return refused(UNKNOWN),
                Some(_) => {}
            },
        }
        let first = taste.fields.first().or(self.mapping.usual.first()).cloned().unwrap_or_default();
        let analyzer = said.get("analyzer").and_then(|a| self.mapping.analysis.analyzer(&super::text(a)));
        let cut = |texts: &[String], f: &mut dyn FnMut(&str)| {
            // An analyzer that is named does not need the field to be there.
            let own = match (&analyzer, &self.asked(&first).place) {
                (Some(a), _) => Some(a.clone()),
                (None, Some(place)) => place.text().map(|t| t.index.clone()),
                (None, None) => return,
            };
            for s in texts {
                let mut n = 0;
                match &own {
                    None => f(&self.mapping.keyword_form(&first, s.clone())),
                    Some(a) => a.each(s, |t| {
                        n += usize::from(t.kind != END);
                        if t.kind != END && n <= MOST_READ {
                            f(&t.text);
                        }
                    }),
                }
            }
        };
        let mut skip = Vec::new();
        cut(&unlike.texts, &mut |w| skip.push((first.clone(), w.to_string())));
        // Lucene never sees them if there are only texts to be like.
        if !like.items.is_empty() {
            for (f, words) in unlike.words(&self.mapping.index, &taste.fields)? {
                skip.extend(words.into_iter().map(|(w, _)| (f.clone(), w)));
            }
        }
        taste.skip = skip.into_iter().collect();
        let mut both = Bool::default();
        if !like.items.is_empty() {
            let mut fields: BTreeMap<String, Found> = BTreeMap::new();
            for (f, words) in like.words(&self.mapping.index, &taste.fields)? {
                let found = fields.entry(f.clone()).or_default();
                words.iter().filter(|(w, _)| !taste.noise(&f, w)).for_each(|(w, n)| found.add(w, *n));
            }
            let mut b = Bool::default();
            for (f, words) in fields {
                self.telling(&taste, words, &[f], &mut b.should)?;
            }
            both.should.extend(taste.enough(b)?);
        }
        if !like.texts.is_empty() {
            let mut found = Found::default();
            cut(&like.texts, &mut |w| {
                if !taste.noise(&first, w) {
                    found.add(w, 1);
                }
            });
            let mut b = Bool::default();
            let own = std::slice::from_ref(&first);
            let fields = if taste.fields.is_empty() { own } else { &taste.fields };
            self.telling(&taste, found, fields, &mut b.should)?;
            both.should.extend(taste.enough(b)?);
        }
        if both.should.is_empty() {
            return Ok(Box::new(Nothing));
        }
        let ids: Vec<Value> = like.items.iter().filter_map(|i| Some(json!(i.0.id.as_ref()?))).collect();
        if include || ids.is_empty() {
            return Ok(Box::new(both));
        }
        let not = vec![self.terms("_id", &ids)?];
        Ok(Box::new(Bool { should: vec![Box::new(both)], not, ..Bool::default() }))
    }

    /// Adds the words that say most, each in that one of the fields where most documents have it.
    fn telling(&self, t: &Taste, mut words: Found, fields: &[String], out: &mut Vec<Q>) -> Result<()> {
        let places: Vec<_> = fields.iter().filter_map(|f| self.asked(f).place).collect();
        let Some(first) = places.first() else { return Ok(()) };
        let all = self.searcher.num_docs();
        let most = t.most.min(words.list.len());
        let mut kept: Vec<(String, usize, f32)> = Vec::new();
        let mut heap = Heap::default();
        in_java(&mut words.list, |w| &w.0);
        for (word, n) in words.list {
            if t.freq > 0 && (n as i64) < t.freq {
                continue;
            }
            let (mut place, mut docs) = (0, 0);
            for (i, p) in places.iter().enumerate() {
                let n = p.docs(self.searcher, &word)?;
                if n > docs {
                    (place, docs) = (i, n);
                }
            }
            if docs == 0 || t.docs.0 > 0 && (docs as i64) < t.docs.0 || docs as i64 > t.docs.1 {
                continue;
            }
            let rare = (((all + 1) as f64 / (docs + 1) as f64).ln() + 1.0) as f32;
            let one = (word, place, n as f32 * rare);
            if kept.len() < most {
                kept.push(one);
                heap.push(kept.len() - 1, |a, b| kept[a].2 < kept[b].2);
            } else if let Some(i) = heap.first().filter(|i| kept[*i].2 < one.2) {
                kept[i] = one;
                heap.settle(|a, b| kept[a].2 < kept[b].2);
            }
        }
        // The one that says least is the measure of the others.
        let least = heap.first().map_or(1.0, |i| kept[i].2);
        while let Some(i) = heap.pop(|a, b| kept[a].2 < kept[b].2) {
            self.spend(1)?;
            let (word, place, score) = &kept[i];
            let boost = if t.boost == 0.0 { 1.0 } else { t.boost * score / least };
            let place = places.get(*place).unwrap_or(first);
            out.push(boosted(Box::new(AnyOf::one(place, word)), boost));
        }
        Ok(())
    }
}

impl Taste {
    /// `None` if there is nothing to look for.
    fn enough(&self, mut b: Bool) -> Result<Option<Q>> {
        if b.should.is_empty() {
            return Ok(None);
        }
        b.least = least_of(&self.least, b.should.len())?;
        Ok(Some(Box::new(b)))
    }
}

/// What the results should be like, or what they should not.
#[derive(Default)]
struct Side<'v> {
    texts: Vec<String>,
    items: Vec<(Item, &'v Value)>,
}

type Counted = Vec<(String, Vec<(String, u64)>)>;

impl<'v> Side<'v> {
    fn read(&mut self, v: Option<&'v Value>) -> Result<()> {
        let mut one = |v: &'v Value| match v {
            Value::Null | Value::Array(_) => {
                illegal("Content of 'like' parameter should either be a string or an object")
            }
            Value::Object(o) => {
                let own =
                    o.iter().filter(|(k, _)| *k != WORDS).map(|(k, v)| (k.clone(), v.clone())).collect();
                self.items.push((Item::parse(&own)?, o.get(WORDS).unwrap_or(&Value::Null)));
                Ok(())
            }
            v => {
                self.texts.push(super::text(v));
                Ok(())
            }
        };
        match v {
            None => Ok(()),
            Some(Value::Array(l)) => l.iter().try_for_each(one),
            Some(v) => one(v),
        }
    }

    /// The words of its documents, by field. If fields are given, others are only taken of a document that asks
    /// for them itself or that is in no index. Those are fields that cannot be used, which had to be left out.
    fn words(&self, index: &str, fields: &[String]) -> Result<Counted> {
        let mut out = vec![];
        for (item, words) in &self.items {
            let any = fields.is_empty() || !item.fields.is_empty() || item.doc.is_some();
            let Some(o) = words.as_object() else {
                return illegal(
                    "[more_like_this] documents can be looked up by the queries of a search, but not here",
                );
            };
            let here = o.get("").or_else(|| o.get(index)).and_then(Value::as_object);
            for (f, l) in here.into_iter().flatten() {
                if !any && !fields.iter().any(|x| x == f || glob(x, f)) {
                    continue;
                }
                let l = l.as_object().into_iter().flatten();
                out.push((f.clone(), l.filter_map(|(w, n)| Some((w.clone(), n.as_u64()?))).collect()));
            }
        }
        Ok(out)
    }
}
