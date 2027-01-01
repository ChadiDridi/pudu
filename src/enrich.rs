//! Adds to documents what other indices know: a policy says where that is and how it is found, and
//! executing the policy copies it. The copy is a hidden index of its own that all nodes have as a whole, and
//! nobody changes it: the next execution makes another one.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Instant;

use anyhow::Result;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, InvertedIndexReader, Searcher, SegmentReader, Term, TERMINATED};

use crate::columns::Col;
use crate::entry;
use crate::error::EsError;
use crate::fields::{self, text, Moment, Rules};
use crate::ingest::doc::{Doc, Field};
use crate::ingest::fail::Fail;
use crate::mapping::{Mapping, Span, Target, SEQ_NO};
use crate::query::shapes::Drawings;
use crate::query::{ip_num, str_term};
use crate::search::{self, Pages, Snapshot};
use crate::shape::{self, Asked, Drawn, Frame, Relation};
use crate::storage::{AliasAction, Engine, Idx, Routes};

/// Where the state has the policies.
pub const POLICIES: &str = "enrich_policy";

/// How the names of the copies begin. After it comes the name of the policy, and when it was executed.
pub const PREFIX: &str = ".enrich-";

/// A copy that nobody uses is deleted after so long, and nothing copies for that long.
pub const OLD: i64 = 24 * 3600 * 1000;

/// Older versions do not know policies. As long as there are nodes that have one, no node does.
pub fn is_known() -> bool {
    entry::level() >= 4
}

fn bad(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// The value is the same.
    Match,
    /// The value is in a range.
    Range,
    /// The value is a place that has something to do with a shape.
    Geo,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Match => "match",
            Kind::Range => "range",
            Kind::Geo => "geo_match",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Policy {
    pub name: String,
    pub kind: Kind,
    pub indices: Vec<String>,
    pub match_field: String,
    pub enrich_fields: Vec<String>,
    pub query: Option<Value>,
}

/// How a value would be called by those who read JSON piece by piece.
fn token(v: &Value) -> &'static str {
    match v {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

/// Names become a part of those of indices.
fn check_name(name: &str) -> Result<(), EsError> {
    let is_odd = |c| "\\/*?\"<>| ,".contains(c);
    let why = if name.contains(is_odd) {
        "must not contain the following characters ['\"','<','*','?','>','|',',','/','\\',' ']".to_string()
    } else if name.contains(['#', ':']) {
        format!("must not contain '{}'", if name.contains('#') { '#' } else { ':' })
    } else if name.starts_with(['_', '-', '+']) {
        "must not start with '_', '-', or '+'".into()
    } else if matches!(name, "." | "..") {
        "must not be '.' or '..'".into()
    } else if name.to_lowercase() != name {
        "must be lowercase".into()
    } else if name.len() + 22 > 255 {
        format!("index name is too long, ({} > 255)", name.len() + 22)
    } else {
        return Ok(());
    };
    Err(bad(format!("Invalid policy name [{name}], {why}")))
}

impl Policy {
    /// From what a request says, which is also how it is kept.
    pub fn parse(name: &str, b: &Value) -> Result<Policy, EsError> {
        let odd = || EsError::parsing("unexpected token");
        if b.is_null() {
            return Err(EsError::bad("parse_exception", "request body or source parameter is required"));
        }
        let (kind, def) = match b.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next()) {
            Some(x) => x,
            None => return Err(odd()),
        };
        let wrong = |m: String| EsError::bad("x_content_parse_exception", format!("[policy] {m}"));
        let Some(def) = def.as_object() else {
            return Err(wrong(format!("Expected START_OBJECT but was: {}", token(def))));
        };
        let kind = match kind.as_str() {
            "match" => Kind::Match,
            "range" => Kind::Range,
            "geo_match" => Kind::Geo,
            k => {
                let m =
                    format!("unsupported policy type [{k}], supported types are [match, geo_match, range]");
                return Err(bad(m));
            }
        };
        let list = |k: &str| -> Result<Option<Vec<String>>, EsError> {
            let one = |v: &Value| match v {
                Value::String(s) => Ok(s.clone()),
                v => Err(wrong(format!("{k} doesn't support values of type: {}", token(v)))),
            };
            match def.get(k) {
                None => Ok(None),
                Some(Value::Array(a)) => a.iter().map(one).collect::<Result<_, _>>().map(Some),
                Some(v) => Ok(Some(vec![one(v)?])),
            }
        };
        let known = ["indices", "match_field", "enrich_fields", "query", "elasticsearch_version"];
        if let Some(k) = def.keys().find(|k| !known.contains(&k.as_str())) {
            return Err(wrong(format!("unknown field [{k}]")));
        }
        let (indices, enrich_fields) = (list("indices")?, list("enrich_fields")?);
        let match_field = match def.get("match_field") {
            None => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(v) => {
                return Err(wrong(format!("match_field doesn't support values of type: {}", token(v))))
            }
        };
        let query = match def.get("query") {
            None => None,
            Some(Value::Object(o)) if o.is_empty() => None,
            Some(q @ Value::Object(_)) => Some(q.clone()),
            Some(v) => return Err(wrong(format!("query doesn't support values of type: {}", token(v)))),
        };
        check_name(name)?;
        match (indices, match_field, enrich_fields) {
            (Some(indices), Some(match_field), Some(enrich_fields)) => {
                Ok(Policy { name: name.into(), kind, indices, match_field, enrich_fields, query })
            }
            (i, m, e) => {
                let all =
                    [("indices", i.is_none()), ("match_field", m.is_none()), ("enrich_fields", e.is_none())];
                let l: Vec<&str> = all.iter().filter(|x| x.1).map(|x| x.0).collect();
                Err(bad(format!("Required [{}]", l.join(", "))))
            }
        }
    }

    pub fn json(&self) -> Value {
        let mut o = json!({
            "indices": self.indices, "match_field": self.match_field, "enrich_fields": self.enrich_fields,
        });
        if let Some(q) = &self.query {
            o["query"] = q.clone();
        }
        json!({ self.kind.name(): o })
    }

    /// As requests show it.
    pub fn shown(&self) -> Value {
        let mut o = self.json();
        o[self.kind.name()]["name"] = json!(self.name);
        json!({ "config": o })
    }

    pub fn get(e: &Engine, name: &str) -> Option<Policy> {
        Policy::parse(name, &e.state_get(POLICIES, name)?).ok()
    }

    pub fn all(e: &Engine) -> Vec<Policy> {
        e.state_list(POLICIES).iter().filter_map(|(n, v)| Policy::parse(n, v).ok()).collect()
    }

    /// What the documents of the copy consist of.
    pub fn copied(&self) -> Value {
        let l: BTreeSet<&String> = self.enrich_fields.iter().chain([&self.match_field]).collect();
        json!(l)
    }

    /// The mapping of a copy of some indices.
    pub fn mapping(&self, from: &[Arc<Idx>]) -> Result<Value, EsError> {
        let mut props = json!({});
        let kind = self.kind.name();
        let all = |f: &str| -> Result<Vec<(String, Value)>, EsError> {
            let mut l = Vec::new();
            for i in from {
                if let Some(d) = definition(&i.mapping.read(), f).map_err(|m| self.unfit(&i.name, &m))? {
                    l.push((i.name.clone(), d));
                }
            }
            Ok(l)
        };
        let l = all(&self.match_field)?;
        if let Some(i) = from.iter().find(|i| !l.iter().any(|d| d.0 == i.name)) {
            let m = format!("could not find the [{}] field", self.match_field);
            return Err(self.unfit(&i.name, &m));
        }
        let Some((first, def)) = l.first() else {
            let m = format!("policy [{}] has nothing to copy: there is no index [{}]", self.name, {
                self.indices.join(",")
            });
            return Err(EsError::new(404, "index_not_found_exception", m));
        };
        let ty = |d: &Value| d["type"].as_str().unwrap_or("object").to_string();
        if let Some((other, d)) = l.iter().find(|x| ty(&x.1) != ty(def)) {
            return Err(bad(format!(
                "Multiple distinct mapping types for field '{}' - indices({first},{other})  types({},{})",
                self.match_field,
                ty(def),
                ty(d)
            )));
        }
        let field = match self.kind {
            Kind::Match if matches!(ty(def).as_str(), "object" | "nested") => {
                let m = format!("[{}] is an object, which no value can be compared to", self.match_field);
                return Err(self.unfit(first, &m));
            }
            // Everything is compared as it is written.
            Kind::Match => json!({"type": "keyword", "doc_values": false}),
            Kind::Geo if ty(def) == "geo_shape" => json!({"type": "geo_shape"}),
            Kind::Geo => {
                return Err(bad(format!(
                    "Field '{}' has type [{}], and policies of type [geo_match] need a [geo_shape]",
                    self.match_field,
                    ty(def)
                )))
            }
            Kind::Range if ty(def).ends_with("_range") => {
                let mut d = json!({"type": ty(def), "doc_values": false});
                if let Some(f) = formats(&l) {
                    d["format"] = json!(f);
                }
                d
            }
            Kind::Range => {
                return Err(bad(format!(
                    "Field '{}' has type [{}] which doesn't appear to be a range type",
                    self.match_field,
                    ty(def)
                )))
            }
        };
        put(&mut props, &self.match_field, field);
        for f in self.enrich_fields.iter().filter(|f| **f != self.match_field) {
            let l = all(f)?;
            // What has several types is copied, but nothing more is known about it.
            let Some((_, def)) = l.first().filter(|d| l.iter().all(|x| ty(&x.1) == ty(&d.1))) else {
                continue;
            };
            let ty = match ty(def).as_str() {
                "nested" | "object" => "object".to_string(),
                // The value is not in the documents of all indices.
                "constant_keyword" => "keyword".into(),
                "search_as_you_type" => "text".into(),
                "completion" | "dense_vector" | "token_count" => continue,
                t => t.into(),
            };
            let mut d = json!({ "type": ty });
            if fields::takes(&ty, "index") {
                d["index"] = json!(false);
            }
            if let Some(f) = formats(&l) {
                d["format"] = json!(f);
            }
            if let Some(n) = def.get("scaling_factor") {
                d["scaling_factor"] = n.clone();
            }
            put(&mut props, f, d);
        }
        Ok(json!({
            "dynamic": "false",
            "_meta": {
                "enrich_readme": "This index is managed by Pudu and should not be modified in any way.",
                "enrich_policy_name": self.name, "enrich_policy_type": kind,
                "enrich_match_field": self.match_field,
            },
            "properties": props,
        }))
    }

    fn unfit(&self, index: &str, why: &str) -> EsError {
        bad(format!(
            "Enrich policy execution for [{}] failed while validating field mappings for index [{index}]: {why}",
            self.name
        ))
    }

    /// The name of the copy that is in use, or of what stands for it.
    pub fn alias(&self) -> String {
        format!("{PREFIX}{}", self.name)
    }
}

/// How a field is defined. `None` if there is none, and an error if documents do not have it under this name.
fn definition(m: &Mapping, f: &str) -> Result<Option<Value>, String> {
    if m.parent_field(f).is_some() {
        return Err(format!("[{f}] is another form of a field, documents only have the field itself"));
    }
    if m.real(f) != f {
        return Err(format!("[{f}] is an alias, documents only have [{}]", m.real(f)));
    }
    if let Some(n) = m.nested_around(f).iter().find(|n| *n != f) {
        return Err(format!("[{f}] is in the nested field [{n}], which can only be copied as a whole"));
    }
    Ok(match m.definition(f) {
        Value::Null if m.is_object(f) => Some(json!({"type": "object"})),
        Value::Null => None,
        d => Some(d),
    })
}

/// All ways in which the dates of a field are written, if they are not the usual ones.
fn formats(l: &[(String, Value)]) -> Option<String> {
    let usual = "strict_date_optional_time||epoch_millis";
    let mut out: Vec<&str> = Vec::new();
    for (_, d) in l {
        for f in d["format"].as_str().unwrap_or(usual).split("||") {
            if !out.contains(&f) {
                out.push(f);
            }
        }
    }
    l.iter().any(|d| d.1["format"].is_string()).then(|| out.join("||"))
}

/// Puts the definition of a field among others.
fn put(props: &mut Value, path: &str, def: Value) {
    let Some(o) = props.as_object_mut() else { return };
    match path.split_once('.') {
        None => {
            let old = o.entry(path).or_insert(json!({}));
            if old.get("properties").is_none() {
                *old = def;
            }
        }
        Some((a, rest)) => {
            let o = o.entry(a).or_insert(json!({}));
            if o.get("properties").is_none() {
                *o = json!({"properties": {}});
            }
            put(&mut o["properties"], rest, def);
        }
    }
}

/// When a copy of a policy was begun, if this is one.
pub fn number(policy: &str, index: &str) -> Option<i64> {
    let n = index.strip_prefix(PREFIX)?.strip_prefix(policy)?.strip_prefix('-')?;
    n.bytes().all(|b| b.is_ascii_digit()).then(|| n.parse().ok())?
}

/// The policy that an index is a copy of, and when it was begun.
pub fn origin(index: &str) -> Option<(&str, i64)> {
    let (policy, _) = index.strip_prefix(PREFIX)?.rsplit_once('-')?;
    Some((policy, number(policy, index)?))
}

/// All copies of a policy.
fn copies(e: &Engine, policy: &str) -> Vec<(i64, String)> {
    e.all().iter().filter_map(|i| Some((number(policy, &i.name)?, i.name.clone()))).collect()
}

/// The copy that is in use.
pub fn current(e: &Engine, policy: &str) -> Option<Arc<Idx>> {
    let l = e.behind(&format!("{PREFIX}{policy}"));
    let i = l.iter().filter_map(|i| Some((number(policy, i)?, i))).max()?;
    e.index(i.1)
}

/// Keeps a new policy. The same on all nodes.
pub fn add(e: &Engine, p: &Policy) -> Result<()> {
    if !is_known() {
        let m = "enrich policies need all nodes of the cluster to have this version of Pudu";
        return Err(bad(m).into());
    }
    if p.kind == Kind::Geo && entry::level() < 11 {
        let m = "policies of type [geo_match] need all nodes of the cluster to have version 0.19 of Pudu";
        return Err(bad(m).into());
    }
    is_new(e, &p.name)?;
    e.state_put(POLICIES, &p.name, Some(p.json()))?;
    Ok(())
}

pub fn is_new(e: &Engine, name: &str) -> Result<(), EsError> {
    match e.state_get(POLICIES, name) {
        None => Ok(()),
        Some(_) => {
            let m = format!("policy [{name}] already exists");
            Err(EsError::bad("resource_already_exists_exception", m))
        }
    }
}

/// Whether some part of a pipeline uses a policy.
fn uses(v: &Value, policy: &str) -> bool {
    match v {
        Value::Object(o) => {
            o.get("enrich").is_some_and(|p| p["policy_name"] == policy) || o.values().any(|v| uses(v, policy))
        }
        Value::Array(a) => a.iter().any(|v| uses(v, policy)),
        _ => false,
    }
}

/// Forgets a policy, with all that was copied for it. The same on all nodes.
pub fn remove(e: &Engine, name: &str) -> Result<()> {
    if e.state_get(POLICIES, name).is_none() {
        let m = format!("policy [{name}] not found");
        return Err(EsError::new(404, "resource_not_found_exception", m).into());
    }
    let l: Vec<String> =
        e.state_list("ingest_pipeline").into_iter().filter(|(_, p)| uses(p, name)).map(|p| p.0).collect();
    if !l.is_empty() {
        let l = l.join(", ");
        let m = format!("Could not delete policy [{name}] because a pipeline is referencing it [{l}]");
        return Err(EsError::new(409, "status_exception", m).into());
    }
    e.state_put(POLICIES, name, None)?;
    e.copies.forget(name);
    copies(e, name).iter().try_for_each(|c| e.delete(&c.1))
}

/// Uses a copy from now on. The same on all nodes. False if a later one was faster.
pub fn swap(e: &Engine, name: &str, b: &Value) -> Result<bool> {
    let index = b["index"].as_str().unwrap_or_default();
    let Some(n) = number(name, index) else { return Err(bad("this is no copy of the policy").into()) };
    if e.state_get(POLICIES, name).as_ref() != b.get("policy") {
        let m = format!("policy [{name}] was deleted or changed while it was being executed");
        return Err(EsError::new(409, "status_exception", m).into());
    }
    let idx = e.index(index).filter(|i| b["uuid"] == i.uuid);
    let idx = idx.ok_or_else(|| EsError::index_not_found(index))?;
    let alias = format!("{PREFIX}{name}");
    let old = e.behind(&alias);
    if old.iter().any(|o| number(name, o) > Some(n)) {
        return Ok(false);
    }
    idx.put_settings(&json!({"blocks.write": true}))?;
    let mut l = vec![AliasAction::Add(alias.clone(), index.into(), json!({"is_hidden": true}))];
    l.extend(old.iter().filter(|o| *o != index).map(|o| AliasAction::Remove(alias.clone(), o.clone())));
    e.alias_all(&l)?;
    e.copies.forget(name);
    // Younger ones may still be filled by others.
    let gone = copies(e, name).into_iter().filter(|c| c.1 != index && (old.contains(&c.1) || c.0 < n - OLD));
    gone.map(|c| c.1).try_for_each(|c| e.delete(&c))?;
    Ok(true)
}

/// What ranges are made of. The ends of all kinds are compared as numbers in the same order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Points {
    pub ty: String,
    pub format: Option<String>,
}

pub struct Reader {
    span: Span,
    rules: Rules,
}

fn whole(n: i64) -> u128 {
    (i128::from(n) - i128::from(i64::MIN)) as u128
}

fn real(f: f64) -> u128 {
    // Zero has no sign here.
    let b = (f + 0.0).to_bits();
    u128::from(if f < 0.0 { !b } else { b | 1 << 63 })
}

impl Points {
    /// Those of a field, if it holds ranges.
    pub fn of(m: &Mapping, field: &str) -> Option<Points> {
        let d = m.definition(field);
        let ty = d["type"].as_str().filter(|t| t.ends_with("_range"))?;
        Some(Points { ty: ty.into(), format: d["format"].as_str().map(Into::into) })
    }

    pub fn span(&self) -> Span {
        match self.ty.as_str() {
            "date_range" => Span::Date,
            "ip_range" => Span::Ip,
            "double_range" | "float_range" => Span::Double,
            _ => Span::Long,
        }
    }

    pub fn reader(&self) -> Reader {
        let mut def = Map::new();
        def.insert("type".into(), json!(self.ty));
        if let Some(f) = &self.format {
            def.insert("format".into(), json!(f));
        }
        Reader { span: self.span(), rules: Rules::new(&def) }
    }
}

impl Reader {
    /// Where a value is among the ends.
    pub fn point(&self, v: &Value) -> Result<u128, String> {
        let num = |v: &Value| self.rules.num.unwrap_or(fields::Num::Double).part(&text(v));
        Ok(match self.span {
            Span::Ip => ip_num(fields::ip(v)?),
            Span::Date => {
                let now = crate::dates::now_ms();
                let zone = crate::dates::Zone::UTC;
                let at = Moment { now, up: false, zone, format: None, exactly: true, counted: true };
                // Numbers are read like texts, so that 2024 is a year.
                whole(self.rules.time(&json!(text(v)), &at)?)
            }
            Span::Double => real(num(v)?),
            Span::Long => {
                let f = num(v)?;
                // All digits of long ones.
                whole(text(v).trim().parse().unwrap_or(f as i64))
            }
        })
    }

    pub fn is_time(&self) -> bool {
        self.span == Span::Date
    }

    /// The same for a time.
    pub fn time(ms: i64) -> u128 {
        whole(ms)
    }

    /// The ends of all ranges in a value.
    fn ranges(&self, v: &Value, out: &mut Vec<(u128, u128)>) {
        use tantivy::schema::OwnedValue::{Str, F64, I64};
        if let Value::Array(a) = v {
            return a.iter().for_each(|v| self.ranges(v, out));
        }
        let ip = |s: &str| s.parse().map_or(0, ip_num);
        match self.span.ends(v, &self.rules, false, true) {
            Some((I64(a), I64(b))) => out.push((whole(a), whole(b))),
            Some((F64(a), F64(b))) => out.push((real(a), real(b))),
            Some((Str(a), Str(b))) => out.push((ip(&a), ip(&b))),
            _ => {}
        }
    }
}

/// Ranges, each with the number of what it belongs to, to be found by what is in them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ranges {
    /// In the order of where they begin.
    l: Vec<(u128, u128, u32)>,
    /// The last end of all up to each of them.
    ends: Vec<u128>,
}

impl Ranges {
    pub fn new(mut l: Vec<(u128, u128, u32)>) -> Ranges {
        l.sort_unstable();
        let mut last = 0;
        let ends = l.iter().map(|r| {
            last = last.max(r.1);
            last
        });
        Ranges { ends: ends.collect(), l }
    }

    /// The numbers of those with a point in them.
    pub fn around(&self, p: u128, out: &mut BTreeSet<u32>) {
        let mut n = self.l.partition_point(|r| r.0 <= p);
        while n > 0 && self.ends[n - 1] >= p {
            n -= 1;
            if self.l[n].1 >= p {
                out.insert(self.l[n].2);
            }
        }
    }
}

/// All values of a field in a document, which may be written `{"a": {"b": 1}}` or `{"a.b": 1}`.
fn values<'a>(v: &'a Value, path: &str, out: &mut Vec<&'a Value>) {
    match v {
        Value::Array(a) => a.iter().for_each(|v| values(v, path, out)),
        Value::Object(o) => {
            for (k, v) in o {
                match path.strip_prefix(k.as_str()) {
                    Some("") => out.push(v),
                    Some(rest) if rest.starts_with('.') => values(v, &rest[1..], out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// The id of a document in a copy, by its number.
pub fn id(n: u32) -> String {
    format!("{n:08x}")
}

/// What was looked up lately.
#[derive(Default)]
struct Recent {
    l: HashMap<String, (u64, usize, Arc<Vec<Value>>)>,
    bytes: usize,
    clock: u64,
}

/// No more than this is kept for one policy.
const MANY: usize = 1000;
const BYTES: usize = 4 << 20;

impl Recent {
    fn get(&mut self, k: &str) -> Option<Arc<Vec<Value>>> {
        self.clock += 1;
        let e = self.l.get_mut(k)?;
        e.0 = self.clock;
        Some(e.2.clone())
    }

    /// Returns how many others had to go.
    fn put(&mut self, k: String, bytes: usize, v: Arc<Vec<Value>>) -> usize {
        let bytes = bytes + k.len() + 100;
        if bytes > BYTES / 16 {
            return 0;
        }
        self.clock += 1;
        self.bytes += bytes;
        if let Some(old) = self.l.insert(k, (self.clock, bytes, v)) {
            self.bytes -= old.1;
        }
        if self.l.len() <= MANY && self.bytes <= BYTES {
            return 0;
        }
        // The half that was used last stays.
        let mut times: Vec<u64> = self.l.values().map(|e| e.0).collect();
        times.sort_unstable();
        let (before, from) = (self.l.len(), times[times.len() / 2]);
        self.l.retain(|_, e| e.0 >= from);
        self.bytes = self.l.values().map(|e| e.1).sum();
        before - self.l.len()
    }
}

/// The documents of a copy one after the other, if they are not too long.
#[derive(Default)]
struct Texts {
    all: String,
    ends: Vec<usize>,
}

impl Texts {
    fn get(&self, n: u32) -> Option<&str> {
        let n = n as usize;
        let start = if n == 0 { 0 } else { *self.ends.get(n - 1)? };
        self.all.get(start..*self.ends.get(n)?)
    }
}

/// A segment of a copy. Its documents follow each other, because they are written and merged in their order.
struct Part {
    /// The number of the first document.
    first: u32,
    count: u32,
    words: Arc<InvertedIndexReader>,
}

/// The boxes around the shapes of documents, by their numbers.
type Frames = Vec<(u32, Frame)>;

/// What is known about the documents of a copy, wherever they are in its files.
#[derive(Default)]
struct Known {
    ranges: Mutex<Option<Arc<Ranges>>>,
    frames: Mutex<Option<Arc<Frames>>>,
    texts: OnceLock<Option<Texts>>,
    recent: Mutex<Recent>,
}

/// The copy of a policy, as this node looks into it. Its documents have numbers in the order in which they were
/// copied.
pub struct Copy {
    pub idx: Arc<Idx>,
    snap: Snapshot,
    parts: Vec<Part>,
    field: String,
    /// The beginning of all words of the field, as the index has them.
    start: Term,
    /// Of a policy about ranges.
    pub points: Option<(Points, Reader)>,
    /// Of a policy about shapes: the columns with them.
    shapes: Option<String>,
    known: Arc<Known>,
}

/// The copies that this node looked into.
#[derive(Default)]
pub struct Copies {
    l: Mutex<HashMap<String, Arc<Copy>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    gone: AtomicU64,
    /// In microseconds.
    hit_time: AtomicU64,
    miss_time: AtomicU64,
}

impl Copies {
    /// The copy that a policy uses now.
    pub fn get(&self, e: &Engine, policy: &str) -> Result<Arc<Copy>> {
        let none = || bad(format!("no enrich index exists for policy with name [{policy}]"));
        let idx = current(e, policy).ok_or_else(none)?;
        // After a start, some of its documents may not be searchable yet.
        idx.refresh()?;
        let old = self.l.lock().get(policy).filter(|c| c.idx.uuid == idx.uuid).cloned();
        if let Some(c) = &old {
            // In a cluster its pieces are merged after it is in use.
            if c.is_same(&idx.snapshot()) {
                return Ok(c.clone());
            }
        }
        let c = Arc::new(Copy::open(e, idx, old.map(|c| c.known.clone()).unwrap_or_default())?);
        self.l.lock().insert(policy.into(), c.clone());
        Ok(c)
    }

    /// Lets go of the files of a copy.
    fn forget(&self, policy: &str) {
        self.l.lock().remove(policy);
    }

    /// Lets go of all of them, because the indices are others now.
    pub fn clear(&self) {
        self.l.lock().clear();
    }

    pub fn stats(&self, node: &str) -> Value {
        let l = self.l.lock();
        let (count, size) = l.values().fold((0, 0), |s, c| {
            let r = c.known.recent.lock();
            let (n, bytes) = match c.known.texts.get() {
                Some(Some(t)) => (t.ends.len(), t.all.len() + 8 * t.ends.len()),
                _ => (r.l.len(), r.bytes),
            };
            (s.0 + n, s.1 + bytes)
        });
        let n = |a: &AtomicU64| a.load(Relaxed);
        json!({
            "node_id": node, "count": count, "hits": n(&self.hits), "misses": n(&self.misses),
            "evictions": n(&self.gone), "hits_time_in_millis": n(&self.hit_time) / 1000,
            "misses_time_in_millis": n(&self.miss_time) / 1000, "size_in_bytes": size,
        })
    }

    pub fn searches(&self) -> u64 {
        self.misses.load(Relaxed)
    }
}

impl Copy {
    fn open(e: &Engine, idx: Arc<Idx>, known: Arc<Known>) -> Result<Copy> {
        // What the copy says, because a policy that came out of a snapshot may be another one.
        let m = idx.mapping.read();
        let field = m.to_json()["_meta"]["enrich_match_field"].as_str().unwrap_or_default().to_string();
        let points = Points::of(&m, &field).map(|p| (p.clone(), p.reader()));
        let (start, shape) = match m.resolve(&field) {
            Target::Keyword(p) => (p, None),
            Target::Shape(p) => (field.clone(), Some(p)),
            _ => (field.clone(), None),
        };
        drop(m);
        let snap = search::snapshot(e, vec![idx.clone()], &Routes::default())?;
        let words = idx.fields.keyword;
        let part = |r: &SegmentReader| -> Result<Part> {
            let count = r.max_doc();
            let Col::I(c) = Col::open(r, &Target::Long(SEQ_NO.into()))? else {
                anyhow::bail!("documents of {} have no numbers", idx.name);
            };
            let first = c.first(0).unwrap_or(0);
            if (0..count).any(|d| c.first(d) != Some(first + i64::from(d))) {
                anyhow::bail!("{} is damaged, execute the policy again", idx.name);
            }
            Ok(Part { first: u32::try_from(first)?, count, words: r.inverted_index(words)? })
        };
        let parts = match snap.place(0) {
            Some(p) => p.searcher.segment_readers().iter().map(part).collect::<Result<_>>()?,
            None => vec![],
        };
        let start = str_term(words, &start, "");
        Ok(Copy { idx, snap, parts, field, start, points, shapes: shape, known })
    }

    fn is_same(&self, s: &Searcher) -> bool {
        let own = self.snap.place(0).map(|p| p.searcher.segment_readers()).unwrap_or_default();
        let is_same = |(a, b): (&SegmentReader, &SegmentReader)| a.segment_id() == b.segment_id();
        own.len() == s.segment_readers().len() && own.iter().zip(s.segment_readers()).all(is_same)
    }

    /// All ranges of the copy, by the numbers of the documents.
    pub fn ranges(&self) -> Result<Arc<Ranges>> {
        let mut r = self.known.ranges.lock();
        if let Some(r) = &*r {
            return Ok(r.clone());
        }
        let Some((_, reader)) = &self.points else { return Ok(Arc::default()) };
        let (all, mut out, mut ends) = (json!({"match_all": {}}), Vec::new(), Vec::new());
        let mut pages = Pages::new(&self.snap, &all, usize::MAX);
        while let Some((_, l)) = pages.next(1000)? {
            for d in l {
                let (doc, mut l) = (serde_json::from_str(&d.source)?, Vec::new());
                values(&doc, &self.field, &mut l);
                l.iter().for_each(|v| reader.ranges(v, &mut ends));
                out.extend(ends.drain(..).map(|e| (e.0, e.1, d.seq as u32)));
            }
        }
        Ok(r.insert(Arc::new(Ranges::new(out))).clone())
    }

    /// The shapes in each of the parts.
    fn drawings(&self) -> Result<Vec<Drawings>> {
        let (Some(p), Some(path)) = (self.snap.place(0), &self.shapes) else { return Ok(vec![]) };
        Ok(p.searcher.segment_readers().iter().map(|r| Drawings::open(r, path)).collect::<Result<_, _>>()?)
    }

    /// The boxes around the shapes of each document.
    fn frames(&self, l: &[Drawings]) -> Arc<Frames> {
        let mut known = self.known.frames.lock();
        known
            .get_or_insert_with(|| {
                let mut out = Vec::new();
                for (p, s) in self.parts.iter().zip(l) {
                    out.extend((0..p.count).map(|d| (p.first + d, s.frame(d))).filter(|f| !f.1.is_empty()));
                }
                Arc::new(out)
            })
            .clone()
    }

    fn drawn(&self, l: &[Drawings], n: u32) -> Drawn {
        let holds = |p: &Part| n.checked_sub(p.first).is_some_and(|d| d < p.count);
        let p = self.parts.iter().position(holds);
        p.map_or_else(Drawn::default, |i| l[i].read(n - self.parts[i].first))
    }

    /// All shapes of the copy, by the numbers of the documents.
    pub fn areas(&self) -> Result<Vec<(u32, Drawn)>> {
        let l = self.drawings()?;
        Ok(self.frames(&l).iter().map(|(n, _)| (*n, self.drawn(&l, *n))).collect())
    }

    /// The numbers of the first documents whose shapes relate to others like this.
    fn related(&self, how: Relation, to: &Asked, max: usize) -> Result<BTreeSet<u32>> {
        let l = self.drawings()?;
        let fits =
            |(n, f): &&(u32, Frame)| to.early(how, f).unwrap_or_else(|| to.answer(how, &self.drawn(&l, *n)));
        Ok(self.frames(&l).iter().filter(fits).map(|f| f.0).take(max).collect())
    }

    /// Every word that the policy looks for, with the numbers of the documents that have it.
    pub fn words(&self) -> Result<Vec<(String, u32)>> {
        let start = self.start.serialized_value_bytes();
        let mut out = Vec::new();
        for p in &self.parts {
            let mut l = p.words.terms().range().ge(start).into_stream()?;
            while l.advance() && l.key().starts_with(start) {
                let word = std::str::from_utf8(&l.key()[start.len()..])?;
                let mut docs = p.words.read_postings_from_terminfo(l.value(), IndexRecordOption::Basic)?;
                while docs.doc() != TERMINATED {
                    out.push((word.to_string(), p.first + docs.doc()));
                    docs.advance();
                }
            }
        }
        Ok(out)
    }

    /// The numbers of the first documents with one of some values.
    fn numbers(&self, l: &[&Value], max: usize) -> Result<BTreeSet<u32>, String> {
        let mut out = BTreeSet::new();
        if let Some((_, reader)) = &self.points {
            let points = l.iter().map(|v| reader.point(v)).collect::<Result<Vec<_>, _>>()?;
            let ranges = self.ranges().map_err(|e| EsError::of(&e).reason)?;
            points.iter().for_each(|p| ranges.around(*p, &mut out));
        } else {
            for v in l {
                let mut t = self.start.clone();
                t.append_bytes(text(v).as_bytes());
                for p in &self.parts {
                    let docs =
                        p.words.read_postings(&t, IndexRecordOption::Basic).map_err(|e| e.to_string())?;
                    let Some(mut docs) = docs else { continue };
                    for _ in 0..max {
                        if docs.doc() == TERMINATED {
                            break;
                        }
                        out.insert(p.first + docs.doc());
                        docs.advance();
                    }
                }
            }
        }
        Ok(out.into_iter().take(max).collect())
    }

    /// All documents, unless they are too long to be kept in memory.
    fn texts(&self) -> Result<Option<&Texts>> {
        if let Some(t) = self.known.texts.get() {
            return Ok(t.as_ref());
        }
        let (all, mut t) = (json!({"match_all": {}}), Texts::default());
        let mut pages = Pages::new(&self.snap, &all, usize::MAX);
        let mut fits = true;
        'pages: while let Some((_, l)) = pages.next(1000)? {
            for d in l {
                t.all.push_str(&d.source);
                fits = d.seq == t.ends.len() as u64 && t.all.len() + 8 * t.ends.len() <= BYTES;
                if !fits {
                    break 'pages;
                }
                t.ends.push(t.all.len());
            }
        }
        t.all.shrink_to_fit();
        Ok(self.known.texts.get_or_init(|| fits.then_some(t)).as_ref())
    }

    /// Reads documents, and says how long they are.
    fn read(&self, l: &BTreeSet<u32>) -> Result<(Vec<Value>, usize)> {
        let place = self.snap.place(0).ok_or_else(|| anyhow::anyhow!("the copy is gone"))?;
        let (mut out, mut bytes) = (Vec::new(), 0);
        for n in l {
            let holds = |p: &Part| n.checked_sub(p.first).is_some_and(|d| d < p.count);
            let Some(ord) = self.parts.iter().position(holds) else { continue };
            let a = DocAddress::new(ord as u32, n - self.parts[ord].first);
            let d = place.row(a)?.source;
            bytes += d.len();
            out.push(serde_json::from_str(&d)?);
        }
        Ok((out, bytes))
    }

    /// The first documents with one of some values, in the order in which they were copied.
    fn find(&self, all: &Copies, v: &Value, how: Relation, max: usize) -> Result<Arc<Vec<Value>>, String> {
        if self.shapes.is_some() {
            let to = Asked::new(&shape::given(v)?)?;
            if how == Relation::Within && to.has_lines() {
                return Err(format!("Field [{}] found an unsupported shape Line", self.field));
            }
            return self.told(all, &format!("{max} {how:?} {v}"), || {
                self.related(how, &to, max).map_err(|e| EsError::of(&e).reason)
            });
        }
        let is_value = |v: &&Value| !matches!(v, Value::Null | Value::Object(_) | Value::Array(_));
        let l: Vec<&Value> = match v {
            Value::Array(a) => a.iter().filter(is_value).collect(),
            v => Some(v).filter(is_value).into_iter().collect(),
        };
        if l.is_empty() {
            return Ok(Arc::default());
        }
        self.told(all, &format!("{max} {v}"), || self.numbers(&l, max))
    }

    /// The documents with some numbers. `key` says what these are the answer to.
    fn told(
        &self,
        all: &Copies,
        key: &str,
        numbers: impl Fn() -> Result<BTreeSet<u32>, String>,
    ) -> Result<Arc<Vec<Value>>, String> {
        let t = Instant::now();
        let time = |to: &AtomicU64| to.fetch_add(t.elapsed().as_micros() as u64, Relaxed);
        let failed = |e: anyhow::Error| EsError::of(&e).reason;
        if let Some(t) = self.texts().map_err(failed)? {
            let l = numbers()?;
            let l = l.iter().filter_map(|n| serde_json::from_str(t.get(*n)?).ok()).collect();
            all.hits.fetch_add(1, Relaxed);
            time(&all.hit_time);
            return Ok(Arc::new(l));
        }
        if let Some(l) = self.known.recent.lock().get(key) {
            all.hits.fetch_add(1, Relaxed);
            time(&all.hit_time);
            return Ok(l);
        }
        let (l, bytes) = self.read(&numbers()?).map_err(failed)?;
        let l = Arc::new(l);
        let gone = self.known.recent.lock().put(key.into(), bytes, l.clone());
        all.misses.fetch_add(1, Relaxed);
        all.gone.fetch_add(gone as u64, Relaxed);
        time(&all.miss_time);
        Ok(l)
    }
}

thread_local! {
    /// See `without`.
    static CLOSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Does something for somebody who may not see what policies copied. Pipelines that would show it fail.
pub fn without<R>(f: impl FnOnce() -> R) -> R {
    struct Open;
    impl Drop for Open {
        fn drop(&mut self) {
            CLOSED.set(false);
        }
    }
    CLOSED.set(true);
    let _open = Open;
    f()
}

/// The processor `enrich` of a pipeline.
pub struct Adder {
    pub engine: Weak<Engine>,
    pub policy: String,
    pub field: Field,
    pub target: Field,
    pub ignore_missing: bool,
    /// Whether what is there already is replaced.
    pub replace: bool,
    pub max: usize,
    /// How the shapes of a policy are to the value.
    pub how: Relation,
}

impl Adder {
    /// Fails if the policy was not executed.
    pub fn check(&self) -> Result<()> {
        let e = self.engine.upgrade().ok_or_else(|| anyhow::anyhow!("no policies here"))?;
        e.copies.get(&e, &self.policy).map(|_| ()).map_err(|e| anyhow::anyhow!(EsError::of(&e).reason))
    }

    /// Adds what was found to a document.
    pub fn run(&self, d: &mut Doc) -> Result<(), Fail> {
        if CLOSED.get() {
            return Err(Fail::arg(format!(
                "what policy [{}] copied is only shown to those with the cluster privilege [monitor_enrich], \
                 [manage_enrich] or [manage_pipeline]",
                self.policy
            )));
        }
        let engine = self.engine.upgrade().ok_or_else(|| Fail::arg("no policies here"))?;
        let v = d.find(&*self.field.at(d)?, self.ignore_missing)?;
        // Nothing is looked for in vain.
        if v.is_null() {
            return Ok(());
        }
        let copy = engine.copies.get(&engine, &self.policy).map_err(|e| Fail::arg(EsError::of(&e).reason))?;
        let found = copy.find(&engine.copies, &v, self.how, self.max).map_err(Fail::arg)?;
        if found.is_empty() {
            return Ok(());
        }
        let to = self.target.at(d)?;
        if !self.replace && d.has(&to) {
            return Ok(());
        }
        let v = if self.max == 1 { found[0].clone() } else { json!(*found) };
        d.set(&to, v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(number("a", ".enrich-a-12"), Some(12));
        assert_eq!(number("a", ".enrich-a-1-12"), None);
        assert_eq!(number("a", ".enrich-a-+12"), None);
        assert_eq!(number("a", ".enrich-a-"), None);
        assert_eq!(number("a", ".enrich-ab-1"), None);
        assert_eq!(origin(".enrich-a-1-12"), Some(("a-1", 12)));
        assert_eq!(origin(".enrich-a"), None);
        for n in ["a.b", ".a", "ä", "a-1", "1"] {
            assert!(check_name(n).is_ok(), "{n}");
        }
        for n in ["A", "a b", "a,b", "a*", "_a", "-a", "a#b", "..", "a:b", &"a".repeat(240)] {
            assert!(check_name(n).is_err(), "{n}");
        }
    }

    #[test]
    fn what_is_in_a_range() {
        let r = Ranges::new(vec![(5, 9, 0), (1, 100, 1), (7, 7, 2), (20, 30, 3), (7, 8, 0)]);
        let at = |p| {
            let mut s = BTreeSet::new();
            r.around(p, &mut s);
            s.into_iter().collect::<Vec<_>>()
        };
        assert_eq!(at(0), [0u32; 0]);
        assert_eq!(at(1), [1]);
        assert_eq!(at(7), [0, 1, 2]);
        assert_eq!(at(10), [1]);
        assert_eq!(at(25), [1, 3]);
        assert_eq!(at(101), [0u32; 0]);
    }

    #[test]
    fn points_of_all_kinds() {
        let r = |ty: &str, format: Option<&str>| {
            Points { ty: ty.into(), format: format.map(Into::into) }.reader()
        };
        let is_in = |r: &Reader, range: Value, v: Value| {
            let mut l = Vec::new();
            r.ranges(&range, &mut l);
            let p = r.point(&v)?;
            Ok::<_, String>(l.iter().any(|x| x.0 <= p && p <= x.1))
        };
        let long = r("long_range", None);
        let big = i64::MAX - 1;
        assert_eq!(is_in(&long, json!({"gte": big}), json!(big)), Ok(true));
        assert_eq!(is_in(&long, json!({"gt": big}), json!(big)), Ok(false));
        assert_eq!(is_in(&long, json!({"lt": 0}), json!("-1")), Ok(true));
        assert!(is_in(&long, json!({"lt": 0}), json!(1.5)).is_err());
        assert!(is_in(&long, json!({"lt": 0}), json!("x")).is_err());
        let real = r("double_range", None);
        assert_eq!(is_in(&real, json!([{"gte": 5}, {"gte": -1.5, "lt": 0}]), json!(-1.5)), Ok(true));
        assert_eq!(is_in(&real, json!({"gte": -1.5, "lt": 0}), json!(0.0)), Ok(false));
        assert_eq!(is_in(&real, json!({"gte": 0, "lt": 1}), json!(-0.0)), Ok(true));
        let ip = r("ip_range", None);
        assert_eq!(is_in(&ip, json!("10.0.0.0/8"), json!("10.255.0.1")), Ok(true));
        assert_eq!(is_in(&ip, json!({"gte": "10.0.0.0", "lt": "10.0.0.9"}), json!("10.0.0.9")), Ok(false));
        assert_eq!(is_in(&ip, json!("2001:db8::/32"), json!("2001:db8::1")), Ok(true));
        let day = r("date_range", Some("dd/MM/yyyy"));
        let january = json!({"gte": "01/01/2026", "lte": "31/01/2026"});
        assert_eq!(is_in(&day, january.clone(), json!("31/01/2026")), Ok(true));
        assert_eq!(is_in(&day, january.clone(), json!("01/02/2026")), Ok(false));
        assert!(is_in(&day, january, json!("2026-01-02")).is_err());
    }

    #[test]
    fn what_is_kept() {
        let mut r = Recent::default();
        for n in 0..MANY {
            assert_eq!(r.put(n.to_string(), 10, Arc::default()), 0);
        }
        assert!(r.get("0").is_some());
        let gone = r.put("x".into(), 10, Arc::default());
        assert_eq!((gone + r.l.len(), r.l.len() <= MANY / 2 + 1), (MANY + 1, true));
        assert!(r.get("0").is_some() && r.get("x").is_some() && r.get("1").is_none());
        assert_eq!(r.bytes, r.l.values().map(|e| e.1).sum::<usize>());
        r.put("large".into(), BYTES, Arc::default());
        assert!(r.get("large").is_none());
    }

    #[test]
    fn fields_in_documents() {
        let d = json!({"a": [{"b": 1}, {"b": [2, 3]}, {"c": 4}], "a.b": 5, "ab": 6});
        let mut l = Vec::new();
        values(&d, "a.b", &mut l);
        assert_eq!(json!(l), json!([1, [2, 3], 5]));
    }
}
