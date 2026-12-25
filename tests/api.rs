//! End-to-end tests over HTTP against a real server on a random port.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use pudu::config::{Config, Role, User};
use pudu::server::{self, Server};
use serde_json::{json, Value};

struct T {
    addr: SocketAddr,
    dir: PathBuf,
    server: Option<Server>,
    rt: tokio::runtime::Runtime,
    auth: Option<String>,
}

fn dir() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!(
        "pudu-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn config(d: &std::path::Path) -> Config {
    Config { listen: "127.0.0.1:0".into(), data: d.join("data"), ..Default::default() }
}

impl T {
    fn new() -> T {
        let d = dir();
        T::with(config(&d), d)
    }

    fn with(cfg: Config, dir: PathBuf) -> T {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let server = rt.block_on(server::start(cfg)).unwrap();
        T { addr: server.addr, dir, server: Some(server), rt, auth: None }
    }

    fn stop(&mut self) {
        if let Some(s) = self.server.take() {
            self.rt.block_on(s.stop());
        }
    }

    fn raw(&self, m: &str, path: &str, body: &str, extra: &str) -> (u16, String, String) {
        let mut s = TcpStream::connect(self.addr).unwrap();
        let auth = self.auth.as_ref().map_or(String::new(), |a| format!("Authorization: {a}\r\n"));
        let host =
            if extra.starts_with("Host:") { String::new() } else { format!("Host: {}\r\n", self.addr) };
        write!(
            s,
            "{m} {path} HTTP/1.1\r\n{host}Connection: close\r\n{auth}{extra}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let (h, b) = out.split_once("\r\n\r\n").unwrap();
        (h[9..12].parse().unwrap(), h.to_string(), b.to_string())
    }

    fn req(&self, m: &str, path: &str, body: Value) -> (u16, Value) {
        let b = match &body {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        let (st, _, b) = self.raw(m, path, &b, "Content-Type: application/json\r\n");
        (st, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    fn ok(&self, m: &str, path: &str, body: Value) -> Value {
        let (st, v) = self.req(m, path, body);
        assert!(st < 300, "{m} {path}: {st} {v}");
        v
    }

    fn bulk(&self, index: &str, docs: &[Value]) {
        let b: String = docs.iter().map(|d| format!("{{\"index\":{{}}}}\n{d}\n")).collect();
        let r = self.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
        assert_eq!(r["errors"], false, "{r}");
    }

    /// Ids or `n` values of the hits of a query, sorted.
    fn find(&self, index: &str, q: Value) -> Vec<i64> {
        let r = self.ok("POST", &format!("/{index}/_search"), json!({"query": q, "size": 1000}));
        let mut v: Vec<i64> = r["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_source"]["n"].as_i64().unwrap())
            .collect();
        assert_eq!(r["hits"]["total"]["value"], v.len());
        let c = self.ok("POST", &format!("/{index}/_count"), json!({ "query": q }));
        assert_eq!(c["count"], v.len(), "count and search disagree on {q}");
        v.sort();
        v
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.stop();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn wait(what: &str, f: impl Fn() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn logs() -> Vec<Value> {
    vec![
        json!({"n": 1, "@timestamp": "2024-01-01T00:00:00Z", "message": "Connection timeout to 10.0.0.1:5432", "level": "error", "ms": 12.5, "ok": false, "host": {"name": "web-1"}, "tags": ["a", "b"]}),
        json!({"n": 2, "@timestamp": "2024-01-01T01:00:00Z", "message": "User logged in", "level": "info", "ms": 3, "ok": true, "host": {"name": "web-2"}}),
        json!({"n": 3, "@timestamp": "2024-01-02T00:00:00Z", "message": "timeout while waiting for connection", "level": "warn", "ms": 100.25, "host": {"name": "web-1"}, "tags": "b"}),
        json!({"n": 4, "@timestamp": "2024-02-01T00:00:00Z", "message": "Disk is almost full", "level": "error", "ms": 7, "ok": true, "host": {"name": "db-1"}}),
    ]
}

#[test]
fn queries() {
    let t = T::new();
    t.ok("PUT", "/logs", json!({"mappings": {"properties": {"ip": {"type": "ip"}}}}));
    t.bulk("logs", &logs());
    t.bulk(
        "logs",
        &[
            json!({"n": 5, "ip": "192.168.1.7", "big": 9007199254740993u64}),
            json!({"n": 6, "ip": "2001:db8::1", "nothing": null}),
        ],
    );
    let f = |q| t.find("logs", q);
    assert_eq!(f(json!({"match_all": {}})), [1, 2, 3, 4, 5, 6]);
    assert_eq!(f(json!({"match": {"message": "timeout disk"}})), [1, 3, 4]);
    assert_eq!(f(json!({"match": {"message": {"query": "TIMEOUT connection", "operator": "and"}}})), [1, 3]);
    assert_eq!(f(json!({"match_phrase": {"message": "connection timeout"}})), [1]);
    let not_phrase = r#"message:timeout AND NOT message:"connection timeout""#;
    assert_eq!(f(json!({"query_string": {"query": not_phrase}})), [3]);
    assert_eq!(f(json!({"match_phrase": {"message": {"query": "timeout connection", "slop": 4}}})), [1, 3]);
    assert_eq!(f(json!({"match_phrase_prefix": {"message": "almost fu"}})), [4]);
    assert_eq!(f(json!({"match": {"message": {"query": "timeuot", "fuzziness": "AUTO"}}})), [1, 3]);
    assert_eq!(f(json!({"match": {"message": "10.0.0.1"}})), [1]);
    assert_eq!(f(json!({"match": {"message": "10.0.0.2"}})), Vec::<i64>::new());
    assert_eq!(f(json!({"term": {"level.keyword": "error"}})), [1, 4]);
    assert_eq!(f(json!({"term": {"level.keyword": {"value": "ERROR", "case_insensitive": true}}})), [1, 4]);
    assert_eq!(f(json!({"terms": {"level.keyword": ["info", "warn"]}})), [2, 3]);
    assert_eq!(f(json!({"term": {"tags.keyword": "b"}})), [1, 3]);
    assert_eq!(f(json!({"term": {"ok": true}})), [2, 4]);
    assert_eq!(f(json!({"term": {"ms": 3}})), [2]);
    assert_eq!(f(json!({"term": {"ms": 12.5}})), [1]);
    assert_eq!(f(json!({"term": {"big": 9007199254740993u64}})), [5]);
    assert_eq!(f(json!({"term": {"big": 9007199254740992u64}})), Vec::<i64>::new());
    assert_eq!(f(json!({"range": {"ms": {"gt": 3, "lte": 12.5}}})), [1, 4]);
    assert_eq!(f(json!({"range": {"@timestamp": {"gte": "2024-01-01", "lte": "2024-01-01"}}})), [1, 2]);
    assert_eq!(
        f(json!({"range": {"@timestamp": {"gte": "2024-01-01T02:00:00+01:00", "lt": "2024-01-01||+1M"}}})),
        [2, 3]
    );
    assert_eq!(f(json!({"range": {"@timestamp": {"gte": "now-1h"}}})), Vec::<i64>::new());
    assert_eq!(f(json!({"range": {"level.keyword": {"gte": "f", "lt": "j"}}})), [2]);
    assert_eq!(f(json!({"prefix": {"host.name.keyword": "web"}})), [1, 2, 3]);
    assert_eq!(f(json!({"wildcard": {"host.name.keyword": {"value": "*-1"}}})), [1, 3, 4]);
    assert_eq!(f(json!({"wildcard": {"message": "Conn*ion"}})), [1, 3]);
    assert_eq!(f(json!({"regexp": {"host.name.keyword": "(web|db)-1"}})), [1, 3, 4]);
    assert_eq!(f(json!({"exists": {"field": "ok"}})), [1, 2, 4]);
    assert_eq!(f(json!({"exists": {"field": "message"}})), [1, 2, 3, 4]);
    assert_eq!(f(json!({"exists": {"field": "ms"}})), [1, 2, 3, 4]);
    assert_eq!(f(json!({"exists": {"field": "host"}})), [1, 2, 3, 4]);
    assert_eq!(f(json!({"exists": {"field": "nothing"}})), Vec::<i64>::new());
    assert_eq!(f(json!({"term": {"ip": "192.168.0.0/16"}})), [5]);
    assert_eq!(f(json!({"term": {"ip": "2001:DB8::1"}})), [6]);
    assert_eq!(f(json!({"range": {"ip": {"gte": "192.168.1.0", "lt": "192.168.1.10"}}})), [5]);
    assert_eq!(
        f(
            json!({"bool": {"must": [{"match": {"message": "timeout"}}], "must_not": {"term": {"level.keyword": "warn"}}}})
        ),
        [1]
    );
    assert_eq!(f(json!({"bool": {"must_not": [{"exists": {"field": "message"}}]}})), [5, 6]);
    assert_eq!(
        f(
            json!({"bool": {"should": [{"term": {"n": 1}}, {"term": {"n": 2}}], "filter": {"term": {"ok": true}}}})
        ),
        [2, 4]
    );
    let three =
        json!([{"term": {"level.keyword": "error"}}, {"term": {"ok": true}}, {"range": {"ms": {"lt": 10}}}]);
    assert_eq!(f(json!({"bool": {"should": three, "minimum_should_match": 2}})), [2, 4]);
    assert_eq!(f(json!({"bool": {"should": three, "minimum_should_match": 3}})), [4]);
    assert_eq!(f(json!({"multi_match": {"query": "error", "fields": ["message", "lev*"]}})), [1, 4]);
    let qs = |q: &str| f(json!({"query_string": {"query": q, "default_operator": "AND"}}));
    assert_eq!(qs("timeout"), [1, 3]);
    assert_eq!(qs("level:error AND NOT message:disk"), [1]);
    assert_eq!(qs("level:(warn OR info) -timeout"), [2]);
    assert_eq!(qs("ms:[3 TO 13] ok:true"), [2, 4]);
    assert_eq!(qs("ms:>50"), [3]);
    assert_eq!(qs("host.name:web*"), [1, 2, 3]);
    assert_eq!(qs("_exists_:tags"), [1, 3]);
    assert_eq!(qs("@timestamp:[2024-01-02 TO *]"), [3, 4]);
    assert_eq!(qs("\"almost full\" OR n:5"), [4, 5]);
    assert_eq!(qs("*"), [1, 2, 3, 4, 5, 6]);
    assert_eq!(t.find("logs", json!({"ids": {"values": ["nope"]}})), Vec::<i64>::new());
    for bad in [
        json!({"nope": {}}),
        json!({"term": {"n": "abc"}}),
        json!({"query_string": {"query": "a:("}}),
        json!({"range": {"@timestamp": {"gte": "yesterday"}}}),
        json!({"match": {"message": {"query": "x", "typo": 1}}}),
        json!({"regexp": {"level.keyword": "("}}),
    ] {
        let (st, r) = t.req("POST", "/logs/_search", json!({ "query": bad }));
        assert_eq!(st, 400, "{bad} {r}");
        assert!(r["error"]["reason"].is_string());
    }
}

#[test]
fn sorting_and_paging() {
    let t = T::new();
    t.bulk("a", &logs());
    t.bulk("b", &[json!({"n": 5, "level": "debug", "ms": 5}), json!({"n": 6})]);
    let order = |sort: Value, more: Value| {
        let mut b = json!({"sort": sort, "size": 100});
        b.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let r = t.ok("POST", "/a,b/_search", b);
        let h = r["hits"]["hits"].as_array().unwrap().clone();
        (h.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect::<Vec<_>>(), h)
    };
    assert_eq!(order(json!([{"ms": "asc"}, {"n": "asc"}]), json!({})).0, [2, 5, 4, 1, 3, 6]);
    assert_eq!(order(json!([{"ms": {"order": "desc"}}, "n"]), json!({})).0, [3, 1, 4, 5, 2, 6]);
    assert_eq!(order(json!([{"ms": {"order": "asc", "missing": "_first"}}]), json!({"size": 2})).0, [6, 2]);
    assert_eq!(order(json!([{"level.keyword": "asc"}, {"n": "desc"}]), json!({})).0, [5, 4, 1, 2, 3, 6]);
    // Walk through all pages, one at a time.
    for sort in [
        json!([{"level.keyword": "desc"}, {"n": "asc"}]),
        json!([{"@timestamp": "desc"}, {"_doc": "asc"}]),
        json!([{"ms": "asc"}, {"_shard_doc": "desc"}]),
    ] {
        let want = order(sort.clone(), json!({})).0;
        let (mut got, mut after) = (vec![], Value::Null);
        loop {
            let (n, h) = order(
                sort.clone(),
                if after.is_null() { json!({"size": 1}) } else { json!({"size": 1, "search_after": after}) },
            );
            let Some(h) = h.first() else { break };
            after = h["sort"].clone();
            got.extend(n);
            assert!(got.len() <= 6, "{sort} {got:?}");
        }
        assert_eq!(got, want, "{sort}");
    }
    // A value that no document has.
    assert_eq!(order(json!([{"level.keyword": "asc"}]), json!({"search_after": ["f"]})).0, [2, 3, 6]);
    assert_eq!(order(json!([{"level.keyword": "desc"}]), json!({"search_after": ["f"]})).0[..2], [1, 4]);
    let r = t.ok("GET", "/a/_search?q=message:timeout&size=1&from=1", Value::Null);
    assert_eq!((&r["hits"]["total"]["value"], r["hits"]["hits"].as_array().unwrap().len()), (&json!(2), 1));
    assert!(r["hits"]["max_score"].as_f64().unwrap() >= r["hits"]["hits"][0]["_score"].as_f64().unwrap());
    assert_eq!(t.req("POST", "/a/_search", json!({"sort": ["message"]})).0, 400);
    assert_eq!(t.req("POST", "/a/_search", json!({"from": 10000})).0, 400);
    // Scroll.
    let mut r = t.ok("POST", "/a,b/_search?scroll=1m", json!({"size": 4}));
    let mut n = 0;
    while !r["hits"]["hits"].as_array().unwrap().is_empty() {
        n += r["hits"]["hits"].as_array().unwrap().len();
        r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": r["_scroll_id"]}));
    }
    assert_eq!(n, 6);
    // A point in time does not see later writes.
    let pit = t.ok("POST", "/a/_pit?keep_alive=1m", Value::Null)["id"].clone();
    t.bulk("a", &[json!({"n": 7})]);
    let r = t.ok("POST", "/_search", json!({"pit": {"id": pit, "keep_alive": "1m"}, "size": 0}));
    assert_eq!(r["hits"]["total"]["value"], 4);
}

#[test]
fn source_fields_and_highlight() {
    let t = T::new();
    t.bulk("a", &logs());
    let r = t.ok("POST", "/a/_search", json!({
        "query": {"match": {"message": "timeout"}}, "sort": ["n"], "_source": {"includes": ["host.*", "n"], "excludes": ["x"]},
        "fields": ["level"], "highlight": {"fields": {"message": {}}}
    }));
    let h = &r["hits"]["hits"][0];
    assert_eq!(h["_source"], json!({"n": 1, "host": {"name": "web-1"}}));
    assert_eq!(h["fields"]["level"], json!(["error"]));
    assert_eq!(h["highlight"]["message"][0], "Connection <em>timeout</em> to 10.0.0.1:5432");
    let r = t.ok("POST", "/a/_search", json!({"_source": false, "size": 1}));
    assert!(r["hits"]["hits"][0].get("_source").is_none());
}

#[test]
fn aggregations() {
    let t = T::new();
    // Two indices, and two segments in the first.
    t.bulk("a", &logs()[..2]);
    t.bulk("a", &logs()[2..3]);
    t.bulk("b", &logs()[3..]);
    let agg = |a: Value| {
        t.ok("POST", "/a,b/_search", json!({"size": 0, "aggs": {"x": a}}))["aggregations"]["x"].clone()
    };
    let r = agg(json!({"terms": {"field": "level.keyword"}, "aggs": {"m": {"avg": {"field": "ms"}}}}));
    assert_eq!(r["buckets"][0], json!({"key": "error", "doc_count": 2, "m": {"value": 9.75}}));
    assert_eq!(r["buckets"].as_array().unwrap().len(), 3);
    let r = agg(
        json!({"terms": {"field": "level.keyword", "size": 1, "order": {"m": "desc"}}, "aggs": {"m": {"max": {"field": "ms"}}}}),
    );
    assert_eq!((&r["buckets"][0]["key"], &r["sum_other_doc_count"]), (&json!("warn"), &json!(3)));
    let r = agg(json!({"terms": {"field": "ok", "missing": "none"}}));
    assert_eq!(r["buckets"][0], json!({"key": 1, "key_as_string": "true", "doc_count": 2}));
    let r = agg(json!({"terms": {"field": "level.keyword", "include": "w.*|i.*", "order": {"_key": "asc"}}}));
    assert_eq!((&r["buckets"][0]["key"], &r["buckets"][1]["key"]), (&json!("info"), &json!("warn")));
    let r = agg(json!({"date_histogram": {"field": "@timestamp", "calendar_interval": "month"}}));
    let b = r["buckets"].as_array().unwrap();
    assert_eq!(
        (b.len(), &b[0]["doc_count"], &b[1]["key_as_string"]),
        (2, &json!(3), &json!("2024-02-01T00:00:00.000Z"))
    );
    let r = agg(
        json!({"date_histogram": {"field": "@timestamp", "fixed_interval": "1d"}, "aggs": {"s": {"sum": {"field": "n"}}, "c": {"cumulative_sum": {"buckets_path": "s"}}}}),
    );
    let b = r["buckets"].as_array().unwrap();
    assert_eq!((b.len(), &b[5]["doc_count"], &b[31]["c"]["value"]), (32, &json!(0), &json!(10.0)));
    let r = agg(
        json!({"date_histogram": {"field": "@timestamp", "calendar_interval": "day", "time_zone": "-01:00", "min_doc_count": 1}}),
    );
    assert_eq!(r["buckets"][0]["key_as_string"], "2023-12-31T00:00:00.000-01:00");
    assert_eq!(r["buckets"][0]["key"], 1703984400000i64);
    let r = agg(json!({"histogram": {"field": "ms", "interval": 50}}));
    assert_eq!(
        r["buckets"].as_array().unwrap().iter().map(|b| b["doc_count"].as_i64().unwrap()).collect::<Vec<_>>(),
        [3, 0, 1]
    );
    let r = agg(json!({"range": {"field": "ms", "ranges": [{"to": 10}, {"from": 10, "key": "slow"}]}}));
    assert_eq!(
        (&r["buckets"][0]["key"], &r["buckets"][0]["doc_count"], &r["buckets"][1]["key"]),
        (&json!("*-10.0"), &json!(2), &json!("slow"))
    );
    let r = agg(
        json!({"filters": {"filters": {"e": {"term": {"level.keyword": "error"}}, "t": {"match": {"message": "timeout"}}}}, "aggs": {"h": {"terms": {"field": "host.name.keyword"}}}}),
    );
    assert_eq!(
        (&r["buckets"]["e"]["doc_count"], &r["buckets"]["t"]["h"]["buckets"][0]["doc_count"]),
        (&json!(2), &json!(2))
    );
    let r = agg(json!({"filter": {"term": {"ok": true}}, "aggs": {"s": {"stats": {"field": "ms"}}}}));
    assert_eq!(
        r,
        json!({"doc_count": 2, "s": {"count": 2, "min": 3.0, "max": 7.0, "avg": 5.0, "sum": 10.0}})
    );
    assert_eq!(agg(json!({"missing": {"field": "ok"}}))["doc_count"], 1);
    assert_eq!(agg(json!({"cardinality": {"field": "host.name.keyword"}}))["value"], 3);
    assert_eq!(agg(json!({"value_count": {"field": "tags.keyword"}}))["value"], 3);
    assert_eq!(agg(json!({"min": {"field": "@timestamp"}}))["value_as_string"], "2024-01-01T00:00:00.000Z");
    assert!(
        (agg(json!({"percentiles": {"field": "ms", "percents": [100, 0]}}))["values"]["100.0"]
            .as_f64()
            .unwrap()
            - 100.25)
            .abs()
            < 0.01
    );
    assert_eq!(agg(json!({"avg": {"field": "nope"}}))["value"], Value::Null);
    let r = t.ok("POST", "/a,b/_search", json!({"size": 0, "aggs": {
        "d": {"terms": {"field": "level.keyword"}, "aggs": {"s": {"sum": {"field": "n"}}}}, "best": {"max_bucket": {"buckets_path": "d>s"}}}}));
    assert_eq!(r["aggregations"]["best"], json!({"value": 5.0, "keys": ["error"]}));
    for bad in [
        json!({"terms": {"field": "message"}}),
        json!({"nope": {}}),
        json!({"date_histogram": {"field": "@timestamp"}}),
        json!({"date_histogram": {"field": "@timestamp", "fixed_interval": "1ms"}}),
    ] {
        assert_eq!(t.req("POST", "/a/_search", json!({"size": 0, "aggs": {"x": bad}})).0, 400, "{bad}");
    }
    // An index without the field, or without documents, does not matter.
    t.ok("PUT", "/empty", Value::Null);
    let r = t.ok(
        "POST",
        "/empty/_search",
        json!({"aggs": {"x": {"terms": {"field": "a"}}, "y": {"sum": {"field": "b"}}}}),
    );
    assert_eq!(r["aggregations"]["x"]["buckets"], json!([]));
}

#[test]
fn documents() {
    let t = T::new();
    assert_eq!(t.req("PUT", "/a/_doc/1", json!({"v": 1, "o": {"x": 1}})).0, 201);
    assert_eq!(t.req("PUT", "/a/_doc/1", json!({"v": 2, "o": {"x": 1}})).0, 200);
    assert_eq!(t.req("PUT", "/a/_create/1", json!({"v": 3})).0, 409);
    // Reads by id see writes that no search has seen yet.
    assert_eq!(t.ok("GET", "/a/_doc/1", Value::Null)["_source"]["v"], 2);
    t.ok("POST", "/a/_update/1", json!({"doc": {"o": {"y": 2}}}));
    assert_eq!(t.ok("GET", "/a/_source/1", Value::Null), json!({"v": 2, "o": {"x": 1, "y": 2}}));
    assert_eq!(t.ok("POST", "/a/_update/1", json!({"doc": {"v": 2}}))["result"], "noop");
    assert_eq!(t.req("POST", "/a/_update/9", json!({"doc": {}})).0, 404);
    t.ok("POST", "/a/_update/9", json!({"doc": {"v": 9}, "doc_as_upsert": true}));
    let id = t.ok("POST", "/a/_doc", json!({"v": 5}))["_id"].as_str().unwrap().to_string();
    assert_eq!(t.ok("GET", &format!("/a/_doc/{id}"), Value::Null)["_source"]["v"], 5);
    t.ok("POST", "/a/_refresh", Value::Null);
    assert_eq!(t.ok("GET", "/a/_count", Value::Null)["count"], 3);
    assert_eq!(t.ok("DELETE", "/a/_doc/1?refresh=true", Value::Null)["result"], "deleted");
    assert_eq!(t.req("DELETE", "/a/_doc/1", Value::Null).0, 404);
    assert_eq!(t.req("GET", "/a/_doc/1", Value::Null).0, 404);
    assert_eq!(t.ok("GET", "/a/_count", Value::Null)["count"], 2);
    let r =
        t.ok("POST", "/_mget", json!({"docs": [{"_index": "a", "_id": "9"}, {"_index": "a", "_id": "no"}]}));
    assert_eq!((&r["docs"][0]["found"], &r["docs"][1]["found"]), (&json!(true), &json!(false)));
    assert_eq!(t.ok("POST", "/a/_delete_by_query", json!({"query": {"term": {"v": 9}}}))["deleted"], 1);
    assert_eq!(t.ok("GET", "/a/_count", Value::Null)["count"], 1);
    // One bad line does not hurt the others.
    let b = "{\"index\":{\"_index\":\"a\",\"_id\":\"g\"}}\n{\"v\":1}\n{\"index\":{\"_index\":\"a\"}}\n{broken\n{\"delete\":{\"_index\":\"a\",\"_id\":\"g\"}}\n{\"create\":{\"_index\":\"Bad\"}}\n{}\n";
    let r = t.ok("POST", "/_bulk", json!(b));
    let st: Vec<_> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i.as_object().unwrap().values().next().unwrap()["status"].as_i64().unwrap())
        .collect();
    assert_eq!((st, &r["errors"]), (vec![201, 400, 200, 400], &json!(true)));
    assert_eq!(t.req("GET", "/none/_search", Value::Null).0, 404);
    assert_eq!(t.req("GET", "/none*/_search", Value::Null).0, 200);
}

#[test]
fn restart_keeps_everything() {
    let mut t = T::new();
    t.ok("PUT", "/a", json!({"mappings": {"properties": {"k": {"type": "keyword"}}}, "aliases": {"al": {}}}));
    t.ok("PUT", "/a/_doc/1", json!({"k": "x", "new": 1}));
    t.stop();
    let t2 = T::with(config(&t.dir), t.dir.clone());
    assert_eq!(t2.ok("GET", "/al/_doc/1", Value::Null)["_source"]["k"], "x");
    let m = t2.ok("GET", "/a/_mapping", Value::Null);
    assert_eq!(
        (&m["a"]["mappings"]["properties"]["k"]["type"], &m["a"]["mappings"]["properties"]["new"]["type"]),
        (&json!("keyword"), &json!("long"))
    );
    drop(t2);
}

#[test]
fn templates_aliases_and_admin() {
    let t = T::new();
    t.ok(
        "PUT",
        "/_component_template/base",
        json!({"template": {"mappings": {"properties": {"c": {"type": "keyword"}}}}}),
    );
    t.ok("PUT", "/_index_template/logs", json!({"index_patterns": ["logs-*"], "composed_of": ["base"], "priority": 5, "template": {
        "mappings": {"properties": {"code": {"type": "keyword"}, "where": {"type": "geo_point"}}}, "aliases": {"all-logs": {}}}}));
    t.bulk("logs-1", &[json!({"n": 1, "code": 5, "c": "x"})]);
    t.bulk("logs-2", &[json!({"n": 2, "code": 6})]);
    assert_eq!(t.find("all-logs", json!({"term": {"code": "5"}})), [1]);
    assert_eq!(t.find("logs-*,-logs-1", json!({"match_all": {}})), [2]);
    assert_eq!(t.req("PUT", "/logs-1", Value::Null).0, 400);
    assert_eq!(t.req("PUT", "/logs-1/_mapping", json!({"properties": {"code": {"type": "long"}}})).0, 400);
    assert_eq!(t.req("DELETE", "/logs-*", Value::Null).0, 400);
    t.ok("DELETE", "/logs-1", Value::Null);
    assert_eq!(t.find("all-logs", json!({"match_all": {}})), [2]);
    assert!(t.ok("GET", "/_cat/indices?v", Value::Null).as_str().unwrap().contains("logs-2"));
    assert_eq!(t.ok("GET", "/_cat/indices?format=json", Value::Null)[0]["docs.count"], "1");
    t.ok("POST", "/logs-2/_forcemerge?max_num_segments=1", Value::Null);
    assert_eq!(t.ok("GET", "/_cluster/health", Value::Null)["status"], "green");
    let c = t.ok("GET", "/logs-2/_field_caps?fields=*", Value::Null);
    assert_eq!(c["fields"]["code"]["keyword"]["aggregatable"], true);
    let (_, h, _) = t.raw("GET", "/", "", "");
    assert!(h.to_lowercase().contains("x-elastic-product: elasticsearch"));
    let (st, _, b) = t.raw("HEAD", "/nope", "", "");
    assert_eq!((st, b.as_str()), (404, ""));
    let m = "{\"index\":\"logs-2\"}\n{\"size\":0}\n{}\n{\"query\":{\"nope\":{}}}\n";
    let r = t.ok("POST", "/_msearch", json!(m));
    assert_eq!((&r["responses"][0]["status"], &r["responses"][1]["status"]), (&json!(200), &json!(400)));
    for p in ["/_ui/", "/_ui/app.js"] {
        assert_eq!(t.raw("GET", p, "", "").0, 200);
    }
    for p in ["/%ff/_search", "/../../etc", "/_ui/../../x", "/a%2fb/_doc/1"] {
        assert!(t.raw("GET", p, "", "").0 >= 400, "{p}");
    }
}

#[test]
fn ingest_pipelines() {
    let t = T::new();
    t.ok(
        "PUT",
        "/_ingest/pipeline/p",
        json!({"processors": [{"grok": {"field": "message", "patterns": ["%{WORD:verb} %{NUMBER:n:int}"]}}]}),
    );
    t.ok("PUT", "/a", json!({"settings": {"index": {"default_pipeline": "p"}}}));
    assert_eq!(t.req("PUT", "/a/_doc/1?refresh=true", json!({"message": "GET 7"})).0, 201);
    assert_eq!(t.find("a", json!({"term": {"verb.keyword": "GET"}})), [7]);
    assert_eq!(t.req("PUT", "/a/_doc/2", json!({"message": "-"})).0, 400);
    assert_eq!(t.req("PUT", "/a/_doc/2?pipeline=_none", json!({"message": "-"})).0, 201);
    assert_eq!(t.req("PUT", "/_ingest/pipeline/bad", json!({"processors": [{"nope": {}}]})).0, 400);
    let r = t.ok("POST", "/_ingest/pipeline/p/_simulate", json!({"docs": [{"_source": {"message": "a 1"}}]}));
    assert_eq!(r["docs"][0]["doc"]["_source"]["n"], 1);
}

#[test]
fn authentication() {
    let d = dir();
    let mut cfg = config(&d);
    let user =
        |n: &str, role| User { name: n.into(), password_hash: pudu::auth::hash("password").unwrap(), role };
    cfg.auth.users = vec![user("root", Role::Admin), user("ship", Role::Write), user("eye", Role::Read)];
    let mut t = T::with(cfg, d);
    let login = |t: &mut T, b: &str| t.auth = Some(format!("Basic {b}"));
    assert_eq!(t.req("GET", "/", Value::Null).0, 401);
    login(&mut t, "cm9vdDp3cm9uZw=="); // root:wrong
    assert_eq!(t.req("GET", "/", Value::Null).0, 401);
    login(&mut t, "c2hpcDpwYXNzd29yZA=="); // ship:password
    assert_eq!(t.req("POST", "/a/_doc?refresh=true", json!({"n": 1})).0, 201);
    assert_eq!(t.req("GET", "/a/_search", Value::Null).0, 403);
    assert_eq!(t.req("DELETE", "/a", Value::Null).0, 403);
    login(&mut t, "ZXllOnBhc3N3b3Jk"); // eye:password
    assert_eq!(t.req("GET", "/a/_search", Value::Null).0, 200);
    assert_eq!(t.req("POST", "/a/_doc", json!({"n": 1})).0, 403);
    assert_eq!(t.req("POST", "/a/_delete_by_query", json!({"query": {"match_all": {}}})).0, 403);
    // Names that look like something a reader may do.
    for (m, p) in [
        ("PUT", "/a/_doc/_search"),
        ("DELETE", "/a/_doc/_search"),
        ("PUT", "/a/_alias/_search"),
        ("PUT", "/_index_template/_search"),
        ("POST", "/_pudu/saved/dashboard/_search"),
        ("POST", "/a/_update/_count"),
        ("POST", "/_reindex"),
    ] {
        assert_eq!(t.req(m, p, json!({"n": 1})).0, 403, "{m} {p}");
    }
    login(&mut t, "c2hpcDpwYXNzd29yZA=="); // ship:password
    assert_eq!(t.req("PUT", "/_index_template/_doc", json!({"index_patterns": "x"})).0, 403);
    login(&mut t, "cm9vdDpwYXNzd29yZA=="); // root:password
    assert_eq!(t.req("DELETE", "/a", Value::Null).0, 200);
    let (st, ..) = t.raw("POST", "/a/_doc", "{}", "Origin: http://evil.example\r\n");
    assert_eq!(st, 403);
}

#[test]
fn public_address_needs_users() {
    let d = dir();
    let cfg = Config { listen: "0.0.0.0:0".into(), ..config(&d) };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let e = rt.block_on(server::start(cfg)).err().unwrap();
    assert!(e.to_string().contains("without authentication"));
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn foreign_host_names() {
    let t = T::new();
    assert_eq!(t.raw("GET", "/", "", "Host: evil.example:9200\r\n").0, 403);
    for h in ["localhost:9200", "127.0.0.1", "[::1]:9200", "pudu:9200"] {
        assert_eq!(t.raw("GET", "/", "", &format!("Host: {h}\r\n")).0, 200, "{h}");
    }
}

#[test]
fn reindex_and_policies() {
    let t = T::new();
    let docs =
        (0..1500).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"n\":{n},\"level\":\"INFO\"}}\n"));
    t.ok("POST", "/old/_bulk", json!(docs.collect::<String>()));
    t.ok("PUT", "/_ingest/pipeline/low", json!({"processors": [{"lowercase": {"field": "level"}}]}));
    let body = json!({"source": {"index": "old", "query": {"range": {"n": {"lt": 1200}}}}, "dest": {"index": "new", "pipeline": "low"}});
    let r = t.ok("POST", "/_reindex?refresh=true", body.clone());
    assert_eq!((&r["created"], &r["updated"]), (&json!(1200), &json!(0)));
    assert_eq!(t.ok("GET", "/new/_doc/7", Value::Null)["_source"]["level"], "info");
    assert_eq!(t.ok("POST", "/_reindex", body)["updated"], 1200);
    let same = json!({"source": {"index": "old"}, "dest": {"index": "old"}});
    assert_eq!(t.req("POST", "/_reindex", same).0, 400);
    let script = json!({"source": {"index": "old"}, "dest": {"index": "x"}, "script": {}});
    assert_eq!(t.req("POST", "/_reindex", script).0, 400);
    assert_eq!(t.req("GET", "/_ilm/policy/p", Value::Null).0, 404);
    t.ok("PUT", "/_ilm/policy/p", json!({"policy": {"phases": {}}}));
    assert!(t.ok("GET", "/_ilm/policy/p", Value::Null)["p"].is_object());
    assert_eq!(t.req("GET", "/_data_stream/ds", Value::Null).0, 404);
    t.ok("PUT", "/_data_stream/ds", Value::Null);
    assert_eq!(t.ok("GET", "/_data_stream/ds", Value::Null)["data_streams"][0]["name"], "ds");
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

#[test]
fn file_pipeline_survives_rotation_and_restart() {
    let d = dir();
    let log = d.join("app.log");
    let line = |n: std::ops::Range<i32>| n.map(|i| format!("line {i}\n")).collect::<String>();
    let add = |s: String| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .unwrap()
            .write_all(s.as_bytes())
            .unwrap()
    };
    add(line(0..2500));
    let conf = d.join("main.conf");
    std::fs::write(
        &conf,
        format!(
            r#"
        input {{ file {{ path => "{0}/app.log" start_position => "beginning" stat_interval => 0.05 }} }}
        filter {{ grok {{ match => {{ "message" => "line %{{INT:n:int}}" }} }} if [n] == 13 {{ drop {{}} }} }}
        output {{ elasticsearch {{ index => "app" }} }}"#,
            d.display()
        ),
    )
    .unwrap();
    let mut cfg = config(&d);
    cfg.pipelines = vec![conf];
    let mut t = T::with(cfg.clone(), d.clone());
    let count = |t: &T| t.req("GET", "/app/_count", Value::Null).1["count"].as_i64().unwrap_or(0);
    wait("first lines", || count(&t) == 2499);
    std::fs::rename(&log, d.join("app.log.1")).unwrap();
    add(line(2500..2600));
    wait("after rotation", || count(&t) == 2599);
    std::thread::sleep(Duration::from_millis(300)); // positions are saved by the next look
    t.stop();
    add(line(2600..2700));
    let t2 = T::with(cfg, d);
    wait("after restart", || count(&t2) == 2699);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(count(&t2), 2699);
    let r = t2.ok("POST", "/app/_search", json!({"size": 0, "aggs": {"u": {"cardinality": {"field": "n"}}}}));
    assert!((r["aggregations"]["u"]["value"].as_i64().unwrap() - 2699).abs() < 80);
    std::mem::forget(t); // same directory as t2, which cleans up
}

#[test]
fn network_inputs() {
    let d = dir();
    let (tcp, sys, beats, http) = (free_port(), free_port(), free_port(), free_port());
    let conf = d.join("net.conf");
    std::fs::write(
        &conf,
        format!(
            r#"
        input {{
          tcp {{ host => "127.0.0.1" port => {tcp} codec => json type => "tcp" }}
          syslog {{ host => "127.0.0.1" port => {sys} type => "syslog" }}
          beats {{ host => "127.0.0.1" port => {beats} type => "beats" }}
          http {{ host => "127.0.0.1" port => {http} type => "http" }}
        }}
        output {{ elasticsearch {{ index => "%{{type}}" }} }}"#
        ),
    )
    .unwrap();
    let mut cfg = config(&d);
    cfg.pipelines = vec![conf];
    let t = T::with(cfg, d);
    TcpStream::connect(("127.0.0.1", tcp)).unwrap().write_all(b"{\"a\":1}\nnot json\n").unwrap();
    TcpStream::connect(("127.0.0.1", sys)).unwrap().write_all(b"<34>Oct 11 22:14:15 m su: hi\n").unwrap();
    std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .send_to(b"<34>Oct 11 22:14:15 m su: hi", ("127.0.0.1", sys))
        .unwrap();

    // What Filebeat sends: a window, then a compressed frame of JSON frames.
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
    for i in 1..=2u32 {
        let j = json!({"@timestamp": "2024-01-01T00:00:00.000Z", "@metadata": {"beat": "filebeat"}, "message": format!("m{i}")}).to_string();
        z.write_all(&[b"2J", &i.to_be_bytes()[..], &(j.len() as u32).to_be_bytes(), j.as_bytes()].concat())
            .unwrap();
    }
    let z = z.finish().unwrap();
    let mut s = TcpStream::connect(("127.0.0.1", beats)).unwrap();
    s.write_all(&[b"2W", &2u32.to_be_bytes()[..], b"2C", &(z.len() as u32).to_be_bytes(), &z].concat())
        .unwrap();
    let mut ack = [0u8; 6];
    s.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"2A\0\0\0\x02");
    let r = t.ok("GET", "/beats/_search?size=1", Value::Null);
    assert_eq!(
        (&r["hits"]["total"]["value"], &r["hits"]["hits"][0]["_source"]["@metadata"]),
        (&json!(2), &Value::Null)
    );

    let mut s = TcpStream::connect(("127.0.0.1", http)).unwrap();
    s.write_all(b"POST / HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 9\r\nConnection: close\r\n\r\n[{\"b\":2}]").unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    let count = |i: &str| t.req("GET", &format!("/{i}/_count"), Value::Null).1["count"].as_i64().unwrap_or(0);
    wait("tcp, syslog and http", || count("tcp") == 2 && count("syslog") == 2 && count("http") == 1);
}
