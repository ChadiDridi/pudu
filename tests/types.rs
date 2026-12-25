//! Nested objects, places, vectors and runtime fields. How they answer is compared with a real
//! Elasticsearch in `bench/diff_types.py`; this is about changes, restarts and the edges.

mod common;

use common::{config, T};
use serde_json::{json, Value};

fn hits(r: &Value) -> Vec<Value> {
    r["hits"]["hits"].as_array().unwrap().clone()
}

fn ids(r: &Value) -> Vec<String> {
    hits(r).iter().map(|h| h["_id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn nested_objects_change_with_their_document() {
    let mut t = T::new();
    let items = json!({"type": "nested", "properties": {"parts": {"type": "nested"}}});
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"items": items}}}));
    let doc = |n: u64| {
        json!({"n": n, "items": [
            {"sku": "a", "count": n, "parts": [{"p": n % 2}, {"p": 7}]},
            {"sku": "b", "count": 100 + n},
        ]})
    };
    t.bulk("i", &(0..50).map(doc).collect::<Vec<_>>());
    let q = |sku: &str, lt: u64| {
        json!({"nested": {"path": "items", "query": {"bool": {"must": [
            {"term": {"items.sku.keyword": sku}}, {"range": {"items.count": {"lt": lt}}}]}}}})
    };
    assert_eq!(t.find("i", q("a", 3)), [0, 1, 2]);
    // The values are there, but not in the same object.
    assert_eq!(t.find("i", q("b", 3)), [0i64; 0]);
    let deep = json!({"nested": {"path": "items.parts", "query": {"term": {"items.parts.p": 1}}}});
    assert_eq!(t.find("i", deep.clone()).len(), 25);
    // Only whole documents are found and counted.
    assert_eq!(t.find("i", json!({"match_all": {}})).len(), 50);
    assert_eq!(t.find("i", json!({"bool": {"must_not": [{"term": {"n": 1}}]}})).len(), 49);

    let change = json!({"doc": {"items": [{"sku": "b", "count": 1}]}});
    let id = ids(&t.ok("POST", "/i/_search", json!({"query": {"term": {"n": 0}}})))[0].clone();
    t.ok("POST", &format!("/i/_update/{id}?refresh=true"), change);
    assert_eq!(t.find("i", q("a", 3)), [1, 2]);
    assert_eq!(t.find("i", q("b", 3)), [0]);

    let r = t.ok("POST", "/i/_delete_by_query?refresh=true", json!({"query": q("a", 10)}));
    assert_eq!(r["deleted"], 9);
    assert_eq!(t.find("i", json!({"match_all": {}})).len(), 41);
    // No object stays behind without its document.
    let aggs = json!({"size": 0, "aggs": {"o": {"nested": {"path": "items"}, "aggs": {"p": {"nested": {"path": "items.parts"}}}}}});
    let r = t.ok("POST", "/i/_search", aggs.clone());
    assert_eq!(r["aggregations"], json!({"o": {"doc_count": 81, "p": {"doc_count": 80}}}));
    let s = json!({"query": q("a", 20), "script": "ctx._source.items.remove(0)"});
    assert_eq!(t.ok("POST", "/i/_update_by_query?refresh=true", s)["updated"], 10);
    assert_eq!(t.find("i", q("a", 20)), [0i64; 0]);

    // From the log after a restart without a commit, and from disk.
    t.ok("PUT", "/i/_doc/x", doc(999));
    t.stop();
    let mut t = T::with(config(&t.dir), t.dir.clone());
    assert_eq!(
        t.find("i", json!({"nested": {"path": "items", "query": {"term": {"items.count": 1099}}}})),
        [999]
    );
    t.ok("POST", "/i/_forcemerge", Value::Null);
    let r = t.ok("POST", "/i/_search", aggs);
    assert_eq!(r["aggregations"]["o"]["doc_count"], 1 + 10 + 2 * 30 + 2);
    assert_eq!(
        t.ok("GET", "/i/_mapping", Value::Null)["i"]["mappings"]["properties"]["items"]["type"],
        "nested"
    );
    // Too many objects are the document's fault, not a reason to run out of memory.
    let many: Vec<Value> = (0..10_001).map(|n| json!({ "count": n })).collect();
    assert_eq!(t.req("PUT", "/i/_doc/big", json!({ "items": many })).0, 400);
    t.stop();
}

#[test]
fn inner_hits_and_paging() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"c": {"type": "nested"}}}}));
    let docs: Vec<Value> = (0..200)
        .map(|n| json!({"n": n, "c": (0..n % 5).map(|k| json!({"k": k, "t": format!("word{k} of {n}")})).collect::<Vec<_>>()}))
        .collect();
    t.bulk("i", &docs);
    let q = json!({"nested": {"path": "c", "query": {"match": {"c.t": "word3"}},
        "inner_hits": {"highlight": {"fields": {"c.t": {}}}}}});
    let r = t.ok("POST", "/i/_search", json!({"query": q, "size": 100, "sort": "n"}));
    assert_eq!(hits(&r).len(), 40);
    for h in hits(&r) {
        let inner = &h["inner_hits"]["c"]["hits"];
        assert_eq!(inner["total"]["value"], 1);
        let one = &inner["hits"][0];
        assert_eq!((&one["_nested"]["offset"], &one["_source"]["k"]), (&json!(3), &json!(3)));
        assert!(one["highlight"]["c.t"][0].as_str().unwrap().starts_with("<em>word3</em>"), "{one}");
    }
    // A scroll sees the same.
    let mut r = t.ok("POST", "/i/_search?scroll=1m", json!({"query": q, "size": 15, "sort": "n"}));
    let mut n = 0;
    while !hits(&r).is_empty() {
        n += hits(&r).len();
        r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": r["_scroll_id"]}));
    }
    assert_eq!(n, 40);
}

#[test]
fn places() {
    let t = T::new();
    t.ok("PUT", "/p", json!({"mappings": {"properties": {"at": {"type": "geo_point"}}}}));
    let docs = [
        json!({"n": 1, "at": {"lat": 48.8566, "lon": 2.3522}}), // Paris
        json!({"n": 2, "at": "51.5074,-0.1278"}),               // London
        json!({"n": 3, "at": [-179.9, -16.5]}),                 // Fiji, on both sides of the line
        json!({"n": 4, "at": "POINT (179.9 -16.5)"}),
        json!({"n": 5}),
    ];
    t.bulk("p", &docs);
    let near = |d: &str| json!({"geo_distance": {"distance": d, "at": "48.85,2.35"}});
    assert_eq!(t.find("p", near("10km")), [1]);
    assert_eq!(t.find("p", near("400km")), [1, 2]);
    let across = json!({"geo_bounding_box": {"at": {"top_left": "0,179", "bottom_right": "-20,-179"}}});
    assert_eq!(t.find("p", across.clone()), [3, 4]);
    let (st, _) = t.req("PUT", "/p/_doc/bad?refresh=true", json!({"n": 6, "at": "nowhere"}));
    // Like any other value that does not fit: kept, but not found.
    assert_eq!(st, 201);
    assert_eq!(t.find("p", json!({"exists": {"field": "at"}})), [1, 2, 3, 4]);
    let sort = json!({"_geo_distance": {"at": "51,0", "unit": "km"}});
    let r = t.ok("POST", "/p/_search", json!({"sort": [sort], "size": 2}));
    assert_eq!(hits(&r)[0]["_source"]["n"], 2);
    assert!((hits(&r)[0]["sort"][0].as_f64().unwrap() - 57.1).abs() < 0.5, "{r}");
    let b = json!({"size": 0, "query": across, "aggs": {"b": {"geo_bounds": {"field": "at"}}}});
    let r = t.ok("POST", "/p/_search", b);
    // The short way around the world.
    assert_eq!(r["aggregations"]["b"]["bounds"]["top_left"]["lon"].as_f64().unwrap().round(), 180.0);
}

fn vector(n: u64, dims: usize) -> Vec<f64> {
    let mut x = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 2000) as f64 / 1000.0 - 1.0
    };
    (0..dims).map(|_| next()).collect()
}

#[test]
fn vectors() {
    let mut t = T::new();
    // Long lists of numbers are vectors without being told, and those are kept with 8 bits.
    let docs: Vec<Value> = (0..600).map(|n| json!({"n": n, "v": vector(n, 400)})).collect();
    for l in docs.chunks(150) {
        t.bulk("v", l);
    }
    let m = t.ok("GET", "/v/_mapping", Value::Null);
    assert_eq!(m["v"]["mappings"]["properties"]["v"]["dims"], 400);
    let q = vector(77, 400);
    let cosine = |n: u64| {
        let v = vector(n, 400);
        let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(x, y)| x * y).sum::<f64>();
        (1.0 + dot(&q, &v) / (dot(&q, &q) * dot(&v, &v)).sqrt()) / 2.0
    };
    let mut best: Vec<(f64, i64)> = (0..600).map(|n| (cosine(n), n as i64)).collect();
    best.sort_by(|a, b| b.0.total_cmp(&a.0));
    let knn = |k: u64, filter: Value| json!({"knn": {"field": "v", "query_vector": q, "k": k, "num_candidates": 50, "filter": filter}, "size": 1000, "_source": ["n"]});
    let check = |t: &T| {
        let r = hits(&t.ok("POST", "/v/_search", knn(20, json!({"match_all": {}}))));
        let found: Vec<i64> = r.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect();
        assert_eq!(found, best[..20].iter().map(|b| b.1).collect::<Vec<_>>());
        // The scores are exact, although the column is not.
        for (h, b) in r.iter().zip(&best) {
            assert!((h["_score"].as_f64().unwrap() - b.0).abs() < 1e-5, "{h} {b:?}");
        }
        let r = hits(&t.ok("POST", "/v/_search", knn(5, json!({"range": {"n": {"lt": 50}}}))));
        let few: Vec<i64> = best.iter().map(|b| b.1).filter(|n| *n < 50).take(5).collect();
        assert_eq!(r.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect::<Vec<_>>(), few);
    };
    check(&t);
    t.stop();
    let mut t = T::with(config(&t.dir), t.dir.clone());
    check(&t);
    let (st, r) = t.req("POST", "/v/_doc", json!({"v": vector(1, 399)}));
    assert_eq!(st, 400, "{r}");
    assert_eq!(
        t.req("POST", "/v/_search", json!({"knn": {"field": "v", "query_vector": [1, 2], "k": 3}})).0,
        400
    );
    // The best of an object's vectors stands for the document.
    let m = json!({"c": {"type": "nested", "properties": {"v": {"type": "dense_vector", "dims": 3, "similarity": "l2_norm"}}}});
    t.ok("PUT", "/c", json!({"mappings": {"properties": m}}));
    t.bulk(
        "c",
        &[
            json!({"n": 1, "c": [{"v": [1, 0, 0]}, {"v": [0, 0, 9]}]}),
            json!({"n": 2, "c": [{"v": [0, 1, 0]}]}),
        ],
    );
    let r = t.ok("POST", "/c/_search", json!({"knn": {"field": "c.v", "query_vector": [0, 0, 8], "k": 2}}));
    let found: Vec<_> = hits(&r).iter().map(|h| (h["_source"]["n"].clone(), h["_score"].clone())).collect();
    assert_eq!((&found[0], found.len()), (&(json!(1), json!(0.5)), 2));
    t.stop();
}

#[test]
fn runtime_fields_and_scripts_that_fail() {
    let mut t = T::new();
    let ms = json!({"type": "long", "script": "emit(doc['ns'].value / 1000000)"});
    t.ok("PUT", "/r", json!({"mappings": {"runtime": {"ms": ms}}}));
    t.bulk("r", &(0..100u64).map(|n| json!({"n": n, "ns": n * 1_000_000})).collect::<Vec<_>>());
    assert_eq!(t.find("r", json!({"range": {"ms": {"lt": 3}}})), [0, 1, 2]);
    // It can be changed at any time, and one of its own replaces it in a request.
    let ms = json!({"type": "long", "script": "emit(doc['ns'].value / 500000)"});
    t.ok("PUT", "/r/_mapping", json!({"runtime": {"ms": ms}}));
    t.stop();
    let t = T::with(config(&t.dir), t.dir.clone());
    assert_eq!(t.find("r", json!({"term": {"ms": 6}})), [3]);
    let own = json!({"ms": {"type": "keyword", "script": "emit('v' + doc['n'].value)"}});
    let b = json!({"runtime_mappings": own, "query": {"term": {"ms": "v9"}}, "fields": ["ms"]});
    let r = t.ok("POST", "/r/_search", b.clone());
    assert_eq!((hits(&r).len(), &hits(&r)[0]["fields"]["ms"]), (1, &json!(["v9"])));
    assert_eq!(
        t.ok("POST", "/r/_count", json!({"runtime_mappings": own, "query": {"prefix": {"ms": "v1"}}}))
            ["count"],
        11
    );
    // A field with the name of a runtime field of the mapping is not indexed twice.
    t.ok("PUT", "/r/_mapping", json!({"runtime": {"ms": null}}));
    assert_eq!(t.find("r", json!({"exists": {"field": "ms"}})), [0i64; 0]);

    let bad = [
        json!({"query": {"script": {"script": "doc['nope'].value > 1"}}}),
        json!({"query": {"script": {"script": "while (true) {}"}}}),
        json!({"runtime_mappings": {"a": {"type": "long", "script": "emit(doc['a'].value)"}}, "query": {"exists": {"field": "a"}}}),
        json!({"aggs": {"x": {"terms": {"script": "doc['n'].value.foo()"}}}}),
        json!({"sort": {"_script": {"type": "string", "script": "doc['nope'].value"}}}),
        json!({"script_fields": {"x": {"script": "1 / 0"}}}),
    ];
    for b in bad {
        let (st, r) = t.req("POST", "/r/_search", b.clone());
        assert!(st == 400 && r["error"]["type"] == "script_exception", "{b}: {st} {r}");
    }
    // Stored scripts, wherever in a request.
    t.ok(
        "PUT",
        "/_scripts/twice",
        json!({"script": {"lang": "painless", "source": "doc['n'].value * params.by"}}),
    );
    let s = json!({"id": "twice", "params": {"by": 2}});
    let b = json!({"size": 0, "aggs": {"f": {"filter": {"range": {"n": {"lt": 3}}}, "aggs": {"s": {"sum": {"script": s}}}}}});
    assert_eq!(t.ok("POST", "/r/_search", b)["aggregations"]["f"]["s"]["value"], 6.0);
}
