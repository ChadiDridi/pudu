//! Scripts in every place that takes one.

mod common;

use common::T;
use serde_json::{json, Value};

#[test]
fn updates() {
    let t = T::new();
    t.ok("PUT", "/i/_doc/1", json!({"n": 1, "tags": ["a"]}));
    let get = |id: &str| t.req("GET", &format!("/i/_doc/{id}"), Value::Null).1["_source"].clone();
    let up = |id: &str, b: Value| t.req("POST", &format!("/i/_update/{id}"), b);
    let s = json!({"script": {"source": "ctx._source.n += params.by; ctx._source.tags.add('b')", "params": {"by": 4}}});
    assert_eq!(up("1", s.clone()).1["_version"], 2);
    assert_eq!(get("1"), json!({"n": 5, "tags": ["a", "b"]}));
    assert_eq!(up("2", s.clone()).0, 404);
    let mut with = s.clone();
    with["upsert"] = json!({"n": 100});
    assert_eq!(up("2", with).1["result"], "created");
    assert_eq!(get("2"), json!({"n": 100}));
    let own = json!({"scripted_upsert": true, "script": "ctx._source.n = ctx.op", "upsert": {}});
    assert_eq!(up("3", own).0, 201);
    assert_eq!(get("3"), json!({"n": "create"}));
    assert_eq!(up("1", json!({"script": "if (ctx._source.n == 5) { ctx.op = 'none' }"})).1["result"], "noop");
    assert_eq!(up("3", json!({"script": "ctx.op = 'delete'"})).1["result"], "deleted");
    assert_eq!(get("3"), Value::Null);
    let (st, e) = up("1", json!({"script": "ctx._source.n.foo()"}));
    assert!(st == 400 && e["error"]["reason"].as_str().unwrap().contains("[foo]"), "{e}");
    // Stored ones, also through the bulk API.
    t.ok(
        "PUT",
        "/_scripts/inc",
        json!({"script": {"lang": "painless", "source": "ctx._source.n += params.k"}}),
    );
    assert_eq!(t.ok("GET", "/_scripts/inc", Value::Null)["script"]["source"], "ctx._source.n += params.k");
    let b = "{\"update\":{\"_id\":\"1\"}}\n{\"script\":{\"id\":\"inc\",\"params\":{\"k\":10}}}\n";
    let r = t.ok("POST", "/i/_bulk", json!(b));
    assert_eq!((&r["errors"], &get("1")["n"]), (&json!(false), &json!(15)));
    t.ok("DELETE", "/_scripts/inc", Value::Null);
    assert_eq!(t.req("GET", "/_scripts/inc", Value::Null).0, 404);
    assert_eq!(up("1", json!({"script": {"id": "inc"}})).0, 400);
}

#[test]
fn by_query() {
    let t = T::new();
    let docs: Vec<Value> = (0..2500).map(|n| json!({"n": n, "g": n % 5})).collect();
    t.bulk("i", &docs);
    let script = "if (ctx._source.g == 1) { ctx.op = 'delete' } else if (ctx._source.g == 2) { ctx.op = 'noop' } else { ctx._source.x = ctx._source.n * 2 }";
    let q = json!({"range": {"n": {"lt": 2000}}});
    let r = t.ok("POST", "/i/_update_by_query?refresh=true", json!({"query": q, "script": script}));
    assert_eq!(
        (&r["total"], &r["updated"], &r["deleted"], &r["noops"]),
        (&json!(2000), &json!(1200), &json!(400), &json!(400))
    );
    assert_eq!(t.find("i", json!({"term": {"g": 1}})).len(), 100);
    let q = json!({"query": {"exists": {"field": "x"}}});
    assert_eq!(t.ok("POST", "/i/_count", q)["count"], 1200);
    // Without a script, for a new mapping, and with the result picked up later.
    let r = t.ok(
        "POST",
        "/i/_update_by_query?wait_for_completion=false&conflicts=proceed",
        json!({"max_docs": 5}),
    );
    let r = t.ok("GET", &format!("/_tasks/{}", r["task"].as_str().unwrap()), Value::Null);
    assert_eq!((&r["completed"], &r["response"]["updated"]), (&json!(true), &json!(5)));
    let r = t.ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "i"}, "dest": {"index": "j"}, "script": {"source": "if (ctx._source.g == 0) ctx.op = 'noop'; ctx._source.remove('g'); ctx._id = 'x' + ctx._source.n"}}),
    );
    assert_eq!((&r["created"], &r["noops"]), (&json!(1600), &json!(500)));
    assert_eq!(t.ok("GET", "/j/_doc/x2", Value::Null)["_source"], json!({"n": 2}));
}

#[test]
fn ingest() {
    let t = T::new();
    t.ok(
        "PUT",
        "/_ingest/pipeline/inner",
        json!({"processors": [{"set": {"field": "in", "value": "{{_index}}/{{a}}"}}]}),
    );
    t.ok(
        "PUT",
        "/_ingest/pipeline/p",
        json!({"processors": [
            {"script": {"source": "ctx.sum = ctx.a + params.b", "params": {"b": 2}}},
            {"drop": {"if": "ctx.a == 13"}},
            {"set": {"if": "ctx.a > 5", "field": "_index", "value": "big"}},
            {"pipeline": {"name": "inner"}}
        ]}),
    );
    for a in [1, 9, 13] {
        t.ok("PUT", &format!("/small/_doc/{a}?pipeline=p&refresh=true"), json!({"a": a}));
    }
    assert_eq!(
        t.ok("GET", "/small/_doc/1", Value::Null)["_source"],
        json!({"a": 1, "sum": 3, "in": "small/1"})
    );
    assert_eq!(t.ok("GET", "/big/_doc/9", Value::Null)["_source"], json!({"a": 9, "sum": 11, "in": "big/9"}));
    assert_eq!(t.ok("GET", "/small,big/_count", Value::Null)["count"], 2);
    // Two that call each other end with an error, not with a crash.
    t.ok("PUT", "/_ingest/pipeline/x", json!({"processors": [{"pipeline": {"name": "y"}}]}));
    t.ok("PUT", "/_ingest/pipeline/y", json!({"processors": [{"pipeline": {"name": "x"}}]}));
    let (st, e) = t.req("PUT", "/small/_doc/2?pipeline=x", json!({}));
    assert!(st == 500 && e["error"]["type"] == "graph_structure_exception", "{e}");
    let r = t.ok(
        "POST",
        "/_ingest/pipeline/p/_simulate",
        json!({"docs": [{"_index": "s", "_source": {"a": 7}}]}),
    );
    assert_eq!(
        (&r["docs"][0]["doc"]["_index"], &r["docs"][0]["doc"]["_source"]["sum"]),
        (&json!("big"), &json!(9))
    );
}

/// A script fails for a document without the value it asks for. That is a matter of those documents only that
/// everything else in a request leaves for it to decide about.
#[test]
fn asked_about_no_more_than_needed() {
    let t = T::new();
    let level = json!({"properties": {
        "k": {"type": "keyword"}, "t": {"type": "text"},
        "o": {"type": "nested", "properties": {"x": {"type": "long"}, "c": {"type": "keyword"}}},
    }});
    t.ok("PUT", "/i", json!({"mappings": level}));
    t.bulk(
        "i",
        &[
            json!({"n": 1, "k": "a", "m": 5, "t": "red fox", "o": [{"x": 1, "c": "r"}, {"x": 9, "c": "g"}]}),
            json!({"n": 2, "k": "b", "t": "red dog", "o": [{"c": "r"}, {"x": 3, "c": "g"}]}),
            json!({"n": 3, "k": "a", "m": 50, "t": "blue fox", "o": {"x": 4, "c": "g"}}),
            json!({"n": 4, "k": "b", "t": "fox"}),
            json!({"n": 5, "k": "c"}),
            json!({"n": 6, "k": "a", "m": 7, "t": "red red fox", "o": [{"x": 8, "c": "g"}, {"x": 6, "c": "g"}]}),
            json!({"n": 7, "k": "gone", "o": {"c": "x"}}),
        ],
    );
    t.ok("POST", "/i/_delete_by_query?refresh=true", json!({"query": {"term": {"k": "gone"}}}));
    let (a, big) = (json!({"term": {"k": "a"}}), json!({"script": {"script": "doc['m'].value > 6"}}));
    let all = json!({"match_all": {}});
    let not_a = json!({"terms": {"k": ["b", "c"]}});
    let (st, v) = t.req("POST", "/i/_search", json!({ "query": big }));
    assert!(st == 400 && v.to_string().contains("doesn't have a value"), "{v}");
    for q in [
        json!({"bool": {"filter": [big, a]}}),
        json!({"bool": {"filter": a, "must": big}}),
        json!({"bool": {"must": big, "must_not": not_a}}),
        json!({"bool": {"filter": a, "must": {"bool": {"must": big}}}}),
        json!({"bool": {"filter": a, "must": {"constant_score": {"filter": big}}}}),
        json!({"bool": {"filter": a, "must": {"dis_max": {"queries": [big, big]}}}}),
        json!({"bool": {"filter": a, "should": [big, {"script": {"script": "doc['m'].value > 40"}}], "minimum_should_match": 1}}),
        json!({"bool": {"filter": a, "must": {"function_score": {"query": all, "min_score": 6, "boost_mode": "replace", "script_score": {"script": "doc['m'].value"}}}}}),
        json!({"function_score": {"query": a, "min_score": 6, "boost_mode": "replace", "script_score": {"script": "doc['m'].value"}}}),
        json!({"bool": {"must_not": [{"script": {"script": "doc['m'].value <= 6"}}, not_a]}}),
    ] {
        assert_eq!(t.find("i", q.clone()), [3, 6], "{q}");
    }
    let ask = |b: Value| t.ok("POST", "/i/_search", b);
    let count = |b: Value| ask(b)["aggregations"]["f"].clone();
    assert_eq!(count(json!({"size": 0, "query": a, "aggs": {"f": {"filter": big}}}))["doc_count"], 2);
    let filters = json!({"filters": {"other_bucket": true, "filters": {"x": big, "y": {"term": {"n": 1}}}}});
    let v = count(json!({"size": 0, "query": a, "aggs": {"f": filters}}));
    assert_eq!(
        (&v["buckets"]["x"]["doc_count"], &v["buckets"]["_other_"]["doc_count"]),
        (&json!(2), &json!(0))
    );
    assert_eq!(ask(json!({"query": a, "post_filter": big}))["hits"]["total"]["value"], 2);
    let functions = json!([{"filter": big, "weight": 3}]);
    let v = ask(
        json!({"query": {"function_score": {"query": a, "functions": functions, "boost_mode": "replace"}}}),
    );
    assert_eq!((&v["hits"]["max_score"], &v["hits"]["hits"][2]["_score"]), (&json!(3.0), &json!(1.0)));
    let v = ask(
        json!({"query": {"boosting": {"positive": {"constant_score": {"filter": a}}, "negative": big, "negative_boost": 0.5}}}),
    );
    assert_eq!(
        (&v["hits"]["hits"][0]["_score"], &v["hits"]["hits"][1]["_score"]),
        (&json!(1.0), &json!(0.5))
    );
    // Fields that are only computed are the same.
    let own = json!({"big": {"type": "boolean", "script": "emit(doc['m'].value > 6)"}});
    for (q, n) in [("big:true AND k:a", 2), ("+k:a -big:true", 1), ("k:a && (big:true || big:false)", 3)] {
        let v = ask(json!({"runtime_mappings": own, "query": {"query_string": {"query": q}}}));
        assert_eq!(v["hits"]["total"]["value"], n, "{q}");
    }
    // Objects, and what is shown of them.
    let of = |q: Value| json!({"nested": {"path": "o", "query": q, "score_mode": "sum", "inner_hits": {}}});
    let wide = json!({"script": {"script": "doc['o.x'].value > 5"}});
    assert_eq!(t.req("POST", "/i/_search", json!({"query": of(wide.clone())})).0, 400);
    let v = ask(json!({"query": {"bool": {"filter": a, "must": of(wide.clone())}}}));
    let l: Vec<_> = v["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h["_source"]["n"].as_i64().unwrap(),
                h["_score"].as_f64().unwrap(),
                h["inner_hits"]["o"]["hits"]["total"]["value"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(l, [(6, 2.0, 2), (1, 1.0, 1)]);
    let green = json!({"bool": {"filter": [wide, {"term": {"o.c": "g"}}]}});
    assert_eq!(t.find("i", of(green)), [1, 6]);
    assert_eq!(t.find("i", json!({"script": {"script": "doc['n'].value > 4"}})), [5, 6]);
    let sort = json!([{"o.x": {"order": "desc", "nested": {"path": "o", "filter": {"script": {"script": "doc['o.x'].value < 9"}}}}}]);
    let v = ask(json!({"query": a, "sort": sort}));
    let l: Vec<_> = v["hits"]["hits"].as_array().unwrap().iter().map(|h| h["sort"][0].clone()).collect();
    assert_eq!(l, [8, 4, 1]);
}
