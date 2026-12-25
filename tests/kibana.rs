//! What Kibana asks for besides documents, and dashboards that are imported from it.

mod common;

use common::T;
use serde_json::{json, Value};

#[test]
fn answers_what_kibana_asks_first() {
    let t = T::new();
    let nodes = t.ok("GET", "/_nodes?filter_path=nodes.*.version,nodes.*.http.publish_address", json!(null));
    let node = nodes["nodes"].as_object().unwrap().values().next().unwrap().clone();
    assert!(
        node["version"].as_str().unwrap().starts_with("8.") && node["http"]["publish_address"].is_string()
    );
    assert_eq!(node.as_object().unwrap().len(), 2, "{node}");
    let x = t.ok("GET", "/_xpack", json!(null));
    assert_eq!((&x["license"]["type"], &x["license"]["status"]), (&json!("basic"), &json!("active")));
    // Kibana hides what is off: Pudu has its own users.
    assert_eq!(x["features"]["security"], json!({"available": true, "enabled": false}));
    assert_eq!(x["features"]["ilm"]["enabled"], true);
    assert_eq!(t.ok("GET", "/_cluster/health", json!(null))["status"], "green");
}

#[test]
fn internal_indexes_stay_out_of_the_way() {
    let t = T::new();
    t.bulk(".internal_1", &[json!({"a": 1})]);
    t.bulk("logs", &[json!({"a": 1})]);
    assert_eq!(t.ok("POST", "/*/_search", json!({}))["hits"]["total"]["value"], 1);
    assert_eq!(t.ok("POST", "/.internal*/_search", json!({}))["hits"]["total"]["value"], 1);
    let hidden = |i: &str| {
        t.ok("GET", &format!("/{i}/_settings"), json!(null))[i]["settings"]["index"]["hidden"].clone()
    };
    assert_eq!((hidden(".internal_1"), hidden("logs")), (json!("true"), Value::Null));
}

#[test]
fn searches_that_are_picked_up_later() {
    let t = T::new();
    t.bulk("logs", &(0..5).map(|n| json!({"n": n})).collect::<Vec<_>>());
    let path = "/logs/_async_search?wait_for_completion_timeout=1s&keep_on_completion=true&keep_alive=1m";
    let r = t.ok("POST", path, json!({"size": 1, "sort": ["n"]}));
    assert_eq!((&r["is_running"], &r["is_partial"]), (&json!(false), &json!(false)));
    assert_eq!(r["response"]["hits"]["total"]["value"], 5);
    let id = r["id"].as_str().unwrap();
    assert_eq!(t.ok("GET", &format!("/_async_search/{id}"), json!(null))["response"], r["response"]);
    assert_eq!(t.ok("GET", &format!("/_async_search/status/{id}"), json!(null))["completion_status"], 200);
    t.ok("DELETE", &format!("/_async_search/{id}"), json!(null));
    assert_eq!(t.req("GET", &format!("/_async_search/{id}"), json!(null)).0, 404);
    // Nothing is kept that nobody asked to keep.
    let r = t.ok("POST", "/logs/_async_search?wait_for_completion_timeout=1s", json!({}));
    assert!(r.get("id").is_none(), "{r}");
    assert_eq!(t.req("POST", "/nope/_async_search", json!({})).0, 404);
}

#[test]
fn lifecycle_policies_say_who_uses_them() {
    let t = T::new();
    let policy = json!({"policy": {"phases": {"hot": {"actions": {"rollover": {"max_age": "1d"}}}, "delete": {"min_age": "7d", "actions": {"delete": {}}}}}});
    t.ok("PUT", "/_ilm/policy/week", policy.clone());
    t.ok("PUT", "/_ilm/policy/week", policy);
    let settings = json!({"index": {"lifecycle": {"name": "week"}}});
    t.ok(
        "PUT",
        "/_index_template/w",
        json!({"index_patterns": ["w-*"], "data_stream": {}, "template": {"settings": settings}}),
    );
    t.ok("POST", "/w-1/_doc", json!({"@timestamp": "2026-01-01T00:00:00Z"}));
    let p = t.ok("GET", "/_ilm/policy/week", json!(null))["week"].clone();
    assert_eq!((&p["version"], &p["policy"]["phases"]["hot"]["min_age"]), (&json!(2), &json!("0ms")));
    assert_eq!(
        (&p["in_use_by"]["data_streams"], &p["in_use_by"]["composable_templates"]),
        (&json!(["w-1"]), &json!(["w"]))
    );
    assert_eq!(p["in_use_by"]["indices"].as_array().unwrap().len(), 1);
    assert_eq!(t.req("GET", "/_ilm/policy/nope", json!(null)).0, 404);
}

#[test]
fn dashboards_come_along() {
    let t = T::new();
    let panel = json!({"type": "visualization", "gridData": {"x": 0, "y": 0, "w": 48, "h": 9}, "embeddableConfig": {"savedVis":
        {"type": "markdown", "title": "Note", "params": {"markdown": "# Hello"}}}});
    let map = json!({"type": "map", "gridData": {"x": 0, "y": 9, "w": 24, "h": 9}, "title": "Where", "embeddableConfig": {"attributes": {}}});
    let d = json!({"type": "dashboard", "id": "a/b", "attributes": {"title": "Web", "panelsJSON": json!([panel, map]).to_string()}, "references": []});
    let r = t.ok("POST", "/_pudu/import/kibana", json!(format!("{d}\n{{\"exportedCount\":1}}\n")));
    assert_eq!(r["dashboards"], json!([{"id": "kibana-a/b", "title": "Web", "panels": 1}]));
    let note =
        json!({"dashboard": "Web", "panel": "Where", "text": "maps are not supported", "skipped": true});
    assert_eq!(r["notes"], json!([note]));
    let saved = t.ok("GET", "/_pudu/saved/dashboard", json!(null))["kibana-a/b"].clone();
    assert_eq!(saved["panels"], json!([{"type": "text", "text": "# Hello", "width": 6.0, "title": "Note"}]));
    for bad in ["", "{\"exportedCount\":0}", "<html>", "{\"type\":\"index-pattern\",\"id\":\"x\"}"] {
        assert_eq!(t.req("POST", "/_pudu/import/kibana", json!(bad)).0, 400, "{bad}");
    }
}

#[test]
fn equal_documents_come_in_the_order_they_were_written() {
    let t = T::new();
    for n in 0..6 {
        // Later segments are larger, and Tantivy puts the largest first.
        t.bulk("s", &(0..=n * 3).map(|i| json!({"n": n * 100 + i, "same": 1})).collect::<Vec<_>>());
    }
    let r = t.ok("POST", "/s/_search", json!({"size": 1000, "sort": [{"same": "asc"}]}));
    let got: Vec<i64> =
        r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect();
    assert!(got.is_sorted(), "{got:?}");
    assert_eq!(got.len(), 51);
}
