//! `_cat` and `_cluster/health`: tables for people and what programs wait for.

mod common;

use common::T;
use serde_json::{json, Value};

fn text(t: &T, path: &str) -> String {
    let (st, _, body) = t.raw("GET", &format!("/_cat/{path}"), "", "");
    assert_eq!(st, 200, "{path}: {body}");
    body
}

fn filled() -> T {
    let t = T::new();
    for (i, n) in [("one", 1), ("two", 12), ("three", 3), ("none", 0)] {
        t.ok("PUT", &format!("/{i}"), json!({}));
        if n > 0 {
            t.bulk(i, &(0..n).map(|n| json!({"n": n})).collect::<Vec<_>>());
        }
    }
    t.ok("POST", "/_refresh", Value::Null);
    t
}

#[test]
fn tables() {
    let t = filled();
    // Numbers are sorted as numbers, and shown on the right.
    let got = text(&t, "indices?v&h=i,docs.count,status&s=dc:desc");
    let want =
        "i     docs.count status\ntwo           12 open\nthree          3 open\none            1 open\nnone           0 open\n";
    assert_eq!(got, want);
    assert_eq!(text(&t, "indices/t*?h=index&s=index"), "three\ntwo\n");
    assert_eq!(text(&t, "indices/x*?v&h=index,pri"), "index pri\n");
    assert_eq!(text(&t, "indices/x*"), "");
    assert_eq!(text(&t, "indices/one?h=doc*,nope&v"), "docs.count docs.deleted\n         1            0\n");
    let r = t.ok("GET", "/_cat/indices/one,two?format=json&h=i,dc&s=i", Value::Null);
    assert_eq!(r, json!([{"i": "one", "dc": "1"}, {"i": "two", "dc": "12"}]));
    let yaml = text(&t, "indices/one?format=yaml&h=i,docs.count");
    assert_eq!(yaml, "---\n- i: \"one\"\n  docs.count: \"1\"\n");
    let (_, head, body) = t.raw("GET", "/_cat/indices/one?h=i", "", "accept: application/json\r\n");
    assert!(head.contains("application/json") && body == "[{\"i\":\"one\"}]", "{head} {body}");
    // Sizes with and without units.
    let of = |q: &str| text(&t, &format!("indices/two?h=ss&{q}")).trim().to_string();
    let exact: u64 = of("bytes=b").parse().unwrap();
    assert_eq!(of("bytes=kb"), (exact / 1024).to_string());
    assert!(of("").ends_with('b'), "{}", of(""));
    // Mistakes.
    let (st, e) = t.req("GET", "/_cat/indices?s=nope", Value::Null);
    assert_eq!((st, &e["error"]["reason"]), (400, &json!("Unable to sort by unknown sort key `nope`")));
    assert_eq!(t.req("GET", "/_cat/indices/nope", Value::Null).0, 404);
    assert_eq!(t.req("GET", "/_cat/nope", Value::Null).0, 404);
    assert!(text(&t, "indices?help").lines().any(|l| l.starts_with("docs.count ") && l.contains("| dc,")));
    // All that are listed are there, with names of columns even if there is nothing in them.
    for l in text(&t, "").lines().filter(|l| !l.contains('{')) {
        let table = l.strip_prefix("/_cat/").unwrap();
        assert!(!text(&t, &format!("{table}?v")).trim().is_empty(), "{table}");
        let r = t.ok("GET", &format!("/_cat/{table}?format=json"), Value::Null);
        assert!(r.is_array(), "{table}");
    }
}

#[test]
fn what_else_there_is() {
    let t = filled();
    t.ok(
        "POST",
        "/_aliases",
        json!({"actions": [
            {"add": {"index": "one", "alias": "a", "filter": {"term": {"n": 0}}, "routing": "7"}},
            {"add": {"index": "two", "alias": "a", "is_write_index": true, "search_routing": "1,2"}}
        ]}),
    );
    assert_eq!(text(&t, "aliases?s=index"), "a one * 7 7   -\na two - - 1,2 true\n");
    let (st, _) = t.req("PUT", "/one/_alias/b", json!({"index_routing": "1,2"}));
    assert_eq!(st, 400);
    t.ok(
        "PUT",
        "/_component_template/c",
        json!({"template": {"mappings": {"properties": {"x": {"type": "long"}}}}, "version": 3}),
    );
    t.ok(
        "PUT",
        "/_index_template/t",
        json!({"index_patterns": ["l-*"], "composed_of": ["c"], "priority": 5}),
    );
    assert_eq!(text(&t, "component_templates"), "c 3 0 1 0 0 [t]\n");
    assert_eq!(text(&t, "templates"), "t [l-*] 5  [c]\n");
    let n = &t.ok("GET", "/_cat/nodes?format=json&h=*", Value::Null)[0];
    assert_eq!((&n["name"], &n["master"], &n["node.role"]), (&json!("pudu"), &json!("*"), &json!("dim")));
    for k in
        ["pid", "heap.current", "ram.percent", "disk.total", "cpu", "load_1m", "uptime", "file_desc.current"]
    {
        assert!(n[k].is_string(), "{k}: {n}");
    }
    let seg = t.ok("GET", "/_cat/segments/two?format=json&bytes=b", Value::Null);
    let sum = |k: &str| {
        seg.as_array().unwrap().iter().map(|s| s[k].as_str().unwrap().parse::<u64>().unwrap()).sum::<u64>()
    };
    assert_eq!(sum("docs.count"), 12);
    assert!(sum("size") > 0);
    let a = &t.ok("GET", "/_cat/allocation?format=json", Value::Null)[0];
    assert_eq!((&a["shards"], &a["node"]), (&json!("4"), &json!("pudu")));
    let s = &t.ok("GET", "/_nodes/stats", Value::Null)["nodes"];
    let s = s.as_object().unwrap().values().next().unwrap();
    assert_eq!(s["indices"]["docs"]["count"], 16);
    assert!(s["fs"]["total"]["available_in_bytes"].as_u64() > Some(0) && s["os"]["mem"].is_object(), "{s}");
}

#[test]
fn waiting_for_health() {
    let t = filled();
    let r = t.ok("GET", "/_cluster/health/one,two?level=shards&wait_for_status=green", Value::Null);
    assert_eq!(
        (&r["status"], &r["active_shards"], &r["timed_out"]),
        (&json!("green"), &json!(2), &json!(false))
    );
    assert_eq!(r["indices"]["one"]["shards"]["0"]["primary_active"], true);
    // It ends when there is not what was waited for.
    let (st, r) = t.req("GET", "/_cluster/health?wait_for_nodes=%3E%3D2&timeout=50ms", Value::Null);
    assert_eq!((st, &r["timed_out"]), (408, &json!(true)));
    let (st, r) = t.req("GET", "/_cluster/health/later?timeout=50ms", Value::Null);
    assert_eq!((st, &r["status"]), (408, &json!("red")));
    // An index that comes while somebody waits for it.
    std::thread::scope(|s| {
        let w =
            s.spawn(|| t.ok("GET", "/_cluster/health/later?wait_for_status=yellow&timeout=20s", Value::Null));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!w.is_finished());
        t.ok("PUT", "/later", json!({}));
        assert_eq!(w.join().unwrap()["status"], "green");
    });
    assert_eq!(t.req("GET", "/_cluster/health?level=x", Value::Null).0, 400);
    assert_eq!(t.req("GET", "/_cluster/health?wait_for_status=blue", Value::Null).0, 400);
}
