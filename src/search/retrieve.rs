//! `retriever`: how the best documents are found, as a tree.
//!
//! `standard` and `knn` are other ways to write a search body, and become one before anything else looks at it. `rrf`
//! puts several lists of documents together by the places that these have in them. Each of its parts is a search of its
//! own in the same snapshot. One more search shows the result: for that one, the documents are already found, like
//! those with the closest vectors, which are looked for before all others too. So other nodes have nothing new to learn.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::DocAddress;

use super::{
    check_window, closest_everywhere, run_some, showing, texts, Hit, Near, Request, Response, Snapshot,
};
use crate::docs::Failure;
use crate::error::{token, EsError};
use crate::fields::text;
use crate::query::{self, has_none, within};

/// The most vectors that may be looked at.
const MOST: usize = 10_000;
/// What `rank_constant` is if nobody says it.
const CONSTANT: usize = 60;
/// Trees deeper than that are no longer a question.
const DEEP: usize = 20;

/// A part of the tree.
enum Node {
    /// A search of its own, with the keys of a search body.
    Leaf {
        body: Map<String, Value>,
        name: Option<String>,
    },
    Fused(Fusion, Option<String>),
}

/// `rrf`, which puts lists together.
pub struct Fusion {
    parts: Vec<Node>,
    constant: usize,
    /// How many documents of each list count.
    window: usize,
}

fn wrong<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("x_content_parse_exception", m).into())
}

fn bad<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("illegal_argument_exception", m).into())
}

/// The value of an option has the wrong type.
fn odd<T>(kind: &str, k: &str, v: &Value) -> Result<T> {
    wrong(format!("[{kind}] {k} doesn't support values of type: {}", token(v)))
}

/// A whole number that may be a text, and what comes after its point does not count.
fn whole(kind: &str, k: &str, v: &Value) -> Result<usize> {
    let n = match v {
        Value::Number(_) | Value::String(_) => text(v).trim().parse::<f64>().ok(),
        _ => return odd(kind, k, v),
    };
    match n.filter(|n| n.is_finite()) {
        Some(n) if n >= 1e9 => Ok(1_000_000_000),
        // Below 0 is as wrong as 0 is.
        Some(n) => Ok(n.max(0.0) as usize),
        None => wrong(format!("[{kind}] failed to parse field [{k}]")),
    }
}

/// One query or several.
fn filters(kind: &str, v: &Value) -> Result<Vec<Value>> {
    match v {
        Value::Object(_) => Ok(vec![v.clone()]),
        Value::Array(l) => match l.iter().find(|q| !q.is_object()) {
            Some(q) => odd(kind, "filter", q),
            None => Ok(l.clone()),
        },
        _ => odd(kind, "filter", v),
    }
}

/// Checks the options of a search for vectors, and writes them in one way. `size` is how many hits are wanted: in a
/// search body, options that are not there follow from it. A retriever needs all of them.
pub fn vectors(o: &Map<String, Value>, size: Option<usize>) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    for (k, v) in o {
        let v = match (k.as_str(), v) {
            ("field" | "_name", Value::String(_)) => v.clone(),
            ("query_vector", Value::Array(_) | Value::String(_)) => v.clone(),
            ("query_vector", Value::Number(_)) => json!([v]),
            ("k" | "num_candidates", v) => json!(whole("knn", k, v)?),
            ("filter", v) => json!(filters("knn", v)?),
            ("similarity", Value::Number(_)) => v.clone(),
            ("similarity", Value::String(s)) => match s.parse::<f64>() {
                Ok(n) => json!(n),
                Err(_) => return wrong("[knn] failed to parse field [similarity]"),
            },
            ("query_vector_builder", _) => {
                return bad("[knn] needs a [query_vector]: Pudu has no models that could make one")
            }
            ("boost" | "inner_hits", v) if size.is_some() => v.clone(),
            ("min_score", v) if size.is_none() => v.clone(),
            ("field" | "_name" | "query_vector" | "similarity", v) => return odd("knn", k, v),
            _ => return wrong(format!("[knn] unknown field [{k}]")),
        };
        out.insert(k.clone(), v);
    }
    let all: &[&str] = if size.is_some() { &["field"] } else { &["field", "k", "num_candidates"] };
    let missing: Vec<&str> = all.iter().filter(|k| !out.contains_key(**k)).copied().collect();
    if !missing.is_empty() {
        return bad(format!("Required [{}]", missing.join(", ")));
    }
    if !out.contains_key("query_vector") {
        return match size {
            Some(_) => bad("either [query_vector_builder] or [query_vector] must be provided"),
            None => wrong("Failed to build [knn] after last required field arrived: either [query_vector] or [query_vector_builder] must be provided"),
        };
    }
    let n = |k: &str| out.get(k).and_then(Value::as_u64).map(|n| n as usize);
    let (k, wide) = (n("k").or(size.map(|s| s.clamp(1, MOST))).unwrap_or(1), n("num_candidates"));
    if k < 1 {
        return bad("[k] must be greater than 0");
    }
    if wide.is_some_and(|w| w < k) {
        return bad("[num_candidates] cannot be less than [k]");
    }
    if wide.unwrap_or(k) > MOST {
        return bad(format!("[num_candidates] cannot exceed [{MOST}]"));
    }
    out.insert("k".into(), json!(k));
    Ok(out)
}

/// `standard`: a query with what belongs to it.
fn standard(o: &Map<String, Value>, more: &[Value]) -> Result<Node> {
    let (mut body, mut name, mut query, mut own) = (Map::new(), None, None, vec![]);
    for (k, v) in o {
        match (k.as_str(), v) {
            ("query", Value::Object(_)) => query = Some(v.clone()),
            ("filter", v) => own = filters("standard", v)?,
            ("_name", Value::String(s)) => name = Some(s.clone()),
            ("sort", Value::Array(_) | Value::Object(_)) | ("search_after", Value::Array(_)) => {
                body.insert(k.clone(), v.clone());
            }
            ("collapse", Value::Object(_)) => {
                body.insert(k.clone(), v.clone());
            }
            ("min_score", v) => {
                body.insert(k.clone(), json!(score("standard", v)?));
            }
            ("terminate_after", Value::Number(n)) if n.as_i64().is_some_and(|n| n < 0) => {
                return bad("terminateAfter must be > 0")
            }
            ("terminate_after", v) => {
                body.insert(k.clone(), json!(whole("standard", k, v)?));
            }
            ("query" | "_name" | "sort" | "search_after" | "collapse", v) => return odd("standard", k, v),
            _ => return wrong(format!("[standard] unknown field [{k}]")),
        }
    }
    let sorted = body.get("sort").is_some_and(|s| *s != json!([]));
    if body.contains_key("search_after") && !sorted {
        return bad("Sort must contain at least one field.");
    }
    own.extend_from_slice(more);
    let q = match (query, own.is_empty()) {
        (q, true) => q,
        (Some(q), _) => Some(json!({"bool": {"must": [q], "filter": own}})),
        (None, _) => Some(json!({"bool": {"filter": own}})),
    };
    body.extend(q.map(|q| ("query".to_string(), q)));
    Ok(Node::Leaf { body, name })
}

fn score(kind: &str, v: &Value) -> Result<f64> {
    match v {
        Value::Number(_) | Value::String(_) => match text(v).parse::<f64>().ok().filter(|n| n.is_finite()) {
            Some(n) => Ok(n),
            None => wrong(format!("[{kind}] failed to parse field [min_score]")),
        },
        _ => odd(kind, "min_score", v),
    }
}

fn nearest(o: &Map<String, Value>, more: &[Value]) -> Result<Node> {
    let mut k = vectors(o, None)?;
    let mut body = Map::new();
    if let Some(v) = k.shift_remove("min_score") {
        body.insert("min_score".into(), json!(score("knn", &v)?));
    }
    if !more.is_empty() {
        let l = k.entry("filter").or_insert_with(|| json!([]));
        l.as_array_mut().into_iter().for_each(|l| l.extend_from_slice(more));
    }
    let name = k.get("_name").map(text);
    body.insert("knn".into(), Value::Object(k));
    Ok(Node::Leaf { body, name })
}

/// Reads a tree. `size` is how many hits are wanted, and `more` are the filters of what is around it.
fn parse(v: &Value, size: usize, more: &[Value], depth: usize) -> Result<Node> {
    let Some(o) = v.as_object() else {
        return Err(EsError::parsing(format!("Unknown key for a {} in [retriever].", token(v))).into());
    };
    let mut l = o.iter();
    let Some((kind, b)) = l.next() else {
        return Err(EsError::parsing("retriever malformed, empty clause found").into());
    };
    let known = ["standard", "knn", "rrf", "text_similarity_reranker", "rule"];
    if !known.contains(&kind.as_str()) {
        return Err(EsError::parsing(format!("unknown retriever [{kind}]")).into());
    }
    let Some(b) = b.as_object() else {
        let m = format!("[{kind}] retriever malformed, no [START_OBJECT] after retriever name");
        return Err(EsError::parsing(m).into());
    };
    if l.next().is_some() {
        let m = format!("[{kind}] malformed retriever, expected [END_OBJECT] but found [FIELD_NAME]");
        return Err(EsError::parsing(m).into());
    }
    if depth > DEEP {
        return Err(EsError::parsing("retriever is nested too deeply").into());
    }
    match kind.as_str() {
        "standard" => standard(b, more),
        "knn" => nearest(b, more),
        "rrf" => fusion(b, size, more, depth),
        _ => bad(format!("the retriever [{kind}] is not supported, only [standard], [knn] and [rrf] are")),
    }
}

fn fusion(o: &Map<String, Value>, size: usize, more: &[Value], depth: usize) -> Result<Node> {
    let (mut list, mut constant, mut window, mut own, mut name) = (None, CONSTANT, size.max(1), vec![], None);
    for (k, v) in o {
        match (k.as_str(), v) {
            ("retrievers", Value::Array(l)) => list = Some(l),
            ("rank_constant", v) => constant = whole("rrf", k, v)?,
            ("rank_window_size", v) => window = whole("rrf", k, v)?,
            ("filter", v) => own = filters("rrf", v)?,
            ("_name", Value::String(s)) => name = Some(s.clone()),
            ("retrievers" | "_name", v) => return odd("rrf", k, v),
            _ => return wrong(format!("[rrf] unknown field [{k}]")),
        }
    }
    let Some(list) = list else { return bad("Required [retrievers]") };
    if list.is_empty() {
        return bad("[rrf] needs at least one retriever in [retrievers]");
    }
    if constant < 1 {
        return bad("[rank_constant] of [rrf] must be at least [1]");
    }
    if window < size.max(1) {
        return bad(format!(
            "[rank_window_size: {window}] of [rrf] must be at least [size: {size}], and [1]"
        ));
    }
    own.extend_from_slice(more);
    let parts = list.iter().map(|v| parse(v, size, &own, depth + 1)).collect::<Result<Vec<_>>>()?;
    for p in &parts {
        if matches!(p, Node::Leaf { body, .. } if body.contains_key("search_after")) {
            return bad("[search_after] cannot be used in a retriever that is a part of [rrf]");
        }
    }
    Ok(Node::Fused(Fusion { parts, constant, window }, name))
}

/// How many hits a search body wants.
fn size(o: &Map<String, Value>) -> usize {
    o.get("size").and_then(|v| whole("search", "size", v).ok()).unwrap_or(10)
}

/// What `rrf` was before there were retrievers: `rank`, next to a query and searches for vectors.
fn old_form(o: &Map<String, Value>) -> Result<Option<Value>> {
    let Some(r) = o.get("rank").filter(|r| !r.is_null()) else { return Ok(None) };
    let Some(b) = r.as_object().filter(|r| r.len() == 1).and_then(|r| r.get("rrf")?.as_object()) else {
        return Err(EsError::parsing("[rank] only supports [rrf]").into());
    };
    let mut b = b.clone();
    if let Some(n) = b.shift_remove("window_size") {
        b.insert("rank_window_size".into(), n);
    }
    let mut parts = vec![];
    parts.extend(o.get("query").filter(|q| !q.is_null()).map(|q| json!({"standard": {"query": q}})));
    let knn = match o.get("knn") {
        Some(Value::Array(l)) => l.iter().collect(),
        Some(v @ Value::Object(_)) => vec![v],
        _ => vec![],
    };
    for v in knn.into_iter().filter_map(Value::as_object) {
        if v.contains_key("inner_hits") {
            return bad("[inner_hits] of [knn] cannot be used with [rank]");
        }
        let mut v = vectors(v, Some(size(o)))?;
        // Only places count, and this does not change them.
        v.shift_remove("boost");
        let wide = (v["k"].as_u64().unwrap_or(1) * 3 / 2).min(MOST as u64);
        v.entry("num_candidates").or_insert(json!(wide));
        parts.push(json!({ "knn": v }));
    }
    if parts.len() < 2 {
        return bad("[rank] needs a [query] and a [knn], or several [knn]");
    }
    b.insert("retrievers".into(), json!(parts));
    Ok(Some(json!({ "rrf": b })))
}

/// A search body whose `knn` is checked.
fn with_vectors<'b>(o: &Map<String, Value>, b: &'b Value) -> Result<Cow<'b, Value>> {
    let one = |v: &Value| match v {
        Value::Object(k) => Ok(Value::Object(vectors(k, Some(size(o)))?)),
        v => Err(EsError::parsing(format!("Unknown key for a {} in [knn].", token(v))).into()),
    };
    let knn = match o.get("knn") {
        None | Some(Value::Null) => return Ok(Cow::Borrowed(b)),
        Some(Value::Array(l)) => Value::Array(l.iter().map(one).collect::<Result<_>>()?),
        Some(v) => one(v)?,
    };
    let mut o = o.clone();
    o.insert("knn".into(), knn);
    Ok(Cow::Owned(Value::Object(o)))
}

/// Writes a search body with a `retriever` as one without, if that is possible. What is left is `rrf`.
pub fn unfold(b: &Value) -> Result<Cow<'_, Value>> {
    let Some(o) = b.as_object() else { return Ok(Cow::Borrowed(b)) };
    let old = old_form(o)?;
    let Some(r) = old.as_ref().or(o.get("retriever")) else { return with_vectors(o, b) };
    let tree = parse(r, size(o), &[], 0)?;
    let mut out = o.clone();
    out.shift_remove("rank");
    if old.is_some() {
        out.shift_remove("query");
        out.shift_remove("knn");
    }
    let set = |k: &&str| match out.get(*k) {
        None | Some(Value::Null) => false,
        // As if they were not there.
        Some(v) => !(*k == "knn" && *v == json!([]) || *k == "terminate_after" && *v == json!(0)),
    };
    let both = ["query", "knn", "search_after", "terminate_after", "sort", "rescore"];
    let both: Vec<&str> = both.iter().filter(|k| set(k)).copied().collect();
    if !both.is_empty() {
        let (what, both) = (if old.is_some() { "rank" } else { "retriever" }, both.join(", "));
        let m = format!("Validation Failed: 1: cannot specify [{what}] and [{both}];");
        return Err(EsError::bad("action_request_validation_exception", m).into());
    }
    match tree {
        Node::Leaf { body, .. } => {
            out.shift_remove("retriever");
            out.extend(body);
        }
        Node::Fused(..) => {
            out.insert("retriever".into(), r.clone());
        }
    }
    Ok(Cow::Owned(Value::Object(out)))
}

/// What does not go together with `rrf` in a search that `unfold` has seen.
pub fn clash(b: &Value, scroll: bool) -> Option<&'static str> {
    b.get("retriever")?;
    match () {
        _ if scroll => Some("cannot specify [rrf] and [scroll]"),
        _ if b.get("slice").is_some_and(|s| !s.is_null()) => Some("cannot specify [rrf] and [slice]"),
        _ => None,
    }
}

/// Reads what `unfold` has left.
pub fn read(v: &Value, size: usize) -> Result<Arc<Fusion>> {
    match parse(v, size, &[], 0)? {
        Node::Fused(f, _) => Ok(Arc::new(f)),
        Node::Leaf { .. } => {
            Err(EsError::parsing(format!("Unknown key for a {} in [retriever].", token(v))).into())
        }
    }
}

/// Documents that were found before a search.
pub struct Known {
    /// For each `knn` in the request.
    pub near: Vec<Vec<Near>>,
    /// Hits without a score only belong to what is counted.
    pub ranked: bool,
}

type Place = (usize, DocAddress);

fn place(h: &Hit) -> Place {
    (h.index, h.addr)
}

/// What a part of the tree found, the best first.
struct List<'t> {
    hits: Vec<Hit>,
    /// Where each document is in it, from 1 on, and how much it counts there.
    places: HashMap<Place, (usize, f32)>,
    name: Option<&'t str>,
    of: Of<'t>,
}

enum Of<'t> {
    /// A search, which can say why it found something.
    Search(Box<Request>, Value),
    Parts(Vec<List<'t>>, usize),
}

/// What is known after all parts were searched.
#[derive(Default)]
struct Sum {
    /// The queries of all parts.
    queries: Vec<Value>,
    /// The searches for vectors, and what they found.
    knn: Vec<(Value, Vec<Near>)>,
    late: bool,
    /// An answer that was not complete.
    partial: Option<super::Shards>,
}

struct Run<'a> {
    snap: &'a Snapshot,
    req: &'a Request,
    body: &'a Value,
}

impl Run<'_> {
    /// Searches with a leaf as if it was a search body of its own.
    fn leaf(
        &self,
        leaf: &Map<String, Value>,
        window: usize,
        sum: &mut Sum,
    ) -> Result<(Vec<Hit>, Request, Value)> {
        let mut b = leaf.clone();
        for k in ["runtime_mappings", "indices_boost"] {
            b.extend(self.body.get(k).map(|v| (k.to_string(), v.clone())));
        }
        b.insert("size".into(), json!(window));
        b.insert("_source".into(), json!(false));
        // The limits of those who ask are around the query of the whole search.
        let none = has_none(b.get("query"));
        let mut q = within(super::query_in(&b), self.body.get("query"));
        if none && query::limits(&q).0.is_some() {
            query::without_query(&mut q);
        }
        b.insert("query".into(), q);
        let b = Value::Object(b);
        let mut req = Request::parse_at(&b, self.req.now)?;
        req.measure(self.req.profile.as_ref());
        check_window(self.snap, &req)?;
        if let Some(own) = leaf.get("knn") {
            let mut near = closest_everywhere(self.snap, &req, &b)?;
            if let Some(m) = req.min_score {
                near.iter_mut().for_each(|l| l.retain(|n| n.score >= m));
            }
            sum.knn.extend(near.iter().map(|l| (own.clone(), l.clone())));
            req.known = Some(Arc::new(Known { near, ranked: false }));
        } else {
            let q = leaf.get("query").cloned().unwrap_or_else(|| json!({"match_all": {}}));
            sum.queries.push(match leaf.get("min_score") {
                Some(m) => json!({"function_score": {"query": q, "min_score": m}}),
                None => q,
            });
        }
        let (r, hits) = run_some(self.snap, &req, &b, 0)?;
        sum.late |= r.late;
        if sum.partial.is_none() && r.shards.is_partial() {
            sum.partial = Some(r.shards);
        }
        Ok((hits, req, b))
    }

    fn list<'t>(&self, node: &'t Node, window: usize, sum: &mut Sum) -> Result<List<'t>> {
        let (hits, of, name) = match node {
            Node::Leaf { body, name } => {
                let (hits, req, b) = self.leaf(body, window, sum)?;
                (hits, Of::Search(Box::new(req), b), name)
            }
            Node::Fused(f, name) => {
                let (mut hits, parts) = self.fuse(f, sum)?;
                hits.truncate(window);
                (hits, Of::Parts(parts, f.constant), name)
            }
        };
        let places = hits.iter().enumerate().map(|(n, h)| (place(h), (n + 1, h.score.unwrap_or(0.0))));
        Ok(List { places: places.collect(), hits, name: name.as_deref(), of })
    }

    /// Searches with all parts and puts their lists together.
    fn fuse<'t>(&self, f: &'t Fusion, sum: &mut Sum) -> Result<(Vec<Hit>, Vec<List<'t>>)> {
        let parts = f.parts.iter().map(|p| self.list(p, f.window, sum)).collect::<Result<Vec<_>>>()?;
        let mut all: HashMap<Place, Hit> = HashMap::new();
        for h in parts.iter().flat_map(|l| &l.hits) {
            let plain = || Hit { score: Some(0.0), sort: vec![], group: None, extra: vec![], ..h.clone() };
            all.entry(place(h)).or_insert_with(plain);
        }
        let mut hits: Vec<Hit> = all.into_values().collect();
        for h in &mut hits {
            h.score =
                Some(parts.iter().filter_map(|l| Some(share(l.places.get(&place(h))?.0, f.constant))).sum());
        }
        let first = |h: &Hit| (h.index, h.rank, h.addr.doc_id);
        hits.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap().then(first(a).cmp(&first(b))));
        hits.truncate(f.window);
        Ok((hits, parts))
    }
}

/// What a place in one list is worth.
fn share(rank: usize, constant: usize) -> f32 {
    1.0 / (rank + constant) as f32
}

/// Runs a search with `rrf`.
pub fn run(
    f: &Fusion,
    snap: &Snapshot,
    req: &Request,
    body: &Value,
    first: usize,
) -> Result<(Response, Vec<Hit>)> {
    let t0 = Instant::now();
    let mut sum = Sum::default();
    let (hits, parts) = Run { snap, req, body }.fuse(f, &mut sum)?;

    // All that the parts matched is counted, but only what has a place is shown.
    let mut b = body.as_object().cloned().unwrap_or_default();
    b.shift_remove("retriever");
    b.shift_remove("indices_boost");
    let q = match sum.queries.is_empty() {
        true => json!({"match_none": {}}),
        false => json!({"constant_score": {"filter": {"bool": {"should": sum.queries}}, "boost": 0}}),
    };
    b.insert("query".into(), within(q, body.get("query")));
    let (mut knn, mut near) = (Vec::new(), Vec::new());
    for (mut k, l) in sum.knn {
        k["boost"] = json!(0);
        knn.push(k);
        near.push(l);
    }
    knn.push(json!({"field": "", "query_vector": [], "k": hits.len().max(1)}));
    near.push(hits.iter().map(Near::of).collect());
    b.insert("knn".into(), json!(knn));
    let b = Value::Object(b);
    let mut last = Request::parse_at(&b, req.now)?;
    last.measure(req.profile.as_ref());
    last.known = Some(Arc::new(Known { near, ranked: true }));
    let (mut r, left) = run_some(snap, &last, &b, first)?;
    if req.explain {
        explain(snap, &mut r, (&parts, f.constant))?;
    }
    r.took = t0.elapsed().as_millis();
    r.late |= sum.late;
    if let Some(s) = sum.partial.filter(|_| !r.shards.is_partial()) {
        r.shards = s;
    }
    Ok((r, left))
}

/// Says for each hit what places it had.
fn explain(snap: &Snapshot, r: &mut Response, (parts, constant): (&[List<'_>], usize)) -> Result<()> {
    // One of a node that is gone is not shown, and then it is not clear which these are.
    if r.places.len() != r.hits.len() {
        return Ok(());
    }
    let places: Vec<Place> = r.places.iter().map(place).collect();
    for (text, (_, why)) in r.hits.iter_mut().zip(fused(snap, parts, constant, &places)?) {
        let mut v: Map<String, Value> = serde_json::from_str(text)?;
        v.insert("_explanation".into(), why);
        *text = Value::Object(v).to_string();
    }
    Ok(())
}

/// The score of each document and where it comes from.
fn fused(snap: &Snapshot, parts: &[List<'_>], constant: usize, of: &[Place]) -> Result<Vec<(f32, Value)>> {
    let below = parts.iter().map(|l| reasons(snap, l, of)).collect::<Result<Vec<_>>>()?;
    let mut out = Vec::with_capacity(of.len());
    for (n, p) in of.iter().enumerate() {
        let (mut all, mut ranks, mut details) = (0.0, vec![], vec![]);
        for (i, l) in parts.iter().enumerate() {
            let which = l.name.map_or_else(|| format!("at index [{i}]"), |n| format!("[{n}]"));
            let Some((rank, _)) = l.places.get(p) else {
                ranks.push(0);
                let m = format!("rrf score: [0], not found in query {which}");
                details.push(json!({"value": 0, "description": m, "details": []}));
                continue;
            };
            let s = share(*rank, constant);
            all += s;
            ranks.push(*rank);
            let m = format!(
                "rrf score: [{s}], for rank [{rank}] in query {which} computed as [1 / ({rank} + {constant})]"
            );
            details.push(json!({"value": rank, "description": m, "details": [below[i][n]]}));
        }
        let m = format!(
            "rrf score: [{all}] computed for initial ranks {ranks:?} with rankConstant: [{constant}] as sum of [1 / (rank + rankConstant)] for each query"
        );
        out.push((all, json!({"value": crate::fields::score_of(all), "description": m, "details": details})));
    }
    Ok(out)
}

/// Why a list has each of these documents. `null` for those that it does not have.
fn reasons(snap: &Snapshot, l: &List<'_>, of: &[Place]) -> Result<Vec<Value>> {
    let (req, body) = match &l.of {
        Of::Parts(parts, constant) => {
            return Ok(fused(snap, parts, *constant, of)?.into_iter().map(|x| x.1).collect())
        }
        Of::Search(req, body) => (req, body),
    };
    let own: Vec<Hit> = l.hits.iter().filter(|h| of.contains(&place(h))).cloned().collect();
    let mut b = body.clone();
    b["explain"] = json!(true);
    let mut ask = Request::parse_at(&b, req.now)?;
    ask.known.clone_from(&req.known);
    let failure = Failure::new(ask.hides());
    let shown = showing(snap, &ask, &own, &failure)?;
    let mut visit = snap.far.as_ref().map(crate::shards::read::Far::visit);
    let (l, _taken) = texts(snap, &ask, &b.to_string(), &mut visit, &shown, &own)?;
    failure.check()?;
    let mut out = vec![Value::Null; of.len()];
    if l.len() == own.len() {
        for (h, text) in own.iter().zip(l) {
            let mut v: Value = serde_json::from_str(&text)?;
            for (o, _) in out.iter_mut().zip(of).filter(|(_, p)| **p == place(h)) {
                *o = v["_explanation"].take();
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn why(v: Value) -> String {
        match unfold(&v) {
            Ok(b) => panic!("{b}"),
            Err(e) => EsError::of(&e).reason,
        }
    }

    #[test]
    fn other_ways_to_write_a_body() {
        let (q, f) = (json!({"match": {"t": "a"}}), json!({"term": {"n": 1}}));
        let knn = json!({"field": "v", "query_vector": 3, "k": "2", "num_candidates": 5.5});
        let plain = json!({"field": "v", "query_vector": [3], "k": 2, "num_candidates": 5});
        for (r, want) in [
            (json!({"standard": {}}), json!({"size": 3, "min_score": 1})),
            (
                json!({"standard": {"query": q, "min_score": "0.5"}}),
                json!({"size": 3, "min_score": 0.5, "query": q}),
            ),
            (
                json!({"standard": {"query": q, "filter": f, "sort": ["n"], "_name": "x"}}),
                json!({"size": 3, "min_score": 1, "sort": ["n"], "query": {"bool": {"must": [q], "filter": [f]}}}),
            ),
            (
                json!({"standard": {"filter": [f, q]}}),
                json!({"size": 3, "min_score": 1, "query": {"bool": {"filter": [f, q]}}}),
            ),
            (json!({"knn": knn}), json!({"size": 3, "min_score": 1, "knn": plain})),
        ] {
            let b = json!({"size": 3, "min_score": 1, "retriever": r});
            assert_eq!(*unfold(&b).unwrap(), want, "{r}");
        }
        let b = json!({ "query": q });
        assert!(matches!(unfold(&b).unwrap(), Cow::Borrowed(_)));
        let b = json!({"query": q, "knn": [knn]});
        assert_eq!(*unfold(&b).unwrap(), json!({"query": q, "knn": [plain]}));
    }

    #[test]
    fn mistakes() {
        let s = json!({"standard": {}});
        for (r, m) in [
            (json!(null), "Unknown key for a VALUE_NULL in [retriever]."),
            (json!({}), "retriever malformed, empty clause found"),
            (json!({"foo": {}}), "unknown retriever [foo]"),
            (
                json!({"standard": []}),
                "[standard] retriever malformed, no [START_OBJECT] after retriever name",
            ),
            (json!({"standard": {"foo": 1}}), "[standard] unknown field [foo]"),
            (
                json!({"standard": {"query": null}}),
                "[standard] query doesn't support values of type: VALUE_NULL",
            ),
            (
                json!({"standard": {"filter": ["x"]}}),
                "[standard] filter doesn't support values of type: VALUE_STRING",
            ),
            (json!({"standard": {"search_after": [1]}}), "Sort must contain at least one field."),
            (json!({"standard": {"min_score": "x"}}), "[standard] failed to parse field [min_score]"),
            (json!({"knn": {"field": "v", "query_vector": [1]}}), "Required [k, num_candidates]"),
            (json!({"rrf": {}}), "Required [retrievers]"),
            (json!({"rrf": {"retrievers": []}}), "[rrf] needs at least one retriever in [retrievers]"),
            (
                json!({"rrf": {"retrievers": [s, s], "rank_constant": 0}}),
                "[rank_constant] of [rrf] must be at least [1]",
            ),
            (
                json!({"rrf": {"retrievers": [s, s], "rank_window_size": 9}}),
                "[rank_window_size: 9] of [rrf] must be at least [size: 10], and [1]",
            ),
            (json!({"rrf": {"retrievers": [s, s], "sort": []}}), "[rrf] unknown field [sort]"),
        ] {
            assert_eq!(why(json!({"retriever": r})), m, "{r}");
        }
        let b = json!({"retriever": s, "query": {}, "sort": ["n"], "knn": []});
        assert_eq!(why(b), "Validation Failed: 1: cannot specify [retriever] and [query, sort];");
        let mut deep = s.clone();
        for _ in 0..DEEP + 2 {
            deep = json!({"rrf": {"retrievers": [deep]}});
        }
        assert_eq!(why(json!({ "retriever": deep })), "retriever is nested too deeply");
    }

    #[test]
    fn the_old_form() {
        let (q, v) =
            (json!({"match_all": {}}), json!({"field": "v", "query_vector": [1], "k": 4, "boost": 2}));
        let b = json!({"size": 2, "query": q, "knn": v, "rank": {"rrf": {"window_size": 7}}});
        let knn = json!({"field": "v", "query_vector": [1], "k": 4, "num_candidates": 6});
        let rrf = json!({"rank_window_size": 7, "retrievers": [{"standard": {"query": q}}, {"knn": knn}]});
        assert_eq!(*unfold(&b).unwrap(), json!({"size": 2, "retriever": {"rrf": rrf}}));
        assert_eq!(
            why(json!({"query": q, "rank": {"rrf": {}}})),
            "[rank] needs a [query] and a [knn], or several [knn]"
        );
    }
}
