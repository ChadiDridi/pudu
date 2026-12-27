//! `typed_keys`: the names of aggregations in an answer with their type in front, `sterms#name`. Clients that turn
//! answers into objects of their own ask for this.

use serde_json::{Map, Value};

/// What the values of a field are, as far as the names of types tell it.
#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Text,
    Whole,
    Real,
}

/// Puts the types in front of the names in `out`, which is the answer to the aggregations of `body`. `kind_of` knows
/// the fields, and gives `None` for those that are not there.
pub fn typed(out: &mut Value, body: &Value, kind_of: &dyn Fn(&str) -> Option<Kind>) {
    let defs = body.get("aggs").or_else(|| body.get("aggregations")).and_then(Value::as_object);
    if let (Some(defs), Some(o)) = (defs, out.as_object_mut()) {
        rename(o, defs, kind_of);
    }
}

fn rename(o: &mut Map<String, Value>, defs: &Map<String, Value>, kind_of: &dyn Fn(&str) -> Option<Kind>) {
    if !o.keys().any(|k| defs.contains_key(k)) {
        return;
    }
    for (k, mut v) in std::mem::take(o) {
        let Some(def) = defs.get(&k) else {
            o.insert(k, v);
            continue;
        };
        let subs = def.get("aggs").or_else(|| def.get("aggregations")).and_then(Value::as_object);
        if let Some(subs) = subs.filter(|s| !s.is_empty()) {
            let each = |v: &mut Value| {
                if let Some(o) = v.as_object_mut() {
                    rename(o, subs, kind_of);
                }
            };
            match v.get_mut("buckets") {
                Some(Value::Array(l)) => l.iter_mut().for_each(each),
                Some(Value::Object(l)) => l.values_mut().for_each(each),
                _ => each(&mut v),
            }
        }
        let ty = def.as_object().into_iter().flatten().find(|(t, _)| !is_other(t));
        match ty.and_then(|(t, p)| name(t, p, kind_of)) {
            Some(t) => o.insert(format!("{t}#{k}"), v),
            None => o.insert(k, v),
        };
    }
}

fn is_other(k: &str) -> bool {
    matches!(k, "aggs" | "aggregations" | "meta")
}

fn name<'a>(ty: &'a str, p: &Value, kind_of: &dyn Fn(&str) -> Option<Kind>) -> Option<&'a str> {
    let kind = || p["field"].as_str().and_then(kind_of);
    let hdr = p.get("hdr").is_some_and(|h| !h.is_null());
    Some(match ty {
        "terms" => match (p["field"].as_str(), p["value_type"].as_str()) {
            (None, Some("long" | "integer" | "short" | "byte" | "boolean" | "date")) => "lterms",
            (None, Some("double" | "float" | "number" | "numeric")) => "dterms",
            (None, _) => "sterms",
            _ => match kind() {
                Some(Kind::Real) => "dterms",
                // Another value for documents without one can make all of them real numbers.
                Some(Kind::Whole) if p["missing"].is_f64() => "dterms",
                Some(Kind::Whole) => "lterms",
                Some(Kind::Text) | None => "sterms",
            },
        },
        "rare_terms" => match kind() {
            Some(Kind::Text) => "srareterms",
            Some(_) => "lrareterms",
            None => "sterms",
        },
        "significant_terms" if matches!(kind(), Some(Kind::Whole | Kind::Real)) => "siglterms",
        "significant_terms" | "significant_text" => "sigsterms",
        "percentiles" if hdr => "hdr_percentiles",
        "percentiles" | "moving_percentiles" => "tdigest_percentiles",
        "percentile_ranks" if hdr => "hdr_percentile_ranks",
        "percentile_ranks" => "tdigest_percentile_ranks",
        "diversified_sampler" => "sampler",
        "cumulative_sum" | "moving_fn" | "serial_diff" | "bucket_script" | "normalize" | "avg_bucket"
        | "sum_bucket" => "simple_value",
        "cumulative_cardinality" => "simple_long_value",
        "min_bucket" | "max_bucket" => "bucket_metric_value",
        "bucket_selector" | "bucket_sort" => return None,
        _ => ty,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn names() {
        let body = json!({"aggs": {
            "a": {"terms": {"field": "k"}, "meta": {"x": 1}, "aggs": {
                "key": {"avg": {"field": "n"}},
                "p": {"percentiles": {"field": "n", "hdr": {}}},
                "s": {"bucket_sort": {"size": 1}}
            }},
            "f": {"aggregations": {"n": {"terms": {"field": "n"}}}, "filter": {"match_all": {}}},
            "r": {"range": {"keyed": true}, "aggs": {"m": {"max_bucket": {}}, "x": {"terms": {"field": "none"}}}}
        }});
        let mut out = json!({
            "a": {"doc_count_error_upper_bound": 0, "buckets": [{"key": {"value": 1}, "p": {"values": {}}}]},
            "f": {"doc_count": 1, "n": {"buckets": []}},
            "r": {"buckets": {"m": {"doc_count": 0, "m": {}, "x": {}}}}
        });
        let kind = |f: &str| match f {
            "k" => Some(Kind::Text),
            "n" => Some(Kind::Whole),
            _ => None,
        };
        typed(&mut out, &body, &kind);
        let should = json!({
            "sterms#a": {
                "doc_count_error_upper_bound": 0,
                "buckets": [{"avg#key": {"value": 1}, "hdr_percentiles#p": {"values": {}}}]
            },
            "filter#f": {"doc_count": 1, "lterms#n": {"buckets": []}},
            "range#r": {"buckets": {"m": {"doc_count": 0, "bucket_metric_value#m": {}, "sterms#x": {}}}}
        });
        assert_eq!(out, should);
    }
}
