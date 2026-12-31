//! Searches that nobody waits for any more, or not as long as they take.

mod common;

use std::io::Write;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use common::nodes::Nodes;
use common::*;
use serde_json::{json, Value};

const DOCS: i64 = 2000;

/// Takes some milliseconds for each document.
fn slow(kind: &str) -> Value {
    let wait = "int x = 0; for (int i = 0; i < 12000; i++) { x += i % 7 } ";
    let script = |end: &str| json!({"source": format!("{wait}{end}")});
    match kind {
        "query" => json!({"query": {"script": {"script": script("return x >= 0")}}}),
        // The one that finds nothing never gives anything to what counts and sorts.
        "nothing" => json!({"query": {"bool": {"filter": [{"script": {"script": script("return x < 0")}}]}}}),
        "aggs" => {
            json!({"size": 0, "aggs": {"t": {"terms": {"script": script("return x + doc['n'].value")}}}})
        }
        "sampler" => json!({"size": 0, "aggs": {"s": {"sampler": {"shard_size": 100_000}, "aggs": {
            "t": {"terms": {"script": script("return x")}}
        }}}}),
        _ => json!({"sort": [{"_script": {"type": "number", "script": script("return x")}}]}),
    }
}

/// Begins a search and gives the connection that its answer will come on. It ends when that is dropped.
fn begin(t: &T, path: &str, b: &Value) -> TcpStream {
    let b = b.to_string();
    let mut s = TcpStream::connect(t.addr).unwrap();
    let h = "Content-Type: application/json\r\n";
    write!(s, "POST {path} HTTP/1.1\r\nHost: {}\r\n{h}Content-Length: {}\r\n\r\n{b}", t.addr, b.len())
        .unwrap();
    s
}

/// Whoever wants little gets it while long searches go on, also from the same index and while it is written to.
#[test]
fn others_do_not_wait() {
    let t = T::new();
    fill(&t, 1);
    t.bulk("other", &[json!({"n": 1})]);
    let one = json!({"query": {"term": {"n": 1}}});
    let everything = json!({"size": 0, "query": {"match_none": {}}, "aggs": {"g": {"global": {}, "aggs": slow("aggs")["aggs"]}}});
    // More of them than there are threads for searches, and one that looks at all documents beside its query.
    for (long, many) in [(slow("aggs"), 6), (everything, 1)] {
        let l: Vec<TcpStream> = (0..many).map(|_| begin(&t, "/slow/_search", &long)).collect();
        wait("the searches to begin", || busy(&t) == many);
        t.ok("PUT", "/slow/_doc/new", json!({"n": -1}));
        for index in ["slow", "other"] {
            let r = t.ok("POST", &format!("/{index}/_search"), one.clone());
            assert_eq!(r["hits"]["total"]["value"], 1, "{r}");
        }
        assert_eq!(busy(&t), many, "it had to wait for others");
        drop(l);
        wait("the searches to stop", || busy(&t) == 0);
    }
}

const KINDS: [&str; 5] = ["query", "nothing", "aggs", "sampler", "sort"];

fn fill(t: &T, shards: i64) {
    let s = json!({"settings": {"number_of_shards": shards, "number_of_replicas": 0}});
    t.ok("PUT", "/slow", s);
    for part in 0..2 {
        let l: Vec<Value> = (0..DOCS / 2).map(|n| json!({"n": n + part * DOCS / 2})).collect();
        t.bulk("slow", &l);
    }
}

/// How many searches a node works on.
fn busy(t: &T) -> i64 {
    let v = t.ok("GET", "/_nodes/stats", Value::Null);
    let l = v["nodes"].as_object().unwrap();
    l.values().filter_map(|n| n["indices"]["search"]["query_current"].as_i64()).sum()
}

/// Sends a search and goes away without waiting for the answer.
fn hang_up(t: &T, path: &str, b: &Value, all_busy: impl Fn() -> bool) {
    let b = b.to_string();
    let mut s = TcpStream::connect(t.addr).unwrap();
    let h = "Content-Type: application/json\r\n";
    write!(s, "POST {path} HTTP/1.1\r\nHost: {}\r\n{h}Content-Length: {}\r\n\r\n{b}", t.addr, b.len())
        .unwrap();
    wait("the search to begin", all_busy);
}

fn soon(what: &str, f: impl Fn() -> bool) {
    let start = Instant::now();
    wait(what, f);
    assert!(start.elapsed() < Duration::from_secs(4), "{what} took {:?}", start.elapsed());
}

#[test]
fn whoever_hangs_up() {
    let t = T::new();
    fill(&t, 1);
    for kind in KINDS {
        hang_up(&t, "/slow/_search", &slow(kind), || busy(&t) == 1);
        soon(kind, || busy(&t) == 0);
    }
    let script = slow("query")["query"].clone();
    hang_up(&t, "/slow/_count", &json!({ "query": script }), || busy(&t) == 1);
    soon("_count", || busy(&t) == 0);
    assert_eq!(t.ok("GET", "/slow/_count", Value::Null)["count"], DOCS);
}

#[test]
fn other_nodes_hear_of_it() {
    let n = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(1));
    fill(&n[0], 6);
    let all = || (0..3).map(|i| busy(&n[i])).collect::<Vec<_>>();
    for kind in ["query", "aggs"] {
        hang_up(&n[0], "/slow/_search", &slow(kind), || all().iter().filter(|b| **b > 0).count() > 1);
        soon(kind, || all() == [0, 0, 0]);
    }
}

#[test]
fn little_time() {
    let n = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(1));
    let one = T::new();
    fill(&one, 1);
    fill(&n[0], 6);
    for (t, kind) in KINDS.iter().map(|k| (&one, *k)).chain([(&n[1], "query"), (&n[1], "aggs")]) {
        let mut b = slow(kind);
        b["timeout"] = json!("100ms");
        let start = Instant::now();
        let r = t.ok("POST", "/slow/_search", b);
        assert!(start.elapsed() < Duration::from_secs(4), "{kind} took {:?}", start.elapsed());
        assert_eq!(r["timed_out"], true, "{kind}: {r}");
        // A sampler begins its work when all are counted.
        let seen = match kind {
            "sampler" => &r["aggregations"]["s"]["t"]["buckets"][0]["doc_count"],
            _ => &r["hits"]["total"]["value"],
        };
        assert!(seen.as_i64().unwrap_or(0) < DOCS, "{kind}: {r}");
    }
    let r = one.ok("POST", "/slow/_search?timeout=1m", json!({"query": {"match_all": {}}}));
    assert_eq!((&r["timed_out"], &r["hits"]["total"]["value"]), (&json!(false), &json!(DOCS)));
    for bad in [json!("soon"), json!(5), json!("5")] {
        assert_eq!(one.req("POST", "/slow/_search", json!({ "timeout": bad })).0, 400);
    }
    assert_eq!(one.ok("POST", "/slow/_search", json!({"timeout": "-1"}))["timed_out"], false);
}

/// A server that stops does not wait for all of a search, and has everything after the next start.
#[test]
fn stopping() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    fill(&t, 1);
    ask_slowly(&t);
    wait("the search to begin", || busy(&t) == 1);
    let start = Instant::now();
    t.stop();
    assert!(start.elapsed() < Duration::from_secs(8), "{:?}", start.elapsed());
    // It lets go of the data as soon as it has seen that it should stop.
    std::thread::sleep(Duration::from_millis(500));
    let t = T::with(config(&d), d);
    assert_eq!(t.ok("GET", "/slow/_count", Value::Null)["count"], DOCS);
}

/// Waits for the answer, in a thread of its own.
fn ask_slowly(t: &T) {
    let mut s = TcpStream::connect(t.addr).unwrap();
    let b = slow("query").to_string();
    let h = "Content-Type: application/json\r\n";
    write!(s, "POST /slow/_search HTTP/1.1\r\nHost: {}\r\n{h}Content-Length: {}\r\n\r\n{b}", t.addr, b.len())
        .unwrap();
    std::thread::spawn(move || std::io::copy(&mut s, &mut std::io::sink()));
}
