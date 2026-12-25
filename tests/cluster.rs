//! Several nodes in one process, each with its own data directory and port.

mod common;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use common::*;
use pudu::config::{Cluster, Config};
use serde_json::{json, Value};

const NAMES: [&str; 4] = ["a", "b", "c", "d"];

struct Nodes {
    dir: PathBuf,
    urls: BTreeMap<String, String>,
    change: fn(&mut Config),
    /// How many nodes are in the configuration of those that are started.
    size: usize,
    n: Vec<Option<T>>,
}

impl Nodes {
    fn new(n: usize) -> Nodes {
        Nodes::with(n, |_| {})
    }

    fn with(n: usize, change: fn(&mut Config)) -> Nodes {
        let mut l = Nodes::down(n, change);
        (0..n).for_each(|i| l.start(i));
        l.whole();
        l
    }

    /// Nothing runs yet.
    fn down(n: usize, change: fn(&mut Config)) -> Nodes {
        let url = |n: &&str| (n.to_string(), format!("http://127.0.0.1:{}", free_port()));
        let urls = NAMES[..n].iter().map(url).collect();
        Nodes { dir: dir(), urls, change, size: n, n: (0..n).map(|_| None).collect() }
    }

    fn data(&self, i: usize) -> PathBuf {
        self.dir.join(NAMES[i])
    }

    fn start(&mut self, i: usize) {
        let mut cfg = Config {
            listen: self.urls[NAMES[i]].trim_start_matches("http://").into(),
            data: self.data(i),
            cluster: Some(Cluster {
                name: NAMES[i].into(),
                secret: "a secret for the tests".into(),
                nodes: self.urls.clone().into_iter().take(self.size).collect(),
                ca: None,
                insecure: false,
                timeout_ms: 400,
                log_mb: 1,
            }),
            ..Default::default()
        };
        (self.change)(&mut cfg);
        self.n[i] = Some(T::with(cfg, self.dir.join(format!("{}-unused", NAMES[i]))));
    }

    fn stop(&mut self, i: usize) {
        self.n[i] = None;
    }

    fn up(&self) -> impl Iterator<Item = &T> {
        self.n.iter().flatten()
    }

    fn state(&self, i: usize) -> Value {
        self[i].ok("GET", "/_pudu/cluster", Value::Null)
    }

    /// Waits until all nodes that should be there are.
    fn whole(&self) {
        wait("the whole cluster", || {
            self.up().all(|t| {
                t.ok("GET", "/_pudu/cluster", Value::Null)["status"] == "green"
                    && t.ok("GET", "/", Value::Null)["cluster_uuid"] != "_na_"
            })
        });
    }

    fn leader(&self) -> usize {
        let mut l = None;
        wait("a leader", || {
            self.up().all(|t| t.ok("GET", "/_pudu/cluster", Value::Null)["leader"].is_string())
        });
        for i in 0..self.n.len() {
            if self.n[i].is_some() {
                l = self.state(i)["leader"].as_str().and_then(|n| NAMES.iter().position(|x| *x == n));
            }
        }
        l.unwrap()
    }

    /// Waits until all nodes have done as much, then compares everything they hold.
    fn same(&self) -> Value {
        wait("all nodes to catch up", || {
            let l: Vec<Value> = self.up().map(|t| here(t)["applied"].clone()).collect();
            // The nodes agree on the name of the cluster by themselves, soon after they first meet.
            let named = |t: &T| t.ok("GET", "/", Value::Null)["cluster_uuid"] != "_na_";
            l.windows(2).all(|w| w[0] == w[1])
                && self.up().all(|t| here(t)["applied"] == here(t)["commit"] && named(t))
        });
        let all: Vec<Value> = self.up().map(content).collect();
        for w in all.windows(2) {
            equal(&w[0], &w[1], "");
        }
        all[0].clone()
    }
}

impl std::ops::Index<usize> for Nodes {
    type Output = T;
    fn index(&self, i: usize) -> &T {
        self.n[i].as_ref().unwrap()
    }
}

impl Drop for Nodes {
    fn drop(&mut self) {
        self.n.clear();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Says where two values differ.
fn equal(a: &Value, b: &Value, at: &str) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            let keys = |m: &serde_json::Map<String, Value>| m.keys().cloned().collect::<Vec<_>>();
            assert_eq!(keys(x), keys(y), "{at}");
            x.iter().for_each(|(k, v)| equal(v, &y[k], &format!("{at}/{k}")));
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{at}");
            x.iter().zip(y).enumerate().for_each(|(i, (v, w))| equal(v, w, &format!("{at}/{i}")));
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

/// What a node itself knows.
fn here(t: &T) -> Value {
    t.ok("GET", "/_pudu/cluster?pudu_here", Value::Null)
}

/// Everything in a node: documents with their numbers, mappings, settings, aliases, templates.
fn content(t: &T) -> Value {
    let get = |p: &str| t.ok("GET", p, Value::Null);
    let mut out = json!({"about": get("/_all?expand_wildcards=all"), "templates": get("/_index_template"),
                         "streams": get("/_data_stream?expand_wildcards=all"), "uuid": get("/")["cluster_uuid"]});
    for i in out["about"].as_object().unwrap().keys().cloned().collect::<Vec<_>>() {
        t.ok("POST", &format!("/{i}/_refresh?pudu_here"), Value::Null);
        let b = json!({"size": 10000, "seq_no_primary_term": true, "version": true, "sort": ["_seq_no"]});
        out["docs"][&i] = t.ok("POST", &format!("/{i}/_search"), b)["hits"]["hits"].clone();
    }
    out
}

fn docs(from: i64, n: i64) -> Vec<Value> {
    (from..from + n).map(|n| json!({"n": n, "text": format!("document {n}"), "g": n % 3})).collect()
}

#[test]
fn every_node_has_everything() {
    let l = Nodes::new(3);
    l[0].bulk("logs", &docs(0, 50));
    l[1].bulk("logs", &docs(50, 50));
    l[2].ok("PUT", "/logs/_doc/x?refresh=true", json!({"n": 1000}));
    for t in l.up() {
        wait("the documents", || t.ok("GET", "/logs/_count", Value::Null)["count"] == 101);
    }
    let all = l.same();
    assert_eq!(all["docs"]["logs"].as_array().unwrap().len(), 101);
}

#[test]
fn goes_on_without_one() {
    let mut l = Nodes::new(3);
    l[0].bulk("logs", &docs(0, 20));
    let gone = l.leader();
    l.stop(gone);
    // Whoever is asked waits for the new leader.
    let other = (gone + 1) % 3;
    l[other].bulk("logs", &docs(20, 20));
    l[(gone + 2) % 3].bulk("more", &docs(0, 5));
    wait("somebody to miss it", || l[other].ok("GET", "/_cluster/health", Value::Null)["status"] == "yellow");
    let nodes = l[other].ok("GET", "/_nodes", Value::Null);
    assert_eq!(nodes["_nodes"], json!({"total": 3, "successful": 2, "failed": 1}));

    l.start(gone);
    l.whole();
    l[gone].bulk("logs", &docs(40, 20));
    let all = l.same();
    assert_eq!(all["docs"]["logs"].as_array().unwrap().len(), 60);
    assert_eq!(all["docs"]["more"].as_array().unwrap().len(), 5);
}

#[test]
fn too_few_to_write() {
    let mut l = Nodes::new(3);
    l[0].bulk("logs", &docs(0, 20));
    l.same();
    l.stop(1);
    l.stop(2);
    wait("the end of the leader", || here(&l[0])["leader"].is_null());
    assert_eq!(l[0].ok("GET", "/_cluster/health", Value::Null)["status"], "red");
    // Reading still works, however many writes are waiting.
    let alone = l.n[0].take().unwrap();
    std::thread::scope(|s| {
        let write = || alone.req("POST", "/logs/_doc", json!({"n": 1})).0;
        let all: Vec<_> = (0..20).map(|_| s.spawn(write)).collect();
        std::thread::sleep(Duration::from_secs(1));
        assert!(all.iter().all(|w| !w.is_finished()));
        assert_eq!(alone.ok("GET", "/logs/_count", Value::Null)["count"], 20);
        l.start(1);
        all.into_iter().for_each(|w| assert_eq!(w.join().unwrap(), 201));
    });
    l.n[0] = Some(alone);
    assert_eq!(l.same()["docs"]["logs"].as_array().unwrap().len(), 40);
}

#[test]
fn changes_from_any_node() {
    let mut l = Nodes::new(3);
    let null = || Value::Null;
    l[0].ok(
        "PUT",
        "/_ingest/pipeline/mark",
        json!({"processors": [{"set": {"field": "marked", "value": true}}]}),
    );
    l[1].ok(
        "PUT",
        "/_index_template/app",
        json!({"index_patterns": ["app"], "data_stream": {}, "template": {
            "settings": {"default_pipeline": "mark"}, "mappings": {"properties": {"host": {"type": "keyword"}}}}}),
    );
    // Follows the pipeline and the template from two other nodes.
    wait("the template", || l[2].req("GET", "/_index_template/app?pudu_here", null()).0 == 200);
    l[2].bulk("plain", &docs(0, 30));
    let app: String = (0..40)
        .map(|n| {
            format!(
                "{{\"create\":{{}}}}\n{}\n",
                json!({"@timestamp": 1700000000000i64 + n, "n": n, "host": "x"})
            )
        })
        .collect();
    let r = l[2].ok("POST", "/app/_bulk?refresh=true", json!(app));
    assert_eq!(r["errors"], false, "{r}");
    assert_eq!(l[2].find("app", json!({"term": {"marked": true}})).len(), 40);

    let r = l[0].ok("POST", "/app/_rollover", json!({"conditions": {"max_docs": 1000}}));
    assert_eq!(r["rolled_over"], false);
    let r = l[1].ok("POST", "/app/_rollover", json!({"conditions": {"max_docs": 10}}));
    assert_eq!((&r["rolled_over"], &r["conditions"]["[max_docs: 10]"]), (&json!(true), &json!(true)), "{r}");
    assert!(r["new_index"].as_str().unwrap().ends_with("-000002"), "{r}");

    l[1].ok("POST", "/_aliases", json!({"actions": [{"add": {"index": "plain", "alias": "p"}}]}));
    l[2].ok("PUT", "/plain/_mapping", json!({"properties": {"later": {"type": "keyword"}}}));
    let r = l[0].ok(
        "POST",
        "/plain/_delete_by_query?refresh=true",
        json!({"query": {"range": {"n": {"gte": 25}}}}),
    );
    assert_eq!(r["deleted"], 5);
    let script = json!({"source": "ctx._source.n += 1000; ctx._source.r = Math.random()"});
    let r = l[1].ok(
        "POST",
        "/plain/_update_by_query?refresh=true",
        json!({"script": script, "query": {"term": {"g": 0}}}),
    );
    assert_eq!(r["updated"], 9);
    let r = l[2].ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "plain"}, "dest": {"index": "copy"}}),
    );
    assert_eq!(r["created"], 25);
    l[0].ok("POST", "/plain/_update/new", json!({"doc": {"n": 7}, "doc_as_upsert": true}));
    let (st, r) = l[1].req("PUT", "/plain/_create/new", json!({"n": 8}));
    assert_eq!((st, &r["error"]["type"]), (409, &json!("version_conflict_engine_exception")), "{r}");
    let (st, r) = l[1].req("DELETE", "/nothing", null());
    assert_eq!((st, &r["error"]["type"]), (404, &json!("index_not_found_exception")), "{r}");
    l[2].bulk("gone", &docs(0, 3));
    l[0].ok("DELETE", "/gone", null());
    l[1].ok("POST", "/_forcemerge", null());

    let before = l.same();
    assert_eq!(before["docs"]["copy"].as_array().unwrap().len(), 25);
    assert!(before["docs"].get("gone").is_none());
    // Everything again from disk.
    (0..3).for_each(|i| l.stop(i));
    (0..3).for_each(|i| l.start(i));
    l.whole();
    equal(&l.same(), &before, "after a restart: ");
}

#[test]
fn what_one_node_keeps() {
    let l = Nodes::new(2);
    l[0].bulk("logs", &docs(0, 30));
    l.same();
    let (a, b) = (&l[0], &l[1]);
    let r = a.ok("POST", "/logs/_search?scroll=1m", json!({"size": 20}));
    let r = b.ok("POST", "/_search/scroll", json!({"scroll_id": r["_scroll_id"], "scroll": "1m"}));
    assert_eq!(r["hits"]["hits"].as_array().unwrap().len(), 10);
    assert_eq!(b.ok("DELETE", "/_search/scroll", json!({"scroll_id": r["_scroll_id"]}))["num_freed"], 1);

    let pit = b.ok("POST", "/logs/_pit?keep_alive=1m", Value::Null)["id"].clone();
    a.bulk("logs", &docs(30, 5));
    let r = a.ok("POST", "/_search", json!({"pit": {"id": pit}, "size": 0}));
    assert_eq!(r["hits"]["total"]["value"], 30);
    assert_eq!(a.ok("DELETE", "/_pit", json!({"id": pit}))["num_freed"], 1);
    assert_eq!(b.req("POST", "/_search", json!({"pit": {"id": pit}})).0, 404);

    let r = a.ok("POST", "/logs/_async_search?keep_on_completion=true", json!({"size": 1}));
    let id = r["id"].as_str().unwrap();
    assert_eq!(b.ok("GET", &format!("/_async_search/{id}"), Value::Null)["response"], r["response"]);

    let r = b.ok(
        "POST",
        "/logs/_delete_by_query?wait_for_completion=false",
        json!({"query": {"term": {"g": 1}}}),
    );
    let r = a.ok("GET", &format!("/_tasks/{}", r["task"].as_str().unwrap()), Value::Null);
    assert_eq!(r["response"]["deleted"], 12);
    l.same();
}

/// Text that does not get smaller, so that the log grows quickly.
fn noise(seed: u64, len: usize) -> String {
    let mut x = seed * 2 + 1;
    let mut next = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        char::from(b'a' + (x % 26) as u8)
    };
    (0..len).map(|_| next()).collect()
}

fn noisy(from: u64, n: u64) -> Vec<Value> {
    (from..from + n).map(|n| json!({"n": n, "noise": noise(n + 1, 20_000)})).collect()
}

#[test]
fn a_new_disk() {
    let mut l = Nodes::with(3, |c| c.storage.dynamic_strings = "keyword".into());
    l[0].ok(
        "PUT",
        "/_index_template/t",
        json!({"index_patterns": ["logs*"], "template": {"aliases": {"all": {}}}}),
    );
    (0..10).for_each(|i| l[0].bulk(&format!("logs-{}", i % 3), &noisy(i * 20, 20)));
    l.same();
    // What it misses is soon more than what the others keep of the log.
    l.stop(2);
    std::fs::remove_dir_all(l.data(2)).unwrap();
    (10..20).for_each(|i| l[0].bulk(&format!("logs-{}", i % 4), &noisy(i * 20, 20)));
    let kept = || {
        let log = std::fs::read_dir(l.data(0).join("cluster")).unwrap().map(|e| e.unwrap());
        log.filter(|e| e.file_name().to_string_lossy().starts_with("log-"))
            // One of them may be deleted just now.
            .filter_map(|e| Some(e.metadata().ok()?.len()))
            .sum::<u64>()
    };
    wait("the log to get shorter", || kept() < 2 << 20);
    l.start(2);
    // Writes go on while it copies.
    (20..30).for_each(|i| l[1].bulk("logs-1", &noisy(i * 20, 20)));
    l.whole();
    l[2].bulk("logs-0", &noisy(1000, 20));
    let all = l.same();
    let n: usize = all["docs"].as_object().unwrap().values().map(|l| l.as_array().unwrap().len()).sum();
    assert_eq!(n, 620);
    assert_eq!(l[2].ok("GET", "/all/_count", Value::Null)["count"], 620);
    // Nothing is left of the copy.
    for i in 0..3 {
        wait("the copies to be deleted", || {
            let mut l = std::fs::read_dir(l.data(i).join("cluster")).unwrap().map(|e| e.unwrap().file_name());
            !l.any(|n| n.to_string_lossy().starts_with("snap-") || n == "incoming")
        });
    }
    l.stop(2);
    l.start(2);
    l.whole();
    equal(&l.same(), &all, "after a restart: ");
}

#[test]
fn begins_with_what_is_there() {
    let mut l = Nodes::down(3, |_| {});
    {
        let t = T::with(
            Config { data: l.data(1), listen: "127.0.0.1:0".into(), ..Default::default() },
            l.dir.join("x"),
        );
        t.bulk("old", &docs(0, 100));
        t.ok(
            "PUT",
            "/_index_template/t",
            json!({"index_patterns": ["new"], "template": {"aliases": {"both": {}}}}),
        );
        t.req("DELETE", "/old/_doc/none", Value::Null);
    }
    (0..3).for_each(|i| l.start(i));
    l.whole();
    l[0].bulk("new", &docs(100, 10));
    let all = l.same();
    assert_eq!(all["docs"]["old"].as_array().unwrap().len(), 100);
    assert_eq!(l[2].ok("GET", "/both/_count", Value::Null)["count"], 10);
    // Not without the others by accident.
    l.stop(1);
    let cfg = Config { data: l.data(1), listen: "127.0.0.1:0".into(), ..Default::default() };
    let e = pudu::storage::Engine::open(cfg).err().unwrap().to_string();
    assert!(e.contains("belongs to a node of a cluster"), "{e}");
}

#[test]
fn data_of_its_own_is_not_overwritten() {
    let mut l = Nodes::down(3, |_| {});
    l.start(0);
    l.start(1);
    {
        let t = T::with(
            Config { data: l.data(2), listen: "127.0.0.1:0".into(), ..Default::default() },
            l.dir.join("x"),
        );
        t.bulk("precious", &docs(0, 10));
    }
    // Two of three may only begin without the third if it is empty, which nobody knows.
    std::thread::sleep(Duration::from_secs(2));
    assert!(here(&l[0])["leader"].is_null());
    // Now it is the one to begin with.
    l.start(2);
    l.whole();
    assert_eq!(l.same()["docs"]["precious"].as_array().unwrap().len(), 10);
    // A fourth one with other data does not get in.
    l.stop(2);
    std::fs::remove_dir_all(l.data(2)).unwrap();
    {
        let t = T::with(
            Config { data: l.data(2), listen: "127.0.0.1:0".into(), ..Default::default() },
            l.dir.join("x"),
        );
        t.bulk("other", &docs(0, 10));
    }
    l.start(2);
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(l[0].ok("GET", "/_cluster/health", Value::Null)["status"], "yellow");
    assert_eq!(l[2].ok("GET", "/other/_count", Value::Null)["count"], 10);
    assert_eq!(l[2].req("GET", "/precious/_count", Value::Null).0, 404);
}

#[test]
fn only_nodes_talk_to_nodes() {
    let l = Nodes::new(2);
    let (st, _, b) = l[0].raw("POST", "/_pudu/cluster/node/submit", "x", "");
    assert_eq!((st, b.as_str()), (403, "it has another cluster.secret"));
    let h = "x-pudu-secret: a secret for the tests\r\nx-pudu-node: z\r\n";
    assert_eq!(l[0].raw("POST", "/_pudu/cluster/node/raft", "x", h).0, 409);
    let h = "x-pudu-secret: a secret for the tests\r\nx-pudu-node: b\r\nx-pudu-rules: 0\r\n";
    assert_eq!(l[0].raw("POST", "/_pudu/cluster/node/raft", "x", h).0, 409);
    let h = "x-pudu-secret: a secret for the tests\r\nx-pudu-node: b\r\nx-pudu-rules: 1;text_keyword\r\n";
    assert_eq!(l[0].raw("POST", "/_pudu/cluster/node/raft", "x", h).0, 400);
    assert_eq!(l[0].raw("POST", "/_pudu/cluster/node/copy", "[\"snap-../..\", \"\", 0]", h).0, 404);
    assert_eq!(l[0].raw("POST", "/_pudu/cluster/node/copy", "[\"snap-1\", \"../vote.json\", 0]", h).0, 404);
    // What only comes from the log cannot be asked for.
    assert!(l[0].req("PUT", "/_pudu/cluster/uuid/x", Value::Null).0 >= 400);
}

#[test]
fn one_node_does_the_chores() {
    let mut l = Nodes::with(3, |c| {
        c.retention = vec![pudu::config::Retention {
            pattern: "tmp-*".into(),
            max_age: Some("3s".into()),
            max_size_mb: None,
        }]
    });
    l[0].bulk("tmp-1", &[json!({"@timestamp": "2020-01-01T00:00:00Z", "n": 1})]);
    let rule = json!({"name": "many", "index": "logs", "every": "1s", "window": "10m", "above": 3, "actions": [{"type": "log"}]});
    l[1].ok("PUT", "/_pudu/alert/many", rule);
    let now = chrono::Utc::now().to_rfc3339();
    l[2].bulk("logs", &(0..5).map(|n| json!({"n": n, "@timestamp": now})).collect::<Vec<_>>());
    let status = |l: &Nodes, i: usize| l[i].ok("GET", "/_pudu/alert/many", Value::Null)["status"].clone();
    wait("the alert", || (0..3).all(|i| status(&l, i) == "firing"));
    let count = |l: &Nodes, i: usize| {
        l[i].ok("GET", "/pudu-alerts/_count?ignore_unavailable=true", Value::Null)["count"].clone()
    };
    wait("the history", || count(&l, 0) == 1);
    // Whoever leads next does not send it again.
    let gone = l.leader();
    l.stop(gone);
    let other = (gone + 1) % 3;
    wait("the next leader", || status(&l, other) == "firing");
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(count(&l, other), 1);
    l[other].ok("POST", "/_pudu/lifecycle", Value::Null);
    wait("the retention", || l.up().all(|t| t.req("GET", "/tmp-1", Value::Null).0 == 404));
    l.start(gone);
    l.whole();
    l.same();
}

#[test]
fn a_disk_that_fails() {
    use std::os::unix::fs::PermissionsExt;
    let mut l = Nodes::new(3);
    l[0].bulk("logs", &docs(0, 10));
    l.same();
    let bad = l.leader();
    let allow = |l: &Nodes, mode| {
        std::fs::set_permissions(l.data(bad).join("indices"), std::fs::Permissions::from_mode(mode)).unwrap()
    };
    allow(&l, 0o500);
    let other = (bad + 1) % 3;
    // The others can do it, so it counts, though the leader fails before it can say so.
    let b: String = docs(0, 10).iter().map(|d| format!("{{\"index\":{{}}}}\n{d}\n")).collect();
    let (st, r) = l[other].req("POST", "/new/_bulk", json!(b));
    assert_eq!((st, &r["error"]["type"]), (503, &json!("timeout_exception")), "{r}");
    let why = l[bad].broken();
    assert!(why.contains("Permission denied"), "{why}");
    l.stop(bad);
    l[other].bulk("logs", &docs(10, 10));
    // Still not better.
    l.start(bad);
    l[bad].broken();
    l.stop(bad);
    allow(&l, 0o755);
    l.start(bad);
    l.whole();
    let all = l.same();
    assert_eq!(all["docs"]["new"].as_array().unwrap().len(), 10);
    assert_eq!(all["docs"]["logs"].as_array().unwrap().len(), 20);
}

#[test]
fn grows_and_shrinks() {
    let mut l = Nodes::down(3, |_| {});
    let green = |l: &Nodes, n| {
        wait("all of them", || {
            l.up().all(|t| {
                let v = t.ok("GET", "/_pudu/cluster", Value::Null);
                v["status"] == "green" && v["nodes"].as_array().unwrap().len() == n
            })
        })
    };
    l.size = 1;
    l.start(0);
    green(&l, 1);
    l[0].bulk("logs", &docs(0, 100));
    for n in 2..=3 {
        l.size = n;
        // The new one first, then the others learn of it one after the other.
        l.start(n - 1);
        for i in 0..n - 1 {
            l.stop(i);
            l.start(i);
            wait("a leader", || here(&l[i])["leader"].is_string());
        }
        green(&l, n);
        l[n - 1].bulk("logs", &docs(n as i64 * 100, 10));
        assert_eq!(l.same()["docs"]["logs"].as_array().unwrap().len(), 90 + n * 10);
    }
    // The last one leaves.
    l.size = 2;
    l.stop(2);
    for i in 0..2 {
        l.stop(i);
        l.start(i);
        wait("a leader", || here(&l[i])["leader"].is_string());
    }
    green(&l, 2);
    l[0].bulk("logs", &docs(500, 10));
    l.same();
}

#[test]
fn what_one_node_took_all_others_know() {
    let l = Nodes::new(3);
    for n in 0..150 {
        let (w, r) = (&l[n % 3], &l[(n + 1) % 3]);
        w.ok("PUT", &format!("/logs/_doc/{n}?refresh=true"), json!({"n": n}));
        r.ok("GET", &format!("/logs/_doc/{n}"), Value::Null);
        assert_eq!(l[(n + 2) % 3].ok("GET", "/logs/_count", Value::Null)["count"], n + 1);
        w.ok("PUT", "/_ingest/pipeline/p", json!({"processors": [{"set": {"field": "seen", "value": n}}]}));
        let d = r.ok("PUT", &format!("/piped/_doc/{n}?pipeline=p&_source=true"), json!({}));
        assert_eq!(d["get"]["_source"]["seen"], n, "{d}");
    }
}
