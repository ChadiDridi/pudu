//! Snapshots: what is in them, what comes back, and what happens when something goes wrong.

use std::path::{Path, PathBuf};
use std::time::Duration;

use pudu::config::Config;
use serde_json::{json, Value};

mod common;
use common::nodes::{equal, Nodes};
use common::*;

const FS: &str = "/_snapshot/r";

fn with_backup(d: &Path) -> Config {
    let mut cfg = config(d);
    cfg.snapshots.paths = vec![d.join("backup")];
    cfg
}

/// A server with a repository `r`.
fn server() -> T {
    let d = dir();
    let t = T::with(with_backup(&d), d);
    register(&t);
    t
}

fn register(t: &T) {
    t.ok("PUT", FS, json!({"type": "fs", "settings": {"location": "r"}}));
}

fn snap(t: &T, name: &str, body: Value) -> Value {
    let r = t.ok("PUT", &format!("{FS}/{name}?wait_for_completion=true"), body);
    assert_eq!(r["snapshot"]["state"], "SUCCESS", "{r}");
    r["snapshot"].clone()
}

/// The same in a cluster. On a busy machine another node may come to lead it in between, which ends what was
/// begun. Then nothing is left of it, and it can be made again.
fn snap_there(t: &T, name: &str) -> Value {
    for _ in 0..5 {
        let (st, v) = t.req("PUT", &format!("{FS}/{name}?wait_for_completion=true"), Value::Null);
        if st == 200 {
            assert_eq!(v["snapshot"]["state"], "SUCCESS", "{v}");
            return v["snapshot"].clone();
        }
        assert!(v["error"]["reason"].as_str().unwrap().ends_with("was aborted"), "{v}");
        let (_, l) = t.req("GET", &format!("{FS}/{name}"), Value::Null);
        assert_eq!(l["error"]["type"], "snapshot_missing_exception", "{l}");
    }
    panic!("the leader changed five times");
}

fn restore(t: &T, name: &str, body: Value) -> Value {
    t.ok("POST", &format!("{FS}/{name}/_restore?wait_for_completion=true"), body)["snapshot"].clone()
}

fn fails(t: &T, m: &str, path: &str, body: Value, status: u16, kind: &str) -> String {
    let (st, v) = t.req(m, path, body);
    assert_eq!((st, v["error"]["type"].as_str()), (status, Some(kind)), "{m} {path}: {v}");
    v["error"]["reason"].as_str().unwrap().to_string()
}

fn docs(from: i64, to: i64) -> Vec<Value> {
    (from..to)
        .map(|n| json!({"n": n, "text": format!("line {n} of a log"), "tag": format!("t{}", n % 7)}))
        .collect()
}

/// Everything there is to know about the documents of an index.
fn all(t: &T, index: &str) -> Value {
    let b = json!({"size": 10_000, "sort": [{"n": "asc"}], "version": true, "query": {"match_all": {}}});
    let r = t.ok("POST", &format!("/{index}/_search"), b);
    let l = r["hits"]["hits"].as_array().unwrap().iter();
    l.map(|h| json!([h["_id"], h["_version"], h["_source"]])).collect()
}

fn files(d: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(d).into_iter().flatten().flatten() {
        match e.path() {
            p if p.is_dir() => out.extend(files(&p)),
            p => out.push(p),
        }
    }
    out
}

#[test]
fn there_and_back() {
    let t = server();
    t.ok(
        "PUT",
        "/a",
        json!({"mappings": {"properties": {"n": {"type": "long"}, "tag": {"type": "keyword"}, "o": {"type": "nested"}}},
               "settings": {"index": {"refresh_interval": "7s", "blocks": {"write": false}}},
               "aliases": {"both": {}, "some": {"is_write_index": true}}}),
    );
    t.bulk("a", &docs(0, 500));
    t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 1000, "o": [{"k": 1}, {"k": 2}]}));
    t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 1001, "o": [{"k": 1}, {"k": 3}]}));
    t.ok("POST", "/a/_delete_by_query?refresh=true", json!({"query": {"range": {"n": {"lt": 10}}}}));
    t.ok("PUT", "/empty", json!({"aliases": {"both": {}}}));
    let (before, mapping) = (all(&t, "a"), t.ok("GET", "/a/_mapping", Value::Null));
    assert_eq!(before.as_array().unwrap().len(), 491);

    let s = snap(&t, "one", json!({"metadata": {"by": "me"}}));
    assert_eq!(s["indices"], json!(["a", "empty"]));
    assert_eq!(
        (&s["pudu"]["docs"], &s["shards"]["total"], &s["metadata"]["by"]),
        (&json!(493), &json!(2), &json!("me"))
    );
    // Nothing of what happens later is in it.
    t.ok("POST", "/a/_delete_by_query?refresh=true", json!({"query": {"match_all": {}}}));
    fails(
        &t,
        "POST",
        &format!("{FS}/one/_restore"),
        json!({"indices": "a"}),
        500,
        "snapshot_restore_exception",
    );
    t.ok("DELETE", "/a", Value::Null);
    t.ok("DELETE", "/empty", Value::Null);

    let r = restore(&t, "one", Value::Null);
    assert_eq!(
        r,
        json!({"snapshot": "one", "indices": ["a", "empty"], "shards": {"total": 2, "failed": 0, "successful": 2}})
    );
    equal(&before, &all(&t, "a"), "documents");
    assert_eq!(mapping, t.ok("GET", "/a/_mapping", Value::Null));
    let s = t.ok("GET", "/a/_settings", Value::Null);
    assert_eq!(s["a"]["settings"]["index"]["refresh_interval"], "7s", "{s}");
    assert!(!s.to_string().contains("restor"), "{s}");
    assert_eq!(t.ok("GET", "/a/_alias", Value::Null)["a"]["aliases"].as_object().unwrap().len(), 2);
    assert_eq!(
        t.ok("GET", "/a/_alias", Value::Null)["a"]["aliases"]["some"],
        json!({"is_write_index": true})
    );
    let nested = json!({"nested": {"path": "o", "query": {"term": {"o.k": 3}}}});
    assert_eq!(t.find("a", nested), [1001]);
    // It is an index like any other.
    t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 5}));
    assert_eq!(t.ok("GET", "/a/_doc/x", Value::Null)["_version"], 3);
    t.bulk("empty", &docs(0, 3));
    assert_eq!(t.find("both", json!({"match_all": {}})).len(), 494);
}

#[test]
fn restored_things_survive_a_restart() {
    let d = dir();
    let mut t = T::with(with_backup(&d), d.clone());
    register(&t);
    t.bulk("a", &docs(0, 300));
    let before = all(&t, "a");
    snap(&t, "one", Value::Null);
    restore(&t, "one", json!({"rename_pattern": "a", "rename_replacement": "b"}));
    t.ok("PUT", "/b/_doc/new", json!({"n": 300}));
    t.stop();
    let t = T::with(with_backup(&d), d);
    equal(&before, &all(&t, "a"), "the old one");
    assert_eq!(t.find("b", json!({"match_all": {}})).len(), 301);
    assert_eq!(t.ok("GET", &format!("{FS}/_all"), Value::Null)["total"], 1);
}

/// Fields of all kinds answer the same when they are back.
#[test]
fn weights_and_versions_come_back() {
    let t = server();
    let p = json!({"v": {"type": "version"}, "w": {"type": "sparse_vector"}, "r": {"type": "rank_feature"}});
    t.ok("PUT", "/a", json!({"mappings": {"properties": p}}));
    let one = |n: i64| json!({"n": n, "v": format!("1.{n}.0"), "w": {"x": n + 1}, "r": 32 - n});
    t.bulk("a", &(0..20).map(one).collect::<Vec<_>>());
    let ask = |i: &str| {
        [
            json!({"sort": ["v"], "size": 12}),
            json!({"query": {"range": {"v": {"gt": "1.9.0"}}}}),
            json!({"query": {"sparse_vector": {"field": "w", "query_vector": {"x": 2}}}}),
            json!({"query": {"rank_feature": {"field": "r"}}}),
        ]
        .map(|b| {
            let r = t.ok("POST", &format!("/{i}/_search"), b);
            let l = r["hits"]["hits"].as_array().unwrap().iter();
            l.map(|h| json!([h["_source"]["n"], h["_score"], h["sort"]])).collect::<Value>()
        })
    };
    let before = ask("a");
    assert_eq!((&before[0][11][0], before[1].as_array().unwrap().len()), (&json!(11), 10));
    snap(&t, "one", Value::Null);
    restore(&t, "one", json!({"rename_pattern": "a", "rename_replacement": "b"}));
    assert_eq!(ask("b"), before);
}

#[test]
fn only_what_is_new_is_sent() {
    let t = server();
    t.bulk("a", &docs(0, 2000));
    t.bulk("b", &docs(0, 2000));
    let one = snap(&t, "one", Value::Null);
    let sent = |s: &Value| s["pudu"]["moved"]["sent_bytes"].as_u64().unwrap();
    assert!(sent(&one) > 10_000);
    let two = snap(&t, "two", Value::Null);
    assert_eq!(sent(&two), 0, "{two}");
    t.bulk("a", &docs(2000, 2010));
    let three = snap(&t, "three", Value::Null);
    assert!((1..sent(&one) / 3).contains(&sent(&three)), "{three}");
    // Deletions are a file that is new, too.
    t.ok("POST", "/b/_delete_by_query?refresh=true", json!({"query": {"term": {"n": 7}}}));
    let four = snap(&t, "four", Value::Null);
    assert!((1..sent(&one) / 3).contains(&sent(&four)), "{four}");

    // What the others need stays when some are deleted.
    let want = all(&t, "b");
    t.ok("DELETE", &format!("{FS}/one,t*"), Value::Null);
    let l = t.ok("GET", &format!("{FS}/_all"), Value::Null);
    assert_eq!((&l["total"], &l["snapshots"][0]["snapshot"]), (&json!(1), &json!("four")));
    t.ok("DELETE", "/a,b", Value::Null);
    restore(&t, "four", Value::Null);
    equal(&want, &all(&t, "b"), "b");
    assert_eq!(t.ok("GET", "/a/_count", Value::Null)["count"], 2010);
    // And nothing stays without them.
    t.ok("DELETE", &format!("{FS}/four"), Value::Null);
    let left = files(&t.dir.join("backup"));
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].ends_with("r/pudu-repository.json"));
}

#[test]
fn deletions_with_the_same_name() {
    // After going back, the same commit number comes again, with other documents deleted.
    let t = server();
    t.bulk("a", &docs(0, 100));
    snap(&t, "start", Value::Null);
    let delete = |n: i64| {
        t.ok("POST", "/a/_delete_by_query?refresh=true", json!({"query": {"term": {"n": n}}}));
    };
    delete(1);
    snap(&t, "without-1", Value::Null);
    t.ok("DELETE", "/a", Value::Null);
    restore(&t, "start", Value::Null);
    delete(2);
    snap(&t, "without-2", Value::Null);
    for (s, gone) in [("without-1", 1), ("without-2", 2), ("start", -1)] {
        t.ok("DELETE", "/a", Value::Null);
        restore(&t, s, Value::Null);
        let want: Vec<i64> = (0..100).filter(|n| *n != gone).collect();
        assert_eq!(t.find("a", json!({"match_all": {}})), want, "{s}");
    }
}

#[test]
fn streams_and_state() {
    let t = server();
    t.ok(
        "PUT",
        "/_index_template/logs",
        json!({"index_patterns": ["logs-*"], "data_stream": {}, "priority": 300}),
    );
    t.ok("PUT", "/_ingest/pipeline/p", json!({"processors": [{"set": {"field": "x", "value": "old"}}]}));
    for n in 0..3 {
        t.ok("POST", "/logs-a/_doc?refresh=true", json!({"@timestamp": "2026-01-01T00:00:00Z", "n": n}));
        t.ok("POST", "/logs-a/_rollover", Value::Null);
    }
    let s = snap(&t, "one", json!({"indices": "logs-a"}));
    assert_eq!((s["data_streams"].clone(), s["indices"].as_array().unwrap().len()), (json!(["logs-a"]), 4));
    t.ok("PUT", "/_ingest/pipeline/p", json!({"processors": [{"set": {"field": "x", "value": "new"}}]}));
    t.ok("PUT", "/_ingest/pipeline/q", json!({"processors": []}));

    // Under another name, next to the old one.
    restore(&t, "one", json!({"rename_pattern": "logs-(.)", "rename_replacement": "logs-$1$1"}));
    assert_eq!(t.find("logs-aa", json!({"match_all": {}})), [0, 1, 2]);
    t.ok("POST", "/logs-aa/_doc?refresh=true", json!({"@timestamp": "2026-01-01T00:00:00Z", "n": 9}));
    assert_eq!(t.find("logs-a", json!({"match_all": {}})), [0, 1, 2]);
    let l = t.ok("GET", "/_data_stream/logs-aa", Value::Null);
    assert_eq!(l["data_streams"][0]["indices"].as_array().unwrap().len(), 4, "{l}");
    let x =
        |t: &T| t.ok("GET", "/_ingest/pipeline/p", Value::Null)["p"]["processors"][0]["set"]["value"].clone();
    assert_eq!(x(&t), "new");

    t.ok("DELETE", "/_data_stream/logs-a", Value::Null);
    restore(&t, "one", json!({"include_global_state": true}));
    assert_eq!(t.find("logs-a", json!({"match_all": {}})), [0, 1, 2]);
    assert_eq!(x(&t), "old");
    t.ok("GET", "/_ingest/pipeline/q", Value::Null);
    t.ok("PUT", "/plain/_doc/1?pipeline=p&refresh=true", json!({"n": 1}));
    assert_eq!(t.ok("GET", "/plain/_doc/1", Value::Null)["_source"]["x"], "old", "cached");
    snap(&t, "two", json!({"include_global_state": false}));
    let m = fails(
        &t,
        "POST",
        &format!("{FS}/two/_restore"),
        json!({"include_global_state": true}),
        500,
        "snapshot_restore_exception",
    );
    assert!(m.contains("no global state"), "{m}");
}

#[test]
fn enrich_policies() {
    let t = server();
    t.ok("PUT", "/users/_doc/1?refresh=true", json!({"mail": "ann@x.org", "age": 30}));
    let p = json!({"match": {"indices": "users", "match_field": "mail", "enrich_fields": ["age"]}});
    t.ok("PUT", "/_enrich/policy/users", p);
    t.ok("PUT", "/_enrich/policy/users/_execute", Value::Null);
    let p = json!({"enrich": {"policy_name": "users", "field": "mail", "target_field": "u"}});
    t.ok("PUT", "/_ingest/pipeline/add", json!({"processors": [p]}));
    snap(&t, "one", json!({"indices": "*,.enrich-*"}));
    let age = |id: &str| {
        t.ok("PUT", &format!("/out/_doc/{id}?pipeline=add"), json!({"mail": "ann@x.org"}));
        t.ok("GET", &format!("/out/_doc/{id}"), Value::Null)["_source"]["u"]["age"].clone()
    };
    assert_eq!(age("1"), 30);
    t.ok("PUT", "/users/_doc/1?refresh=true", json!({"mail": "ann@x.org", "age": 31}));
    t.ok("PUT", "/_enrich/policy/users/_execute", Value::Null);
    assert_eq!(age("2"), 31);
    t.ok("DELETE", "/_ingest/pipeline/add", Value::Null);
    t.ok("DELETE", "/_enrich/policy/users", Value::Null);
    t.ok("DELETE", "/users", Value::Null);

    // The policy comes back with the state, and what it copied with the indices.
    restore(&t, "one", json!({"include_global_state": true, "indices": "*,.enrich-*"}));
    assert_eq!(t.ok("GET", "/_enrich/policy", Value::Null)["policies"].as_array().unwrap().len(), 1);
    assert_eq!(age("3"), 30);
    t.ok("PUT", "/users/_doc/1?refresh=true", json!({"mail": "ann@x.org", "age": 32}));
    t.ok("PUT", "/_enrich/policy/users/_execute", Value::Null);
    assert_eq!(age("4"), 32);
    let l = t.ok("GET", "/_cat/indices/.enrich-*?format=json&expand_wildcards=all", Value::Null);
    assert_eq!(l.as_array().unwrap().len(), 1, "{l}");
}

#[test]
fn choices() {
    let t = server();
    for i in ["a-1", "a-2", "b"] {
        t.bulk(i, &docs(0, 5));
    }
    t.ok("PUT", "/b/_settings", json!({"index.blocks.write": true}));
    snap(&t, "all", Value::Null);
    let s = snap(&t, "some", json!({"indices": ["a-*", "-a-2"]}));
    assert_eq!(s["indices"], json!(["a-1"]));
    fails(&t, "PUT", &format!("{FS}/x"), json!({"indices": "nothing"}), 404, "index_not_found_exception");
    snap(&t, "x", json!({"indices": "nothing,b", "ignore_unavailable": true}));
    fails(&t, "PUT", &format!("{FS}/x"), Value::Null, 400, "snapshot_name_already_in_use_exception");
    for n in ["Upper", "_x", "a%20b", "a,b", "a*"] {
        fails(&t, "PUT", &format!("{FS}/{n}"), Value::Null, 400, "invalid_snapshot_name_exception");
    }
    fails(&t, "PUT", &format!("{FS}/y"), json!({"indexes": "b"}), 400, "illegal_argument_exception");
    fails(&t, "POST", &format!("{FS}/none/_restore"), Value::Null, 404, "snapshot_missing_exception");
    fails(&t, "GET", &format!("{FS}/none"), Value::Null, 404, "snapshot_missing_exception");
    assert_eq!(t.ok("GET", &format!("{FS}/none?ignore_unavailable=true"), Value::Null)["total"], 0);
    fails(&t, "GET", "/_snapshot/none/_all", Value::Null, 404, "repository_missing_exception");
    fails(&t, "PUT", "/_snapshot/none/x", Value::Null, 404, "repository_missing_exception");

    // A block does not keep the documents out, and is there again afterwards.
    t.ok("DELETE", "/b", Value::Null);
    restore(&t, "all", json!({"indices": "b", "index_settings": {"index.refresh_interval": "9s"}}));
    assert_eq!(t.find("b", json!({"match_all": {}})), [0, 1, 2, 3, 4]);
    assert_eq!(t.req("PUT", "/b/_doc/1", json!({"n": 1})).0, 403);
    assert_eq!(t.ok("GET", "/b/_settings", Value::Null)["b"]["settings"]["index"]["refresh_interval"], "9s");

    let l = t.ok("GET", &format!("{FS}/_all?sort=name&order=desc&size=1&offset=1"), Value::Null);
    assert_eq!(
        (&l["snapshots"][0]["snapshot"], &l["total"], &l["remaining"]),
        (&json!("some"), &json!(3), &json!(1))
    );
    t.ok("PUT", &format!("{FS}/all/_clone/copy"), json!({"indices": "a-*"}));
    let l = t.ok("GET", &format!("{FS}/copy"), Value::Null);
    assert_eq!(l["snapshots"][0]["indices"], json!(["a-1", "a-2"]));
    t.ok("DELETE", &format!("{FS}/all"), Value::Null);
    restore(&t, "copy", json!({"rename_pattern": "^", "rename_replacement": "c-"}));
    assert_eq!(t.find("c-a-2", json!({"match_all": {}})), [0, 1, 2, 3, 4]);
    let cat = t.raw("GET", "/_cat/snapshots/r?v", "", "").2;
    assert!(cat.starts_with("id ") && cat.lines().count() == 4 && cat.contains("SUCCESS"), "{cat}");
    assert_eq!(t.raw("GET", "/_cat/repositories", "", "").2.trim(), "r fs");
    let s = t.ok("GET", &format!("{FS}/copy/_status"), Value::Null);
    assert_eq!(s["snapshots"][0]["shards_stats"]["done"], 2, "{s}");
}

#[test]
fn repositories() {
    let d = dir();
    std::fs::create_dir_all(d.join("elsewhere")).unwrap();
    std::fs::create_dir_all(d.join("backup")).unwrap();
    std::os::unix::fs::symlink(d.join("elsewhere"), d.join("backup/link")).unwrap();
    let mut cfg = with_backup(&d);
    cfg.snapshots.paths.push(d.clone());
    let t = T::with(with_backup(&d), d.clone());
    let put = |b: Value| t.req("PUT", "/_snapshot/x", b);
    let fs = |l: &str| json!({"type": "fs", "settings": {"location": l}});
    let outside = d.join("elsewhere");
    for l in ["../elsewhere", "/etc", "link", "link/deeper", outside.to_str().unwrap(), "a/../../elsewhere"] {
        let (st, v) = put(fs(l));
        assert!(st == 400 && v.to_string().contains("snapshots.paths"), "{l}: {st} {v}");
    }
    for b in [
        json!({}),
        json!({"type": "hdfs", "settings": {}}),
        json!({"type": "fs", "settings": {}}),
        json!({"type": "fs", "settings": {"location": "a", "what": 1}}),
        json!({"type": "s3", "settings": {"bucket": "b"}}),
        json!({"type": "fs", "settings": {"location": "a", "max_snapshot_bytes_per_sec": "fast"}}),
    ] {
        assert_eq!(put(b.clone()).0, 400, "{b}");
    }
    assert!(files(&outside).is_empty());
    put(fs("a"));
    let (st, v) = t.req("GET", "/_snapshot", Value::Null);
    assert_eq!((st, &v["x"]["type"], &v["x"]["settings"]["location"]), (200, &json!("fs"), &json!("a")));
    assert_eq!(
        t.ok("POST", "/_snapshot/x/_verify", Value::Null),
        json!({"nodes": {"pudu": {"name": "pudu"}}})
    );
    let r = t.ok("POST", "/_snapshot/x/_cleanup", Value::Null);
    assert_eq!(r, json!({"results": {"deleted_bytes": 0, "deleted_blobs": 0}}));
    t.bulk("i", &docs(0, 5));
    t.ok("PUT", "/_snapshot/x/s?wait_for_completion=true", Value::Null);

    // Another server may read it. Without a repository, it does not make one.
    let ro = |l: &str| json!({"type": "fs", "settings": {"location": l, "readonly": true}});
    t.ok("PUT", "/_snapshot/ro", ro("a"));
    assert_eq!(t.req("PUT", "/_snapshot/ro2", ro("nothing")).0, 500);
    assert_eq!(t.ok("GET", "/_snapshot/ro/_all", Value::Null)["total"], 1);
    fails(&t, "PUT", "/_snapshot/ro/y", Value::Null, 500, "repository_exception");
    fails(&t, "DELETE", "/_snapshot/ro/s", Value::Null, 500, "repository_exception");
    t.ok(
        "POST",
        "/_snapshot/ro/s/_restore?wait_for_completion=true",
        json!({"rename_pattern": "i", "rename_replacement": "j"}),
    );
    assert_eq!(t.find("j", json!({"match_all": {}})).len(), 5);

    // A disk that is not there must not be replaced by the directory below it.
    std::fs::rename(d.join("backup/a"), d.join("backup/away")).unwrap();
    let m = fails(&t, "PUT", "/_snapshot/x/t", Value::Null, 500, "repository_exception");
    assert!(m.contains("mounted"), "{m}");
    assert!(!d.join("backup/a").exists());
    std::fs::rename(d.join("backup/away"), d.join("backup/a")).unwrap();
    t.ok("DELETE", "/_snapshot/x", Value::Null);
    fails(&t, "GET", "/_snapshot/x", Value::Null, 404, "repository_missing_exception");
    assert!(d.join("backup/a/pudu-repository.json").exists());
    put(fs("a"));
    assert_eq!(t.ok("GET", "/_snapshot/x/_all", Value::Null)["total"], 1);
    // Data that is lost together with the server is no backup.
    let mut t = t;
    t.stop();
    let t = T::with(cfg, d.clone());
    let (st, v) = t.req("PUT", "/_snapshot/y", fs(d.join("data/r").to_str().unwrap()));
    assert!(st == 400 && v.to_string().contains("data directory"), "{v}");
}

#[test]
fn damage_is_noticed() {
    let t = server();
    t.bulk("a", &docs(0, 2000));
    snap(&t, "one", Value::Null);
    let l = files(&t.dir.join("backup/r/data"));
    let big = l.iter().max_by_key(|p| p.metadata().unwrap().len()).unwrap();
    let good = std::fs::read(big).unwrap();
    let mut b = good.clone();
    let middle = b.len() / 2;
    b[middle] ^= 1;
    for bad in [Some(&b[..]), Some(&b[..10]), Some(&b[..0]), None] {
        match bad {
            Some(b) => std::fs::write(big, b).unwrap(),
            None => std::fs::remove_file(big).unwrap(),
        }
        let (st, v) = t.req(
            "POST",
            &format!("{FS}/one/_restore?wait_for_completion=true"),
            json!({"rename_pattern": "a", "rename_replacement": "b"}),
        );
        assert!(st >= 500 && v.to_string().contains("index b"), "{v}");
        // Nothing of it is left.
        assert_eq!(t.req("GET", "/b", Value::Null).0, 404);
        assert_eq!(files(&t.dir.join("data/snapshots")).len(), 0);
    }
    std::fs::write(big, good).unwrap();
    restore(&t, "one", json!({"rename_pattern": "a", "rename_replacement": "b"}));
    assert_eq!(t.ok("GET", "/b/_count", Value::Null)["count"], 2000);

    // Without its manifest, nobody knows what the other snapshot needs: nothing is deleted.
    snap(&t, "two", Value::Null);
    let m = files(&t.dir.join("backup/r/manifests"));
    std::fs::write(&m[0], "x").unwrap();
    let there = files(&t.dir.join("backup")).len();
    let one = files(&t.dir.join("backup/r/snapshots"));
    let damaged = m[0].file_name().unwrap().to_str().unwrap().split('.').next().unwrap().to_string();
    let broken = one.iter().find(|p| p.to_str().unwrap().contains(&damaged)).unwrap();
    let other = if broken.to_str().unwrap().contains("/one.") { "two" } else { "one" };
    assert_eq!(t.req("DELETE", &format!("{FS}/{other}"), Value::Null).0, 500);
    assert_eq!(files(&t.dir.join("backup")).len(), there);
}

#[test]
fn while_it_is_filled() {
    // A slow repository leaves some time to look.
    let t = server();
    t.bulk("a", &docs(0, 3000));
    snap(&t, "one", Value::Null);
    let slow = json!({"type": "fs", "settings": {"location": "r", "max_restore_bytes_per_sec": "40kb", "max_snapshot_bytes_per_sec": "20kb"}});
    t.ok("PUT", "/_snapshot/slow", slow);
    let body = json!({"rename_pattern": "a", "rename_replacement": "b"});
    assert_eq!(t.ok("POST", "/_snapshot/slow/one/_restore", body.clone()), json!({"accepted": true}));
    assert_eq!(t.req("PUT", "/b/_doc/1", json!({"n": 1})).0, 503);
    assert_eq!(t.ok("GET", "/_search", Value::Null)["hits"]["total"]["value"], 3000);
    fails(&t, "POST", &format!("{FS}/one/_restore"), body, 503, "concurrent_snapshot_execution_exception");
    let o = t.ok("GET", "/_pudu/snapshots", Value::Null);
    assert_eq!((&o["jobs"][0]["kind"], &o["jobs"][0]["running"]), (&json!("restore"), &json!(true)), "{o}");
    wait("the restore", || t.ok("GET", "/_pudu/snapshots", Value::Null)["jobs"][0]["running"] == false);
    assert_eq!(t.ok("GET", "/b/_count", Value::Null)["count"], 3000);
    t.ok("PUT", "/b/_doc/1", json!({"n": 1}));

    // One that is being made can be given up, by deleting it.
    t.bulk(
        "c",
        &(0..3000).map(|n| json!({"n": n, "x": format!("{:x}", n * 7919 % 100_003)})).collect::<Vec<_>>(),
    );
    t.ok("PUT", "/_snapshot/slow/two", Value::Null);
    let l = t.ok("GET", "/_snapshot/slow/_current", Value::Null);
    assert_eq!(l["snapshots"][0]["state"], "IN_PROGRESS", "{l}");
    assert_eq!(t.ok("GET", "/_snapshot/_status", Value::Null)["snapshots"][0]["state"], "STARTED");
    fails(&t, "DELETE", "/_snapshot/slow", Value::Null, 500, "repository_exception");
    t.ok("DELETE", "/_snapshot/slow/two", Value::Null);
    let l = t.ok("GET", &format!("{FS}/_all"), Value::Null);
    assert_eq!((&l["total"], &l["snapshots"][0]["snapshot"]), (&json!(1), &json!("one")));
    snap(&t, "two", Value::Null);
}

#[test]
fn stopped_in_the_middle() {
    let d = dir();
    let mut t = T::with(with_backup(&d), d.clone());
    register(&t);
    t.bulk("a", &docs(0, 3000));
    snap(&t, "one", Value::Null);
    t.ok("PUT", "/_snapshot/slow", json!({"type": "fs", "settings": {"location": "r", "max_restore_bytes_per_sec": "10kb", "max_snapshot_bytes_per_sec": "5kb"}}));
    t.ok("POST", "/_snapshot/slow/one/_restore", json!({"rename_pattern": "a", "rename_replacement": "b"}));
    let begin = std::time::Instant::now();
    t.stop();
    assert!(begin.elapsed() < Duration::from_secs(12), "{:?}", begin.elapsed());
    // As after a crash, too: the state says that there was a restore.
    let state = d.join("data/state.json");
    let mut s: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    let had = s["restoring"].as_object().is_some_and(|o| !o.is_empty());
    if !had {
        s["restoring"] = json!({"x": {"indices": ["gone"], "streams": []}});
        std::fs::write(&state, s.to_string()).unwrap();
    }
    std::fs::create_dir_all(d.join("data/snapshots/left/index")).unwrap();
    let mut t = T::with(with_backup(&d), d.clone());
    wait("the restore to be given up", || {
        let s: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap_or_default();
        s["restoring"].as_object().is_none_or(|o| o.is_empty())
    });
    assert_eq!(t.req("GET", "/b", Value::Null).0, 404);
    assert!(!d.join("data/snapshots/left").exists());
    t.bulk("a", &docs(3000, 6000));
    t.ok("PUT", "/_snapshot/slow/two", Value::Null);
    t.stop();
    let t = T::with(with_backup(&d), d);
    assert_eq!(t.ok("GET", &format!("{FS}/_all"), Value::Null)["total"], 1);
    snap(&t, "two", Value::Null);
}

#[test]
fn policies() {
    let t = server();
    t.bulk("a", &docs(0, 20));
    let p = json!({"schedule": "0 30 1 * * ?", "name": "<nightly-{now/d}>", "repository": "r",
                   "config": {"indices": ["a"]}, "retention": {"expire_after": "30d", "max_count": 2}});
    t.ok("PUT", "/_slm/policy/nightly", p.clone());
    for (k, v) in [
        ("schedule", json!("every day")),
        ("repository", json!("none")),
        ("retention", json!({"max": 1})),
        ("name", json!("UP")),
    ] {
        let mut p = p.clone();
        p[k] = v;
        fails(
            &t,
            "PUT",
            "/_slm/policy/x",
            p,
            400,
            if k == "name" { "invalid_snapshot_name_exception" } else { "illegal_argument_exception" },
        );
    }
    let show = || t.ok("GET", "/_slm/policy/nightly", Value::Null)["nightly"].clone();
    assert!(show()["next_execution_millis"].as_i64() > show()["modified_date_millis"].as_i64());
    let mut names = Vec::new();
    for n in 1..=3 {
        let r = t.ok("POST", "/_slm/policy/nightly/_execute", Value::Null);
        names.push(r["snapshot_name"].as_str().unwrap().to_string());
        wait("the snapshot", || show()["stats"]["snapshots_taken"] == n);
    }
    assert!(names[0].starts_with("nightly-20"), "{names:?}");
    let l = t.ok("GET", &format!("{FS}/_all?slm_policy_filter=nightly"), Value::Null);
    let l: Vec<&str> =
        l["snapshots"].as_array().unwrap().iter().map(|s| s["snapshot"].as_str().unwrap()).collect();
    assert_eq!(l, [&names[1], &names[2]]);
    assert_eq!(
        (&show()["stats"]["snapshots_deleted"], &show()["last_success"]["snapshot_name"]),
        (&json!(1), &json!(names[2]))
    );
    // One that somebody made stays.
    snap(&t, "mine", Value::Null);
    let mut q = p.clone();
    q["retention"]["max_count"] = json!(1);
    t.ok("PUT", "/_slm/policy/nightly", q);
    assert_eq!(show()["version"], 2);
    t.ok("POST", "/_slm/_execute_retention", Value::Null);
    assert_eq!(t.ok("GET", &format!("{FS}/_all"), Value::Null)["total"], 2);

    // By the clock, and not while it is stopped.
    let soon =
        json!({"schedule": "* * * * * ?", "name": "often", "repository": "r", "retention": {"max_count": 1}});
    t.ok("POST", "/_slm/stop", Value::Null);
    assert_eq!(t.ok("GET", "/_slm/status", Value::Null)["operation_mode"], "STOPPED");
    t.ok("PUT", "/_slm/policy/often", soon);
    std::thread::sleep(Duration::from_millis(1800));
    let taken =
        || t.ok("GET", "/_slm/stats", Value::Null)["policy_stats"][1]["snapshots_taken"].as_i64().unwrap();
    assert_eq!(taken(), 0);
    t.ok("POST", "/_slm/start", Value::Null);
    wait("some snapshots", || taken() >= 2);
    t.ok("DELETE", "/_slm/policy/often", Value::Null);
    assert_eq!(t.req("GET", "/_slm/policy/often", Value::Null).0, 404);
    // A failure is noted.
    std::fs::rename(t.dir.join("backup/r"), t.dir.join("backup/away")).unwrap();
    t.ok("POST", "/_slm/policy/nightly/_execute", Value::Null);
    wait("the failure", || show()["stats"]["snapshots_failed"] == 1);
    assert!(show()["last_failure"]["details"].as_str().unwrap().contains("mounted"));
}

#[test]
fn rules_leave_restored_indices_alone() {
    let d = dir();
    let mut cfg = with_backup(&d);
    cfg.retention = vec![toml::from_str("pattern = 'old*'\nmax_age = '1d'").unwrap()];
    let mut t = T::with(cfg.clone(), d.clone());
    register(&t);
    let gone = json!({"phases": {"delete": {"min_age": "0ms", "actions": {"delete": {}}}}});
    t.ok("PUT", "/_ilm/policy/gone", json!({ "policy": gone }));
    t.ok("POST", "/old/_doc?refresh=true", json!({"@timestamp": "2020-01-01T00:00:00Z", "n": 1}));
    t.ok("PUT", "/ruled", json!({"settings": {"index.lifecycle.name": "gone"}}));
    // New indices are left alone as well.
    t.stop();
    let meta = d.join("data/indices/old/meta.json");
    let mut m: Value = serde_json::from_slice(&std::fs::read(&meta).unwrap()).unwrap();
    m["created"] = json!(1_577_836_800_000i64);
    std::fs::write(&meta, m.to_string()).unwrap();
    let t = T::with(cfg, d);
    snap(&t, "one", Value::Null);
    let there = || ["/old", "/ruled"].map(|i| t.req("GET", i, Value::Null).0);
    t.ok("POST", "/_pudu/lifecycle", Value::Null);
    assert_eq!(there(), [404, 404]);
    restore(&t, "one", Value::Null);
    t.ok("POST", "/_pudu/lifecycle", Value::Null);
    assert_eq!(there(), [200, 200]);
}

fn shared(cfg: &mut Config) {
    cfg.snapshots.paths = vec![cfg.data.parent().unwrap().join("backup")];
}

#[test]
fn in_a_cluster() {
    let mut c = Nodes::with(3, shared);
    let leader = c.leader();
    let other = (leader + 1) % 3;
    register(&c[other]);
    c[other].bulk("a", &docs(0, 1500));
    c[other].ok("POST", "/a/_delete_by_query?refresh=true", json!({"query": {"range": {"n": {"lt": 100}}}}));
    c[other].ok("PUT", "/_ingest/pipeline/p", json!({"processors": []}));
    let before = all(&c[other], "a");
    let s = snap_there(&c[other], "one");
    assert_eq!(s["pudu"]["docs"], 1400);
    for i in 0..3 {
        assert_eq!(c[i].ok("GET", &format!("{FS}/_all"), Value::Null)["snapshots"][0]["uuid"], s["uuid"]);
    }
    c[other].ok("DELETE", "/a", Value::Null);
    c[other].ok("DELETE", "/_ingest/pipeline/p", Value::Null);
    restore(&c[other], "one", json!({"include_global_state": true}));
    c[other].ok("GET", "/_ingest/pipeline/p", Value::Null);
    for i in 0..3 {
        wait("the documents", || all(&c[i], "a") == before);
    }
    c[other].ok("PUT", "/a/_doc/1?refresh=true", json!({"n": 5000}));

    // Without its leader, another node goes on.
    c.stop(leader);
    c.leader();
    snap_there(&c[other], "two");
    c[other].ok("DELETE", "/a", Value::Null);
    restore(&c[other], "two", Value::Null);
    assert_eq!(c[other].ok("GET", "/a/_count", Value::Null)["count"], 1401);
    let e = fails(
        &c[other],
        "POST",
        &format!("{FS}/two/_restore"),
        Value::Null,
        500,
        "snapshot_restore_exception",
    );
    assert!(e.contains("there is an open index with that name"), "{e}");
}

#[test]
fn not_a_shared_directory() {
    let c = Nodes::with(3, |cfg| cfg.snapshots.paths = vec![cfg.data.with_extension("own")]);
    let (st, v) = c[0].req("PUT", FS, json!({"type": "fs", "settings": {"location": "r"}}));
    assert!(st == 500 && v.to_string().contains("all nodes share"), "{st} {v}");
    assert_eq!(c[0].ok("GET", "/_snapshot", Value::Null), json!({}));
}

fn divided(cfg: &mut Config) {
    shared(cfg);
    let c = cfg.cluster.as_mut().unwrap();
    (c.copies, c.shards) = (Some(2), Some(3));
}

#[test]
fn divided_indices() {
    let mut c = Nodes::with(3, divided);
    let t = &c[1];
    wait("the groups", || t.req("PUT", "/a", Value::Null).0 == 200);
    t.bulk("a", &docs(0, 1500));
    t.ok("POST", "/a/_delete_by_query?refresh=true", json!({"query": {"range": {"n": {"lt": 100}}}}));
    t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 7000}));
    t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 7001}));
    t.ok("PUT", "/few", Value::Null);
    t.ok("PUT", "/few/_doc/1?refresh=true", json!({"n": 1}));
    register(t);
    let before = all(t, "a");
    let s = snap(t, "one", Value::Null);
    assert_eq!((&s["pudu"]["docs"], &s["shards"]["total"]), (&json!(1402), &json!(6)), "{s}");
    let again = snap(t, "again", Value::Null);
    assert_eq!(again["pudu"]["moved"]["sent_bytes"], 0, "{again}");
    t.ok("DELETE", "/a", Value::Null);
    restore(t, "one", json!({"indices": "a"}));
    equal(&before, &all(t, "a"), "documents");
    assert_eq!(t.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 7002}))["_version"], 3);

    // With a node less, there is still a copy of everything.
    c.stop(0);
    c.leader();
    wait("a snapshot without a node", || {
        let n = format!(
            "less-{}",
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
        );
        c[1].req("PUT", &format!("{FS}/{n}?wait_for_completion=true"), Value::Null).0 == 200
    });

    // A single server gets one index of all parts.
    let d = dir();
    let mut cfg = config(&d);
    cfg.snapshots.paths = vec![c.dir.join("backup")];
    let one = T::with(cfg, d);
    one.ok("PUT", FS, json!({"type": "fs", "settings": {"location": "r", "readonly": true}}));
    restore(&one, "one", Value::Null);
    equal(&before, &all(&one, "a"), "in one piece");
    assert_eq!(one.find("few", json!({"match_all": {}})), [1]);
    assert_eq!(one.ok("PUT", "/a/_doc/x?refresh=true", json!({"n": 7002}))["_version"], 3);
}

#[test]
fn from_one_server_to_a_divided_cluster() {
    let d = dir();
    std::fs::create_dir_all(&d).unwrap();
    let t = T::with(with_backup(&d), d.clone());
    register(&t);
    t.ok(
        "PUT",
        "/a",
        json!({"mappings": {"properties": {"tag": {"type": "keyword"}}}, "aliases": {"x": {}}}),
    );
    t.bulk("a", &docs(0, 1000));
    let before = all(&t, "a");
    snap(&t, "one", Value::Null);
    let c = Nodes::with(3, divided);
    std::fs::create_dir_all(c.dir.join("backup")).unwrap();
    let ok = std::process::Command::new("cp")
        .arg("-r")
        .arg(d.join("backup/r"))
        .arg(c.dir.join("backup/"))
        .status();
    assert!(ok.unwrap().success());
    register(&c[2]);
    restore(&c[2], "one", Value::Null);
    equal(&before, &all(&c[2], "a"), "documents");
    assert_eq!(c[0].find("x", json!({"term": {"tag": "t3"}})).len(), 143);
    let s = c[0].ok("GET", "/a/_settings", Value::Null);
    assert_eq!(s["a"]["settings"]["index"]["number_of_shards"], "3", "{s}");
}

/// How the files of an index are to be read comes with them, and nobody can choose otherwise.
#[test]
fn mappings_come_along() {
    let t = server();
    let m = json!({"_source": {"excludes": ["secret"]}, "properties": {
        "secret": {"type": "keyword"}, "no": {"type": "keyword", "index": false, "doc_values": false}, "day": {"type": "date", "format": "dd/MM/yyyy"}}});
    t.ok("PUT", "/a", json!({ "mappings": m }));
    t.bulk("a", &[json!({"n": 1, "secret": "x", "no": "y", "day": "05/03/2024"})]);
    snap(&t, "one", Value::Null);
    t.ok("DELETE", "/a", Value::Null);
    let b = json!({"index_settings": {"pudu.reads": 1, "index.pudu.reads": 1}, "ignore_index_settings": ["pudu.*", "index.pudu.reads", "*"]});
    restore(&t, "one", b);
    assert_eq!(t.find("a", json!({"term": {"secret": "x"}})), [1]);
    assert_eq!(t.find("a", json!({"term": {"day": "05/03/2024"}})), [1]);
    let (st, r) = t.req("POST", "/a/_search", json!({"query": {"term": {"no": "y"}}}));
    assert_eq!(st, 400, "{r}");

    // The nodes of a cluster write the documents again, which takes all of them.
    let c = Nodes::with(3, divided);
    let ok = std::process::Command::new("cp")
        .arg("-r")
        .arg(t.dir.join("backup"))
        .arg(c.dir.join("backup"))
        .status();
    assert!(ok.unwrap().success());
    register(&c[0]);
    let (st, r) = c[0].req("POST", &format!("{FS}/one/_restore?wait_for_completion=true"), Value::Null);
    assert!(st >= 400 && r.to_string().contains("_source"), "{st} {r}");
    assert_eq!(c[0].req("GET", "/a", Value::Null).0, 404);
}
