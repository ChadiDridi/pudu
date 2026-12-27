//! Words in texts: how they are cut, found, counted and shown. The files in `data/elasticsearch` say what
//! Elasticsearch 8.17.4 answers.

mod common;

use common::T;
use serde_json::{json, Value};

const TEXTS: &str = include_str!("data/elasticsearch/texts.json");
const MARKS: &str = include_str!("data/elasticsearch/marks.json");
const WORDS: &str = include_str!("data/elasticsearch/words.json");

/// The documents of a file, each with the same text in many fields, and an index for them.
fn load(t: &T, all: &Value) {
    t.ok("PUT", "/texts", all["index"].clone());
    let mut lines = String::new();
    for (n, d) in all["docs"].as_array().unwrap().iter().enumerate() {
        let mut o = d["more"].clone();
        for kind in ["text", "word"] {
            for f in all[kind].as_array().unwrap() {
                if !d["without"].as_array().unwrap().contains(f) {
                    o[f.as_str().unwrap()] = d[kind].clone();
                }
            }
        }
        lines += &format!("{}\n{o}\n", json!({"index": {"_id": n.to_string()}}));
    }
    let (status, _, r) =
        t.raw("POST", "/texts/_bulk?refresh=true", &lines, "Content-Type: application/x-ndjson\r\n");
    assert!(status == 200 && r.contains("\"errors\":false"), "{r}");
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 3e-6 * a.abs().max(1e-9)
}

/// Asks all that a file has questions for, and returns what is wrong.
fn compare(t: &T, all: &Value, size: usize, wrong: impl Fn(&Value, &Value) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let asked = all["asked"].as_array().unwrap();
    assert!(asked.len() > 300);
    for a in asked {
        let mut b = a[0].clone();
        (b["size"], b["_source"], b["track_total_hits"]) = (json!(size), json!(false), json!(true));
        let (status, r) = t.req("POST", "/texts/_search", b);
        let fits = match status {
            200 => a[1] == 200 && !wrong(a, &r),
            _ => {
                let e = &r["error"]["root_cause"][0];
                let said = e["reason"].as_str().unwrap();
                a[1] == status && a[2] == e["type"] && said.starts_with(a[3].as_str().unwrap())
            }
        };
        if !fits {
            out.push(format!("{a}\n    {}", r.to_string().chars().take(1000).collect::<String>()));
        }
    }
    out
}

fn none(wrong: &[String]) {
    let some: Vec<_> = wrong.iter().take(5).cloned().collect();
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), some.join("\n"));
}

#[test]
fn found_and_counted() {
    let t = T::new();
    let all: Value = serde_json::from_str(TEXTS).unwrap();
    load(&t, &all);
    none(&compare(&t, &all, 5, |a, r| {
        let l = r["hits"]["hits"].as_array().unwrap();
        let own = a[3].as_array().unwrap();
        let same = |(x, h): (&Value, &Value)| {
            x[0] == h["_id"] && close(x[1].as_f64().unwrap(), h["_score"].as_f64().unwrap())
        };
        a[2] != r["hits"]["total"]["value"] || l.len() != own.len() || !own.iter().zip(l).all(same)
    }));
}

#[test]
fn shown() {
    let t = T::new();
    let mut all: Value = serde_json::from_str(MARKS).unwrap();
    load(&t, &all);
    // They were asked for all fields, but only some of them are in the file. The others would take long.
    for (_, a) in all["asked"].as_array_mut().unwrap().iter_mut().enumerate().filter(|a| a.0 % 20 > 0) {
        let own = a[3][0][1].as_object().unwrap().keys().map(|f| (f.clone(), json!({})));
        a[0]["highlight"]["fields"] = Value::Object(own.collect());
    }
    none(&compare(&t, &all, 10, |a, r| {
        let own = &a[3][0];
        let hit = r["hits"]["hits"].as_array().unwrap().iter().find(|h| h["_id"] == own[0]);
        let Some(hit) = hit else { return true };
        own[1].as_object().unwrap().iter().any(|(f, l)| hit["highlight"][f] != *l)
    }));
}

#[test]
fn cut() {
    let t = T::new();
    let all: Vec<Value> = serde_json::from_str(WORDS).unwrap();
    assert!(all.len() > 200);
    let mut wrong = Vec::new();
    for a in &all {
        let (status, r) = t.req("POST", "/_analyze", a[0].clone());
        let own = match (status, r["tokens"].as_array()) {
            (200, Some(l)) => {
                let one = |t: &Value| {
                    let long = t.get("positionLength").cloned().unwrap_or(json!(1));
                    json!([t["token"], t["start_offset"], t["end_offset"], t["type"], t["position"], long])
                };
                l.iter().map(one).collect()
            }
            (200, None) => r.clone(),
            _ => json!([r["error"]["type"], r["error"]["reason"]]),
        };
        // Pudu may say more than that.
        let more = || {
            status != 200
                && a[2][0] == own[0]
                && own[1].as_str().unwrap().starts_with(a[2][1].as_str().unwrap())
        };
        if a[1] != status || a[2] != own && !more() {
            wrong.push(format!("{a}\n    {own}"));
        }
    }
    none(&wrong);
}

fn ids(r: &Value) -> Vec<&str> {
    let mut l: Vec<_> =
        r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_id"].as_str().unwrap()).collect();
    l.sort();
    l
}

fn buckets(v: &Value) -> Vec<(String, i64)> {
    let l = v["buckets"].as_array().unwrap_or_else(|| panic!("{v}"));
    l.iter().map(|b| (b["key"].as_str().unwrap().into(), b["doc_count"].as_i64().unwrap())).collect()
}

fn say(l: &[(&str, i64)]) -> Vec<(String, i64)> {
    l.iter().map(|(w, n)| (w.to_string(), *n)).collect()
}

/// Copies out of `nested` objects go where the target is, and not into the object they come from.
#[test]
fn copies_and_nested() {
    let t = T::new();
    let m = json!({"properties": {
        "all": {"type": "text"},
        "l": {"type": "nested", "properties": {
            "a": {"type": "text", "copy_to": ["all", "l.both"]}, "b": {"type": "text", "copy_to": "l.both"}, "both": {"type": "text"},
            "in": {"type": "nested", "include_in_root": true, "properties": {"c": {"type": "text", "copy_to": "l.both"}}}}}}});
    t.ok("PUT", "/x", json!({ "mappings": m }));
    t.ok(
        "PUT",
        "/x/_doc/1",
        json!({"l": [{"a": "one fox", "b": "two", "in": [{"c": "deep"}]}, {"a": "three"}]}),
    );
    t.ok("PUT", "/x/_doc/2?refresh=true", json!({"all": "fox", "l": [{"b": "fox"}]}));
    let find = |q: Value| {
        let r = t.ok("POST", "/x/_search", json!({ "query": q }));
        ids(&r).join(" ")
    };
    let inside = |p: &str, q: Value| json!({"nested": {"path": p, "query": q}});
    assert_eq!(find(json!({"match": {"all": "fox"}})), "1 2");
    assert_eq!(find(json!({"match_phrase": {"all": "one fox"}})), "1");
    assert_eq!(find(inside("l", json!({"match": {"all": "fox"}}))), "");
    assert_eq!(find(inside("l", json!({"match": {"l.both": "fox"}}))), "1 2");
    assert_eq!(
        find(inside("l", json!({"match": {"l.both": {"query": "one two deep", "operator": "and"}}}))),
        "1"
    );
    assert_eq!(
        find(inside("l", json!({"match": {"l.both": {"query": "one three", "operator": "and"}}}))),
        ""
    );
    assert_eq!(find(json!({"match": {"l.in.c": "deep"}})), "1");
    assert_eq!(find(json!({"match": {"l.a": "fox"}})), "");
    let q = json!({"nested": {"path": "l", "query": {"match": {"l.both": "three"}}, "inner_hits": {"_source": false, "fields": ["l.a", "l.both"], "highlight": {"fields": {"l.both": {}}}}}});
    let r = t.ok("POST", "/x/_search", json!({"query": q, "fields": ["all", "l.b"], "_source": false}));
    let h = &r["hits"]["hits"][0];
    assert_eq!(h["fields"], json!({"all": ["one fox", "three"], "l": [{"b": ["two"]}]}));
    let own = &h["inner_hits"]["l"]["hits"]["hits"][0];
    assert_eq!(
        (&own["_nested"]["offset"], &own["fields"]),
        (&json!(1), &json!({"l": [{"a": ["three"], "both": ["three"]}]}))
    );
    assert_eq!(own["highlight"], json!({"l.both": ["<em>three</em>"]}));
    for (from, to, why) in [
        ("top", "l.b", "Illegal combination of [copy_to] and [nested] mappings: [copy_to] may only copy data to the current nested document or any of its parents, however one [copy_to] directive is trying to copy data from nested object [null] to [l]"),
        ("top", "o", "Cannot copy to field [o] since it is mapped as an object"),
        ("top", "all.k", "[copy_to] may not be used to copy to a multi-field: [all.k]"),
    ] {
        let p = json!({"all": {"type": "text", "fields": {"k": {"type": "keyword"}}}, "l": {"type": "nested", "properties": {"b": {"type": "text"}}}, "o": {"properties": {"b": {"type": "text"}}}, from: {"type": "text", "copy_to": to}});
        let r = t.req("PUT", "/y", json!({"mappings": {"properties": p}}));
        assert_eq!((r.0, &r.1["error"]["type"]), (400, &json!("illegal_argument_exception")), "{}", r.1);
        assert!(r.1["error"]["reason"].as_str().unwrap().starts_with(why), "{}", r.1);
    }
}

/// The words of a text as values, which `fielddata` allows.
#[test]
fn words_as_values() {
    let mut t = T::new();
    let m = json!({"properties": {
        "n": {"type": "long"}, "p": {"type": "text"}, "w": {"type": "text", "analyzer": "english", "fielddata": true},
        "o": {"type": "text", "fielddata": true, "fielddata_frequency_filter": {"min": 2, "max": 0.7}},
        "l": {"type": "nested", "properties": {"w": {"type": "text", "fielddata": true}}}}});
    t.ok("PUT", "/x", json!({"settings": {"number_of_shards": 1}, "mappings": m}));
    let docs = [
        json!({"n": 1, "p": "x", "w": "The foxes running", "o": "a b", "l": [{"w": "b a"}, {"w": "a"}]}),
        json!({"n": 2, "p": "x", "w": ["a fox", "a dog"], "o": "a c"}),
        json!({"n": 3, "p": "x", "w": "", "o": "a b d"}),
        json!({"n": 4, "p": "x"}),
    ];
    t.bulk("x", &docs);
    let check = |t: &T| {
        let aggs = json!({
            "w": {"terms": {"field": "w"}}, "o": {"terms": {"field": "o"}}, "m": {"missing": {"field": "w"}}, "c": {"value_count": {"field": "w"}},
            "k": {"terms": {"field": "w", "order": {"n": "desc"}, "include": "[df].*", "missing": "none"}, "aggs": {"n": {"max": {"field": "n"}}}},
            "l": {"nested": {"path": "l"}, "aggs": {"w": {"terms": {"field": "l.w"}}}},
            "s": {"composite": {"sources": [{"w": {"terms": {"field": "w"}}}]}}});
        let r = t.ok("POST", "/x/_search", json!({"size": 0, "aggs": aggs}));
        let a = &r["aggregations"];
        assert_eq!(buckets(&a["w"]), say(&[("fox", 2), ("dog", 1), ("run", 1)]));
        assert_eq!(buckets(&a["o"]), say(&[("b", 2)]));
        assert_eq!((&a["m"]["doc_count"], &a["c"]["value"]), (&json!(2), &json!(4)));
        assert_eq!(buckets(&a["k"]), say(&[("dog", 1), ("fox", 2)]));
        assert_eq!(buckets(&a["l"]["w"]), say(&[("a", 2), ("b", 1)]));
        assert_eq!(a["s"]["buckets"][0], json!({"key": {"w": "dog"}, "doc_count": 1}));
        let q = json!({"sort": [{"w": "desc"}, "n"], "_source": false, "docvalue_fields": ["w*"], "script_fields": {"s": {"script": "doc['w'].size()"}}});
        let r = t.ok("POST", "/x/_search", q);
        let l = r["hits"]["hits"].as_array().unwrap();
        let sort: Vec<_> = l.iter().map(|h| h["sort"].clone()).collect();
        assert_eq!(json!(sort), json!([["run", 1], ["fox", 2], [null, 3], [null, 4]]));
        assert_eq!(l[1]["fields"], json!({"w": ["dog", "fox"], "s": [2]}));
        let r = t.req("POST", "/x/_search", json!({"aggs": {"p": {"terms": {"field": "p"}}}}));
        assert_eq!(r.0, 400);
        assert!(r.1["error"]["reason"].as_str().unwrap().contains("set fielddata=true on [p]"), "{}", r.1);
        let r = t.ok("GET", "/x/_field_caps?fields=p,w", Value::Null);
        let can = |f: &str| r["fields"][f]["text"]["aggregatable"].clone();
        assert_eq!((can("p"), can("w")), (json!(false), json!(true)));
    };
    check(&t);
    t.stop();
    let d = t.dir.clone();
    check(&T::with(common::config(&d), d));
}

/// Texts made to take long.
#[test]
fn endless_words() {
    let t = T::new();
    let a = json!({
        "filter": {"short": {"type": "truncate", "length": 100}, "p": {"type": "word_delimiter_graph", "catenate_all": true, "preserve_original": true}, "g": {"type": "edge_ngram", "min_gram": 1, "max_gram": 20}},
        "analyzer": {"p": {"tokenizer": "keyword", "filter": ["p", "flatten_graph", "short"]}, "g": {"tokenizer": "standard", "filter": ["g"]}, "s": {"tokenizer": "standard", "filter": ["lowercase", "shingle"]}}});
    let f = json!({"p": {"type": "text", "analyzer": "p"}, "g": {"type": "text", "analyzer": "g"}, "s": {"type": "text", "analyzer": "s"}});
    t.ok("PUT", "/x", json!({"settings": {"analysis": a}, "mappings": {"properties": {"m": {"type": "text", "fields": f}}}}));
    let start = std::time::Instant::now();
    let long = [
        "a".repeat(200_000),
        "a1-B".repeat(50_000),
        ".".repeat(200_000),
        "\u{301}".repeat(100_000),
        "東".repeat(20_000),
        "👩\u{200d}".repeat(20_000),
        "a.b".repeat(60_000),
        "'".repeat(100_000),
        "\"quoted. ".repeat(10_000),
    ];
    for (n, m) in long.iter().enumerate() {
        t.ok("PUT", &format!("/x/_doc/{n}"), json!({"m": format!("start {m} fox")}));
    }
    t.ok("POST", "/x/_refresh", Value::Null);
    let q = json!({"query": {"match": {"m": "fox"}}, "_source": false, "size": 20, "highlight": {"fields": {"m*": {}}}});
    let r = t.ok("POST", "/x/_search", q);
    let l = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(l.len(), long.len());
    assert!(l.iter().all(|h| h["highlight"]["m"][0].as_str().unwrap().ends_with("<em>fox</em>")), "{r}");
    // Without any of the care that this needs it takes minutes.
    assert!(start.elapsed().as_secs() < 60, "{:?}", start.elapsed());
}

/// What fields that are computed have of all this, and what tells values from words.
#[test]
fn others_than_texts() {
    let t = T::new();
    let run = json!({"r": {"type": "keyword", "script": "emit(doc['k'].value + '-x')"}});
    t.ok("PUT", "/x", json!({"mappings": {"runtime": run, "properties": {"k": {"type": "keyword"}, "d": {"type": "date"}, "n": {"type": "long"}, "b": {"type": "boolean"}, "t": {"type": "text"}}}}));
    t.ok("PUT", "/x/_doc/1", json!({"k": "apple", "d": 5, "n": 5, "b": true, "t": "5 true"}));
    t.ok("PUT", "/x/_doc/2?refresh=true", json!({"k": "pear", "d": 7, "n": 7, "b": false, "t": "seven"}));
    let find = |q: Value| ids(&t.ok("POST", "/x/_search", json!({ "query": q }))).join(" ");
    for (q, own) in [
        (json!({"prefix": {"r": "app"}}), "1"),
        (json!({"fuzzy": {"r": "aple-x"}}), "1"),
        (json!({"wildcard": {"r": "*r-x"}}), "2"),
        (json!({"query_string": {"query": "r:app*"}}), "1"),
        (json!({"multi_match": {"query": 5, "fields": ["n", "d", "t"]}}), "1"),
        (json!({"multi_match": {"query": true, "fields": ["b", "t"]}}), "1"),
        (json!({"query_string": {"query": ">=7", "default_field": "n"}}), "2"),
    ] {
        assert_eq!(find(q.clone()), own, "{q}");
    }
    let r = t.req("POST", "/x/_search", json!({"query": {"prefix": {"n": "5"}}}));
    assert_eq!(r.0, 400);
    let own = "Can only use prefix queries on keyword, text and wildcard fields - not on [n] which is of type [long]";
    assert!(r.1["error"]["root_cause"][0]["reason"].as_str().unwrap().contains(own), "{}", r.1);
}

/// A template that no index can be made with is refused when it comes, not when documents do.
#[test]
fn templates_with_analyzers() {
    let t = T::new();
    let put = |kind: &str, b: Value| t.req("PUT", &format!("/_{kind}/x"), b);
    let wrong = json!({"settings": {"analysis": {"analyzer": {"a": {"tokenizer": "nope"}}}}});
    let r = put("index_template", json!({"index_patterns": ["x*"], "template": wrong}));
    let own = "composable template [x] template after composition is invalid: Custom Analyzer [a] failed to find tokenizer under name [nope]";
    assert_eq!((r.0, &r.1["error"]["reason"]), (400, &json!(own)));
    assert_eq!(put("component_template", json!({"template": wrong})).0, 400);
    assert_eq!(put("template", json!({"index_patterns": ["x*"], "settings": wrong["settings"]})).0, 400);
    let uses =
        json!({"mappings": {"properties": {"o": {"properties": {"m": {"type": "text", "analyzer": "a"}}}}}});
    let r = put("index_template", json!({"index_patterns": ["x*"], "template": uses}));
    assert_eq!((r.0, &r.1["error"]["type"]), (400, &json!("mapper_parsing_exception")), "{}", r.1);
    // Together with the part that has the analyzer it is right.
    let part = json!({"settings": {"analysis": {"analyzer": {"a": {"tokenizer": "whitespace"}}}}});
    assert_eq!(put("component_template", json!({"template": part})).0, 200);
    let r = put("index_template", json!({"index_patterns": ["x*"], "composed_of": ["x"], "template": uses}));
    assert_eq!(r.0, 200, "{}", r.1);
    t.ok("PUT", "/x1/_doc/1?refresh=true", json!({"o": {"m": "Wi-Fi off"}}));
    let r = t.ok("POST", "/x1/_search", json!({"query": {"term": {"o.m": "Wi-Fi"}}}));
    assert_eq!(ids(&r), ["1"]);
}

/// Words of a document count wherever it is, and there have to be enough of them.
#[test]
fn like_others() {
    let mut t = T::new();
    let m = json!({"properties": {"m": {"type": "text"}, "w": {"type": "text", "analyzer": "english"}, "k": {"type": "keyword"}, "l": {"type": "nested", "properties": {"m": {"type": "text"}}}}});
    let parts = json!({"settings": {"number_of_shards": 3}, "mappings": m});
    t.ok("PUT", "/x", parts);
    let docs: Vec<Value> = (0..12)
        .map(|n| {
            let m = if n % 2 == 0 { format!("red fox jumps {n}") } else { format!("lazy dogs sleep {n}") };
            json!({"m": m, "w": m, "k": if n < 6 { "low" } else { "high" }, "l": [{"m": m}]})
        })
        .collect();
    for (n, d) in docs.iter().enumerate() {
        t.ok("PUT", &format!("/x/_doc/{n}"), d.clone());
    }
    t.ok("POST", "/x/_refresh", Value::Null);
    let few = |like: Value| json!({"like": like, "fields": ["m"], "min_term_freq": 1, "min_doc_freq": 1});
    let find = |t: &T, b: Value| {
        let r = t.ok(
            "POST",
            "/x/_search",
            json!({"size": 20, "query": {"more_like_this": b}, "highlight": {"fields": {"m": {}}}}),
        );
        assert!(
            r["hits"]["hits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|h| h["highlight"]["m"][0].as_str().unwrap().contains("<em>")),
            "{r}"
        );
        ids(&r).join(" ")
    };
    let check = |t: &T| {
        assert_eq!(find(t, few(json!({"_id": "2"}))), "0 10 4 6 8");
        assert_eq!(find(t, few(json!({"_id": "2", "_index": "x"}))), "0 10 4 6 8");
        let mut b = few(json!([{"_id": "2"}, {"_id": "3"}]));
        b["minimum_should_match"] = json!(3);
        assert_eq!(find(t, b.clone()), "0 1 10 11 4 5 6 7 8 9");
        b["include"] = json!(true);
        assert_eq!(find(t, b), "0 1 10 11 2 3 4 5 6 7 8 9");
        assert_eq!(find(t, few(json!("the red dogs"))), "0 1 10 11 2 3 4 5 6 7 8 9");
        assert_eq!(find(t, few(json!({"doc": {"m": "a lazy fox"}}))), "0 1 10 11 2 3 4 5 6 7 8 9");
        let mut b = few(json!("red dogs"));
        b["unlike"] = json!([{"_id": "0"}, "red"]);
        assert_eq!(find(t, b), "1 11 3 5 7 9");
        // What is not there is like nothing.
        for l in [
            json!({"_id": "99"}),
            json!({"_id": "1", "_index": "y"}),
            json!("unseen"),
            json!({"_id": "2", "version": 7}),
        ] {
            assert_eq!(find(t, few(l.clone())), "", "{l}");
        }
        // Values for `terms` come from one part of the index, and are for all.
        let far = |id: &str, path: &str| json!({"terms": {"k": {"index": "x", "id": id, "path": path}}});
        let q = |q: Value| ids(&t.ok("POST", "/x/_search", json!({"size": 20, "query": q}))).join(" ");
        assert_eq!(q(far("11", "k")), "10 11 6 7 8 9");
        assert_eq!(
            q(json!({"bool": {"must": [far("0", "k")], "must_not": [{"ids": {"values": ["0", "1"]}}]}})),
            "2 3 4 5"
        );
        assert_eq!((q(far("11", "l.k")), q(far("12", "k"))), (String::new(), String::new()));
        let inside = json!({"nested": {"path": "l", "query": {"more_like_this": {"like": {"_id": "2"}, "fields": ["l.m"], "min_term_freq": 1, "min_doc_freq": 1}}}});
        assert_eq!(q(inside), "0 10 4 6 8");
    };
    check(&t);
    for (b, why) in [
        (json!({"fields": ["m"]}), "more_like_this requires 'like' to be specified"),
        (json!({"like": "a", "fields": []}), "more_like_this requires 'fields' to be non-empty"),
        (
            json!({"like": {"_id": "1", "doc": {}}}),
            "failed to parse More Like This item. either [id] or [doc] can be specified, but not both!",
        ),
        (json!({"like": "a", "max_query_terms": 0}), "requires 'maxQueryTerms' to be greater than 0"),
        (json!({"like": "a", "nope": 1}), "[mlt] query does not support [nope]"),
    ] {
        let (st, r) = t.req("POST", "/x/_search", json!({"query": {"more_like_this": b}}));
        assert_eq!((st, &r["error"]["reason"]), (400, &json!(why)));
    }
    let many = json!({"list": (0..65_537).map(|n| n.to_string()).collect::<Vec<_>>()});
    t.ok("PUT", "/x/_doc/many?refresh=true", many);
    let far = json!({"query": {"terms": {"k": {"index": "x", "id": "many", "path": "list"}}}});
    let (st, r) = t.req("POST", "/x/_search", far);
    assert!(st == 400 && r.to_string().contains("[65537]"), "{r}");
    t.ok("DELETE", "/x/_doc/many?refresh=true", Value::Null);
    t.stop();
    let d = t.dir.clone();
    check(&T::with(common::config(&d), d));
}
