//! `collapse`: of all hits with the same value, only the best is shown. The others can be shown with it.

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::named::SCORES;
use super::partial::Broken;
use super::{run_telling, Hit, Request, Snapshot, SortVal, MAX_WINDOW};
use crate::error::{token, EsError};
use crate::fields::text;
use crate::query::{limited, INNER_HITS};
use crate::room::Taken;

pub struct Collapse {
    pub field: String,
    /// What to show of all with the same value: a name, and the options of a search.
    inner: Vec<(String, Map<String, Value>)>,
}

fn wrong<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("x_content_parse_exception", m).into())
}

impl Collapse {
    pub fn parse(v: &Value) -> Result<Collapse> {
        let Some(o) = v.as_object() else {
            return Err(EsError::parsing(format!("Unknown key for a {} in [collapse].", token(v))).into());
        };
        let (mut field, mut inner) = (None, Vec::new());
        for (k, v) in o {
            match (k.as_str(), v) {
                ("field", Value::String(f)) => field = Some(f.clone()),
                ("max_concurrent_group_searches", Value::Number(_)) => {}
                ("inner_hits", Value::Object(o)) => inner.push(o),
                ("inner_hits", Value::Array(l)) if l.iter().all(Value::is_object) => {
                    inner.extend(l.iter().filter_map(Value::as_object));
                }
                ("field" | "max_concurrent_group_searches" | "inner_hits", v) => {
                    return wrong(format!("[collapse] {k} doesn't support values of type: {}", token(v)))
                }
                _ => return wrong(format!("[collapse] unknown field [{k}]")),
            }
        }
        let Some(field) = field else { return wrong("[collapse] requires a [field]") };
        let mut out: Vec<(String, Map<String, Value>)> = Vec::new();
        for o in inner {
            let mut o = o.clone();
            let Some(name) = o.remove("name").filter(|n| !n.is_null()).map(|n| text(&n)) else {
                return wrong("[collapse] failed to parse field [inner_hits]: inner_hits must have a [name]");
            };
            if out.iter().any(|x| x.0 == name) {
                return wrong(format!(
                    "[collapse] failed to parse field [inner_hits]: [inner_hits] already contains an entry for \
                     key [{name}]"
                ));
            }
            let known = |k: &str| INNER_HITS.contains(&k) || k == "collapse";
            if let Some(k) = o.keys().find(|k| !known(k)) {
                return wrong(format!("[inner_hits] unknown field [{k}]"));
            }
            if o.get("collapse").is_some_and(|c| c.get("inner_hits").is_some()) {
                return wrong(
                    "[inner_hits] failed to parse field [collapse]: it cannot have [inner_hits] again",
                );
            }
            o.remove("ignore_unmapped");
            o.entry("size").or_insert(json!(3));
            Request::parse(&Value::Object(o.clone()))?.within(MAX_WINDOW)?;
            out.push((name, o));
        }
        Ok(Collapse { field, inner: out })
    }

    /// Puts the others with the same value into the hits, which are texts. The request is given with its body.
    /// Returns the indices that could not be asked for the others.
    pub fn expand(
        &self,
        snap: &Snapshot,
        (req, of): (&Request, &Value),
        page: &[Hit],
        hits: &mut [String],
        taken: &mut Taken,
    ) -> Result<Broken> {
        let mut broken = Broken::default();
        if self.inner.is_empty() || page.len() != hits.len() {
            return Ok(broken);
        }
        let ranked = req.known.as_ref().is_some_and(|k| k.ranked);
        for (h, text) in page.iter().zip(hits) {
            let mut b = Map::new();
            match h.group.as_ref().filter(|g| !matches!(g, SortVal::Null)) {
                Some(g) => b.insert("filter".into(), json!([{"term": {&self.field: g.json()}}])),
                None => b.insert("must_not".into(), json!([{"exists": {"field": self.field}}])),
            };
            // Without a query, nothing counts.
            if !crate::query::has_none(of.get("query")) && !ranked {
                b.insert("must".into(), req.query.clone());
            }
            if let Some(f) = &req.post_filter {
                let l = b.entry("filter").or_insert_with(|| json!([]));
                l.as_array_mut().unwrap().push(f.clone());
            }
            let group = json!({ "bool": b });
            let mut base = Map::new();
            if ranked {
                // The same documents have the same scores again, and only those of the group are shown.
                base.extend(["query", "knn"].map(|k| (k.to_string(), of[k].clone())));
                base.insert("post_filter".into(), group);
            } else {
                let q = req.only.as_ref().map_or_else(|| group.clone(), |o| limited(group.clone(), o));
                base.insert("query".into(), q);
            }
            let mut found = Map::new();
            for (name, options) in &self.inner {
                let mut body = options.clone();
                body.extend(base.clone());
                for k in ["runtime_mappings", SCORES] {
                    body.extend(of.get(k).map(|v| (k.to_string(), v.clone())));
                }
                let body = Value::Object(body);
                let mut ask = Request::parse_at(&body, req.now)?;
                ask.known = req.known.clone().filter(|_| ranked);
                let (r, not) = run_telling(snap, &ask, &body)?;
                broken.extend(not);
                found.insert(name.clone(), r.inner()?);
            }
            let before = text.len();
            put(text, found)?;
            taken.add(text.len().saturating_sub(before))?;
        }
        Ok(broken)
    }
}

/// Adds hits to one that is a text, and may have objects of `nested` fields already.
fn put(hit: &mut String, mut found: Map<String, Value>) -> Result<()> {
    if hit.contains("\"inner_hits\":") {
        let mut v: Map<String, Value> = serde_json::from_str(hit)?;
        if let Some(Value::Object(o)) = v.shift_remove("inner_hits") {
            for (k, x) in o {
                found.entry(k).or_insert(x);
            }
            v.insert("inner_hits".into(), Value::Object(found));
            *hit = Value::Object(v).to_string();
            return Ok(());
        }
    }
    hit.pop();
    hit.push_str(&format!(",\"inner_hits\":{}}}", Value::Object(found)));
    Ok(())
}
