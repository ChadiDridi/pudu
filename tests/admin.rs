//! End-to-end tests over HTTP: versions, aliases, data streams, lifecycle policies.

mod common;

use common::*;
use serde_json::{json, Value};

#[test]
fn versions_and_concurrency() {
    let mut t = T::new();
    let r = t.ok("PUT", "/v/_doc/a", json!({"n": 1}));
    assert_eq!((&r["_version"], &r["_seq_no"]), (&json!(1), &json!(0)));
    let r = t.ok("PUT", "/v/_doc/a", json!({"n": 2}));
    assert_eq!((&r["_version"], &r["_seq_no"], &r["result"]), (&json!(2), &json!(1), &json!("updated")));
    // Somebody else read it before the second write.
    let (st, r) = t.req("PUT", "/v/_doc/a?if_seq_no=0&if_primary_term=1", json!({"n": 3}));
    assert_eq!((st, &r["error"]["type"]), (409, &json!("version_conflict_engine_exception")));
    t.ok("PUT", "/v/_doc/a?if_seq_no=1&if_primary_term=1", json!({"n": 3}));
    assert_eq!(t.req("DELETE", "/v/_doc/a?if_seq_no=1&if_primary_term=1", Value::Null).0, 409);
    assert_eq!(t.req("PUT", "/v/_doc/zz?if_seq_no=1&if_primary_term=1", json!({})).0, 409);
    t.ok("PUT", "/v/_doc/ext?version=7&version_type=external", json!({"n": 7}));
    assert_eq!(t.req("PUT", "/v/_doc/ext?version=7&version_type=external", json!({"n": 7})).0, 409);
    let b = "{\"index\":{\"_id\":\"a\",\"if_seq_no\":0,\"if_primary_term\":1}}\n{\"n\":9}\n{\"update\":{\"_id\":\"a\"}}\n{\"doc\":{\"m\":1}}\n";
    let r = t.ok("POST", "/v/_bulk", json!(b));
    assert_eq!((&r["errors"], &r["items"][0]["index"]["status"]), (&json!(true), &json!(409)));
    assert_eq!(r["items"][1]["update"]["_version"], 4);
    let check = |t: &T| {
        let d = t.ok("GET", "/v/_doc/a", Value::Null);
        assert_eq!((&d["_version"], &d["_seq_no"]), (&json!(4), &json!(4)));
        let d = t.ok("GET", "/v/_doc/ext", Value::Null);
        assert_eq!(d["_version"], 7);
    };
    check(&t);
    t.ok("POST", "/v/_refresh", Value::Null);
    check(&t);
    let q = json!({"query": {"ids": {"values": ["a"]}}, "version": true, "seq_no_primary_term": true});
    let h = &t.ok("POST", "/v/_search", q)["hits"]["hits"][0];
    assert_eq!((&h["_version"], &h["_seq_no"], &h["_primary_term"]), (&json!(4), &json!(4), &json!(1)));
    // Numbers go on after a restart, also when the last write was a deletion.
    let r = t.ok("DELETE", "/v/_doc/ext", Value::Null);
    assert_eq!((&r["_version"], &r["_seq_no"]), (&json!(8), &json!(5)));
    let cfg = config(&t.dir);
    t.stop();
    let t = T::with(cfg, t.dir.clone());
    assert_eq!(t.ok("GET", "/v/_doc/a", Value::Null)["_version"], 4);
    assert_eq!(t.ok("PUT", "/v/_doc/new", json!({}))["_seq_no"], 6);
}

#[test]
fn alias_options() {
    let t = T::new();
    for i in ["l-000001", "l-000002", ".hidden"] {
        t.ok("PUT", &format!("/{i}"), Value::Null);
    }
    let add = |i: &str, w: bool| json!({"add": {"index": i, "alias": "l", "is_write_index": w}});
    t.ok("POST", "/_aliases", json!({"actions": [add("l-000001", false), add("l-000002", true)]}));
    assert_eq!(t.ok("POST", "/l/_doc?refresh=true", json!({"n": 1}))["_index"], "l-000002");
    assert_eq!(t.find("l", json!({"match_all": {}})), [1]);
    // All or nothing, if somebody wants that.
    let two = json!({"actions": [{"remove": {"index": "l-000002", "alias": "l"}}, {"remove": {"index": "l-000001", "alias": "nope", "must_exist": true}}]});
    assert_eq!(t.req("POST", "/_aliases", two).0, 404);
    assert_eq!(t.ok("GET", "/_alias/l", Value::Null).as_object().unwrap().len(), 2);
    let f = json!({"actions": [{"add": {"index": "l-000001", "alias": "f", "filter": {"term": {"n": 1}}}}]});
    t.ok("POST", "/_aliases", f);
    // An alias takes the place of an index in one step.
    let swap = json!({"actions": [{"remove_index": {"index": "l-000001"}}, {"add": {"index": "l-000002", "alias": "l-000001"}}]});
    t.ok("POST", "/_aliases", swap);
    assert_eq!(t.find("l-000001", json!({"match_all": {}})), [1]);
    let names =
        |p: &str| t.ok("GET", p, Value::Null).as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(names("/*"), ["l-000002"]);
    assert_eq!(names("/.hid*"), [".hidden"]);
    assert_eq!(names("/*?expand_wildcards=all"), [".hidden", "l-000002"]);
    let day = pudu::dates::to_utc(pudu::dates::now_ms()).format("%Y.%m.%d").to_string();
    assert_eq!(t.ok("POST", "/%3Cd-%7Bnow%2Fd%7D%3E/_doc", json!({}))["_index"], format!("d-{day}"));
}

#[test]
fn data_streams_and_policies() {
    let mut t = T::new();
    let policy = json!({"policy": {"phases": {
        "hot": {"actions": {"rollover": {"max_docs": 2}}},
        "warm": {"min_age": "0ms", "actions": {"readonly": {}, "forcemerge": {"max_num_segments": 1}}},
        "delete": {"min_age": "1h", "actions": {"delete": {}}}
    }}});
    t.ok("PUT", "/_ilm/policy/short", policy);
    let tpl = json!({"index_patterns": ["logs-*"], "data_stream": {}, "priority": 10, "template": {
        "settings": {"index": {"lifecycle": {"name": "short"}}}, "mappings": {"properties": {"host": {"type": "keyword"}}}}});
    t.ok("PUT", "/_index_template/logs", tpl);
    let doc = |n: i64| json!({"@timestamp": "2024-01-01T00:00:00Z", "n": n, "host": "a"});
    t.bulk("logs-app", &[doc(1)]);
    let backing = |t: &T| -> Vec<String> {
        let d = t.ok("GET", "/_data_stream/logs-app", Value::Null);
        let l = d["data_streams"][0]["indices"].as_array().unwrap().clone();
        l.iter().map(|i| i["index_name"].as_str().unwrap().to_string()).collect()
    };
    let first = backing(&t)[0].clone();
    assert!(first.starts_with(".ds-logs-app-") && first.ends_with("-000001"), "{first}");
    let run = |t: &T| t.ok("POST", "/_pudu/lifecycle", Value::Null);
    run(&t);
    assert_eq!(backing(&t).len(), 1);
    t.bulk("logs-app", &[doc(2), doc(3)]);
    run(&t);
    assert_eq!(backing(&t).len(), 2);
    t.bulk("logs-app", &[doc(4)]);
    assert_eq!(t.find("logs-app", json!({"match_all": {}})), [1, 2, 3, 4]);
    assert_eq!(t.find("logs-*", json!({"term": {"host": "a"}})), [1, 2, 3, 4]);
    assert_eq!(t.find("*", json!({"match_all": {}})), [1, 2, 3, 4]);
    assert_eq!(t.find("*,-logs-*", json!({"match_all": {}})), [0i64; 0]);
    // The old one goes to the next phase, the new one does not.
    run(&t);
    let e = t.ok("GET", "/logs-app/_ilm/explain", Value::Null);
    assert_eq!(e["indices"][&first]["phase"], "warm");
    assert_eq!(e["indices"][&backing(&t)[1]]["phase"], "hot");
    let (st, r) = t.req("POST", &format!("/{first}/_doc"), doc(9));
    assert_eq!((st, &r["error"]["type"]), (403, &json!("cluster_block_exception")));
    let aged = |i: &str| {
        let old = pudu::dates::now_ms() - 7_200_000;
        t.ok("PUT", &format!("/{i}/_settings"), json!({"index.lifecycle.origination_date": old}));
    };
    aged(&first);
    aged(&backing(&t)[1]);
    run(&t);
    assert_eq!(backing(&t).len(), 1, "the write index stays");
    assert_eq!(t.req("DELETE", &format!("/{}", backing(&t)[0]), Value::Null).0, 400);
    let cfg = config(&t.dir);
    t.stop();
    let t = T::with(cfg, t.dir.clone());
    assert_eq!(t.find("logs-app", json!({"match_all": {}})), [4]);
    t.ok("DELETE", "/_data_stream/logs-app", Value::Null);
    assert_eq!(t.req("GET", "/logs-app/_search", Value::Null).0, 404);
}

#[test]
fn rollover_with_alias_and_stream_retention() {
    let t = T::new();
    t.ok("PUT", "/a-000009", json!({"aliases": {"a": {"is_write_index": true}}}));
    t.ok("POST", "/a/_doc?refresh=true", json!({"n": 1}));
    let r = t.ok("POST", "/a/_rollover", json!({"conditions": {"max_docs": 5}}));
    assert_eq!((&r["rolled_over"], &r["conditions"]["[max_docs: 5]"]), (&json!(false), &json!(false)));
    let r = t.ok("POST", "/a/_rollover", json!({"conditions": {"max_docs": 1}}));
    assert_eq!((&r["new_index"], &r["rolled_over"]), (&json!("a-000010"), &json!(true)));
    assert_eq!(t.ok("POST", "/a/_doc?refresh=true", json!({"n": 2}))["_index"], "a-000010");
    assert_eq!(t.find("a", json!({"match_all": {}})), [1, 2]);

    let tpl = json!({"index_patterns": ["m-*"], "data_stream": {}, "template": {"lifecycle": {"data_retention": "1h"}}});
    t.ok("PUT", "/_index_template/m", tpl);
    t.bulk("m-1", &[json!({"@timestamp": 1, "n": 1})]);
    t.ok("POST", "/m-1/_rollover", Value::Null);
    let l = t.ok("GET", "/_data_stream/m-1", Value::Null);
    let old = l["data_streams"][0]["indices"][0]["index_name"].as_str().unwrap().to_string();
    let run = || t.ok("POST", "/_pudu/lifecycle", Value::Null);
    run();
    assert_eq!(t.find("m-1", json!({"match_all": {}})), [1]);
    t.ok("PUT", &format!("/{old}/_settings"), json!({"lifecycle": {"origination_date": 5}}));
    run();
    assert_eq!(t.find("m-1", json!({"match_all": {}})), [0i64; 0]);
}

#[test]
fn many_begin_a_data_stream_at_once() {
    let t = T::new();
    t.ok("PUT", "/_index_template/s", json!({"index_patterns": ["s-*"], "data_stream": {}}));
    for n in 0..30 {
        let doc = json!({"@timestamp": "2024-01-01T00:00:00Z", "n": 1});
        let write = || t.req("POST", &format!("/s-{n}/_doc"), doc.clone());
        std::thread::scope(|s| {
            let all: Vec<_> = (0..8).map(|_| s.spawn(write)).collect();
            all.into_iter().map(|w| w.join().unwrap()).for_each(|(st, r)| assert_eq!(st, 201, "{r}"));
        });
        assert_eq!(
            t.ok("GET", &format!("/_data_stream/s-{n}"), Value::Null)["data_streams"][0]["generation"],
            1
        );
    }
}

#[test]
fn merging_while_merges_are_running() {
    let t = T::new();
    let mut n = 0;
    for _ in 0..4 {
        // Eight segments make the server merge by itself.
        for _ in 0..8 {
            let line = |i| format!("{{\"index\":{{}}}}\n{{\"n\":{i},\"text\":\"some words {i}\"}}\n");
            t.ok("POST", "/m/_bulk?refresh=true", json!((n..n + 300).map(line).collect::<String>()));
            n += 300;
        }
        t.ok("POST", "/m/_forcemerge?max_num_segments=1", Value::Null);
        assert_eq!(t.ok("GET", "/m/_count", Value::Null)["count"], n);
    }
    assert_eq!(t.ok("GET", "/m/_stats", Value::Null)["indices"]["m"]["primaries"]["segments"]["count"], 1);
}
