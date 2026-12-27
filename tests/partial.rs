//! Searches in several indices of which some cannot do what is asked.

mod common;

use common::nodes::Nodes;
use common::*;
use serde_json::{json, Value};

fn fill(t: &T) {
    t.ok("PUT", "/words", json!({"mappings": {"properties": {"n": {"type": "keyword"}}}}));
    t.bulk("words", &[json!({"n": "z", "t": "red fox"}), json!({"n": "5", "t": "blue fox"})]);
    t.bulk("numbers", &[json!({"n": 5, "t": "red hen"}), json!({"n": 7, "t": "blue hen"})]);
    t.bulk("more", &[json!({"n": 5, "t": "red cow"})]);
}

fn hits(v: &Value) -> Vec<&str> {
    let l = v["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{v}"));
    l.iter().map(|h| h["_source"]["t"].as_str().unwrap()).collect()
}

/// The indices that failed, with the types of their errors.
fn failed(v: &Value) -> Vec<(&str, &str)> {
    let l = v["_shards"]["failures"].as_array().into_iter().flatten();
    l.map(|f| (f["index"].as_str().unwrap_or(""), f["reason"]["type"].as_str().unwrap())).collect()
}

fn check(t: &T) {
    let all = "words,numbers,more";
    let ask = |i: &str, b: Value| t.ok("POST", &format!("/{i}/_search"), b);
    let v = ask(all, json!({"query": {"term": {"n": "z"}}}));
    assert_eq!(hits(&v), ["red fox"]);
    assert_eq!(failed(&v), [("more", "query_shard_exception"), ("numbers", "query_shard_exception")]);
    let s = &v["_shards"];
    let places = s["total"].as_i64().unwrap();
    assert_eq!(s["failed"].as_i64().unwrap() + s["successful"].as_i64().unwrap(), places);
    assert_eq!(v["hits"]["total"]["value"], 1);
    // Nothing is counted twice, and nothing of the others is counted.
    let v = ask(
        all,
        json!({"size": 0, "aggs": {"a": {"avg": {"field": "n"}}, "t": {"terms": {"field": "t.keyword"}},
        "g": {"global": {}, "aggs": {"c": {"value_count": {"field": "t.keyword"}}}}}}),
    );
    assert_eq!(failed(&v), [("words", "illegal_argument_exception")]);
    let a = &v["aggregations"];
    assert_eq!(a["a"]["value"].as_f64().unwrap(), 17.0 / 3.0);
    assert_eq!((a["t"]["buckets"].as_array().unwrap().len(), &a["g"]["c"]["value"]), (3, &json!(3)), "{v}");
    let v = ask(all, json!({"query": {"script": {"script": "doc['n'].value > 5"}}}));
    assert_eq!((hits(&v), failed(&v)), (vec!["blue hen"], vec![("words", "script_exception")]));
    let v = t.ok("POST", &format!("/{all}/_count"), json!({"query": {"term": {"n": "z"}}}));
    assert_eq!((&v["count"], failed(&v).len()), (&json!(1), 2));
    // Only the others of a group are asked for something that one of the indices cannot do.
    let twice = json!({"_script": {"type": "number", "script": "doc['n'].value * 2"}});
    let b = json!({"collapse": {"field": "t.keyword", "inner_hits": {"name": "i", "sort": [twice]}}});
    let v = ask(all, b);
    assert_eq!((hits(&v).len(), failed(&v)), (5, vec![("words", "script_exception")]), "{v}");
    for h in v["hits"]["hits"].as_array().unwrap() {
        let n = &h["inner_hits"]["i"]["hits"]["total"]["value"];
        assert_eq!(*n, json!(i32::from(h["_index"] != "words")), "{v}");
    }
    // All pages do without them.
    let b = json!({"size": 1, "query": {"range": {"n": {"gte": "5z"}}}});
    let mut v = t.ok("POST", &format!("/{all}/_search?scroll=1m"), b);
    let mut seen = vec![];
    while !hits(&v).is_empty() {
        assert_eq!(failed(&v).len(), 2);
        seen.push(hits(&v)[0].to_string());
        v = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": v["_scroll_id"]}));
    }
    assert_eq!(seen, ["red fox"]);
    // Whoever wants everything or nothing gets nothing.
    let p = format!("/{all}/_search?allow_partial_search_results=false");
    let (st, v) = t.req("POST", &p, json!({"query": {"term": {"n": "z"}}}));
    assert_eq!((st, &v["error"]["type"]), (400, &json!("query_shard_exception")), "{v}");
    // If none of them can, or if the request is wrong, that is an error.
    for (i, b, kind) in [
        ("numbers,more", json!({"query": {"term": {"n": "z"}}}), "query_shard_exception"),
        ("numbers", json!({"query": {"term": {"n": "z"}}}), "query_shard_exception"),
        (all, json!({"query": {"foo": {}}}), "parsing_exception"),
        (all, json!({"sort": ["t"]}), "illegal_argument_exception"),
    ] {
        let (st, v) = t.req("POST", &format!("/{i}/_search"), b);
        assert_eq!((st, &v["error"]["type"]), (400, &json!(kind)), "{v}");
        assert!(!v.to_string().contains("pudu_"), "{v}");
    }
    // Changes are made everywhere or nowhere, and a table has no place to say that something is missing.
    let q = json!({"query": {"term": {"n": "z"}}});
    let (st, v) = t.req("POST", &format!("/{all}/_delete_by_query"), q);
    assert_eq!(st, 400, "{v}");
    assert_eq!(t.ok("GET", &format!("/{all}/_count"), Value::Null)["count"], 5);
}

#[test]
fn on_one_server() {
    let t = T::new();
    fill(&t);
    check(&t);
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    fill(&l[0]);
    l.up().for_each(check);
}

/// It makes no difference for documents that are hidden.
#[test]
fn with_hidden_documents() {
    let t = T::new();
    fill(&t);
    t.ok(
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "words", "alias": "some", "filter": {"term": {"t": "red"}}}},
            {"add": {"index": "numbers", "alias": "some", "filter": {"term": {"t": "red"}}}},
        ]}),
    );
    let v = t.ok("POST", "/some/_search", json!({"query": {"range": {"n": {"gte": "5z"}}}}));
    assert_eq!((hits(&v), failed(&v).len()), (vec!["red fox"], 1));
    let v = t.ok("POST", "/some/_search", json!({"query": {"script": {"script": "doc['n'].value > 1"}}}));
    assert_eq!((hits(&v), failed(&v)), (vec!["red hen"], vec![("words", "script_exception")]));
    // What such a script says about documents is not told.
    assert!(!v.to_string().contains("compare"), "{v}");
}
