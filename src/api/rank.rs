//! `_rank_eval`: how good searches are. Somebody has rated documents for some questions, and the best that are found
//! for each are compared with that.

use std::collections::HashMap;

use super::template::Filled;
use super::*;
use crate::error::token;
use crate::fields::{is_true, text};

/// How many documents count if nobody says it.
const K: i64 = 10;

/// What is told about the places of good documents, as one number.
enum Metric {
    Precision {
        k: i64,
        good: i64,
        /// Documents that nobody has rated do not count.
        ignore: bool,
    },
    Recall {
        k: i64,
        good: i64,
    },
    First {
        k: i64,
        good: i64,
    },
    Gain {
        k: i64,
        normalize: bool,
        unknown: Option<i64>,
    },
    Cascade {
        k: i64,
        most: i64,
        unknown: Option<i64>,
    },
}

/// Something wrong inside of a field, and why.
fn inside(of: &str, k: &str, why: anyhow::Error) -> anyhow::Error {
    because(format!("[{of}] failed to parse field [{k}]"), why)
}

/// All is there, but it does not go together.
fn built(of: &str, m: impl Into<String>) -> anyhow::Error {
    let why = EsError::bad("illegal_argument_exception", m).into();
    because(format!("Failed to build [{of}] after last required field arrived"), why)
}

fn because(m: String, why: anyhow::Error) -> anyhow::Error {
    let more = Map::from_iter([("caused_by".to_string(), EsError::of(&why).json())]);
    EsError::bad("x_content_parse_exception", m).with(more).into()
}

fn odd(m: String) -> anyhow::Error {
    EsError::bad("x_content_parse_exception", m).into()
}

fn unlike(of: &str, k: &str, v: &Value) -> anyhow::Error {
    odd(format!("[{of}] {k} doesn't support values of type: {}", token(v)))
}

fn unknown(of: &str, k: &str) -> anyhow::Error {
    odd(format!("[{of}] unknown field [{k}]"))
}

/// Fails if not all of some fields are there.
fn required(l: &[(&str, bool)]) -> Result<()> {
    let gone: Vec<&str> = l.iter().filter(|f| !f.1).map(|f| f.0).collect();
    match gone.is_empty() {
        true => Ok(()),
        false => bad(format!("Required [{}]", gone.join(", "))),
    }
}

fn bad<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("illegal_argument_exception", m).into())
}

fn object<'a>(of: &str, v: &'a Value) -> Result<&'a Map<String, Value>> {
    v.as_object().ok_or_else(|| odd(format!("[{of}] Expected START_OBJECT but was: {}", token(v))))
}

/// A whole number. What is behind the point does not count.
fn whole(of: &str, k: &str, v: &Value) -> Result<i64> {
    let n = match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|n| n as i64)),
        Value::String(s) => s.parse().ok().or_else(|| s.parse::<f64>().ok().map(|n| n as i64)),
        _ => return Err(unlike(of, k, v)),
    };
    let n = n.filter(|n| i32::try_from(*n).is_ok());
    let bad = || EsError::bad("number_format_exception", format!("For input string: \"{}\"", text(v)));
    n.ok_or_else(|| inside(of, k, bad().into()))
}

fn string(of: &str, k: &str, v: &Value) -> Result<String> {
    v.as_str().map(str::to_string).ok_or_else(|| unlike(of, k, v))
}

/// One or several of them.
fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice)
}

impl Metric {
    fn read(v: &Value) -> Result<Metric> {
        let o = v.as_object().ok_or_else(|| unlike("rank_eval", "metric", v))?;
        let token = |want: &str, found: &str| {
            let m = format!("Failed to parse object: expecting token of type [{want}] but found [{found}]");
            inside("rank_eval", "metric", EsError::parsing(m).into())
        };
        let Some((name, v)) = o.iter().next() else { return Err(token("FIELD_NAME", "END_OBJECT")) };
        let m = Metric::of(name, v).map_err(|e| inside("rank_eval", "metric", e))?;
        if o.len() > 1 {
            return Err(token("END_OBJECT", "FIELD_NAME"));
        }
        Ok(m)
    }

    fn of(name: &str, v: &Value) -> Result<Metric> {
        let (parser, rest): (&str, &[&str]) = match name {
            "precision" => (name, &["relevant_rating_threshold", "ignore_unlabeled"]),
            "recall" => (name, &["relevant_rating_threshold"]),
            "mean_reciprocal_rank" => ("reciprocal_rank", &["relevant_rating_threshold"]),
            "dcg" => (name, &["normalize", "unknown_doc_rating"]),
            "expected_reciprocal_rank" => (name, &["maximum_relevance", "unknown_doc_rating"]),
            _ => {
                let m = format!("unknown field [{name}]");
                return Err(EsError::bad("named_object_not_found_exception", m).into());
            }
        };
        let (mut k, mut good, mut flag, mut most, mut rating) = (K, 1, false, None, None);
        for (key, v) in object(parser, v)? {
            match key.as_str() {
                "k" => k = whole(parser, key, v)?,
                x if !rest.contains(&x) => return Err(unknown(parser, x)),
                "relevant_rating_threshold" => good = whole(parser, key, v)?,
                "maximum_relevance" => most = Some(whole(parser, key, v)?),
                "unknown_doc_rating" => rating = Some(whole(parser, key, v)?),
                _ if !matches!(v, Value::Bool(_) | Value::String(_)) => return Err(unlike(parser, key, v)),
                _ => {
                    flag = is_true(v).ok_or_else(|| {
                        let m = "as only [true] or [false] are allowed.";
                        let m = format!("Failed to parse value [{}] {m}", text(v));
                        inside(parser, key, EsError::bad("illegal_argument_exception", m).into())
                    })?
                }
            }
        }
        if rest.contains(&"relevant_rating_threshold") {
            if good < 0 {
                let m = "Relevant rating threshold for precision must be positive integer.";
                return Err(built(parser, m));
            }
            if k <= 0 {
                return Err(built(parser, "Window size k must be positive."));
            }
        }
        required(&[("maximum_relevance", most.is_some() || name != "expected_reciprocal_rank")])?;
        Ok(match name {
            "precision" => Metric::Precision { k, good, ignore: flag },
            "recall" => Metric::Recall { k, good },
            "mean_reciprocal_rank" => Metric::First { k, good },
            "dcg" => Metric::Gain { k, normalize: flag, unknown: rating },
            _ => Metric::Cascade { k, most: most.unwrap_or_default(), unknown: rating },
        })
    }

    /// How many documents each search has to find.
    fn window(&self) -> i64 {
        match self {
            Metric::Precision { k, .. }
            | Metric::Recall { k, .. }
            | Metric::First { k, .. }
            | Metric::Gain { k, .. }
            | Metric::Cascade { k, .. } => *k,
        }
    }

    /// The number for one search, and what it is made of. `found` are the ratings of what was found, the best one
    /// first, and `all` those that there are.
    fn rate(&self, found: &[Option<i64>], all: &[i64]) -> (f64, Value) {
        let share = |a: usize, b: usize| if b > 0 { a as f64 / b as f64 } else { 0.0 };
        let unrated = found.iter().filter(|r| r.is_none()).count();
        match self {
            Metric::Precision { good, ignore, .. } => {
                let hits = found.iter().flatten().filter(|r| *r >= good).count();
                let of = if *ignore { found.len() - unrated } else { found.len() };
                let about = json!({"relevant_docs_retrieved": hits, "docs_retrieved": of});
                (share(hits, of), json!({ "precision": about }))
            }
            Metric::Recall { good, .. } => {
                let hits = found.iter().flatten().filter(|r| *r >= good).count();
                let of = all.iter().filter(|r| *r >= good).count();
                let about = json!({"relevant_docs_retrieved": hits, "relevant_docs": of});
                (share(hits, of), json!({ "recall": about }))
            }
            Metric::First { good, .. } => {
                let at = found.iter().position(|r| r.is_some_and(|r| r >= *good)).map(|n| n + 1);
                let about = json!({"first_relevant": at.map_or(-1, |n| n as i64)});
                (at.map_or(0.0, |n| 1.0 / n as f64), json!({ "mean_reciprocal_rank": about }))
            }
            Metric::Gain { normalize, unknown, .. } => {
                let gain = gain(found.iter().map(|r| r.or(*unknown)));
                let mut about = json!({ "dcg": gain });
                let mut score = gain;
                if *normalize {
                    // As if the best of all had been found first.
                    let mut best = all.to_vec();
                    best.sort_unstable_by(|a, b| b.cmp(a));
                    let ideal = self::gain(best.into_iter().take(found.len()).map(Some));
                    score = if ideal == 0.0 { 0.0 } else { gain / ideal };
                    if ideal != 0.0 {
                        about["ideal_dcg"] = json!(ideal);
                        about["normalized_dcg"] = json!(score);
                    }
                }
                about["unrated_docs"] = json!(unrated);
                (score, json!({ "dcg": about }))
            }
            Metric::Cascade { most, unknown, .. } => {
                // Somebody looks at one after the other, and stops at each with a chance.
                let (mut looks, mut sum) = (1.0, 0.0);
                for (n, r) in found.iter().enumerate() {
                    if let Some(r) = r.or(*unknown) {
                        let stops = (pow(r) - 1.0) / pow(*most);
                        sum += looks * stops / (n + 1) as f64;
                        looks *= 1.0 - stops;
                    }
                }
                (sum, json!({"expected_reciprocal_rank": {"unrated_docs": unrated}}))
            }
        }
    }
}

fn pow(n: i64) -> f64 {
    2f64.powi(n as i32)
}

/// Each document counts less than those before it.
fn gain(l: impl Iterator<Item = Option<i64>>) -> f64 {
    let one = |(n, r): (usize, Option<i64>)| Some((pow(r?) - 1.0) / ((n + 2) as f64).ln() * 2f64.ln());
    l.enumerate().filter_map(one).fold(0.0, |a, b| a + b)
}

/// A question.
struct Asked {
    id: String,
    /// The body of a search, or the template for it with its values.
    what: Result<Value, (String, Map<String, Value>)>,
    ratings: HashMap<(String, String), i64>,
    shown: Vec<Value>,
}

/// Fails if a search asks for more than documents.
fn plain(b: &Value) -> Result<(), EsError> {
    let has = |k: &str| b.get(k).is_some_and(|v| !v.is_null());
    let on = |k: &str| b.get(k).and_then(is_true) == Some(true);
    let what = match () {
        _ if has("aggs") || has("aggregations") => "contain aggregations",
        _ if has("suggest") => "contain a suggest section",
        _ if has("highlight") => "contain a highlighter section",
        _ if on("explain") => "use explain",
        _ if on("profile") => "use profile",
        _ => return Ok(()),
    };
    let m = format!("Query in rated requests should not {what}.");
    Err(EsError::bad("illegal_argument_exception", m))
}

fn rated(v: &Value) -> Result<((String, String), i64)> {
    const NAME: &str = "rated_document";
    let (mut index, mut id, mut rating) = (None, None, None);
    for (k, v) in object(NAME, v)? {
        match k.as_str() {
            "_index" => index = Some(string(NAME, k, v)?),
            "_id" => id = Some(string(NAME, k, v)?),
            "rating" => rating = Some(whole(NAME, k, v)?),
            _ => return Err(unknown(NAME, k)),
        }
    }
    required(&[("_index", index.is_some()), ("_id", id.is_some()), ("rating", rating.is_some())])?;
    Ok(((index.unwrap_or_default(), id.unwrap_or_default()), rating.unwrap_or_default()))
}

impl Asked {
    fn read(v: &Value) -> Result<Asked> {
        const NAME: &str = "request";
        let (mut id, mut body, mut ratings, mut params, mut shown, mut template) =
            (None, None, None, Map::new(), vec![], None);
        for (k, v) in object(NAME, v)? {
            match (k.as_str(), v) {
                ("id", _) => id = Some(string(NAME, k, v)?),
                ("template_id", _) => template = Some(string(NAME, k, v)?),
                ("request", Value::Object(_)) => body = Some(v.clone()),
                ("params", Value::Object(p)) => params = p.clone(),
                ("ratings", Value::Object(_) | Value::Array(_)) => {
                    let l: Result<Vec<_>> = list(v).iter().map(rated).collect();
                    ratings = Some(l.map_err(|e| inside(NAME, k, e))?);
                }
                ("summary_fields", Value::String(_) | Value::Array(_)) => {
                    let l = list(v).iter().map(|v| match v {
                        Value::String(_) | Value::Number(_) | Value::Bool(_) => Ok(Value::String(text(v))),
                        v => Err(unlike(NAME, k, v)),
                    });
                    shown = l.collect::<Result<_>>()?;
                }
                ("request" | "params" | "ratings" | "summary_fields", _) => return Err(unlike(NAME, k, v)),
                _ => return Err(unknown(NAME, k)),
            }
        }
        required(&[("id", id.is_some()), ("ratings", ratings.is_some())])?;
        let (id, all) = (id.unwrap_or_default(), ratings.unwrap_or_default());
        let wrong = |m: &str| Err(built(NAME, m));
        if body.is_some() && (!params.is_empty() || template.is_some()) {
            let m = "Set both, verbatim test request and test request template parameters.";
            return wrong(&format!("Ambiguous rated request: {m}"));
        }
        if body.is_none() && params.is_empty() {
            return wrong("Need to set at least test request or test request template parameters.");
        }
        if body.is_none() && template.is_none() {
            return wrong(
                "If template parameters are supplied need to set id of template to apply them to too.",
            );
        }
        let mut ratings = HashMap::new();
        for (key, r) in all {
            if let Some(twice) = ratings.insert(key.clone(), r).map(|_| key) {
                let key = json!({"_index": twice.0, "_id": twice.1});
                let m = format!("Found duplicate rated document key [{key}] in evaluation request [{id}]");
                return wrong(&m);
            }
        }
        if let Some(b) = &body {
            let b = unfold(b).map_err(|e| inside(NAME, "request", e))?;
            Request::parse(&b).map_err(|e| inside(NAME, "request", e))?;
            plain(&b).map_err(|e| built(NAME, e.reason))?;
        }
        let what = body.ok_or_else(|| (template.unwrap_or_default(), params));
        Ok(Asked { id, what, ratings, shown })
    }
}

/// Reads one of the `templates`.
fn template(v: &Value) -> Result<(String, Value)> {
    const NAME: &str = "script_with_id";
    let (mut id, mut what) = (None, None);
    for (k, v) in object(NAME, v)? {
        match (k.as_str(), v) {
            ("id", _) => id = Some(string(NAME, k, v)?),
            ("template", Value::Object(o)) => {
                if let Some(k) =
                    o.keys().find(|k| !["source", "id", "lang", "options", "params"].contains(&&***k))
                {
                    return Err(inside(NAME, "template", unknown("script", k)));
                }
                if let Some(l) = o.get("lang").filter(|l| **l != "mustache") {
                    let m = format!("templates are written in [mustache], not in [{}]", text(l));
                    let e = EsError::bad("illegal_argument_exception", m);
                    return Err(inside(NAME, "template", e.into()));
                }
                let used = o.iter().filter(|(k, _)| matches!(k.as_str(), "source" | "id"));
                what = Some(Value::Object(used.map(|(k, v)| (k.clone(), v.clone())).collect()));
            }
            ("template", _) => return Err(unlike(NAME, k, v)),
            _ => return Err(unknown(NAME, k)),
        }
    }
    required(&[("id", id.is_some()), ("template", what.is_some())])?;
    Ok((id.unwrap_or_default(), what.unwrap_or_default()))
}

impl Call<'_> {
    pub(super) fn rank_eval(&self, app: &App, index: &str) -> Result<Reply> {
        const NAME: &str = "rank_eval";
        let b = self.needed()?;
        // Whether there is such a `search_type`.
        self.valid(&Value::Null)?;
        let (mut asked, mut metric, mut templates) = (None, None, HashMap::new());
        for (k, v) in object(NAME, &b)? {
            match (k.as_str(), v) {
                ("requests", Value::Object(_) | Value::Array(_)) => {
                    let l: Result<Vec<_>> = list(v).iter().map(Asked::read).collect();
                    asked = Some(l.map_err(|e| inside(NAME, k, e))?);
                }
                ("templates", Value::Object(_) | Value::Array(_)) => {
                    let l: Result<Vec<_>> = list(v).iter().map(template).collect();
                    templates = l.map_err(|e| inside(NAME, k, e))?.into_iter().collect();
                }
                ("metric", _) => metric = Some(Metric::read(v)?),
                // They are asked one after the other, because each of them uses all processors already.
                ("max_concurrent_searches", _) => {
                    if whole(NAME, k, v)? < 1 {
                        return bad("maxConcurrentSearchRequests must be positive");
                    }
                }
                ("requests" | "templates", _) => return Err(unlike(NAME, k, v)),
                _ => return Err(unknown(NAME, k)),
            }
        }
        required(&[("requests", asked.is_some()), ("metric", metric.is_some())])?;
        let (Some(mut asked), Some(metric)) = (asked, metric) else { return Err(not_found().into()) };
        if asked.is_empty() {
            let m = "Cannot evaluate ranking if no search requests with rated results are provided. Seen: []";
            return Err(built(NAME, m));
        }
        let gone = |a: &&Asked| a.what.as_ref().is_err_and(|(t, _)| !templates.contains_key(t));
        if let Some(a) = asked.iter().find(gone) {
            let m = "Cannot evaluate ranking if neither template nor evaluation request is provided.";
            let e = EsError::bad("illegal_state_exception", format!("{m} Seen for request id: {}", a.id));
            return Err(because(
                format!("Failed to build [{NAME}] after last required field arrived"),
                e.into(),
            ));
        }
        // All of them have to be fine, even if nobody uses one.
        for t in templates.values() {
            Filled::read(t)?.template(app)?;
        }
        for a in &mut asked {
            if let Err((t, params)) = &a.what {
                let mut t = templates[t].clone();
                t["params"] = json!(params);
                let b = Filled::read(&t)?.render(app)?;
                let b = unfold(&b)?.into_owned();
                Request::parse(&b)?;
                plain(&b)?;
                a.what = Ok(b);
            }
        }
        if metric.window() < 0 {
            return bad(format!("[size] parameter cannot be negative, found [{}]", metric.window()));
        }
        // That an index is missing is told for each of them, but not that somebody may not read it.
        if let Some(e) = self.look(app, index).err().filter(|e| EsError::of(e).kind == "security_exception") {
            return Err(e);
        }
        // Of several with the same name, the last one counts.
        let (mut details, mut failures) = (Map::new(), Map::new());
        for a in asked {
            let Ok(mut b) = a.what else { continue };
            b["size"] = json!(metric.window());
            b["_source"] = if a.shown.is_empty() { json!(false) } else { json!(a.shown) };
            let mut run = || -> Result<Value> {
                self.valid(&b)?;
                self.prepare(app, &mut b, index)?;
                let (s, _taken) = self.run_search(app, index, &b)?;
                Ok(serde_json::from_str::<Value>(&s)?["hits"]["hits"].take())
            };
            match run() {
                Ok(hits) => {
                    details.insert(a.id, judged(&metric, hits, &a.ratings));
                }
                Err(e) => {
                    crate::halt::check()?;
                    let mut v: Value = serde_json::from_slice(&failure(&e).body)?;
                    failures.insert(a.id, json!({"error": v["error"].take()}));
                }
            }
        }
        let scores = details.values().filter_map(|d| d["metric_score"].as_f64());
        let score = match details.len() {
            0 => json!("NaN"),
            n => json!(scores.sum::<f64>() / n as f64),
        };
        ok(json!({"metric_score": score, "details": details, "failures": failures}))
    }
}

/// What came out for one search.
fn judged(metric: &Metric, hits: Value, ratings: &HashMap<(String, String), i64>) -> Value {
    let Value::Array(hits) = hits else { return Value::Null };
    let name = |h: &Value, k: &str| h[k].as_str().unwrap_or_default().to_string();
    let found: Vec<Option<i64>> =
        hits.iter().map(|h| ratings.get(&(name(h, "_index"), name(h, "_id"))).copied()).collect();
    let all: Vec<i64> = ratings.values().copied().collect();
    let (score, about) = metric.rate(&found, &all);
    let unrated = hits.iter().zip(&found).filter(|(_, r)| r.is_none());
    let unrated: Vec<Value> = unrated.map(|(h, _)| json!({"_index": h["_index"], "_id": h["_id"]})).collect();
    let hits: Vec<Value> =
        hits.into_iter().zip(&found).map(|(h, r)| json!({"hit": h, "rating": r})).collect();
    json!({"metric_score": score, "unrated_docs": unrated, "hits": hits, "metric_details": about})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(m: Value, found: &[Option<i64>], all: &[i64]) -> f64 {
        Metric::read(&m).unwrap().rate(found, all).0
    }

    #[test]
    fn numbers() {
        // What Elasticsearch says about the same.
        let (found, all) = ([None, None, Some(3), None, None], [3, 1, 0, 2]);
        for (m, want) in [
            (json!({"precision": {}}), 0.2),
            (json!({"precision": {"ignore_unlabeled": true}}), 1.0),
            (json!({"precision": {"relevant_rating_threshold": 4}}), 0.0),
            (json!({"recall": {}}), 1.0 / 3.0),
            (json!({"mean_reciprocal_rank": {}}), 1.0 / 3.0),
            (json!({"dcg": {}}), 3.5),
            (json!({"dcg": {"normalize": true}}), 0.3726262671130989),
            (json!({"expected_reciprocal_rank": {"maximum_relevance": 3}}), 0.2916666666666667),
            (json!({"expected_reciprocal_rank": {"maximum_relevance": 2}}), 0.5833333333333334),
        ] {
            let n = rate(m.clone(), &found, &all);
            assert!((n - want).abs() < 1e-12, "{m}: {n}");
            assert_eq!(rate(m, &[], &[]), 0.0);
        }
        let n = rate(json!({"dcg": {"unknown_doc_rating": 2}}), &found[..3], &all);
        assert!((n - 8.392789260714373).abs() < 1e-12, "{n}");
    }
}
