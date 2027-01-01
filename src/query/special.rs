//! `pinned`, which puts some documents before all others, and `terms_set`, where each document says how many of the
//! words it has to have.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::{Score, SegmentReader};

use super::text::least_of;
use super::{only, perr, text, Ctx};
use crate::columns::Col;
use crate::docs::{DocHost, Program};
use crate::error::{token, EsError};
use crate::mapping::Target;
use crate::scan::{Judge, Picks, Rescore};
use crate::score::covering::{Covering, Least, OpenLeast};
use crate::score::{Boosted, Constant, DisMax, Q};

/// Scores up to this one are for documents that are not pinned.
const ORGANIC: Score = 1.701_411_8e38; // 2^127
/// The bits of the score of the last pinned document. Each one before it has the next higher number.
const LAST: u32 = 0x7f00_0002;
const MOST_PINNED: usize = 100;

fn refused<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("query_shard_exception", m).into())
}

impl Ctx<'_> {
    pub fn pinned(&self, b: &Value, depth: usize) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return perr("[pinned] query malformed, no start_object after query name");
        };
        // The index, if it matters, and the id.
        let mut wanted: Vec<(Option<&str>, String)> = Vec::new();
        let id = |v: &Value| match v {
            Value::String(_) | Value::Number(_) => Ok(text(v)),
            v => perr(format!("[pinned] ids doesn't support values of type: {}", token(v))),
        };
        for (k, v) in o {
            match (k.as_str(), v) {
                ("organic" | "boost" | "_name", _) => {}
                ("ids" | "docs", _) if o.contains_key("ids") && o.contains_key("docs") => {
                    return perr("[pinned] needs either [ids] or [docs], not both")
                }
                ("ids", Value::Array(l)) => {
                    for v in l {
                        wanted.push((None, id(v)?));
                    }
                }
                ("ids", v) => wanted.push((None, id(v)?)),
                ("docs", Value::Array(l)) => {
                    for d in l {
                        let of = |k: &str| d.get(k).filter(|v| v.is_string() || v.is_number());
                        let known =
                            d.as_object().is_some_and(|o| o.keys().all(|k| k == "_id" || k == "_index"));
                        let (Some(id), true) = (of("_id"), known) else {
                            return perr("[pinned] failed to parse field [docs]: each needs an [_id], and may have an [_index]");
                        };
                        wanted.push((of("_index").and_then(Value::as_str), text(id)));
                    }
                }
                ("docs", v) => {
                    return perr(format!("[pinned] docs doesn't support values of type: {}", token(v)))
                }
                _ => return perr(format!("[pinned] unknown field [{k}]")),
            }
        }
        let Some(organic) = o.get("organic") else { return perr("Required [organic]") };
        if !o.contains_key("ids") && !o.contains_key("docs") {
            return perr("[pinned] requires [ids] or [docs]");
        }
        if wanted.len() > MOST_PINNED {
            return perr(format!("[pinned] can have {MOST_PINNED} documents, not {}", wanted.len()));
        }
        if let Some((_, id)) =
            (1..wanted.len()).find(|i| wanted[..*i].contains(&wanted[*i])).map(|i| &wanted[i])
        {
            return perr(format!("[pinned] has the document [{id}] twice"));
        }
        let organic = self.parse_at(organic, depth + 1)?;
        // A boost of everything also comes before the limit.
        let judge = |_: &SegmentReader| Ok(Box::new(|_, s: Score| Some(s.min(ORGANIC))) as Judge);
        let told = self.judged("CappedScore(", || ")".into(), None, |_, _, _| Ok(("capped:".into(), vec![])));
        let told = told.map(Arc::new);
        let picks = Picks::All;
        let mut all: Vec<Q> =
            vec![Box::new(Rescore { inner: organic, judge: Arc::new(judge), picks, under: true, told })];
        for (n, (index, id)) in wanted.iter().rev().enumerate() {
            let mut q = json!({"ids": {"values": [id]}});
            if let Some(i) = index {
                q = json!({"bool": {"filter": [q, {"term": {"_index": i}}]}});
            }
            let score = Score::from_bits(LAST + n as u32);
            let q = Boosted(Box::new(Constant(self.parse_at(&q, depth + 1)?)), score);
            all.push(self.said(Box::new(q), || format!("ConstantScore(_id:({id}))")));
        }
        Ok(Box::new(DisMax { list: all, tie: 0.0 }))
    }

    pub fn terms_set(&self, b: &Value, depth: usize) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return perr("[terms_set] query malformed, no start_object after query name");
        };
        let mut o = o.iter();
        let (f, v) = match (o.next(), o.next()) {
            (Some(x), None) => x,
            (Some(_), Some(_)) => return perr("[terms_set] unknown token [FIELD_NAME]"),
            (None, _) => return perr("[terms_set] unknown token [END_OBJECT]"),
        };
        let Some(o) = v.as_object() else {
            return perr(format!("[terms_set] unknown token [{}]", token(v)));
        };
        const HOW: [&str; 3] =
            ["minimum_should_match", "minimum_should_match_field", "minimum_should_match_script"];
        only("terms_set", Some(o), &[&["terms", "boost", "_name"][..], &HOW].concat())?;
        let words = match o.get("terms") {
            None => &vec![],
            Some(Value::Array(l)) => l,
            Some(_) => return perr("[terms_set] query does not support [terms]"),
        };
        if words.iter().any(Value::is_null) {
            return perr("No value specified for terms query");
        }
        let how: Vec<_> =
            HOW.iter().filter_map(|k| Some((*k, o.get(*k).filter(|v| !v.is_null())?))).collect();
        let least = match how[..] {
            [] => return refused("failed to create query: No minimum should match has been specified"),
            [(k, v)] => self.least(k, v, words.len())?,
            _ => {
                let m = "A field or value has already been specified. Cannot specify both a script and a field or value";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        };
        self.spend(words.len())?;
        let mut list = Vec::with_capacity(words.len());
        for w in words {
            list.push(self.parse_at(&json!({"term": {f: {"value": w}}}), depth + 1)?);
        }
        Ok(Box::new(Covering { list, least }))
    }

    /// How many of `n` words a document has to have: a number, the name of a field or a script.
    fn least(&self, how: &str, v: &Value, n: usize) -> Result<OpenLeast> {
        match how {
            "minimum_should_match" => {
                let least = least_of(&text(v), n)? as i64;
                Ok(Arc::new(move |_| Ok(Box::new(move |_| Some(least)) as Least)))
            }
            "minimum_should_match_field" => {
                let f = text(v);
                let target = match self.resolve(&f) {
                    t @ (Target::Long(_) | Target::Double(_) | Target::Date(_)) => t,
                    Target::Unmapped => {
                        return refused(format!("failed to find minimum_should_match field [{f}]"))
                    }
                    _ => {
                        return refused(format!(
                            "failed to create query: the minimum_should_match field [{f}] is not a number"
                        ))
                    }
                };
                Ok(Arc::new(move |r| {
                    let c = Col::open(r, &target)?;
                    Ok(Box::new(move |d| {
                        let mut least: Option<f64> = None;
                        c.each_number(&[d], |_, raw| {
                            let v = c.as_f64(raw);
                            least = Some(least.map_or(v, |l| l.min(v)));
                        });
                        least.map(|v| v as i64)
                    }))
                }))
            }
            _ => {
                let mut script = match v {
                    Value::String(s) => Map::from_iter([("source".to_string(), json!(s))]),
                    Value::Object(o) => o.clone(),
                    v => return perr(format!("[terms_set] unknown token [{}]", token(v))),
                };
                let params = script.entry("params").or_insert_with(|| json!({}));
                if let Some(p) = params.as_object_mut() {
                    p.insert("num_terms".into(), json!(n));
                }
                let p = Program::new(&Value::Object(script))?;
                let (env, failure, known) = (self.env(), self.failure.clone(), self.known(true));
                Ok(Arc::new(move |r| {
                    let (h, failure) = (DocHost::new(env.clone(), r, Some(&p)), failure.clone());
                    let known = known.as_ref().map(|k| k(r)).transpose()?;
                    Ok(Box::new(move |d| {
                        if known.as_ref().is_some_and(|k| !k(d)) {
                            return None;
                        }
                        let v = h.run(d)?;
                        if v.num().is_none() {
                            failure.set(format!(
                                "minimum_should_match_script has to return a number, not {}",
                                v.json()
                            ));
                        }
                        v.num().map(|n| n as i64)
                    }))
                }))
            }
        }
    }
}
