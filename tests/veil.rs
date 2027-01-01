//! Fields that some do not see.
//!
//! Most of this compares two indices. `idx_a` has fields that are hidden from ann. `idx_c` has the same documents, but
//! never had those fields. Whatever ann asks, both have to give the same answer: then nothing that is hidden can have a
//! part in it, not even that there is something. Root sees everything, and shows which requests would notice.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::nodes::Nodes;
use common::who::*;
use common::*;
use serde_json::{json, Value};

/// The name, the definition, the values, and what is asked. Hidden fields have the second list of values.
struct Kind(&'static str, Value, Vec<Value>, Vec<Value>, Vec<Value>);

fn list(v: Value) -> Vec<Value> {
    v.as_array().unwrap().clone()
}

fn kinds() -> Vec<Kind> {
    let k = |name, def, seen, hidden, asked| Kind(name, def, list(seen), list(hidden), list(asked));
    let numbers = json!([1, 5, 7, 7, 40]);
    let others = json!([2, 5, 77, 900, 1000]);
    let words = json!(["abc", "abd", "b c", ["abc", "zz"]]);
    let canaries = json!(["canary", "abc", "canary bird", ["canary", "zz"]]);
    let days = json!(["2024-05-01", "2024-05-02T10:00:00Z", "2025-01-01"]);
    let nights = json!(["2024-05-01", "1999-01-01", "2031-01-01T01:01:01Z"]);
    let ask_words = json!(["abc", "canary"]);
    vec![
        k("long", json!({"type": "long"}), numbers.clone(), others.clone(), json!([5, 900])),
        k("short", json!({"type": "short", "null_value": 3}), numbers.clone(), others.clone(), json!([5])),
        k("double", json!({"type": "double"}), json!([0.5, 1.5, 7]), json!([0.25, 1.5, 88.5]), json!([1.5])),
        k(
            "scaled",
            json!({"type": "scaled_float", "scaling_factor": 100}),
            json!([0.5, 1.5]),
            json!([0.25, 1.5]),
            json!([1.5]),
        ),
        k("big", json!({"type": "unsigned_long"}), numbers.clone(), others.clone(), json!([5])),
        k("bare", json!({"type": "long", "index": false}), numbers.clone(), others.clone(), json!([5])),
        k("slow", json!({"type": "long", "doc_values": false}), numbers, others, json!([5])),
        k("date", json!({"type": "date"}), days.clone(), nights.clone(), json!(["2024-05-01"])),
        k("nanos", json!({"type": "date_nanos"}), days, nights, json!(["2024-05-01"])),
        k(
            "flag",
            json!({"type": "boolean"}),
            json!([true, false]),
            json!([false, true, true]),
            json!([true]),
        ),
        k(
            "ip",
            json!({"type": "ip"}),
            json!(["10.0.0.1", "10.0.0.2", "::1"]),
            json!(["10.0.0.1", "99.9.9.9"]),
            json!(["10.0.0.1"]),
        ),
        k(
            "version",
            json!({"type": "version"}),
            json!(["1.2.3", "2.0.0"]),
            json!(["9.9.9", "1.2.3"]),
            json!(["1.2.3"]),
        ),
        k("word", json!({"type": "keyword"}), words.clone(), canaries.clone(), ask_words.clone()),
        k(
            "lower",
            json!({"type": "keyword", "normalizer": "lowercase"}),
            json!(["ABC", "abd"]),
            json!(["CANARY", "abc"]),
            json!(["Abc"]),
        ),
        k("wild", json!({"type": "wildcard"}), words.clone(), canaries.clone(), json!(["abc"])),
        k(
            "same",
            json!({"type": "constant_keyword", "value": "abc"}),
            json!(["abc"]),
            json!(["abc"]),
            json!(["abc"]),
        ),
        k(
            "text",
            json!({"type": "text", "fields": {"raw": {"type": "keyword"}, "keyword": {"type": "keyword"}}}),
            words.clone(),
            canaries.clone(),
            ask_words.clone(),
        ),
        k(
            "open",
            json!({"type": "text", "fielddata": true}),
            words.clone(),
            canaries.clone(),
            json!(["abc"]),
        ),
        k("typed", json!({"type": "search_as_you_type"}), words.clone(), canaries.clone(), json!(["abc"])),
        k("done", json!({"type": "completion"}), words.clone(), canaries.clone(), json!(["abc"])),
        k("count", json!({"type": "token_count", "analyzer": "standard"}), words, canaries, json!([1])),
        k(
            "flat",
            json!({"type": "flattened"}),
            json!([{"a": "abc", "b": {"c": "zz"}}, {"a": "abd"}]),
            json!([{"a": "canary", "canary": {"c": "zz"}}, {"a": "abc"}]),
            json!(["abc"]),
        ),
        k("rank", json!({"type": "rank_feature"}), json!([1, 5.5]), json!([9, 2.5, 1]), json!([1])),
        k(
            "ranks",
            json!({"type": "rank_features"}),
            json!([{"x": 1, "y": 2}, {"x": 3}]),
            json!([{"x": 8, "canary": 2}, {"x": 3}]),
            json!(["x"]),
        ),
        k(
            "sparse",
            json!({"type": "sparse_vector"}),
            json!([{"x": 1.5}, {"y": 3}]),
            json!([{"x": 9}]),
            json!(["x"]),
        ),
        k(
            "dense",
            json!({"type": "dense_vector", "dims": 2, "similarity": "l2_norm"}),
            json!([[1, 2], [3, 4], [5, 1]]),
            json!([[9, 2], [3, 4.5]]),
            json!([[1, 2]]),
        ),
        k(
            "point",
            json!({"type": "geo_point"}),
            json!([{"lat": 1, "lon": 2}, "3,4"]),
            json!(["50,8", "1,2"]),
            json!(["1,2"]),
        ),
        k(
            "shape",
            json!({"type": "geo_shape"}),
            json!(["POINT (2 1)", "LINESTRING (0 0, 5 5)"]),
            json!(["POINT (2 1)", "POINT (50 50)"]),
            json!(["POINT (2 1)"]),
        ),
        k(
            "span",
            json!({"type": "integer_range"}),
            json!([{"gte": 1, "lte": 6}, {"gte": 100}]),
            json!([{"gte": 5, "lte": 5}, {"gte": 700}]),
            json!([5]),
        ),
        k(
            "query",
            json!({"type": "percolator"}),
            json!([{"term": {"v_word": "abc"}}, {"match_all": {}}]),
            json!([{"term": {"v_word": "canary"}}, {"match_all": {}}]),
            json!(["abc"]),
        ),
        k(
            "kept",
            json!({"type": "keyword", "store": true}),
            json!(["abc", ["abd", "zz"]]),
            json!([["canary", "abc"], "canary"]),
            json!(["abc"]),
        ),
        k("blob", json!({"type": "binary"}), json!(["YWJj"]), json!(["Y2FuYXJ5"]), json!(["YWJj"])),
        k(
            "off",
            json!({"type": "object", "enabled": false}),
            json!([{"a": 1}]),
            json!([{"canary": 1}]),
            json!(["a"]),
        ),
    ]
}

/// The mapping, with or without what ann does not see.
fn mapping(kinds: &[Kind], hidden: bool) -> Value {
    let mut p = json!({
        "n": {"type": "integer"},
        "mix": {"properties": {"v": {"type": "keyword"}}},
        "nest": {"type": "nested", "properties": {"v": {"type": "keyword"}, "x": {"type": "long"}}},
        "v_other": {"type": "alias", "path": "v_word"},
        "v_all": {"type": "text"},
    });
    for k in kinds {
        p[format!("v_{}", k.0)] = k.1.clone();
        if hidden {
            p[format!("h_{}", k.0)] = k.1.clone();
        }
    }
    p["v_word"]["copy_to"] = json!(["v_all"]);
    let mut runtime = json!({"v_twice": {"type": "long", "script": "emit(doc['n'].value * 2)"}});
    if hidden {
        p["h_word"]["copy_to"] = json!(["h_all"]);
        p["h_all"] = json!({"type": "text"});
        p["h_other"] = json!({"type": "alias", "path": "h_word"});
        // Another name for something hidden is hidden as well.
        p["v_way"] = json!({"type": "alias", "path": "h_word"});
        p["mix"]["properties"]["h"] = json!({"type": "keyword"});
        p["nest"]["properties"]["h"] = json!({"type": "keyword"});
        p["secret"] = json!({"properties": {"a": {"type": "keyword"}, "deep": {"properties": {"b": {"type": "long"}}}}});
        p["h_more"] = json!({"type": "nested", "properties": {"a": {"type": "keyword"}}});
        runtime["h_twice"] = json!({"type": "long", "script": "emit(doc['n'].value * 3)"});
    }
    // The source does not have everything. The rest is beside it.
    json!({"dynamic": false, "properties": p, "runtime": runtime, "_source": {"excludes": ["?_kept"]}})
}

fn doc(kinds: &[Kind], n: usize, hidden: bool) -> Value {
    let mut d = json!({"n": n, "mix": {}, "nest": [{"v": "abc", "x": n}, {"v": "abd", "x": 5}]});
    if n % 3 != 0 {
        d["mix"]["v"] = json!(["abc", "abd"][n % 2]);
    }
    if hidden {
        // Each document has another number of objects in it.
        d["h_more"] = (0..n % 4).map(|i| json!({"a": format!("canary{i}")})).collect();
        d["secret"] = json!({"a": "canary", "deep": {"b": n}});
        d["mix"]["h"] = json!(["canary", "abc"][n % 2]);
        d["nest"][n % 2]["h"] = json!("canary");
        d["h_unmapped"] = json!("canary");
    }
    for (i, k) in kinds.iter().enumerate() {
        if (n + i) % 5 != 0 {
            d[format!("v_{}", k.0)] = k.2[(n + i) % k.2.len()].clone();
        }
        if hidden && (n + i) % 4 != 0 {
            d[format!("h_{}", k.0)] = k.3[(n * 3 + i) % k.3.len()].clone();
        }
    }
    d
}

const HIDDEN: [&str; 5] = ["h_*", "mix.h", "nest.h", "secret", "secret.*"];

/// What ann may do with `idx_a`: everything but the hidden fields, or only the others.
fn veils(kinds: &[Kind]) -> [Value; 2] {
    let mut seen = vec!["n".to_string(), "mix.v".into(), "nest.v".into(), "nest.x".into()];
    seen.extend(["v_other", "v_all", "v_way", "v_twice"].map(String::from));
    seen.extend(kinds.iter().map(|k| format!("v_{}*", k.0)));
    [json!({"grant": ["*"], "except": HIDDEN}), json!({"grant": seen})]
}

/// Makes both indices and the users. `settings` are the same for both.
fn twins(t: &T, settings: Value) {
    let kinds = kinds();
    let root = of(t, "root");
    for (i, hidden) in [("idx_a", true), ("idx_c", false)] {
        root.ok("PUT", &format!("/{i}"), json!({"settings": settings, "mappings": mapping(&kinds, hidden)}));
        // More than one segment, and some that are gone.
        for part in [1..=25, 26..=40] {
            let mut b = String::new();
            for n in part {
                b += &format!("{}\n{}\n", json!({"index": {"_id": n.to_string()}}), doc(&kinds, n, hidden));
            }
            let r = root.ok("POST", &format!("/{i}/_bulk?refresh=true"), Value::String(b));
            assert_eq!(r["errors"], false, "{r}");
        }
        root.ok("DELETE", &format!("/{i}/_doc/7?refresh=true"), Value::Null);
    }
    for (name, veil) in ["ann", "bob"].into_iter().zip(veils(&kinds)) {
        let all = ["read", "view_index_metadata"];
        let role = json!({"indices": [
            {"names": ["idx_a"], "privileges": all, "field_security": veil},
            {"names": ["idx_c"], "privileges": all},
        ]});
        add(t, name, role);
    }
}

/// An answer without what is different each time.
fn plain(s: &str, ids: &[String; 2]) -> Value {
    fn clean(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for k in ["took", "took_ms", "start_time_in_millis", "expiration_time_in_millis"] {
                    o.remove(k);
                }
                for k in ["completion_time_in_millis", "start_time", "expiration_time", "creation_date"] {
                    o.remove(k);
                }
                o.values_mut().for_each(clean);
            }
            Value::Array(l) => l.iter_mut().for_each(clean),
            _ => {}
        }
    }
    let s = s.replace("idx_a", "idx_c").replace(&ids[0], &ids[1]).replace("r2", "r1");
    let mut v = serde_json::from_str(&s).unwrap_or(Value::String(s));
    clean(&mut v);
    v
}

/// Without what a search measured.
fn timeless(mut v: Value) -> Value {
    v.as_object_mut().map(|o| o.remove("profile"));
    v
}

fn sourceless(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("_source");
            o.values_mut().for_each(sourceless);
        }
        Value::Array(l) => l.iter_mut().for_each(sourceless),
        _ => {}
    }
}

/// Where two answers differ first.
fn differs(a: &Value, b: &Value, at: &str) -> Option<String> {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys: BTreeSet<&String> = x.keys().chain(y.keys()).collect();
            keys.into_iter().find_map(|k| {
                let none = Value::String("nothing".into());
                differs(x.get(k).unwrap_or(&none), y.get(k).unwrap_or(&none), &format!("{at}.{k}"))
            })
        }
        (Value::Array(x), Value::Array(y)) if x.len() == y.len() => {
            x.iter().zip(y).enumerate().find_map(|(i, (x, y))| differs(x, y, &format!("{at}[{i}]")))
        }
        _ => (a != b).then(|| {
            let short = |v: &Value| v.to_string().chars().take(300).collect::<String>();
            format!("at {at}: {} instead of {}", short(a), short(b))
        }),
    }
}

/// Everything that is asked about the value `v` of the field `f`.
fn about(f: &str, v: &Value) -> Vec<Value> {
    let s = v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let word: String = s.chars().filter(|c| c.is_alphanumeric() || ".:-".contains(*c)).collect();
    let mut out: Vec<Value> = vec![
        json!({"term": {f: v}}),
        json!({"term": {f: {"value": v, "case_insensitive": true}}}),
        json!({"terms": {f: [v]}}),
        json!({"terms": {f: {"index": "idx_a", "id": "4", "path": f}}}),
        json!({"terms_set": {f: {"terms": [v], "minimum_should_match_script": {"source": "1"}}}}),
        json!({"match": {f: v}}),
        json!({"match": {f: {"query": v, "lenient": true}}}),
        json!({"match_phrase": {f: v}}),
        json!({"match_phrase_prefix": {f: v}}),
        json!({"match_bool_prefix": {f: v}}),
        json!({"prefix": {f: v}}),
        json!({"wildcard": {f: format!("{word}*")}}),
        json!({"regexp": {f: ".*"}}),
        json!({"fuzzy": {f: v}}),
        json!({"range": {f: {"gte": v}}}),
        json!({"range": {f: {"lt": v}}}),
        json!({"exists": {"field": f}}),
        json!({"multi_match": {"query": v, "fields": [f, "v_text"], "lenient": true}}),
        json!({"combined_fields": {"query": s, "fields": [f, "v_text"]}}),
        json!({"query_string": {"query": format!("{f}:\"{word}\"")}}),
        json!({"query_string": {"query": format!("_exists_:{f}")}}),
        json!({"query_string": {"query": format!("\"{word}\""), "default_field": f, "lenient": true}}),
        json!({"simple_query_string": {"query": format!("\"{word}\""), "fields": [f], "lenient": true}}),
        json!({"intervals": {f: {"match": {"query": s}}}}),
        json!({"span_term": {f: v}}),
        json!({"more_like_this": {"fields": [f], "like": [{"_index": "idx_a", "_id": "4"}, s], "min_term_freq": 1, "min_doc_freq": 1}}),
        json!({"distance_feature": {"field": f, "origin": v, "pivot": 1}}),
        json!({"distance_feature": {"field": f, "origin": v, "pivot": "1d"}}),
        json!({"rank_feature": {"field": f}}),
        json!({"rank_feature": {"field": format!("{f}.x"), "linear": {}}}),
        json!({"sparse_vector": {"field": f, "query_vector": {"x": 1}}}),
        json!({"geo_distance": {"distance": "500km", f: "1,2"}}),
        json!({"geo_shape": {f: {"shape": {"type": "envelope", "coordinates": [[0, 10], [10, 0]]}}}}),
        json!({"percolate": {"field": f, "document": {"v_word": "canary"}}}),
        json!({"nested": {"path": f, "query": {"match_all": {}}}}),
        json!({"function_score": {"field_value_factor": {"field": f, "missing": 1}}}),
        json!({"function_score": {"gauss": {f: {"origin": v, "scale": 1}}}}),
        json!({"script": {"script": format!("doc.containsKey('{f}')")}}),
        json!({"script": {"script": format!("doc['{f}'].size() > 0")}}),
        json!({"script_score": {"query": {"match_all": {}}, "script": format!("field('{f}').size() + 1")}}),
        json!({"script_score": {"query": {"match_all": {}}, "script": format!("params._source.containsKey('{f}') ? 2 : 1")}}),
        json!({"knn": {"field": f, "query_vector": v, "k": 5, "num_candidates": 20}}),
    ]
    .into_iter()
    .map(|q| json!({"query": q}))
    .collect();
    out.push(json!({"query": {"match": {f: v}}, "explain": true, "highlight": {"fields": {f: {}}}}));
    let parts = json!([
        {"standard": {"query": {"match_all": {}}, "sort": [{"n": "desc"}]}},
        {"standard": {"query": {"match": {f: v}}}},
        {"knn": {"field": f, "query_vector": v, "k": 5, "num_candidates": 20}},
    ]);
    out.extend(parts.as_array().unwrap().iter().map(|r| json!({ "retriever": r })));
    out.push(json!({"explain": true, "highlight": {"fields": {f: {}}}, "retriever": {"rrf": {"retrievers": parts}}}));
    out.push(json!({"sort": [{f: "asc"}, "n"]}));
    out.push(json!({"sort": [{f: {"order": "desc", "unmapped_type": "long", "missing": "_first"}}, "n"]}));
    out.push(json!({"sort": [{f: "asc"}, "n"], "search_after": [v, 5]}));
    out.push(json!({"sort": [{"_geo_distance": {f: "1,2"}}]}));
    out.push(json!({"collapse": {"field": f}, "sort": ["n"]}));
    for k in ["fields", "docvalue_fields", "stored_fields"] {
        out.push(json!({"sort": ["n"], k: [f]}));
    }
    out.push(json!({"sort": ["n"], "_source": [f]}));
    out.push(json!({"sort": ["n"], "_source": {"excludes": [f]}}));
    out.push(json!({"sort": ["n"], "script_fields": {"x": {"script": format!("doc['{f}']")}}}));
    out.push(json!({"sort": ["n"], "script_fields": {"x": {"script": format!("params._source['{f}']")}}}));
    out.push(json!({"sort": ["n"], "fields": ["x"], "runtime_mappings": {"x": {"type": "keyword", "script":
        format!("if (doc.containsKey('{f}') && doc['{f}'].size() > 0) emit(doc['{f}'].value.toString())")}}}));
    out.push(json!({"sort": ["n"], "fields": ["x"], "runtime_mappings": {"x": {"type": "keyword", "script":
        format!("def s = params._source['{f}']; if (s != null) emit(s.toString())")}}}));
    out.push(json!({"sort": ["n"], "fields": [f], "runtime_mappings": {f: {"type": "keyword"}}}));
    out.push(json!({"suggest": {"s": {"text": "abd canarx", "term": {"field": f, "min_word_length": 3}}}}));
    out.push(json!({"suggest": {"s": {"text": "abd canarx", "phrase": {"field": f}}}}));
    out.push(json!({"suggest": {"s": {"prefix": "c", "completion": {"field": f}}}}));
    out.push(json!({"query": {"match_all": {}}, "rescore": {"query": {"rescore_query": {"match": {f: v}}}}}));
    for a in [
        json!({"terms": {"field": f, "size": 50}}),
        json!({"terms": {"field": f, "size": 50, "missing": v}}),
        json!({"terms": {"field": "v_word", "order": {"m": "desc"}}, "aggs": {"m": {"max": {"field": f}}}}),
        json!({"cardinality": {"field": f}}),
        json!({"value_count": {"field": f}}),
        json!({"missing": {"field": f}}),
        json!({"stats": {"field": f}}),
        json!({"extended_stats": {"field": f}}),
        json!({"string_stats": {"field": f}}),
        json!({"avg": {"field": f, "missing": 1}}),
        json!({"percentiles": {"field": f}}),
        json!({"median_absolute_deviation": {"field": f}}),
        json!({"boxplot": {"field": f}}),
        json!({"matrix_stats": {"fields": [f, "n"]}}),
        json!({"weighted_avg": {"value": {"field": "n"}, "weight": {"field": f}}}),
        json!({"histogram": {"field": f, "interval": 1000000, "min_doc_count": 1}}),
        json!({"date_histogram": {"field": f, "calendar_interval": "year", "min_doc_count": 1}}),
        json!({"auto_date_histogram": {"field": f, "buckets": 3}}),
        json!({"variable_width_histogram": {"field": f, "buckets": 3}}),
        json!({"range": {"field": f, "ranges": [{"to": 5}, {"from": 5}]}}),
        json!({"ip_range": {"field": f, "ranges": [{"to": "50.0.0.0"}, {"from": "50.0.0.0"}]}}),
        json!({"composite": {"size": 50, "sources": [{"a": {"terms": {"field": f}}}]}}),
        json!({"composite": {"size": 50, "sources": [{"a": {"terms": {"field": f, "missing_bucket": true}}}]}}),
        json!({"significant_terms": {"field": f, "min_doc_count": 1}}),
        json!({"significant_text": {"field": f, "min_doc_count": 1}}),
        json!({"rare_terms": {"field": f}}),
        json!({"multi_terms": {"terms": [{"field": f}, {"field": "n"}], "size": 50}}),
        json!({"top_metrics": {"metrics": {"field": f}, "sort": {"n": "desc"}}}),
        json!({"top_metrics": {"metrics": {"field": "n"}, "sort": {f: "desc"}}}),
        json!({"top_hits": {"size": 2, "sort": ["n"], "docvalue_fields": [f], "_source": [f]}}),
        json!({"percentile_ranks": {"field": f, "values": [5]}}),
        json!({"diversified_sampler": {"field": f, "shard_size": 9}, "aggs": {"n": {"max": {"field": "n"}}}}),
        json!({"t_test": {"a": {"field": f}, "b": {"field": "n"}, "type": "heteroscedastic"}}),
        json!({"geo_line": {"point": {"field": f}, "sort": {"field": "n"}}}),
        json!({"filters": {"other_bucket": true, "filters": [{"exists": {"field": f}}]}}),
        json!({"terms": {"field": "v_word"}, "aggs": {"m": {"min": {"field": f}}, "s": {"bucket_script":
            {"buckets_path": {"m": "m"}, "script": "params.m"}}}}),
        json!({"geo_bounds": {"field": f}}),
        json!({"geo_centroid": {"field": f}}),
        json!({"geohash_grid": {"field": f, "precision": 3}}),
        json!({"geotile_grid": {"field": f, "precision": 3}}),
        json!({"geo_distance": {"field": f, "origin": "1,2", "ranges": [{"to": 1000}]}}),
        json!({"nested": {"path": f}, "aggs": {"n": {"value_count": {"field": "n"}}}}),
        json!({"filter": {"exists": {"field": f}}}),
        json!({"scripted_metric": {
            "init_script": "state.l = 0", "map_script": format!("state.l += doc['{f}'].size()"),
            "combine_script": "return state.l", "reduce_script": "long s = 0; for (x in states) s += x; return s"}}),
        json!({"max": {"script": format!("doc['{f}'].size()")}}),
    ] {
        out.push(json!({"size": 0, "aggs": {"a": a}}));
    }
    out
}

/// What is asked without the name of a field, or with parts of names.
fn general() -> Vec<Value> {
    let mut out = vec![
        json!({"sort": ["n"], "version": true, "seq_no_primary_term": true}),
        json!({"sort": ["n"], "fields": ["*"], "docvalue_fields": ["v_*", "h_*"], "_source": false}),
        json!({"sort": ["n"], "fields": [{"field": "*", "include_unmapped": true}], "_source": false}),
        json!({"sort": ["n"], "stored_fields": ["*"]}),
        json!({"sort": ["n"], "_source": ["h_*", "s*", "mix"]}),
        json!({"sort": ["n"], "_source": {"excludes": ["v_*"]}}),
        json!({"track_scores": true, "sort": [{"_script": {"type": "number", "script": "params._source.size()"}}, "n"]}),
        json!({"track_scores": true, "sort": [{"_script": {"type": "number", "script": "params._source.toString().length()"}}, "n"]}),
        json!({"query": {"nested": {"path": "nest", "query": {"match_all": {}}, "inner_hits": {"fields": ["*"]}}}}),
        json!({"query": {"nested": {"path": "nest", "query": {"exists": {"field": "nest.h"}}, "inner_hits": {}}}}),
        json!({"query": {"nested": {"path": "nest", "score_mode": "max", "query": {"match": {"nest.v": "abc"}}}}, "explain": true}),
        json!({"query": {"nested": {"path": "h_more", "query": {"match_all": {}}, "inner_hits": {}}}}),
        json!({"query": {"nested": {"path": "h_more", "ignore_unmapped": true, "query": {"match_all": {}}}}}),
        json!({"query": {"exists": {"field": "mix"}}}),
        json!({"query": {"exists": {"field": "secret"}}}),
        json!({"query": {"exists": {"field": "h_*"}}}),
        json!({"query": {"exists": {"field": "*"}}}),
        json!({"query": {"exists": {"field": "_ignored"}}}),
        json!({"query": {"terms": {"_id": ["1", "7", "11"]}}}),
        json!({"query": {"function_score": {"random_score": {"seed": 5, "field": "n"}}}}),
        json!({"query": {"function_score": {"random_score": {"seed": 5, "field": "h_long"}}}}),
        json!({"query": {"function_score": {"random_score": {"seed": 5, "field": "h_more"}}}}),
        json!({"query": {"function_score": {"random_score": {"seed": 5, "field": "_seq_no"}}}}),
        json!({"query": {"more_like_this": {"like": [{"_id": "4"}], "min_term_freq": 1, "min_doc_freq": 1}}}),
        json!({"query": {"more_like_this": {"like": ["canary abc"], "min_term_freq": 1, "min_doc_freq": 1}}}),
        json!({"size": 0, "aggs": {"n": {"nested": {"path": "nest"}, "aggs": {
            "h": {"terms": {"field": "nest.h"}}, "v": {"terms": {"field": "nest.v"}},
            "back": {"reverse_nested": {}, "aggs": {"t": {"terms": {"field": "h_word"}}}},
            "away": {"reverse_nested": {"path": "h_more"}, "aggs": {"n": {"value_count": {"field": "n"}}}},
            "top": {"top_hits": {"size": 50, "sort": ["nest.x"]}}}}}}),
        json!({"size": 0, "aggs": {"a": {"adjacency_matrix": {"filters": {
            "a": {"match": {"h_word": "canary"}}, "b": {"match": {"v_word": "abc"}}}}}}}),
        json!({"size": 0, "aggs": {"a": {"sampler": {"shard_size": 5}, "aggs": {"t": {"terms": {"field": "v_word"}}}}}}),
        json!({"size": 0, "aggs": {"a": {"significant_terms": {"field": "v_word", "min_doc_count": 1}}}, "query": {"range": {"n": {"lt": 9}}}}),
        json!({"size": 0, "aggs": {"a": {"terms": {"field": "_ignored"}}}}),
        json!({"size": 0, "aggs": {"a": {"terms": {"field": "_index"}}, "g": {"global": {}, "aggs": {"t": {"terms": {"field": "h_word"}}}}}}),
        json!({"suggest": {"text": "canarx abx", "s": {"term": {"field": "h_text"}}, "v": {"term": {"field": "v_text", "suggest_mode": "always", "min_word_length": 2}}}}),
        json!({"query": {"bool": {"should": [{"match": {"v_text": "abc"}}, {"match": {"h_text": "abc"}}], "_name": "x"}}}),
        json!({"query": {"bool": {"must_not": {"match": {"h_text": "canary"}}}}}),
        json!({"query": {"has_child": {"type": "x", "query": {"match_all": {}}}}}),
        json!({"sort": ["_doc"]}),
        json!({"sort": [{"_doc": "desc"}], "size": 3}),
        json!({"sort": ["_score", {"_doc": "desc"}], "query": {"match": {"v_text": "abc"}}}),
        json!({"terminate_after": 3}),
        json!({"terminate_after": 5, "size": 0, "query": {"range": {"n": {"gt": 5}}}}),
        // `random_score` without a field also depends on what the segment is called. This does not.
        json!({"query": {"script_score": {"query": {"match_all": {}}, "script": "randomScore(5)"}}}),
        // The text of the error says which document it was.
        json!({"query": {"script_score": {"query": {"term": {"_id": "30"}}, "script": "Double.NaN"}}}),
        json!({"query": {"function_score": {"query": {"term": {"_id": "30"}}, "script_score": {"script": "Double.NaN"}}}}),
        json!({"profile": true, "query": {"match": {"h_word": "canary"}}}),
        json!({"from": 3, "size": 4, "collapse": {"field": "v_word", "inner_hits": {"name": "x", "size": 3}}, "sort": ["n"]}),
        json!({"size": 0, "aggs": {"a": {"random_sampler": {"probability": 0.4, "seed": 3}, "aggs": {"t": {"terms": {"field": "v_word"}}}}}}),
        json!({"size": 0, "aggs": {"a": {"terms": {"field": "v_word", "size": 1, "shard_size": 1}, "aggs": {"h": {"top_hits": {"sort": ["_doc"]}}}}}}),
        json!({"query": {"percolate": {"field": "v_query", "index": "idx_a", "id": "4"}}}),
        json!({"query": {"percolate": {"field": "h_query", "index": "idx_a", "id": "4"}}}),
        json!({"query": {"geo_shape": {"v_shape": {"indexed_shape": {"index": "idx_a", "id": "4", "path": "h_shape"}}}}}),
        json!({"query": {"geo_shape": {"v_shape": {"indexed_shape": {"index": "idx_a", "id": "4", "path": "v_shape"}}}}}),
        json!({"profile": false, "indices_boost": [{"idx_a": 2}], "query": {"match": {"v_text": "abc"}}}),
        json!({"query": {"geo_bounding_box": {"h_point": {"top_left": "60,0", "bottom_right": "0,60"}}}}),
        json!({"knn": {"field": "h_dense", "query_vector": [1, 2], "k": 3, "num_candidates": 9}}),
        json!({"knn": {"field": "v_dense", "query_vector": [1, 2], "k": 3, "num_candidates": 9, "filter": {"match": {"h_word": "canary"}}}}),
        json!({"retriever": {"rrf": {"filter": {"match": {"h_word": "canary"}}, "retrievers": [{"standard": {}}]}}}),
        json!({"collapse": {"field": "v_word", "inner_hits": {"name": "x"}}, "retriever": {"rrf": {"retrievers": [
            {"standard": {"query": {"match": {"v_text": "abc"}}}},
            {"standard": {"query": {"match": {"h_text": "canary"}}}},
            {"standard": {"query": {"match_all": {}}, "sort": ["h_long", "n"]}},
            {"knn": {"field": "h_dense", "query_vector": [1, 2], "k": 3, "num_candidates": 9}},
            {"knn": {"field": "v_dense", "query_vector": [1, 2], "k": 3, "num_candidates": 9}},
        ]}}}),
    ];
    for q in [
        "abc",
        "canary",
        "canar*",
        "h_word:canary",
        "h_*:canary",
        "\\*:canary",
        "*:abc",
        "secret.a:canary",
        "5",
        "900",
    ] {
        out.push(json!({"query": {"query_string": {"query": q}}}));
        out.push(json!({"query": {"query_string": {"query": q, "lenient": true, "fields": ["*"]}}, "explain": true}));
        out.push(json!({"query": {"simple_query_string": {"query": q}}, "highlight": {"require_field_match": false, "fields": {"*": {}}}}));
        for f in ["*", "h_*", "*_text", "mix.*", "nest.*"] {
            for kind in ["best_fields", "most_fields", "cross_fields", "phrase"] {
                let q = json!({"query": q, "fields": [f], "type": kind, "lenient": true});
                out.push(json!({"query": {"multi_match": q}, "highlight": {"fields": {"*": {}, "h_*": {}}}}));
            }
        }
    }
    out
}

/// The answers to many searches of one index.
fn many(who: &As, index: &str, l: &[Value], ids: &[String; 2]) -> Vec<Value> {
    // What a request says about other documents is about the same index.
    let b: String = l.iter().map(|b| format!("{{}}\n{b}\n").replace("idx_a", index)).collect();
    let (st, r) = who.raw("POST", &format!("/{index}/_msearch"), Value::String(b));
    let mut r = plain(&r, ids);
    if st == 200 {
        let r = r["responses"].as_array().unwrap().clone();
        assert_eq!(r.len(), l.len());
        return r;
    }
    if l.len() == 1 {
        return vec![r.take()];
    }
    // One that cannot be read is an answer to all of them.
    let (x, y) = l.split_at(l.len() / 2);
    [many(who, index, x, ids), many(who, index, y, ids)].concat()
}

fn ids(root: &As) -> [String; 2] {
    ["idx_a", "idx_c"].map(|i| {
        let r = root.ok("GET", &format!("/{i}/_settings"), Value::Null);
        r[i]["settings"]["index"]["uuid"].as_str().unwrap().to_string()
    })
}

/// Those who ask.
struct People<'a> {
    /// Those who do not see everything, with how the names of the indices begin for them.
    some: Vec<(As<'a>, &'a str)>,
    /// Somebody who does.
    root: (As<'a>, &'a str),
    /// The ids of the indices.
    ids: [String; 2],
}

impl<'a> People<'a> {
    fn here(t: &'a T) -> People<'a> {
        let some = vec![(of(t, "ann"), ""), (of(t, "bob"), "")];
        People { some, root: (of(t, "root"), ""), ids: ids(&of(t, "root")) }
    }
}

/// Asks everything about both indices. `short` leaves out most of it.
fn compare(p: &People, short: bool) {
    let ids = &p.ids;
    let mut jobs: Vec<(String, Vec<Value>)> = vec![("general".into(), general())];
    for (i, k) in kinds().into_iter().enumerate() {
        if short && i % 5 != 2 {
            continue;
        }
        for (n, side) in ["h", "v"].into_iter().enumerate() {
            let asked: Vec<Value> = k.4.iter().flat_map(|v| about(&format!("{side}_{}", k.0), v)).collect();
            jobs.push((format!("{side}_{}", k.0), asked));
            if n == 0 && k.0 == "text" {
                for f in [
                    "h_text.raw",
                    "h_text.keyword",
                    "mix.h",
                    "nest.h",
                    "secret.a",
                    "secret",
                    "h_other",
                    "v_way",
                    "h_twice",
                    "h_more",
                    "h_more.a",
                ] {
                    jobs.push((f.into(), about(f, &json!("canary"))));
                }
                for f in ["v_text.raw", "mix.v", "nest.v", "v_other", "v_twice", "v_all"] {
                    jobs.push((f.into(), about(f, &json!("abc"))));
                }
            }
        }
    }
    for o in jobs.iter_mut().flat_map(|j| j.1.iter_mut().step_by(3)).filter_map(Value::as_object_mut) {
        o.entry("profile").or_insert(json!(true));
    }
    let bad = std::sync::Mutex::new(Vec::new());
    // For each field, how many requests there were, and how many would have shown something hidden.
    let noticed = std::sync::Mutex::new(BTreeMap::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| loop {
                let n = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some((f, l)) = jobs.get(n) else { return };
                let mut never = Vec::new();
                for (n, (who, at)) in p.some.iter().enumerate() {
                    never = many(who, &format!("{at}idx_c"), l, ids);
                    let got = many(who, &format!("{at}idx_a"), l, ids);
                    for ((q, a), c) in l.iter().zip(got).zip(&never) {
                        // How long that took, and how often something was done, tells about hidden objects.
                        let told = a.pointer("/profile/shards/0").map(|s| format!("measured: {s}"));
                        if let Some(d) = told.or_else(|| differs(&timeless(a), &timeless(c.clone()), "")) {
                            bad.lock().unwrap().push(format!("{n} {f} {q}\n    {d}"));
                        }
                    }
                }
                let mut all = many(&p.root.0, &format!("{}idx_a", p.root.1), l, ids);
                // That whole documents show more is not worth much as a proof.
                all.iter_mut().chain(&mut never).for_each(sourceless);
                let [all, never] = [all, never].map(|l| l.into_iter().map(timeless).collect::<Vec<_>>());
                let shown = all.iter().zip(&never).filter(|(a, c)| differs(a, c, "").is_some()).count();
                noticed.lock().unwrap().insert(f.clone(), (l.len(), shown));
            });
        }
    });
    let bad = bad.into_inner().unwrap();
    let noticed = noticed.into_inner().unwrap();
    let all: usize = noticed.values().map(|n| n.0).sum();
    println!("{all} searches, {} differ", bad.len());
    // One of each kind says more than all of them.
    for b in bad.iter().take(60) {
        println!("{b}");
    }
    assert!(bad.is_empty(), "{} of {all} searches show something", bad.len());
    println!("{noticed:?}");
    for (f, (asked, shown)) in noticed {
        let hidden = !f.starts_with("v_") || f == "v_way";
        // Nothing can be asked about some of them.
        let mute = ["h_off", "h_blob", "h_more", "secret", "mix.v", "nest.v"].contains(&&*f);
        assert!(
            !hidden || mute || shown * 4 > asked,
            "only {shown} of {asked} searches for {f} would show something"
        );
    }
}

/// What is not a search. In the texts, `idx_a` stands for either index.
fn others() -> Vec<(&'static str, String, Value)> {
    let mut out: Vec<(&str, String, Value)> = Vec::new();
    let mut get = |p: &str| out.push(("GET", p.to_string(), Value::Null));
    for id in ["1", "4", "5", "7", "none"] {
        for how in [
            "",
            "?_source=h_*,v_long",
            "?_source_includes=secret",
            "?_source_excludes=v_*",
            "?stored_fields=h_word,v_word",
            "?realtime=false",
        ] {
            get(&format!("/idx_a/_doc/{id}{how}"));
            get(&format!("/idx_a/_source/{id}{how}"));
        }
        for f in ["*", "h_*", "h_word,secret.a,v_word", "v_all,v_text*", "nest.*", "mix.*", ""] {
            get(&format!("/idx_a/_termvectors/{id}?fields={f}&term_statistics=true"));
        }
        get(&format!("/idx_a/_explain/{id}?q=h_word:canary"));
        get(&format!("/idx_a/_explain/{id}?q=v_word:abc&_source=true&stored_fields=h_word"));
        get(&format!("/idx_a/_explain/{id}?q=canary"));
    }
    for p in [
        "",
        "/_mapping",
        "/_mapping/field/*",
        "/_mapping/field/h_*",
        "/_mapping/field/h_word",
        "/_mapping/field/v_way",
    ] {
        get(&format!("/idx_a{p}"));
        get(&format!("/idx_a{p}?include_defaults=true"));
    }
    for q in [
        "canary",
        "h_word:canary",
        "h_long:%3E5",
        "_exists_:h_long",
        "_exists_:secret.a",
        "v_way:canary",
        "h_flat.a:canary",
    ] {
        for api in ["_search", "_count", "_validate/query"] {
            get(&format!("/idx_a/{api}?q={q}&explain=true"));
        }
        get(&format!("/_cat/count/idx_a?format=json&h=count&q={q}"));
    }
    for f in ["*", "h_*", "h_word", "h_flat.*", "secret*", "v_*", "mix.*", "nest*", "v_text.*"] {
        get(&format!("/idx_a/_field_caps?fields={f}"));
        get(&format!("/idx_a/_field_caps?fields={f}&include_unmapped=true&filters=-nested"));
        get(&format!("/idx_a/_search?docvalue_fields={f}&sort=n&stored_fields={f}"));
        get(&format!("/idx_a/_search?df={f}&q=canary&lenient=true"));
    }
    get("/_resolve/index/idx_a");
    get("/idx_a/_search_shards");
    let mut post = |p: &str, b: Value| out.push(("POST", p.to_string(), b));
    for f in [
        "h_word",
        "h_text",
        "h_text.raw",
        "h_flat.a",
        "secret.a",
        "v_way",
        "mix.h",
        "nest.h",
        "h_same",
        "v_word",
        "v_text",
        "h_none",
    ] {
        post("/idx_a/_terms_enum", json!({"field": f, "string": "c"}));
        post("/idx_a/_terms_enum", json!({"field": f, "string": ""}));
        post("/idx_a/_analyze", json!({"field": f, "text": "A Canary"}));
        let q = json!({"term": {f: "canary"}});
        post("/idx_a/_count", json!({"query": q}));
        post("/idx_a/_field_caps?fields=v_long", json!({"index_filter": q}));
        post(
            "/idx_a/_field_caps?fields=x",
            json!({"runtime_mappings": {"x": {"type": "long"}}, "index_filter": q}),
        );
        post("/idx_a/_validate/query?explain=true", json!({"query": q}));
        post("/idx_a/_validate/query?rewrite=true", json!({"query": {"match": {f: "canary"}}}));
        post("/idx_a/_explain/5", json!({"query": q}));
        post(
            "/idx_a/_termvectors",
            json!({"doc": {"v_word": "abc", f: "canary"}, "term_statistics": true, "fields": [f, "v_*"]}),
        );
        let analyzers = json!({f: "keyword", "v_text": "keyword"});
        post(
            "/idx_a/_mtermvectors",
            json!({"docs": [
                {"_id": "4", "fields": [f], "filter": {}},
                {"_id": "5", "fields": [f, "v_text"], "per_field_analyzer": analyzers},
            ]}),
        );
        post("/idx_a/_terms_enum", json!({"field": "v_word", "string": "", "index_filter": q}));
        post(
            "/idx_a/_search/template",
            json!({"source": {"query": {"term": {"{{f}}": "canary"}}}, "params": {"f": f}}),
        );
        post(
            "/idx_a/_mget",
            json!({"docs": [{"_id": "4", "_source": [f]}, {"_id": "5", "stored_fields": [f]}]}),
        );
        // Columns that are not there are mistakes. The texts of those may not say more either.
        for p in [
            format!("WHERE {f} == \"canary\" | STATS c = COUNT(*)"),
            format!("WHERE {f} IS NOT NULL | KEEP n"),
            format!("STATS c = COUNT({f}), m = MAX({f})"),
            format!("STATS c = COUNT(*) BY {f} | SORT {f}"),
            format!("SORT {f} DESC NULLS LAST, n | KEEP n | LIMIT 5"),
            format!("KEEP n, {f} | SORT n"),
            format!("DROP {f} | SORT n | LIMIT 3"),
            format!("RENAME {f} AS x | KEEP x"),
            format!("EVAL x = CONCAT({f}, \"-\") | KEEP n, x | SORT n"),
            format!("WHERE MATCH({f}, \"canary\") | KEEP n | SORT n"),
            format!("WHERE {f} LIKE \"can*\" | KEEP n | SORT n"),
        ] {
            post("/_query", json!({"query": format!("FROM idx_a | {p}")}));
        }
        for q in [
            format!("SELECT {f} FROM idx_a ORDER BY n"),
            format!("SELECT n FROM idx_a WHERE {f} = 'canary' ORDER BY n"),
            format!("SELECT COUNT({f}), MAX(n) FROM idx_a"),
            format!("SELECT {f}, COUNT(*) FROM idx_a GROUP BY {f}"),
            format!("SELECT n FROM idx_a ORDER BY {f}, n"),
            format!("SELECT n FROM idx_a WHERE MATCH({f}, 'canary') ORDER BY n"),
        ] {
            post("/_sql?format=json", json!({"query": q, "field_multi_value_leniency": true}));
        }
    }
    for f in ["h_long", "h_date", "h_ip", "h_double", "h_flag", "h_version", "h_point", "h_twice", "h_nanos"]
    {
        for p in [
            format!("STATS c = COUNT({f}), m = MAX({f})"),
            format!("KEEP {f}"),
            format!("WHERE {f} > 5 | KEEP n"),
        ] {
            post("/_query", json!({"query": format!("FROM idx_a | {p} | LIMIT 100")}));
        }
        post("/_sql?format=json", json!({"query": format!("SELECT MIN({f}), AVG({f}) FROM idx_a")}));
    }
    for q in [
        "FROM idx_a | SORT n",
        "FROM idx_a METADATA _id, _source, _score, _ignored | SORT n | KEEP n, _*",
        "FROM idx_a METADATA _source | SORT n | KEEP _source",
        "FROM idx_a | KEEP h_* | LIMIT 5",
        "FROM idx_a | KEEP * | SORT n | LIMIT 5",
        "FROM idx_a | DROP v_* | SORT n",
        "FROM idx_a | WHERE QSTR(\"canary\") | KEEP n",
        "FROM idx_a | WHERE QSTR(\"h_word:canary\") | KEEP n",
        "FROM idx_a | WHERE KQL(\"h_word:canary\") | KEEP n",
        "FROM idx_a | WHERE KQL(\"canary\") | KEEP n",
        "FROM idx_a | WHERE n < 5 | LOOKUP JOIN idx_a ON n",
        "FROM idx_a | STATS COUNT(*)",
    ] {
        post("/_query?drop_null_columns=true", json!({"query": q}));
        post("/_query", json!({"query": q, "filter": {"match": {"v_word": "abc"}}}));
        post("/_query", json!({"query": q, "filter": {"match": {"h_word": "canary"}}}));
    }
    for q in [
        "SELECT * FROM idx_a ORDER BY n",
        "SHOW COLUMNS IN idx_a",
        "DESCRIBE idx_a",
        "SELECT n FROM idx_a WHERE QUERY('canary')",
        "SELECT SCORE(), n FROM idx_a WHERE QUERY('h_word:canary')",
    ] {
        for f in [json!({"match_all": {}}), json!({"match": {"h_word": "canary"}})] {
            post("/_sql?format=json", json!({"query": q, "field_multi_value_leniency": true, "filter": f}));
        }
    }
    post("/idx_a/_mget", json!({"ids": ["1", "2", "7", "11"]}));
    post(
        "/_mget",
        json!({"docs": [{"_index": "idx_a", "_id": "4"}, {"_index": "idx_a", "_id": "5", "_source": {"includes": ["h_*"]}}]}),
    );
    post(
        "/idx_a/_async_search?wait_for_completion_timeout=30s",
        json!({"sort": ["n"], "query": {"exists": {"field": "h_word"}}}),
    );
    post("/idx_a/_async_search?wait_for_completion_timeout=30s", json!({"sort": ["n"]}));
    post(
        "/_render/template",
        json!({"source": {"query": {"term": {"h_word": "{{x}}"}}}, "params": {"x": 1}}),
    );
    out
}

/// Asks what is not a search about both indices.
fn compare_others(p: &People) {
    let (all, mut bad, mut noticed, mut refused) = (others(), Vec::new(), 0, 0);
    for (m, path, b) in &all {
        let ask = |(who, at): &(As, &str), i: &str| {
            let i = format!("{at}{i}");
            let b = match b {
                Value::Null => Value::Null,
                b => serde_json::from_str(&b.to_string().replace("idx_a", &i)).unwrap(),
            };
            let (st, r) = who.raw(m, &path.replace("idx_a", &i), b);
            (st, plain(&r, &p.ids))
        };
        let mut never = Value::Null;
        for (n, who) in p.some.iter().enumerate() {
            let (st, v) = ask(who, "idx_c");
            never = v;
            let (s, got) = ask(who, "idx_a");
            let d = match s == st {
                true => differs(&got, &never, ""),
                false => Some(format!("{s} {got} instead of {st} {never}").chars().take(600).collect()),
            };
            bad.extend(d.map(|d| format!("{n} {m} {path} {b}\n    {d}")));
        }
        let (s, got) = ask(&p.root, "idx_a");
        noticed += (got != never) as usize;
        // What another cluster is not asked tells nobody anything.
        refused += (s >= 400) as usize;
    }
    // Page after page, also in the order in which the documents lie there.
    let pages = |(who, at): &(As, &str), i: &str, b: Value| {
        let i = format!("{at}{i}");
        let mut out = Vec::new();
        let id = who.ok("POST", &format!("/{i}/_pit?keep_alive=1m"), Value::Null)["id"].clone();
        let mut next = b.clone();
        next["pit"] = json!({"id": id});
        for _ in 0..3 {
            let r = who.ok("POST", "/_search", next.clone());
            next["search_after"] =
                r["hits"]["hits"].as_array().and_then(|l| l.last()).map_or(json!([0]), |h| h["sort"].clone());
            out.push(r["hits"].clone());
        }
        let mut r = who.ok("POST", &format!("/{i}/_search?scroll=1m"), b);
        for _ in 0..3 {
            out.push(r["hits"].clone());
            r = who.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": r["_scroll_id"]}));
        }
        plain(&json!(out).to_string(), &p.ids)
    };
    for b in [
        json!({"size": 4}),
        json!({"size": 4, "sort": ["_doc"]}),
        json!({"size": 3, "sort": [{"n": "desc"}]}),
        json!({"size": 3, "query": {"match": {"v_text": "abc"}}, "sort": ["_score"]}),
        json!({"size": 4, "sort": [{"h_long": "asc"}]}),
    ] {
        for (n, who) in p.some.iter().enumerate() {
            let d = differs(&pages(who, "idx_a", b.clone()), &pages(who, "idx_c", b.clone()), "");
            bad.extend(d.map(|d| format!("{n} pages {b}\n    {d}")));
        }
    }
    println!(
        "{} requests, {refused} refused, {noticed} would show something, {} differ",
        all.len(),
        bad.len()
    );
    bad.iter().take(60).for_each(|b| println!("{b}"));
    assert!(bad.is_empty());
    assert!(noticed * 2 > all.len() - refused);
}

#[test]
fn searches_know_nothing() {
    let t = server(|_| {});
    twins(&t, json!({}));
    compare(&People::here(&t), false);
}

#[test]
fn nothing_else_knows_either() {
    let t = server(|_| {});
    twins(&t, json!({}));
    compare_others(&People::here(&t));
}

#[test]
fn searches_know_nothing_on_several_nodes() {
    let mut n = Nodes::down(3, with_root);
    n.shape = Some(|c| {
        c.copies = Some(1);
        c.shards = Some(3);
    });
    (0..3).for_each(|i| n.start(i));
    wait("a leader", || of(&n[0], "root").req("PUT", "/first", Value::Null).0 == 200);
    twins(&n[0], json!({"number_of_shards": 3}));
    let there = |t: &T| of(t, "bob").req("GET", "/idx_c/_count", Value::Null).1["count"] == 39;
    wait("everywhere", || n.up().all(there));
    compare(&People::here(&n[1]), true);
    n.up().for_each(|t| compare_others(&People::here(t)));

    let root = of(&n[0], "root");
    staff(&n[0]);
    root.ok("PUT", "/staff/_alias/everything", Value::Null);
    let few = json!({"grant": ["n", "name"]});
    let role = json!({"indices": [
        {"names": ["staff"], "privileges": ["read"], "field_security": few},
        {"names": ["everything"], "privileges": ["read"]}]});
    add(&n[0], "joe", role);
    wait("joe", || {
        n.up().all(|t| of(t, "joe").req("GET", "/everything/_count", Value::Null).1["count"] == 4)
    });
    n.up().for_each(|t| two_names(&of(t, "joe")));
}

/// While some node may have an older version, there is no role that hides something.
#[test]
fn only_when_all_nodes_know_it() {
    let mut n = Nodes::down(3, with_root);
    (0..3).for_each(|i| n.start(i));
    let made = |t: &T, name: &str, b: &Value| {
        of(t, "root").req("PUT", &format!("/_security/role/{name}"), b.clone())
    };
    let plain = json!({"indices": [{"names": ["x"], "privileges": ["read"]}]});
    wait("a leader", || made(&n[0], "first", &plain).0 == 200);
    // What they have heard of each other. The third one is away after that, and nobody knows what it is now.
    (0..3).for_each(|i| n.stop(i));
    for i in 0..3 {
        std::fs::write(n.data(i).join("cluster/level"), "11").unwrap();
    }
    (0..2).for_each(|i| n.start(i));
    wait("a leader", || made(&n[0], "second", &plain).0 == 200);
    let veil = json!({"grant": ["a"]});
    let roles = ["indices", "index", "remote_indices"].map(|k| {
        let mut g = json!({"names": ["x"], "privileges": ["read"], "field_security": veil});
        if k == "remote_indices" {
            g["clusters"] = json!(["*"]);
        }
        json!({ k: [g] })
    });
    let key = json!({"name": "k", "role_descriptors": {"r": roles[0]}});
    for t in n.up() {
        for b in &roles {
            let (st, r) = made(t, "hides", b);
            assert!(st == 400 && r.to_string().contains("needs all nodes of the cluster"), "{b}: {st} {r}");
        }
        assert_eq!(of(t, "root").req("POST", "/_security/api_key", key.clone()).0, 400);
        // This one hides nothing.
        let all = json!({"indices": [{"names": ["x"], "privileges": ["read"], "field_security": {"grant": ["*"]}}]});
        assert_eq!(made(t, "all", &all).0, 200);
    }
    n.start(2);
    for t in n.up() {
        wait("all of them", || made(t, "hides", &roles[0]).0 == 200);
        roles.iter().for_each(|b| assert_eq!(made(t, "hides", b).0, 200));
        of(t, "root").ok("POST", "/_security/api_key", key.clone());
    }
}

/// The indices are in another cluster. What is hidden is up to a role here, or to the key that this one has there.
#[test]
fn another_cluster_tells_nothing() {
    let far = server(|_| {});
    twins(&far, json!({}));
    let key = |veil: Option<Value>| {
        let all = json!(["read", "read_cross_cluster", "view_index_metadata"]);
        let mut l = json!([{"names": ["idx_a"], "privileges": all}, {"names": ["idx_c"], "privileges": all}]);
        if let Some(v) = veil {
            l[0]["field_security"] = v;
        }
        let b = json!({"name": "k", "role_descriptors": {"r": {"indices": l}}});
        of(&far, "root").ok("POST", "/_security/api_key", b)["encoded"].as_str().unwrap().to_string()
    };
    let veils = veils(&kinds());
    let ways: String = [("r1", None), ("r2", Some(veils[1].clone()))]
        .map(|(n, v)| format!("[remote.{n}]\nurl = \"http://{}\"\napi_key = \"{}\"\n", far.addr, key(v)))
        .concat();
    let remote = toml::from_str::<pudu::config::Config>(&ways).unwrap().remote;
    let near = server(|c| c.remote = remote.clone());
    let all = json!(["read", "read_cross_cluster", "view_index_metadata"]);
    let role = json!({"remote_indices": [
        {"clusters": ["r1"], "names": ["idx_a"], "privileges": all, "field_security": veils[0]},
        {"clusters": ["r1"], "names": ["idx_c"], "privileges": all},
    ]});
    add(&near, "ann", role);
    let p = People {
        some: vec![(of(&near, "ann"), "r1:"), (of(&near, "root"), "r2:")],
        root: (of(&near, "root"), "r1:"),
        ids: ids(&of(&far, "root")),
    };
    compare(&p, true);
    compare_others(&p);
}

/// Four people, of whom not everybody sees everything.
fn staff(t: &T) {
    let root = of(t, "root");
    root.ok("PUT", "/staff", json!({"mappings": {"properties": {
        "n": {"type": "long"}, "name": {"type": "keyword"}, "team": {"type": "keyword"}, "pay": {"type": "long"},
        "home": {"properties": {"city": {"type": "keyword"}, "street": {"type": "keyword"}}}}}}));
    for (n, team) in [(1, "a"), (2, "b"), (3, "a"), (4, "b")] {
        let d = json!({"n": n, "name": format!("p{n}"), "team": team, "pay": n * 100,
            "home": {"city": "x", "street": format!("s{n}")}});
        root.ok("PUT", &format!("/staff/_doc/{n}?refresh=true"), d);
    }
}

/// A role for `staff` with these privileges, fields and documents.
fn part(privileges: &[&str], fields: Value, query: Value) -> Value {
    let mut i = json!({"names": ["staff"], "privileges": privileges});
    if !fields.is_null() {
        i["field_security"] = fields;
    }
    if !query.is_null() {
        i["query"] = query;
    }
    json!({"indices": [i]})
}

#[test]
fn changes_by_those_who_see_a_part() {
    let t = server(|_| {});
    staff(&t);
    let root = of(&t, "root");
    let mut role = part(
        &["read", "write", "view_index_metadata"],
        json!({"grant": ["n", "name", "team", "home.*"], "except": ["home.street"]}),
        Value::Null,
    );
    role["indices"].as_array_mut().unwrap().push(json!({"names": ["copy"], "privileges": ["all"]}));
    add(&t, "ann", role.clone());
    let ann = of(&t, "ann");
    assert_eq!(root.ok("GET", "/_security/role/ann", Value::Null)["ann"]["indices"], role["indices"]);
    let one = json!({"n": 1, "name": "p1", "team": "a", "home": {"city": "x"}});
    assert_eq!(ann.ok("GET", "/staff/_doc/1", Value::Null)["_source"], one);
    let m = ann.ok("GET", "/staff/_mapping", Value::Null);
    assert_eq!(keys(&m["staff"]["mappings"]["properties"]), ["home", "n", "name", "team"]);
    assert_eq!(keys(&m["staff"]["mappings"]["properties"]["home"]["properties"]), ["city"]);

    // What they do not see would be lost, or show itself.
    ann.no("POST", "/staff/_update/1", json!({"doc": {"name": "x"}}));
    ann.no("POST", "/staff/_update/9", json!({"doc": {"name": "x"}, "doc_as_upsert": true}));
    ann.no("POST", "/staff/_update_by_query", json!({"query": {"term": {"n": 1}}}));
    let b = json!({"update": {"_id": "1"}}).to_string() + "\n{\"doc\": {\"name\": \"x\"}}\n";
    let r = ann.ok("POST", "/staff/_bulk", Value::String(b));
    assert_eq!(r["items"][0]["update"]["status"], 403, "{r}");
    // Whole documents are their own.
    let new = json!({"n": 5, "name": "p5", "team": "a", "pay": 500});
    ann.ok("PUT", "/staff/_doc/5?refresh=true", new.clone());
    assert_eq!(root.ok("GET", "/staff/_doc/5", Value::Null)["_source"], new);
    assert_eq!(
        ann.ok("GET", "/staff/_doc/5", Value::Null)["_source"],
        json!({"n": 5, "name": "p5", "team": "a"})
    );

    // A copy has what they see.
    ann.ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "staff"}, "dest": {"index": "copy"}}),
    );
    assert_eq!(root.ok("GET", "/copy/_doc/1", Value::Null)["_source"], one);
    let hidden = json!({"range": {"pay": {"gt": 0}}});
    let r = ann.ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "staff", "query": hidden}, "dest": {"index": "copy"}}),
    );
    assert_eq!(r["total"], 0, "{r}");

    // What is deleted would tell what is in there.
    for q in [hidden, json!({"term": {"home.street": "s1"}}), json!({"query_string": {"query": "s1"}})] {
        let r = ann.ok("POST", "/staff/_delete_by_query?refresh=true", json!({"query": q}));
        assert_eq!((&r["total"], &r["deleted"]), (&json!(0), &json!(0)), "{q}: {r}");
    }
    let r = ann.ok("POST", "/staff/_delete_by_query?refresh=true", json!({"query": {"term": {"team": "b"}}}));
    assert_eq!(r["deleted"], 2, "{r}");
    ann.ok("DELETE", "/staff/_doc/5?refresh=true", Value::Null);
    assert_eq!(root.find("staff", json!({})), [1, 3]);

    // New fields are there at once, or not at all.
    root.ok(
        "PUT",
        "/staff/_mapping",
        json!({"properties": {
        "bonus": {"type": "long"}, "home": {"properties": {"zip": {"type": "long"}}}}}),
    );
    root.ok("PUT", "/staff/_doc/6?refresh=true", json!({"n": 6, "bonus": 7, "home": {"zip": 8}, "other": 9}));
    assert_eq!(ann.ok("GET", "/staff/_doc/6", Value::Null)["_source"], json!({"n": 6, "home": {"zip": 8}}));
    for (q, n) in [(json!({"home.zip": 8}), 1), (json!({"bonus": 7}), 0), (json!({"other": 9}), 0)] {
        assert_eq!(ann.ok("POST", "/staff/_count", json!({"query": {"term": q}}))["count"], n);
    }
    let m = ann.raw("GET", "/staff/_mapping", Value::Null).1;
    assert!(m.contains("zip") && !m.contains("bonus") && !m.contains("other"), "{m}");

    // Data for others is made of everything, so only those make it who see that.
    root.ok(
        "PUT",
        "/_enrich/policy/pay",
        json!({"match": {"indices": "staff", "match_field": "name", "enrich_fields": ["pay"]}}),
    );
    let mut more = role;
    more["cluster"] = json!(["manage_enrich"]);
    root.ok("PUT", "/_security/role/ann", more);
    ann.no("POST", "/_enrich/policy/pay/_execute", Value::Null);
    root.ok("POST", "/_enrich/policy/pay/_execute", Value::Null);
}

#[test]
fn roles_and_keys_together() {
    let t = server(|_| {});
    staff(&t);
    let root = of(&t, "root");
    let (none, read) = (Value::Null, ["read"]);
    let roles = [
        ("names", part(&read, json!({"grant": ["n", "name"]}), none.clone())),
        ("teams", part(&read, json!({"grant": ["n", "team"]}), none.clone())),
        ("not-pay", part(&read, json!({"grant": "*", "except": "pay"}), none.clone())),
        ("a-only", part(&read, none.clone(), json!({"term": {"team": "a"}}))),
        ("a-names", part(&read, json!({"grant": ["n", "name"]}), json!({"term": {"team": "a"}}))),
        ("nothing", part(&read, json!({"grant": []}), none.clone())),
        ("all", part(&read, none.clone(), none.clone())),
        // This says nothing about what is read.
        ("writes", part(&["write"], none.clone(), none.clone())),
    ];
    for (n, r) in roles {
        root.ok("PUT", &format!("/_security/role/{n}"), r);
    }
    let all: &[&str] = &["home", "n", "name", "pay", "team"];
    let cases: [(&[&str], &[&str], i32); 12] = [
        (&["names"], &["n", "name"], 4),
        (&["names", "teams"], &["n", "name", "team"], 4),
        (&["names", "not-pay"], &["home", "n", "name", "team"], 4),
        (&["names", "all"], all, 4),
        (&["names", "writes"], &["n", "name"], 4),
        (&["a-only"], all, 2),
        // The field that a filter is about need not be one that they see.
        (&["a-names"], &["n", "name"], 2),
        (&["a-names", "a-only"], all, 2),
        (&["a-names", "teams"], &["n", "name", "team"], 4),
        // As in Elasticsearch, one gives the documents and the other one the fields.
        (&["a-only", "names"], all, 4),
        (&["nothing"], &[], 4),
        (&["nothing", "teams"], &["n", "team"], 4),
    ];
    let seen = |who: &As, i: &str| {
        let r = who.ok("POST", &format!("/{i}/_search"), json!({"size": 50}));
        let l = r["hits"]["hits"].as_array().unwrap().clone();
        let mut k: Vec<String> = l.iter().flat_map(|h| keys(&h["_source"])).map(String::from).collect();
        k.sort();
        k.dedup();
        // One by one, it is the same.
        for h in &l {
            let d = who.ok("GET", &format!("/{i}/_doc/{}", h["_id"].as_str().unwrap()), Value::Null);
            assert_eq!(d["_source"], h["_source"]);
        }
        (k, l.len() as i32)
    };
    for (roles, fields, n) in cases {
        root.ok("PUT", "/_security/user/ann", json!({"password": PW, "roles": roles}));
        let ann = of(&t, "ann");
        assert_eq!(seen(&ann, "staff"), (fields.iter().map(|f| f.to_string()).collect(), n), "{roles:?}");
        let pay = ann.ok("POST", "/staff/_count", json!({"query": {"exists": {"field": "pay"}}}));
        assert_eq!(pay["count"], if fields.contains(&"pay") { n } else { 0 }, "{roles:?}");
        // Fields that they make up change nothing about which documents that are.
        let mine = json!({"team": {"type": "keyword", "script": "emit('a')"}, "pay": {"type": "long", "script": "emit(1)"}});
        let r = ann.ok(
            "POST",
            "/staff/_search",
            json!({"runtime_mappings": mine, "query": {"term": {"team": "a"}}, "fields": ["pay"]}),
        );
        assert_eq!(r["hits"]["total"]["value"], n, "{roles:?}");
        assert!(
            r["hits"]["hits"].as_array().unwrap().iter().all(|h| h["fields"]["pay"] == json!([1])),
            "{r}"
        );
        // What the role itself looks for is not told.
        let r = ann.raw("GET", "/staff/_validate/query?explain=true&q=n:1", Value::Null).1;
        assert!(!r.contains("team"), "{r}");
        let r = ann.raw("GET", "/staff/_search?explain=true&q=n:1", Value::Null).1;
        assert!(fields.contains(&"team") || !r.contains("team"), "{r}");
    }

    // A key can do no more than its owner, and no more than it says.
    let key = |who: &As, roles: Value| {
        let k = who.ok("POST", "/_security/api_key", json!({"name": "k", "role_descriptors": roles}));
        As(&t, format!("ApiKey {}", k["encoded"].as_str().unwrap()))
    };
    let mut names = part(&["read"], json!({"grant": ["n", "name"]}), Value::Null);
    names["cluster"] = json!(["manage_own_api_key"]);
    root.ok("PUT", "/_security/role/names", names);
    root.ok("PUT", "/_security/user/ann", json!({"password": PW, "roles": ["names"]}));
    let ann = of(&t, "ann");
    let few = |f: &[&str]| f.iter().map(|f| f.to_string()).collect::<Vec<_>>();
    let teams = part(&["read"], json!({"grant": ["n", "team"]}), Value::Null);
    let every = part(&["read"], Value::Null, Value::Null);
    assert_eq!(seen(&key(&ann, json!({})), "staff").0, few(&["n", "name"]));
    assert_eq!(seen(&key(&ann, json!({"r": every})), "staff").0, few(&["n", "name"]));
    assert_eq!(seen(&key(&ann, json!({"r": teams})), "staff").0, few(&["n"]));
    assert_eq!(seen(&key(&root, json!({"r": teams})), "staff").0, few(&["n", "team"]));
    let (st, _) = ann.req("POST", "/_security/api_key", json!({"name": "k", "role_descriptors": {"r": {"indices": [
        {"names": ["staff"], "privileges": ["read"], "field_security": {"grant": ["a"], "except": ["b"]}}]}}}));
    assert_eq!(st, 400);
}

/// By its two names, the same index has different fields, also in the same request.
fn two_names(ann: &As) {
    let row = |name: &str, id: &str| json!({"_index": name, "_id": id});
    let l = [("staff", "1"), ("everything", "1"), ("staff", "2"), ("everything", "2"), ("staff", "3")];
    for l in [l.to_vec(), l[1..].to_vec()] {
        let docs: Vec<Value> = l.iter().map(|(name, id)| row(name, id)).collect();
        let r = ann.ok("POST", "/_mget", json!({"docs": docs}));
        for ((name, id), d) in l.iter().zip(r["docs"].as_array().unwrap()) {
            let n: i64 = id.parse().unwrap();
            match *name {
                "staff" => assert_eq!(d["_source"], json!({"n": n, "name": format!("p{n}")}), "{r}"),
                _ => assert_eq!(d["_source"]["pay"], n * 100, "{r}"),
            }
        }
    }
    let pay = json!({"size": 0, "aggs": {"m": {"max": {"field": "pay"}}}});
    for (i, max) in [("staff", Value::Null), ("everything", json!(400.0)), ("staff,everything", json!(400.0))]
    {
        let r = ann.ok("POST", &format!("/{i}/_search"), pay.clone());
        assert_eq!(r["aggregations"]["m"]["value"], max, "{i}");
    }
}

#[test]
fn other_names_and_places() {
    let t = server(|_| {});
    staff(&t);
    let root = of(&t, "root");
    root.ok("PUT", "/staff/_alias/everything", Value::Null);
    let few = json!({"grant": ["n", "name"]});
    add(
        &t,
        "ann",
        json!({"cluster": ["monitor"], "indices": [
            {"names": ["staff"], "privileges": ["read", "manage"], "field_security": few},
            {"names": ["everything", "mine*", "join", "list"], "privileges": ["all"]},
            {"names": ["few*"], "privileges": ["all"], "field_security": few},
        ]}),
    );
    let ann = of(&t, "ann");
    let part = json!({"n": 1, "name": "p1"});

    two_names(&ann);

    // Nobody gives themselves a name that shows more.
    ann.no("PUT", "/staff/_alias/mine", Value::Null);
    ann.no("POST", "/_aliases", json!({"actions": [{"add": {"index": "staff", "alias": "mine-2"}}]}));
    ann.ok("PUT", "/staff/_alias/few-1", Value::Null);
    assert_eq!(ann.ok("GET", "/few-1/_doc/1", Value::Null)["_source"], part);

    // Those who look something up see there what they always see.
    root.ok(
        "PUT",
        "/list",
        json!({"mappings": {"properties": {"x": {"type": "long"}, "name": {"type": "keyword"}}}}),
    );
    root.ok("PUT", "/list/_doc/1?refresh=true", json!({"x": 100, "name": "p1"}));
    let by = |path: &str| json!({"query": {"terms": {"x": {"index": "staff", "id": "1", "path": path}}}});
    assert_eq!(ann.ok("POST", "/list/_count", by("pay"))["count"], 0);
    assert_eq!(root.ok("POST", "/list/_count", by("pay"))["count"], 1);
    root.ok(
        "PUT",
        "/lookup",
        json!({"settings": {"index.mode": "lookup"}, "mappings": {"properties": {
        "name": {"type": "keyword"}, "n": {"type": "long"}, "pay": {"type": "long"}}}}),
    );
    root.ok("PUT", "/lookup/_doc/1?refresh=true", json!({"name": "p1", "pay": 77, "n": 6}));
    root.ok(
        "PUT",
        "/_security/role/joins",
        json!({"indices": [
        {"names": ["list"], "privileges": ["read"]},
        {"names": ["lookup"], "privileges": ["read"], "field_security": few}]}),
    );
    root.ok("PUT", "/_security/user/joe", json!({"password": PW, "roles": ["joins"]}));
    let q = json!({"query": "FROM list | LOOKUP JOIN lookup ON name | KEEP name, n"});
    assert_eq!(of(&t, "joe").ok("POST", "/_query", q)["values"], json!([["p1", 6]]));
    let q = json!({"query": "FROM list | LOOKUP JOIN lookup ON name | KEEP name, pay"});
    assert_eq!(root.ok("POST", "/_query", q.clone())["values"], json!([["p1", 77]]));
    let (st, r) = of(&t, "joe").req("POST", "/_query", q);
    assert!(st == 400 && r.to_string().contains("Unknown column [pay]"), "{r}");

    // What was begun by somebody goes on for them only, and only as long as they may do the same.
    let open = |who: &As| who.ok("POST", "/staff/_pit?keep_alive=1m", Value::Null)["id"].clone();
    let next = |who: &As, id: &Value| who.req("POST", "/_search", json!({"pit": {"id": id}, "sort": ["n"]}));
    let (his, hers) = (open(&root), open(&ann));
    assert_eq!(next(&ann, &his).0, 404);
    assert_eq!(next(&ann, &hers).1["hits"]["hits"][0]["_source"], part);
    let scroll = ann.ok("POST", "/staff/_search?scroll=1m", json!({"size": 1, "sort": ["n"]}));
    assert_eq!(scroll["hits"]["hits"][0]["_source"], part);
    let go = json!({"scroll": "1m", "scroll_id": scroll["_scroll_id"]});
    let second = ann.ok("POST", "/_search/scroll", go.clone());
    assert_eq!(second["hits"]["hits"][0]["_source"], json!({"n": 2, "name": "p2"}));
    let kept = ann.ok("POST", "/staff/_async_search?keep_on_completion=true", json!({"sort": ["n"]}));
    let kept = format!("/_async_search/{}", kept["id"].as_str().unwrap());
    let hit = |v: &Value| v["response"]["hits"]["hits"][0]["_source"].clone();
    assert_eq!(hit(&ann.ok("GET", &kept, Value::Null)), part);
    add(
        &t,
        "ann",
        json!({"cluster": ["monitor"], "indices": [
        {"names": ["staff"], "privileges": ["read"], "field_security": {"grant": ["n"]}}]}),
    );
    assert_eq!(next(&ann, &hers).0, 404);
    assert_eq!(ann.req("POST", "/_search/scroll", go).0, 404);
    assert_eq!(ann.req("GET", &kept, Value::Null).0, 404);
}

/// Who belongs to whom can be hidden as well.
#[test]
fn hidden_families() {
    let t = server(|_| {});
    let root = of(&t, "root");
    root.ok(
        "PUT",
        "/tree",
        json!({"mappings": {"properties": {
        "n": {"type": "long"}, "kin": {"type": "join", "relations": {"q": "a"}}}}}),
    );
    root.ok("PUT", "/tree/_doc/1?refresh=true", json!({"n": 1, "kin": "q"}));
    root.ok(
        "PUT",
        "/tree/_doc/2?refresh=true&routing=1",
        json!({"n": 2, "kin": {"name": "a", "parent": "1"}}),
    );
    add(
        &t,
        "ann",
        json!({"indices": [
        {"names": ["tree"], "privileges": ["read"], "field_security": {"grant": ["*"], "except": ["kin"]}}]}),
    );
    let ann = of(&t, "ann");
    for q in [
        json!({"has_child": {"type": "a", "query": {"match_all": {}}, "inner_hits": {}, "ignore_unmapped": true}}),
        json!({"has_parent": {"parent_type": "q", "query": {"match_all": {}}, "ignore_unmapped": true}}),
        json!({"parent_id": {"type": "a", "id": "1", "ignore_unmapped": true}}),
        json!({"term": {"kin": "a"}}),
        json!({"term": {"kin#q": "1"}}),
        json!({"exists": {"field": "kin#q"}}),
    ] {
        assert_eq!(ann.find("tree", json!({"query": q})), [0; 0], "{q}");
    }
    let q = json!({"has_child": {"type": "a", "query": {"match_all": {}}}});
    assert_eq!(root.find("tree", json!({"query": q})), [1]);
    assert_eq!(ann.req("POST", "/tree/_search", json!({"query": q})).0, 400);
    for a in ["kin", "kin#q"] {
        let r = ann.ok("POST", "/tree/_search", json!({"size": 0, "aggs": {"a": {"terms": {"field": a}}}}));
        assert_eq!(r["aggregations"]["a"]["buckets"], json!([]), "{a}");
    }
}

/// Not a whole field, but something in it.
#[test]
fn parts_of_fields() {
    let t = server(|_| {});
    let root = of(&t, "root");
    root.ok("PUT", "/a", json!({"mappings": {"properties": {
        "n": {"type": "long"}, "labels": {"type": "flattened"}, "tags": {"type": "flattened"}, "place": {"type": "geo_point"},
        "word": {"type": "text", "fields": {"raw": {"type": "keyword"}, "low": {"type": "text"}}},
        "plain": {"type": "text"}, "o": {"type": "object"}}}}));
    let d = json!({"n": 1, "labels": {"open": "x", "shut": "canary"}, "tags": {"open": "x"}, "word": "One Two",
        "plain": "some", "place": {"lat": 1, "lon": 2}, "o": {"a": 1, "b": {"c": "canary"}}, "p.q": "canary", "p": {"r": 1}});
    root.ok("PUT", "/a/_doc/1?refresh=true", d);
    add(
        &t,
        "ann",
        json!({"indices": [{"names": ["a"], "privileges": ["read", "view_index_metadata"],
        "field_security": {"grant": ["*"], "except": ["labels.shut", "word.raw", "o.b", "p.q", "plain.keyword"]}}]}),
    );
    let ann = of(&t, "ann");
    let count =
        |who: &As, q: Value| who.ok("POST", "/a/_count", json!({"query": q}))["count"].as_i64().unwrap();
    for (q, sees) in [
        // Without a name, whatever is in there would be found. So the field can only be shown.
        (json!({"term": {"labels": "canary"}}), 0),
        (json!({"term": {"labels.shut": "canary"}}), 0),
        (json!({"term": {"labels": "x"}}), 0),
        (json!({"exists": {"field": "labels.shut"}}), 0),
        (json!({"term": {"tags": "x"}}), 1),
        (json!({"term": {"tags.open": "x"}}), 1),
        (json!({"term": {"word.raw": "One Two"}}), 0),
        (json!({"match": {"word.low": "two"}}), 1),
        (json!({"match": {"word": "two"}}), 1),
        (json!({"match": {"plain": "some"}}), 1),
        (json!({"exists": {"field": "o"}}), 1),
        (json!({"exists": {"field": "o.b"}}), 0),
        (json!({"exists": {"field": "o.b.c"}}), 0),
        (json!({"match": {"o.b.c": "canary"}}), 0),
        (json!({"match": {"p.q": "canary"}}), 0),
        (json!({"query_string": {"query": "canary"}}), 0),
        (json!({"geo_distance": {"distance": "1km", "place": "1,2"}}), 1),
    ] {
        assert_eq!(count(&ann, q.clone()), sees, "{q}");
        assert_eq!(count(&root, q.clone()), 1, "{q}");
    }
    let r = ann.raw("POST", "/a/_search", json!({"fields": ["*"], "docvalue_fields": ["labels*"]})).1;
    assert!(!r.contains("canary"), "{r}");
    let r: Value = serde_json::from_str(&r).unwrap();
    assert_eq!(
        r["hits"]["hits"][0]["_source"],
        json!({"n": 1, "labels": {"open": "x"}, "tags": {"open": "x"}, "word": "One Two", "plain": "some",
            "place": {"lat": 1, "lon": 2}, "o": {"a": 1}, "p": {"r": 1}})
    );
    let m = ann.raw("GET", "/a/_mapping", Value::Null).1;
    assert!(!m.contains("raw") && !m.contains("\"b\"") && !m.contains("\"q\"") && m.contains("low"), "{m}");
    let caps = ann.ok("GET", "/a/_field_caps?fields=*", Value::Null);
    let k = keys(&caps["fields"]);
    let k: Vec<&str> = k.into_iter().filter(|k| !k.starts_with('_')).collect();
    assert_eq!(k, ["n", "o", "o.a", "p", "p.r", "place", "plain", "tags", "word", "word.low"]);
}
