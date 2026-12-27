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

/// Writes documents again until it is sure that they are there, as shippers do. On a busy machine there may be
/// no leader for a moment while nodes are missing.
fn send(t: &T, docs: &[Value]) {
    let one = |d: &Value| format!("{{\"index\":{{\"_id\":\"{}\"}}}}\n{d}\n", d["n"]);
    let b = json!(docs.iter().map(one).collect::<String>());
    wait("the documents to be written", || {
        let (status, r) = t.req("POST", "/logs/_bulk?refresh=true", b.clone());
        let retry = |s: &Value| s == 503;
        let l = r["items"].as_array().map(Vec::as_slice).unwrap_or_default();
        assert!(
            status == 503
                || l.iter()
                    .all(|i| i["index"]["status"].as_u64() < Some(300) || retry(&i["index"]["status"])),
            "{r}"
        );
        status == 200 && r["errors"] == false
    });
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

/// Waits until every node says that the parts are where they should be.
fn settled(l: &Nodes, groups: usize) {
    wait("the groups", || {
        l.up().all(|t| {
            let v = get(t, "/_pudu/cluster");
            v["groups"]
                .as_array()
                .is_some_and(|g| g.len() == groups && g.iter().all(|g| g["status"] == "green"))
        })
    });
}

/// All documents of an index, by their numbers.
fn all(t: &T, index: &str) -> Vec<i64> {
    t.ok("POST", &format!("/{index}/_refresh"), Value::Null);
    let v = t.ok("POST", &format!("/{index}/_search"), json!({"size": 10000, "sort": ["n"]}));
    assert_eq!(v["_shards"]["failed"], 0, "{v}");
    numbers(&v)
}

#[test]
fn goes_on_without_one() {
    let mut l = Nodes::with(3, two);
    l[0].bulk("logs", &docs(0, 300));
    settled(&l, 3);
    for gone in 0..3 {
        let first = 300 + 200 * gone as i64;
        l.stop(gone);
        let (a, b) = ((gone + 1) % 3, (gone + 2) % 3);
        l[a].bulk("logs", &docs(first, 100));
        l[b].bulk("logs", &docs(first + 100, 100));
        for t in l.up() {
            assert_eq!(all(t, "logs"), (0..first + 200).collect::<Vec<_>>());
        }
        l[a].bulk(&format!("new-{gone}"), &docs(0, 100));
        assert_eq!(all(&l[b], &format!("new-{gone}")).len(), 100);
        l.start(gone);
        l.whole();
        settled(&l, 3);
        assert_eq!(all(&l[gone], "logs"), (0..first + 200).collect::<Vec<_>>());
    }
}

#[test]
fn all_nodes_start_again() {
    let mut l = Nodes::with(3, two);
    l[0].bulk("logs", &docs(0, 300));
    l[1].ok("PUT", "/logs/_doc/a?refresh=true", json!({"n": 300, "new": {"field": "x"}}));
    let mapping = get(&l[0], "/logs/_mapping");
    (0..3).for_each(|i| l.stop(i));
    (0..3).for_each(|i| l.start(i));
    l.whole();
    for t in l.up() {
        assert_eq!(all(t, "logs"), (0..=300).collect::<Vec<_>>());
        assert_eq!(get(t, "/logs/_mapping"), mapping);
        assert_eq!(t.find("logs", json!({"term": {"new.field.keyword": "x"}})), [300]);
    }
    l[2].bulk("logs", &docs(301, 100));
    assert_eq!(all(&l[0], "logs").len(), 401);
}

#[test]
fn one_document() {
    let l = Nodes::with(3, two);
    let (a, b) = (&l[0], &l[1]);
    for n in 0..20 {
        let p = format!("/x/_doc/{n}");
        let v = a.ok("PUT", &p, json!({"n": n}));
        assert_eq!((&v["_version"], &v["result"]), (&json!(1), &json!("created")));
        // Whoever is asked next knows about it, searchable or not.
        assert_eq!(get(b, &p)["_source"], json!({"n": n}));
        let v = b.ok("PUT", &p, json!({"n": n, "again": true}));
        assert_eq!((&v["_version"], &v["result"]), (&json!(2), &json!("updated")));
        let (seq, wrong) = (v["_seq_no"].as_u64().unwrap(), 1000);
        assert_eq!(a.req("PUT", &format!("{p}?if_seq_no={wrong}&if_primary_term=1"), json!({})).0, 409);
        a.ok("PUT", &format!("{p}?if_seq_no={seq}&if_primary_term=1"), json!({"n": n, "third": 1}));
        assert_eq!(b.req("PUT", &format!("/x/_create/{n}"), json!({})).0, 409);
        let v = b.ok("POST", &format!("/x/_update/{n}?_source=true"), json!({"doc": {"fourth": n}}));
        assert_eq!(v["get"]["_source"], json!({"n": n, "third": 1, "fourth": n}));
        assert_eq!(get(a, &format!("/x/_source/{n}")), json!({"n": n, "third": 1, "fourth": n}));
    }
    let v = l[2].ok("POST", "/_mget", json!({"docs": [
        {"_index": "x", "_id": "3"}, {"_index": "none", "_id": "3"}, {"_index": "x", "_id": "no"}, {"_index": "x", "_id": 19}
    ]}));
    let found: Vec<_> = v["docs"].as_array().unwrap().iter().map(|d| d["found"].as_bool()).collect();
    assert_eq!(found, [Some(true), None, Some(false), Some(true)]);
    assert_eq!(v["docs"][3]["_source"]["n"], 19);
    b.ok("DELETE", "/x/_doc/5", Value::Null);
    assert_eq!(a.req("GET", "/x/_doc/5", Value::Null).0, 404);
    // One that came without an id is found by the one it got.
    for n in 0..20 {
        let id = b.ok("POST", "/x/_doc", json!({"n": 100 + n}))["_id"].as_str().unwrap().to_string();
        assert_eq!(get(a, &format!("/x/_doc/{id}"))["_source"]["n"], 100 + n);
    }
    assert_eq!(all(&l[2], "x").len(), 39);
}

#[test]
fn fields_that_come_with_documents() {
    let l = Nodes::with(3, two);
    l[0].ok("PUT", "/x", Value::Null);
    // All at once, and not alike. What comes first is right, on all nodes.
    std::thread::scope(|s| {
        for (i, t) in l.up().enumerate() {
            s.spawn(move || {
                for k in 0..10 {
                    let doc = |n: i64| {
                        let mut d = json!({"n": n});
                        d[format!("f{k}")] = if i == 0 { json!(n) } else { json!(format!("text {n}")) };
                        d[format!("own{i}")] = json!({"deep": [n, n + 1]});
                        d
                    };
                    let b: String = (0..30)
                        .map(|n| format!("{{\"index\":{{}}}}\n{}\n", doc(1000 * i as i64 + 30 * k + n)))
                        .collect();
                    let r = t.ok("POST", "/x/_bulk?refresh=true", json!(b));
                    assert_eq!(r["errors"], false, "{r}");
                }
            });
        }
    });
    let mapping = get(&l[0], "/x/_mapping")["x"]["mappings"]["properties"].clone();
    let ty = |f: &str| mapping[f]["type"].as_str().unwrap_or("object").to_string();
    for k in 0..10 {
        assert!(matches!(ty(&format!("f{k}")).as_str(), "long" | "text"), "{mapping}");
    }
    // Text is left out where numbers belong, but not the other way around.
    let there = |f: &str| if ty(f) == "text" { 90 } else { 30 };
    let n = all(&l[0], "x").len();
    assert_eq!(n, 900);
    for t in l.up() {
        assert_eq!(get(t, "/x/_mapping")["x"]["mappings"]["properties"], mapping);
        for k in 0..10 {
            let f = format!("f{k}");
            // Every document with the field is found by it.
            let q = json!({"size": 0, "query": {"exists": {"field": f}}});
            assert_eq!(t.ok("POST", "/x/_search", q)["hits"]["total"]["value"], there(&f));
            if ty(&f) == "text" {
                let q = json!({"size": 0, "query": {"match": {f: "text"}}});
                assert_eq!(t.ok("POST", "/x/_search", q)["hits"]["total"]["value"], 60);
            }
        }
        assert_eq!(count(t, "x"), n as i64);
    }
}

#[test]
fn many_at_once() {
    let l = Nodes::with(3, two);
    l[0].bulk("a", &docs(0, 1000));
    let same = |t: &T, m: &str, p: &str, b: Value| t.ok(m, p, b);
    // Changes, copies and deletes by a query.
    let v = same(&l[1], "POST", "/a/_delete_by_query", json!({"query": {"range": {"n": {"gte": 900}}}}));
    assert_eq!((&v["deleted"], &v["total"]), (&json!(100), &json!(100)));
    let script = json!({"query": {"term": {"g": 1}}, "script": "ctx._source.g = 10"});
    let v = same(&l[2], "POST", "/a/_update_by_query?refresh=true", script);
    assert_eq!((&v["updated"], &v["version_conflicts"]), (&json!(300), &json!(0)));
    let v = same(
        &l[0],
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "a"}, "dest": {"index": "b"}}),
    );
    assert_eq!(v["created"], 900);
    for t in l.up() {
        assert_eq!(all(t, "a"), (0..900).collect::<Vec<_>>());
        assert_eq!(all(t, "b"), (0..900).collect::<Vec<_>>());
        assert_eq!(t.find("b", json!({"term": {"g": 10}})).len(), 300);
    }
    // Page by page, while others write.
    let page = json!({"size": 170, "sort": [{"n": "desc"}]});
    let mut v = same(&l[0], "POST", "/a/_search?scroll=1m", page);
    let id = v["_scroll_id"].as_str().unwrap().to_string();
    same(&l[1], "POST", "/a/_delete_by_query", json!({"query": {"match_all": {}}}));
    same(&l[1], "POST", "/a/_forcemerge", Value::Null);
    let mut seen = vec![];
    while !numbers(&v).is_empty() {
        seen.extend(numbers(&v));
        // Any node can be asked for more.
        v = same(&l[2], "POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": id}));
    }
    assert_eq!(seen, (0..900).rev().collect::<Vec<_>>());
    assert_eq!(same(&l[1], "DELETE", "/_search/scroll", json!({"scroll_id": id}))["num_freed"], 1);
    // The same for a point in time.
    let pit = same(&l[1], "POST", "/b/_pit?keep_alive=1m", Value::Null)["id"].as_str().unwrap().to_string();
    same(&l[0], "POST", "/b/_delete_by_query", json!({"query": {"match_all": {}}}));
    let (mut seen, mut after) = (vec![], Value::Null);
    loop {
        let mut b = json!({"size": 200, "sort": ["g", "n"], "pit": {"id": pit, "keep_alive": "1m"}});
        if !after.is_null() {
            b["search_after"] = after;
        }
        let v = same(&l[2], "POST", "/_search", b);
        let hits = v["hits"]["hits"].as_array().unwrap();
        let Some(last) = hits.last() else { break };
        after = last["sort"].clone();
        seen.extend(numbers(&v));
    }
    seen.sort();
    assert_eq!(seen, (0..900).collect::<Vec<_>>());
    same(&l[2], "DELETE", "/_pit", json!({"id": pit}));
    assert_eq!(l[0].req("POST", "/_search", json!({"pit": {"id": pit}})).0, 404);
    assert_eq!(all(&l[0], "b"), Vec::<i64>::new());
}

/// Directories of parts on all nodes.
fn parts(l: &Nodes) -> usize {
    let dirs = |p: std::path::PathBuf| std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path());
    (0..l.n.len()).flat_map(|i| dirs(l.data(i).join("shards"))).flat_map(|g| dirs(g.join("indices"))).count()
}

#[test]
fn what_is_deleted_goes() {
    let l = Nodes::with(3, two);
    let b: String = (0..100).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n}}}\n")).collect();
    l[0].ok("POST", "/a/_bulk", json!(b));
    l[1].ok("POST", "/b/_bulk", json!(b));
    settled(&l, 3);
    wait("the parts", || parts(&l) == 12);
    l[2].ok("DELETE", "/a", Value::Null);
    // One with the same name has nothing to do with it.
    l[1].bulk("a", &docs(500, 10));
    assert_eq!(all(&l[0], "a"), (500..510).collect::<Vec<_>>());
    wait("the parts to go", || parts(&l) == 6 + 2);
    l[2].ok("DELETE", "/a,b", Value::Null);
    wait("all parts to go", || parts(&l) == 0);
}

#[test]
fn one_copy_and_one_node_less() {
    let mut l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(1));
    settled(&l, 3);
    let b: String = (0..300).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n}}}\n")).collect();
    assert_eq!(l[0].ok("POST", "/x/_bulk?refresh=true", json!(b))["errors"], false);
    l[0].bulk("one", &docs(0, 10));
    assert_eq!(count(&l[1], "x"), 300);
    l.stop(2);
    // What is left is found, and the answer says that something is missing.
    let v = l[0].ok("POST", "/x/_search", json!({"size": 1000, "sort": ["n"]}));
    let left = numbers(&v);
    assert!(left.len() > 100 && left.len() < 300, "{}", left.len());
    assert_eq!(v["_shards"]["total"], 3);
    assert_eq!(v["_shards"]["failed"], 1);
    let strict = l[1].req("POST", "/x/_search?allow_partial_search_results=false", json!({}));
    assert_eq!(strict.0, 503, "{}", strict.1);
    // Documents without an id go where there is room for them.
    let b: String = (0..100).map(|n| format!("{{\"index\":{{}}}}\n{{\"n\":{}}}\n", 1000 + n)).collect();
    let mut done = 0;
    wait("the others to take them", || l[0].ok("POST", "/x/_bulk?refresh=true", json!(b))["errors"] == false);
    done += count(&l[1], "x") - left.len() as i64;
    assert!(done >= 100, "{done}");
    wait("it to be missed", || get(&l[0], "/_cluster/health")["status"] == "red");
    l.start(2);
    l.whole();
    settled(&l, 3);
    assert!(all(&l[0], "x").len() >= 400);
}

/// Documents that have their number as id, so that each belongs to a certain part.
fn numbered(t: &T, index: &str, l: std::ops::Range<i64>) -> Value {
    let b: String = l.map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n}}}\n")).collect();
    t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b))
}

fn red(l: &Nodes) -> Vec<u64> {
    let v = get(l.up().next().unwrap(), "/_pudu/cluster");
    let groups = v["groups"].as_array().into_iter().flatten().filter(|g| g["status"] == "red");
    groups.map(|g| g["group"].as_u64().unwrap()).collect()
}

fn restart(g: u64) -> String {
    format!("/_pudu/cluster/groups/{g}/restart?accept_data_loss=true")
}

#[test]
fn a_part_is_lost() {
    let mut l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(1));
    settled(&l, 3);
    assert_eq!(numbered(&l[0], "x", 0..300)["errors"], false);
    l.stop(1);
    std::fs::remove_dir_all(l.data(1)).unwrap();
    l.start(1);
    wait("the others to miss it", || red(&l).len() == 1 && here(&l[1])["leader"].is_string());
    // One can still look at it.
    let v = l[0].ok("GET", "/_cat/indices/x?format=json", Value::Null);
    assert_eq!((&v[0]["health"], &v[0]["pri"]), (&json!("red"), &json!("3")));
    let v = get(&l[2], "/x/_stats");
    assert_eq!((&v["_shards"]["failed"], &v["indices"]["x"]["health"]), (&json!(1), &json!("red")));
    let n = v["_all"]["primaries"]["docs"]["count"].as_i64().unwrap();
    assert!(n > 100 && n < 300 && get(&l[1], "/_pudu/status")["docs"] == n, "{v}");
    let g = red(&l)[0];
    let (status, v) = l[0].req("POST", &format!("/_pudu/cluster/groups/{g}/restart"), Value::Null);
    assert!(status == 400 && v.to_string().contains("accept_data_loss"), "{v}");
    let well = (1..4).find(|x| *x != g).unwrap();
    let (status, v) = l[0].req("POST", &restart(well), Value::Null);
    assert!(status == 400 && v.to_string().contains("needs no help"), "{v}");
    assert_eq!(l[0].req("POST", &restart(9), Value::Null).0, 404);
    // One that is silent may have what is missed, so somebody has to say that it is lost.
    l.stop(1);
    let (status, v) = l[2].req("POST", &restart(g), Value::Null);
    assert!(status == 503 && v.to_string().contains("add &without=b if"), "{status} {v}");
    assert_eq!(l[2].req("POST", &format!("{}&without=x", restart(g)), Value::Null).0, 400);
    assert_eq!(red(&l), [g]);
    l.start(1);
    wait("it to be there", || here(&l[1])["leader"].is_string());
    let v = l[2].ok("POST", &restart(g), Value::Null);
    assert_eq!((&v["group"], &v["instead_of"], &v["data_from"]), (&json!(4), &json!(g), &Value::Null));
    settled(&l, 3);
    let left = all(&l[0], "x");
    assert!(left.len() > 100 && left.len() < 300, "{}", left.len());
    // Its place is not empty for long, and all agree on what is there.
    assert_eq!(numbered(&l[1], "x", 0..300)["errors"], false);
    for t in l.up() {
        assert_eq!(all(t, "x"), (0..300).collect::<Vec<_>>());
    }
    (0..3).for_each(|i| l.stop(i));
    (0..3).for_each(|i| l.start(i));
    l.whole();
    settled(&l, 3);
    assert_eq!(all(&l[1], "x"), (0..300).collect::<Vec<_>>());
}

#[test]
fn two_nodes_do_not_come_back() {
    let mut l = Nodes::with(5, two);
    settled(&l, 5);
    assert_eq!(numbered(&l[0], "x", 0..300)["errors"], false);
    let groups = get(&l[0], "/_pudu/cluster")["groups"].clone();
    let data = groups[0]["nodes"].as_array().unwrap().iter().filter(|n| n["role"] == "data");
    let data: Vec<usize> = data.map(|n| NAMES.iter().position(|x| n["name"] == *x).unwrap()).collect();
    let (i, k) = (data[0], data[1]);
    l.stop(i);
    l.stop(k);
    // Of these two, one comes back with an empty disk.
    std::fs::remove_dir_all(l.data(i)).unwrap();
    l.start(i);
    let other = (0..5).find(|n| ![i, k].contains(n)).unwrap();
    wait("something to be missed", || here(&l[i])["leader"].is_string() && !red(&l).is_empty());
    let (status, v) = l[other].req("POST", &restart(red(&l)[0]), Value::Null);
    assert!(status == 503 && v.to_string().contains(&format!("&without={} if", NAMES[k])), "{status} {v}");
    for g in red(&l) {
        l[other].ok("POST", &format!("{}&without={}", restart(g), NAMES[k]), Value::Null);
    }
    wait("nothing to be missed", || red(&l).is_empty());
    assert_eq!(numbered(&l[other], "x", 0..300)["errors"], false);
    assert_eq!(all(&l[i], "x"), (0..300).collect::<Vec<_>>());
}

#[test]
fn most_nodes_are_lost() {
    let mut l = Nodes::with(3, two);
    settled(&l, 3);
    assert_eq!(numbered(&l[0], "x", 0..300)["errors"], false);
    l[1].bulk("y", &docs(0, 300));
    let groups = get(&l[0], "/_pudu/cluster")["groups"].clone();
    let has = |g: &&Value| {
        let l = g["nodes"].as_array().unwrap();
        l.iter().any(|n| n["name"] == "c" && n["role"] == "data")
    };
    assert_eq!(groups.as_array().unwrap().iter().filter(has).count(), 2);
    let before = all(&l[2], "x");
    assert_eq!(before.len(), 300);
    (0..3).for_each(|i| l.stop(i));
    (0..2).for_each(|i| std::fs::remove_dir_all(l.data(i)).unwrap());
    std::fs::remove_dir_all(l.data(2).join("cluster")).unwrap();
    (0..3).for_each(|i| l.start(i));
    wait("the nodes", || (0..3).all(|i| here(&l[i])["leader"].is_string()) && red(&l).len() == 3);
    let mut kept = 0;
    for g in red(&l) {
        let v = l[0].ok("POST", &restart(g), Value::Null);
        assert!(v["data_from"].is_null() || v["data_from"] == "c", "{v}");
        kept += i32::from(v["data_from"] == "c");
    }
    assert_eq!(kept, 2);
    settled(&l, 3);
    let left = all(&l[0], "x");
    assert!(left.len() > 150 && left.len() < 300, "{}", left.len());
    assert_eq!(numbered(&l[1], "x", 0..300)["errors"], false);
    l[1].bulk("y", &docs(300, 100));
    // All of it is on two nodes again.
    let y = all(&l[2], "y");
    for gone in 0..3 {
        l.stop(gone);
        for t in l.up() {
            assert_eq!(all(t, "x"), (0..300).collect::<Vec<_>>());
            assert_eq!(all(t, "y"), y);
        }
        l.start(gone);
        l.whole();
        settled(&l, 3);
    }
}

#[test]
fn grows_and_shrinks() {
    grow_and_shrink(|c| (c.copies, c.shards) = (Some(2), Some(6)), 3);
}

#[test]
fn grows_and_shrinks_with_one_copy() {
    grow_and_shrink(|c| (c.copies, c.shards) = (Some(1), Some(6)), 1);
}

/// The new node should have at least `share` of six groups.
fn grow_and_shrink(change: fn(&mut pudu::config::Cluster), share: usize) {
    let mut l = Nodes::down(4, |_| {});
    l.shape = Some(change);
    l.size = 3;
    (0..3).for_each(|i| l.start(i));
    l.whole();
    settled(&l, 6);
    l[0].bulk("logs", &docs(0, 600));
    let on = |t: &T, name: &str| {
        let v = get(t, "/_pudu/cluster");
        let has = |g: &&Value| g["nodes"].as_array().unwrap().iter().any(|n| n["name"] == name);
        v["groups"].as_array().unwrap().iter().filter(has).count()
    };
    assert_eq!(on(&l[0], "d"), 0);
    // One node after the other gets the new configuration.
    l.size = 4;
    for i in 0..3 {
        l.stop(i);
        l.start(i);
        wait("it to be there", || get(&l[i], "/_cluster/health")["number_of_nodes"].as_u64() >= Some(3));
        send(&l[i], &docs(600 + 10 * i as i64, 10));
    }
    l.start(3);
    l.whole();
    wait("the new node to get its share", || on(&l[0], "d") >= share);
    settled(&l, 6);
    for t in l.up() {
        assert_eq!(all(t, "logs"), (0..630).collect::<Vec<_>>());
    }
    // It leaves again. The only copy of something has to go first.
    if share == 1 {
        let name = "cluster.routing.allocation.exclude._name";
        let set = |v: Value| l[1].req("PUT", "/_cluster/settings", json!({"persistent": {name: v}}));
        assert_eq!(set(json!("*")).0, 400);
        assert_eq!(set(json!("d")).0, 200);
        // Other nodes carry it out a moment later.
        wait("the setting to be everywhere", || {
            get(&l[2], "/_cluster/settings?flat_settings=true")["persistent"][name] == "d"
        });
        wait("it to be empty", || on(&l[0], "d") == 0);
        settled(&l, 6);
        assert_eq!(all(&l[3], "logs"), (0..630).collect::<Vec<_>>());
    }
    l.size = 3;
    for i in 0..3 {
        l.stop(i);
        l.start(i);
        wait("it to be there", || get(&l[i], "/_cluster/health")["number_of_nodes"].as_u64() >= Some(3));
    }
    wait("the others to take over", || on(&l[0], "d") == 0);
    l.stop(3);
    settled(&l, 6);
    for t in l.up() {
        assert_eq!(all(t, "logs"), (0..630).collect::<Vec<_>>());
    }
}

#[test]
fn next_to_those_that_are_not_divided() {
    let mut l = Nodes::new(3);
    l[0].bulk("old", &docs(0, 100));
    l.change = two;
    for i in 0..3 {
        l.stop(i);
        l.start(i);
        wait("it to be there", || get(&l[i], "/_cluster/health")["number_of_nodes"] == 3);
    }
    settled(&l, 3);
    l[1].bulk("new", &docs(100, 100));
    l[1].bulk(".hidden", &docs(0, 10));
    let shards =
        |i: &str| get(&l[2], &format!("/{i}/_settings"))[i]["settings"]["index"]["number_of_shards"].clone();
    assert_eq!((shards("old"), shards("new"), shards(".hidden")), (json!("1"), json!("3"), json!("1")));
    for t in l.up() {
        assert_eq!(all(t, "old,new"), (0..200).collect::<Vec<_>>());
        let b = json!({"size": 0, "aggs": {"i": {"terms": {"field": "_index"}, "aggs": {
            "top": {"top_hits": {"size": 2, "sort": [{"n": "desc"}], "_source": ["n"]}}}}}});
        let v = t.ok("POST", "/old,new/_search", b);
        let i = v["aggregations"]["i"]["buckets"].as_array().unwrap();
        assert_eq!((i[0]["key"].as_str(), i[1]["key"].as_str()), (Some("new"), Some("old")));
        assert_eq!(numbers(&i[0]["top"]), [199, 198]);
        assert_eq!(numbers(&i[1]["top"]), [99, 98]);
    }
    let v = l[0].ok(
        "POST",
        "/old,new/_delete_by_query",
        json!({"query": {"range": {"n": {"gte": 50, "lt": 150}}}}),
    );
    assert_eq!(v["deleted"], 100);
    assert_eq!(all(&l[1], "old,new").len(), 100);
}

#[test]
fn streams_age_as_a_whole() {
    let l = Nodes::with(3, two);
    let t = &l[0];
    let policy = json!({"policy": {"phases": {"hot": {"actions": {"rollover": {"max_docs": 50}}}}}});
    t.ok("PUT", "/_ilm/policy/p", policy);
    let settings = json!({"index.lifecycle.name": "p", "number_of_shards": 2, "number_of_replicas": 1});
    let template = json!({"index_patterns": ["s-*"], "data_stream": {}, "template": {"settings": settings}});
    t.ok("PUT", "/_index_template/s", template);
    let b: String = (0..60)
        .map(|n| format!("{{\"create\":{{}}}}\n{}\n", json!({"@timestamp": 1000 * n, "n": n})))
        .collect();
    assert_eq!(l[1].ok("POST", "/s-1/_bulk?refresh=true", json!(b))["errors"], false);
    let list = || get(t, "/_data_stream/s-1")["data_streams"][0]["indices"].as_array().unwrap().len();
    assert_eq!(list(), 1);
    let v = get(&l[2], "/_cat/indices/s-1?format=json");
    assert_eq!((&v[0]["pri"], &v[0]["rep"], &v[0]["docs.count"]), (&json!("2"), &json!("1"), &json!("60")));
    // No part has as many, but all of them together do.
    let leader = l.leader();
    l[leader].ok("POST", "/_pudu/lifecycle", Value::Null);
    wait("a new index", || list() == 2);
    assert_eq!(all(&l[2], "s-1"), (0..60).collect::<Vec<_>>());
}

#[test]
fn updates_through_pipelines_and_tables() {
    let mut l = Nodes::with(3, two);
    let p = json!({"processors": [{"script": "ctx.sum = ctx.a + ctx.b; ctx.on = ctx._index"}]});
    l[1].ok("PUT", "/_ingest/pipeline/sum", p);
    let s = json!({"index": {"number_of_shards": 3, "number_of_replicas": 1, "default_pipeline": "sum"}});
    l[2].ok("PUT", "/x", json!({"settings": s}));
    l[0].ok("PUT", "/whole", json!({"settings": {"index": {"default_pipeline": "sum"}}}));
    for i in ["x", "whole"] {
        for n in 0..12 {
            l[n % 3].ok("PUT", &format!("/{i}/_doc/{n}"), json!({"a": n, "b": 1}));
        }
        // Whoever is asked, and wherever the document is, one is not lost.
        std::thread::scope(|s| {
            for w in 0..6 {
                let t = &l[w % 3];
                s.spawn(move || {
                    for n in 0..24 {
                        let b = json!({"script": "ctx._source.a += 100"});
                        t.ok("POST", &format!("/{i}/_update/{}?retry_on_conflict=1000", n % 12), b);
                    }
                });
            }
        });
        for n in 0..12 {
            let d = get(&l[(n + 1) % 3], &format!("/{i}/_doc/{n}"))["_source"].clone();
            assert_eq!(d, json!({"a": n + 1200, "b": 1, "sum": n + 1201, "on": i}));
        }
    }
    l[0].ok("POST", "/_refresh", Value::Null);
    settled(&l, 3);
    // The same is told by all: every copy, and every segment of all parts.
    let sum = |v: &Value, k: &str| -> u64 {
        v.as_array().unwrap().iter().map(|r| r[k].as_str().unwrap().parse::<u64>().unwrap()).sum()
    };
    for t in l.up() {
        let s = get(t, "/_cat/shards/x?format=json&h=shard,prirep,state,docs,node");
        assert_eq!((s.as_array().unwrap().len(), sum(&s, "docs")), (6, 24), "{s}");
        let s = get(t, "/_cat/segments/x?format=json&h=prirep,docs.count");
        assert_eq!(sum(&s, "docs.count"), 24, "{s}");
        let i = get(t, "/_cat/indices/x?format=json&h=pri,rep,docs.count,health");
        assert_eq!(i, json!([{"pri": "3", "rep": "1", "docs.count": "12", "health": "green"}]));
        let n = get(t, "/_cat/nodes?format=json&h=name,master,pid,state");
        let n = n.as_array().unwrap();
        assert!(n.len() == 3 && n.iter().all(|n| n["pid"].is_string()), "{n:?}");
        assert_eq!(n.iter().filter(|n| n["master"] == "*").count(), 1);
        let h = get(t, "/_cluster/health/x?level=shards&wait_for_status=green&timeout=20s");
        assert_eq!((&h["active_primary_shards"], &h["active_shards"]), (&json!(3), &json!(6)), "{h}");
        assert_eq!(h["indices"]["x"]["shards"].as_object().unwrap().len(), 3);
    }
    // Without one node.
    l.stop(2);
    let (st, h) =
        l[0].req("GET", "/_cluster/health?wait_for_nodes=2&wait_for_status=yellow&timeout=30s", Value::Null);
    assert_eq!((st, &h["status"], &h["number_of_nodes"]), (200, &json!("yellow"), &json!(2)), "{h}");
    let (st, h) = l[1].req("GET", "/_cluster/health?wait_for_status=green&timeout=100ms", Value::Null);
    assert_eq!((st, &h["timed_out"]), (408, &json!(true)), "{h}");
    let n = get(&l[0], "/_cat/nodes?format=json&h=name,pid,state");
    assert_eq!(n.as_array().unwrap().iter().filter(|n| n["pid"].is_string()).count(), 2, "{n}");
    l.start(2);
    let h =
        l[1].ok("GET", "/_cluster/health?wait_for_nodes=3&wait_for_status=green&timeout=60s", Value::Null);
    assert_eq!(h["timed_out"], false);
}
