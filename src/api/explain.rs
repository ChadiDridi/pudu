//! Requests about queries and fields instead of documents: why a document counts what it does, whether a query is
//! right, and which values of a field begin with something.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::security::limited;
use super::{ok, with, App, Asked, Call, Reply};
use crate::error::{token, EsError};
use crate::mapping::Target;
use crate::query::why::ABOUT;
use crate::search::{self, Request};
use crate::storage::{Idx, Resolved, Routes};

/// More values are not shown at once.
const MOST_TERMS: usize = 10_000;
/// How long to look for them unless something else is asked for, and at most, in milliseconds.
const PATIENCE: (i64, i64) = (1000, 60_000);

fn invalid(m: &str) -> anyhow::Error {
    EsError::bad("action_request_validation_exception", format!("Validation Failed: 1: {m};")).into()
}

/// Fails if a request about a query is about something else as well.
fn only_query(b: &Value) -> Result<()> {
    match b.as_object().and_then(|o| o.keys().find(|k| *k != "query")) {
        Some(k) => Err(EsError::parsing(format!("request does not support [{k}]")).into()),
        None => Ok(()),
    }
}

/// Whether an error is about how something is written, which is the same for every index.
fn is_general(e: &EsError) -> bool {
    e.status == 400 && matches!(e.kind, "parsing_exception" | "x_content_parse_exception")
}

impl Call<'_> {
    pub(super) fn explain(&self, app: &App, index: &str, id: &str) -> Result<Reply> {
        let b = self.query_body(app)?;
        only_query(&b)?;
        let Some(q) = b.get("query").filter(|q| !q.is_null()) else {
            return Err(invalid("query is missing"));
        };
        let Resolved { mut list, sights, .. } = self.look(app, index)?;
        let Some(idx) = list.pop().filter(|_| list.is_empty()) else {
            return Err(EsError::index_not_found(index).into());
        };
        let routing = Self::routing_of(app, index, &idx, id, self.param("routing"))?;
        let at = Routes::to(idx.place_of(id, routing.as_deref()));
        let asked = Asked { idx: idx.clone(), id, routing, sights: sights.clone() };
        let Some(doc) = self.docs(app, &[asked])?.remove(0) else {
            return with(404, json!({"_index": idx.name, "_id": id, "matched": false}));
        };
        let b = json!({
            "query": {ABOUT: {"id": id, "query": q}}, "size": 1, "_source": false, "explain": true,
        });
        let b = limited(&b, sights.as_ref());
        let snap = search::snapshot(&app.engine, vec![idx.clone()], &at)?;
        let r = search::run(&snap, &Request::parse(&b)?, &b)?;
        self.partial(&r.shards, None)?;
        let hit = r.hits.first().map(|h| serde_json::from_str::<Value>(h)).transpose()?;
        // It can be gone by now.
        let Some(mut hit) = hit else {
            return with(404, json!({"_index": idx.name, "_id": id, "matched": false}));
        };
        let mut out = json!({"_index": idx.name, "_id": id, "matched": hit["matched"]});
        out["explanation"] = hit["_explanation"].take();
        let source = self.source_param();
        if self.param("stored_fields").is_some() || source.as_ref().is_some_and(|s| s != "false") {
            let stored = self.stored_param();
            let mut get =
                Self::show_doc(&idx, id, Some(doc), &source.or(Some(json!(false))), stored.as_deref())?;
            for k in ["_index", "_id", "_version"] {
                get.as_object_mut().map(|o| o.remove(k));
            }
            out["get"] = get;
        }
        ok(out)
    }

    pub(super) fn validate(&self, app: &App, index: &str) -> Result<Reply> {
        let explain = self.flag("explain") || self.flag("rewrite");
        let general = |e: &EsError| {
            let mut out = json!({"valid": false});
            if explain {
                out["error"] = json!(format!("{}: {}", e.kind, e.reason));
            }
            ok(out)
        };
        let known = self.query_body(app).and_then(|b| only_query(&b).map(|()| b));
        let b = match known {
            Ok(b) => b,
            Err(e) => match e.downcast_ref::<EsError>().filter(|e| is_general(e)) {
                Some(e) => return general(e),
                None => return Err(e),
            },
        };
        let all = json!({"match_all": {}});
        let q = match b.get("query") {
            Some(Value::Null) | None if self.body.is_empty() => &all,
            Some(Value::Null) | None => return Err(invalid("query cannot be null")),
            Some(q) => q,
        };
        let Resolved { list, sights, .. } = self.look(app, index)?;
        let n: usize = list.iter().map(|i| i.spread().0).sum();
        let mut valid = true;
        let mut each = Vec::new();
        for i in &list {
            let mut o = json!({"index": i.name});
            if self.flag("all_shards") {
                o["shard"] = json!(0);
            }
            let only = sights.as_ref().is_some_and(|s| s.get(&i.name) != Some(&Value::Null));
            match search::said(i, q, only) {
                Ok(text) => {
                    o["valid"] = json!(true);
                    o["explanation"] = json!(text);
                }
                Err(e) => {
                    let e = EsError::of(&e);
                    if is_general(&e) {
                        return general(&e);
                    }
                    valid = false;
                    o["valid"] = json!(false);
                    o["error"] = json!(format!("[{}/{}] {}: {}", i.name, i.uuid, e.kind, e.reason));
                }
            }
            each.push(o);
        }
        let mut out = json!({"_shards": {"total": n, "successful": n, "failed": 0}, "valid": valid});
        if explain && !each.is_empty() {
            out["explanations"] = json!(each);
        }
        ok(out)
    }

    pub(super) fn terms_enum(&self, app: &App, index: &str) -> Result<Reply> {
        if self.body.is_empty() {
            let m = "request body or source parameter is required";
            return Err(EsError::bad("parse_exception", m).into());
        }
        let a = Wanted::parse(&self.json()?)?;
        let Resolved { mut list, sights, routes, .. } = self.look(app, index)?;
        if let Some(q) = &a.filter {
            let snap = search::snapshot(&app.engine, list.clone(), &routes)?;
            let q = json!({ "query": q });
            let (n, shards) = search::count_each(&snap, &limited(&q, sights.as_ref())["query"], None)?;
            let mut n = n.into_iter();
            list.retain(|i| n.next() != Some(0) || shards.is_unsure(&i.name));
        }
        let shards: usize = list.iter().map(|i| i.spread().0).sum();
        // Values of different types cannot be looked for together.
        let mut kinds: BTreeMap<String, Vec<Arc<Idx>>> = BTreeMap::new();
        for i in list {
            let kind = a.kind(&i);
            if let Some(k) = kind {
                kinds.entry(k).or_default().push(i);
            }
        }
        let several = kinds.len() > 1;
        let (mut terms, mut seen, mut complete) = (Vec::new(), BTreeSet::new(), a.size <= MOST_TERMS);
        let size = a.size.min(MOST_TERMS);
        for l in kinds.into_values() {
            let snap = search::snapshot(&app.engine, l, &routes)?;
            let b = a.search(size);
            let b = limited(&b, sights.as_ref());
            let r = search::run(&snap, &Request::parse(&b)?, &b)?;
            self.partial(&r.shards, None)?;
            complete &= !r.late;
            let found = r.aggs.unwrap_or_default();
            for t in found["terms"]["buckets"].as_array().into_iter().flatten() {
                let t = crate::fields::text(&t["key"]);
                if seen.insert(t.clone()) {
                    terms.push(t);
                }
            }
        }
        if several {
            terms.sort_unstable();
        }
        terms.truncate(size);
        ok(json!({
            "_shards": {"total": shards, "successful": shards, "failed": 0}, "terms": terms, "complete": complete,
        }))
    }
}

/// What `_terms_enum` is asked for.
struct Wanted {
    field: String,
    start: String,
    size: usize,
    fold: bool,
    after: Option<String>,
    filter: Option<Value>,
    /// In milliseconds.
    timeout: i64,
}

impl Wanted {
    fn parse(b: &Value) -> Result<Wanted> {
        let wrong = |m: String| {
            let m = format!("[terms_enum_request] {m}");
            anyhow::Error::from(EsError::bad("x_content_parse_exception", m))
        };
        let none = Map::new();
        let o = match b {
            Value::Object(o) => o,
            Value::Null => &none,
            _ => return Err(wrong("Expected START_OBJECT".into())),
        };
        let mut out = Wanted {
            field: String::new(),
            start: String::new(),
            size: 10,
            fold: false,
            after: None,
            filter: None,
            timeout: PATIENCE.0,
        };
        let mut named = false;
        for (k, v) in o {
            let no = || wrong(format!("{k} doesn't support values of type: {}", token(v)));
            let word = || v.as_str().map(str::to_string).ok_or_else(no);
            match k.as_str() {
                "field" => (out.field, named) = (word()?, true),
                "string" => out.start = word()?,
                "search_after" => out.after = Some(word()?),
                "size" => {
                    let n = v.as_f64().or_else(|| v.as_str()?.parse().ok()).ok_or_else(no)?;
                    out.size = n.max(1.0) as usize;
                }
                "case_insensitive" => {
                    out.fold = v.as_bool().or_else(|| v.as_str()?.parse().ok()).ok_or_else(no)?;
                }
                "index_filter" => out.filter = Some(v.clone()),
                "timeout" => {
                    let text = word()?;
                    out.timeout = crate::dates::parse_duration(&text).ok_or_else(|| {
                        let m = format!(
                            "failed to parse setting [timeout] with value [{text}] as a time value: unit is \
                             missing or unrecognized"
                        );
                        EsError::bad("illegal_argument_exception", m)
                    })?;
                }
                _ => return Err(wrong(format!("unknown field [{k}]"))),
            }
        }
        if !named {
            return Err(invalid("field cannot be null"));
        }
        if out.timeout > PATIENCE.1 {
            return Err(invalid("Timeout cannot be > 1 minute"));
        }
        Ok(out)
    }

    /// What kind of values the field has in an index. `None` if they cannot be listed.
    fn kind(&self, i: &Idx) -> Option<String> {
        let m = i.mapping.read();
        let name = self.field.as_str();
        // Those that every index has.
        if name.starts_with('_') || m.runtime.contains_key(name) {
            return None;
        }
        let of =
            |t: &str| matches!(t, "keyword" | "constant_keyword" | "version" | "ip").then(|| t.to_string());
        match m.resolve(name) {
            Target::Ip(_) => Some("ip".into()),
            Target::Version(_) => Some("version".into()),
            Target::Index(_) => Some("keyword".into()),
            Target::Keyword(p) => match m.type_name(&p) {
                // The names of what is in it are only known one by one.
                "flattened" if m.real(name) == p => None,
                "object" => Some("keyword".into()),
                // A text that is kept as a whole besides.
                "text" => Some("keyword".into()),
                "flattened" => Some("keyword".into()),
                t => of(t),
            },
            _ => None,
        }
    }

    fn search(&self, size: usize) -> Value {
        let mut start = json!({crate::aggs::START: self.start, "fold": self.fold});
        if let Some(a) = &self.after {
            start["after"] = json!(a);
        }
        json!({
            "size": 0,
            "timeout": format!("{}ms", self.timeout.max(1)),
            "aggs": {"terms": {"terms": {
                "field": self.field, "size": size, "order": {"_key": "asc"}, "include": start,
            }}},
        })
    }
}
