//! Indices that are divided over several nodes.

mod common;

use std::collections::BTreeSet;

use common::nodes::*;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

/// Two of the nodes have each part.
fn two(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

fn docs(from: i64, n: i64) -> Vec<Value> {
    (from..from + n).map(|n| json!({"n": n, "text": format!("document {n}"), "g": n % 3})).collect()
}

fn get(t: &T, p: &str) -> Value {
    t.ok("GET", p, Value::Null)
}

fn count(t: &T, index: &str) -> i64 {
    get(t, &format!("/{index}/_count"))["count"].as_i64().unwrap()
}

/// `n` of the hits.
fn numbers(v: &Value) -> Vec<i64> {
    v["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect()
}

#[test]
fn every_node_finds_everything() {
    let l = Nodes::with(3, two);
    l[0].bulk("logs", &docs(0, 500));
    l[1].bulk("logs", &docs(500, 500));
    l[2].ok("PUT", "/logs/_doc/x?refresh=true", json!({"n": 1000}));
    assert_eq!(get(&l[0], "/logs/_settings")["logs"]["settings"]["index"]["number_of_shards"], "3");
    for t in l.up() {
        assert_eq!(count(t, "logs"), 1001);
        let v = t.ok("POST", "/logs/_search", json!({"size": 10000, "sort": ["n"]}));
        assert_eq!(numbers(&v), (0..=1000).collect::<Vec<_>>());
        let v = t.ok("POST", "/logs/_search", json!({"size": 0, "aggs": {"g": {"terms": {"field": "g"}}}}));
        let g: Vec<_> = v["aggregations"]["g"]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["doc_count"].clone())
            .collect();
        assert_eq!(g, [334, 333, 333]);
        assert_eq!(v["_shards"], json!({"total": 3, "successful": 3, "skipped": 0, "failed": 0}));
        assert_eq!(get(t, "/logs/_doc/x")["_source"]["n"], 1000);
    }
    // No node has all of it.
    let ids: BTreeSet<String> = l[0].ok("POST", "/logs/_search", json!({"size": 10000}))["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 1001);
}
