//! Several nodes in one process, each with its own data directory and port.

use std::collections::BTreeMap;
use std::path::PathBuf;

use pudu::config::{Cluster, Config};
use serde_json::Value;

use super::*;

pub const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];

pub struct Nodes {
    pub dir: PathBuf,
    pub urls: BTreeMap<String, String>,
    pub change: fn(&mut Config),
    pub shape: Option<fn(&mut Cluster)>,
    /// How many nodes are in the configuration of those that are started.
    pub size: usize,
    pub n: Vec<Option<T>>,
}

impl Nodes {
    pub fn new(n: usize) -> Nodes {
        Nodes::with(n, |_| {})
    }

    pub fn with(n: usize, change: fn(&mut Config)) -> Nodes {
        let mut l = Nodes::down(n, change);
        (0..n).for_each(|i| l.start(i));
        l.whole();
        l
    }

    /// Nothing runs yet.
    pub fn down(n: usize, change: fn(&mut Config)) -> Nodes {
        let url = |n: &&str| (n.to_string(), format!("http://127.0.0.1:{}", free_port()));
        let urls = NAMES[..n].iter().map(url).collect();
        Nodes { dir: dir(), urls, change, shape: None, size: n, n: (0..n).map(|_| None).collect() }
    }

    pub fn data(&self, i: usize) -> PathBuf {
        self.dir.join(NAMES[i])
    }

    pub fn start(&mut self, i: usize) {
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
                copies: None,
                shards: None,
            }),
            ..Default::default()
        };
        (self.change)(&mut cfg);
        self.shape.iter().for_each(|f| f(cfg.cluster.as_mut().unwrap()));
        self.n[i] = Some(T::with(cfg, self.dir.join(format!("{}-unused", NAMES[i]))));
    }

    pub fn stop(&mut self, i: usize) {
        self.n[i] = None;
    }

    pub fn up(&self) -> impl Iterator<Item = &T> {
        self.n.iter().flatten()
    }

    pub fn state(&self, i: usize) -> Value {
        self[i].ok("GET", "/_pudu/cluster", Value::Null)
    }

    /// Waits until all nodes that should be there are.
    pub fn whole(&self) {
        wait("the whole cluster", || {
            self.up().all(|t| {
                t.ok("GET", "/_pudu/cluster", Value::Null)["status"] == "green"
                    && t.ok("GET", "/", Value::Null)["cluster_uuid"] != "_na_"
            })
        });
    }

    pub fn leader(&self) -> usize {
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
pub fn equal(a: &Value, b: &Value, at: &str) {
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
pub fn here(t: &T) -> Value {
    t.ok("GET", "/_pudu/cluster?pudu_here", Value::Null)
}

/// Waits until all nodes have done as much, then compares everything they hold.
pub fn same(l: &Nodes) -> Value {
    wait("all nodes to catch up", || {
        let applied: Vec<Value> = l.up().map(|t| here(t)["applied"].clone()).collect();
        // The nodes agree on the name of the cluster by themselves, soon after they first meet.
        let named = |t: &T| t.ok("GET", "/", Value::Null)["cluster_uuid"] != "_na_";
        applied.windows(2).all(|w| w[0] == w[1])
            && l.up().all(|t| here(t)["applied"] == here(t)["commit"] && named(t))
    });
    let all: Vec<Value> = l.up().map(content).collect();
    for w in all.windows(2) {
        equal(&w[0], &w[1], "");
    }
    all[0].clone()
}

/// Everything in a node: documents with their numbers, mappings, settings, aliases, templates.
pub fn content(t: &T) -> Value {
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
