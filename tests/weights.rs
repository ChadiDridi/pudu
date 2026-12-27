//! Fields whose words have a weight, and fields with the version of some software. How they answer is compared with
//! a real Elasticsearch; this is about changes, restarts, several nodes and the edges.

mod common;

use common::nodes::Nodes;
use common::{config, T};
use serde_json::{json, Value};

fn fields() -> Value {
    json!({"mappings": {"properties": {
        "rank": {"type": "rank_feature"},
        "length": {"type": "rank_feature", "positive_score_impact": false},
        "topics": {"type": "rank_features"},
        "words": {"type": "sparse_vector"},
        "rooms": {"type": "nested", "properties": {"words": {"type": "sparse_vector"}}},
    }}})
}

fn pages() -> Vec<Value> {
    vec![
        json!({"n": 0, "rank": 8, "length": 4, "topics": {"sport": 2, "news": 0.5}, "words": {"red": 1.5, "fox": 0.5}}),
        json!({"n": 1, "rank": 4, "length": 1, "topics": {"news": 4}, "words": [{"red": 0.25}, {"red": 2}]}),
        json!({"n": 2, "rank": [16], "topics": {"sport": "8"}, "rooms": [{"words": {"bed": 1}}, {"words": {"bed": 4}}]}),
        json!({"n": 3, "rank": null, "topics": {}, "words": []}),
    ]
}

/// The documents that are found, best first, with their scores.
fn found(t: &T, q: Value) -> Vec<(i64, f64)> {
    let r = t.ok("POST", "/i/_search", json!({ "query": q }));
    let one = |h: &Value| {
        let s = h["_score"].as_f64().unwrap();
        (h["_source"]["n"].as_i64().unwrap(), (s * 1000.0).round() / 1000.0)
    };
    r["hits"]["hits"].as_array().unwrap().iter().map(one).collect()
}

fn why(t: &T, m: &str, path: &str, b: Value) -> String {
    let (st, v) = t.req(m, path, b.clone());
    assert_eq!(st, 400, "{path} {b}: {v}");
    let mut e = &v["error"];
    while e["caused_by"].is_object() {
        e = &e["caused_by"];
    }
    e["reason"].as_str().unwrap().to_string()
}

fn answers(t: &T) {
    let rank = |f: &str, more: Value| {
        let mut q = json!({ "field": f });
        q.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        found(t, json!({ "rank_feature": q }))
    };
    let half = json!({"saturation": {"pivot": 8}});
    assert_eq!(rank("rank", half.clone()), [(2, 0.667), (0, 0.5), (1, 0.333)]);
    assert_eq!(rank("rank", json!({"linear": {}})), [(2, 16.0), (0, 8.0), (1, 4.0)]);
    assert_eq!(
        rank("rank", json!({"log": {"scaling_factor": 1}, "boost": 2})),
        [(2, 5.666), (0, 4.394), (1, 3.219)]
    );
    let steep = json!({"sigmoid": {"pivot": 8, "exponent": 2}});
    assert_eq!(rank("rank", steep), [(2, 0.8), (0, 0.5), (1, 0.2)]);
    // Here less is better, and `1 / n` is what is compared with the pivot.
    assert_eq!(rank("length", json!({"saturation": {"pivot": 0.25}})), [(1, 0.8), (0, 0.5)]);
    assert_eq!(rank("topics.news", half), [(1, 0.333), (0, 0.059)]);
    assert_eq!(found(t, json!({"term": {"topics": "sport"}})), [(2, 8.0), (0, 2.0)]);
    let words = |v: Value| found(t, json!({"sparse_vector": {"field": "words", "query_vector": v}}));
    assert_eq!(words(json!({"red": 2, "fox": 4, "nope": 1})), [(0, 5.0), (1, 4.0)]);
    let q = json!({"sparse_vector": {"field": "rooms.words", "query_vector": {"bed": 1}}});
    assert_eq!(found(t, json!({"nested": {"path": "rooms", "query": q, "score_mode": "max"}})), [(2, 4.0)]);
    assert_eq!(t.find("i", json!({"exists": {"field": "words"}})), [0, 1]);
    assert_eq!(t.find("i", json!({"exists": {"field": "rank"}})), [0, 1, 2]);
}

#[test]
fn words_with_weights() {
    let mut t = T::new();
    t.ok("PUT", "/i", fields());
    t.bulk("i", &pages());
    answers(&t);
    let bad = |d: Value| why(&t, "POST", "/i/_doc", d);
    assert!(bad(json!({"rank": 0})).contains("must be a positive normal float"));
    assert!(bad(json!({"rank": [1, 2]})).contains("do not support indexing multiple values"));
    assert!(!bad(json!({"topics": 5})).is_empty() && !bad(json!({"words": {"a": 0}})).is_empty());
    assert!(bad(json!({"topics": {"a.b": 1}})).contains("do not support dots"));
    assert_eq!(t.find("i", json!({"match_all": {}})).len(), 4);
    let ask = |b: Value| why(&t, "POST", "/i/_search", b);
    assert!(ask(json!({"query": {"term": {"rank": 8}}})).contains("[rank_feature]"));
    assert!(ask(json!({"query": {"rank_feature": {"field": "n"}}})).contains("[rank_feature]"));
    assert!(!ask(json!({"sort": "rank"})).is_empty());
    assert!(!ask(json!({"aggs": {"a": {"terms": {"field": "topics"}}}})).is_empty());
    let more = json!({"properties": {"x": {"type": "text", "fields": {"r": {"type": "rank_features"}}}}});
    assert!(why(&t, "PUT", "/i/_mapping", more).contains("can't be used in multifields"));
    // From the log, from disk, and in a copy.
    t.stop();
    let t = T::with(config(&t.dir.clone()), t.dir.clone());
    answers(&t);
    t.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null);
    answers(&t);
}

#[test]
fn words_that_are_everywhere_do_not_count() {
    let t = T::new();
    t.ok("PUT", "/i", fields());
    let mut l: Vec<Value> =
        (0..200).map(|n| json!({"n": n, "words": {"the": 0.1, format!("w{n}"): 2}})).collect();
    l[7]["words"]["rare"] = json!(1);
    t.bulk("i", &l);
    t.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null);
    let count = |more: Value| {
        let mut q = json!({"field": "words", "query_vector": {"the": 0.05, "rare": 3}});
        q.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        t.ok("POST", "/i/_count", json!({"query": {"sparse_vector": q}}))["count"].as_u64().unwrap()
    };
    assert_eq!(count(json!({})), 200);
    assert_eq!(count(json!({"prune": true})), 1);
    let only = json!({"prune": true, "pruning_config": {"only_score_pruned_tokens": true}});
    assert_eq!(count(only), 200);
    let never = json!({"prune": true, "pruning_config": {"tokens_weight_threshold": 0}});
    assert_eq!(count(never), 200);
}

const VERSIONS: [&str; 8] =
    ["1.10.0", "1.9.0", "1.9.0-beta", "1.9.0-alpha.2", "1.9.0-alpha.10", "2.0", "1.10.0+build", "not one"];
const ORDER: [i64; 8] = [3, 4, 2, 1, 0, 6, 5, 7];

fn in_order(t: &T) -> Vec<i64> {
    let r = t.ok("POST", "/v/_search", json!({"sort": ["v"], "size": 20}));
    r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect()
}

fn versions() -> Vec<Value> {
    VERSIONS.iter().enumerate().map(|(n, v)| json!({"n": n, "v": v})).collect()
}

fn software() -> Value {
    json!({"mappings": {"properties": {"v": {"type": "version"}}}})
}

#[test]
fn versions_have_their_own_order() {
    let mut t = T::new();
    t.ok("PUT", "/v", software());
    t.bulk("v", &versions());
    let check = |t: &T| {
        assert_eq!(in_order(t), ORDER);
        let range = |r: Value| t.find("v", json!({"range": {"v": r}}));
        assert_eq!(range(json!({"gte": "1.9.0", "lt": "2"})), [0, 1, 6]);
        assert_eq!(range(json!({"gt": "1.9.0-alpha.2", "lte": "1.9.0"})), [1, 2, 4]);
        assert_eq!(t.find("v", json!({"term": {"v": "1.10.0"}})), [0]);
        assert_eq!(t.find("v", json!({"prefix": {"v": "1.9"}})), [1, 2, 3, 4]);
        let b = json!({"size": 0, "aggs": {"v": {"terms": {"field": "v", "order": {"_key": "desc"}, "size": 3}}}});
        let r = t.ok("POST", "/v/_search", b)["aggregations"]["v"]["buckets"].clone();
        let keys: Vec<_> = r.as_array().unwrap().iter().map(|b| b["key"].as_str().unwrap()).collect();
        assert_eq!(keys, ["not one", "2.0", "1.10.0+build"]);
    };
    check(&t);
    t.ok("PUT", "/v2", software());
    t.bulk("v2", &[json!({"v": [5, "1.10"]})]);
    let r = t.ok("POST", "/v2/_search", json!({"fields": ["v"]}));
    assert_eq!(r["hits"]["hits"][0]["fields"]["v"], json!(["5", "1.10"]));
    let b = json!({"sort": ["v"], "size": 2, "search_after": ["1.9.0"]});
    let r = t.ok("POST", "/v/_search", b);
    assert_eq!(r["hits"]["hits"][0]["sort"], json!(["1.10.0"]));
    let r =
        t.ok("POST", "/_query", json!({"query": "FROM v | WHERE v >= \"1.10.0\" | SORT v DESC | KEEP n"}));
    assert_eq!(r["values"], json!([[7], [5], [6], [0]]), "{r}");
    t.stop();
    let t = T::with(config(&t.dir.clone()), t.dir.clone());
    check(&t);
}

/// Before version 0.16 they were sorted like words. That stays so in those indices, but not in a copy.
#[test]
fn versions_in_older_indices() {
    let mut t = T::new();
    t.ok("PUT", "/v", software());
    t.bulk("v", &versions());
    t.stop();
    for f in std::fs::read_dir(t.dir.join("data/indices")).unwrap() {
        let f = f.unwrap().path().join("meta.json");
        let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        m["settings"]["pudu.reads"] = json!(3);
        std::fs::write(&f, m.to_string()).unwrap();
    }
    let t = T::with(config(&t.dir.clone()), t.dir.clone());
    let mut words: Vec<usize> = (0..VERSIONS.len()).collect();
    words.sort_by_key(|n| VERSIONS[*n]);
    assert_eq!(in_order(&t), words.into_iter().map(|n| n as i64).collect::<Vec<_>>());
    let m = why(&t, "PUT", "/v/_mapping", json!({"properties": {"w": {"type": "nope"}}}));
    assert!(m.contains("nope"), "{m}");
    t.ok("PUT", "/w", software());
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "v"}, "dest": {"index": "w"}}));
    t.ok("DELETE", "/v", Value::Null);
    t.ok("PUT", "/v", software());
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "w"}, "dest": {"index": "v"}}));
    assert_eq!(in_order(&t), ORDER);
}

/// The documents are spread over the nodes, and the order has to be right all the same.
#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(1));
    for (i, mut b) in [("i", fields()), ("v", software())] {
        b["settings"] = json!({"number_of_shards": 3});
        l[0].ok("PUT", &format!("/{i}"), b);
    }
    l[1].bulk("i", &pages());
    l[2].bulk("v", &versions());
    for t in l.up() {
        answers(t);
        assert_eq!(in_order(t), ORDER);
        let b =
            json!({"size": 0, "aggs": {"v": {"terms": {"field": "v", "order": {"_key": "asc"}, "size": 2}}}});
        let r = t.ok("POST", "/v/_search", b)["aggregations"]["v"]["buckets"].clone();
        assert_eq!((&r[0]["key"], &r[1]["key"]), (&json!("1.9.0-alpha.2"), &json!("1.9.0-alpha.10")), "{r}");
    }
}
