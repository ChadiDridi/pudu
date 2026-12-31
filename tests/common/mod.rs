//! A real server on a random port, and a small client for it.
#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use pudu::config::Config;
use pudu::server::{self, Server};
use serde_json::{json, Value};

pub mod nodes;
pub mod who;

pub struct T {
    pub addr: SocketAddr,
    pub dir: PathBuf,
    pub server: Option<Server>,
    rt: tokio::runtime::Runtime,
    pub auth: Option<String>,
}

pub fn dir() -> PathBuf {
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

pub fn config(d: &std::path::Path) -> Config {
    Config { listen: "127.0.0.1:0".into(), data: d.join("data"), ..Default::default() }
}

impl T {
    pub fn new() -> T {
        let d = dir();
        T::with(config(&d), d)
    }

    pub fn with(cfg: Config, dir: PathBuf) -> T {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            // More than `main` has, since nothing is optimized here.
            .thread_stack_size(16 << 20)
            .enable_all()
            .build()
            .unwrap();
        let server = rt.block_on(server::start(cfg)).unwrap();
        T { addr: server.addr, dir, server: Some(server), rt, auth: None }
    }

    pub fn stop(&mut self) {
        if let Some(s) = self.server.take() {
            self.rt.block_on(s.stop());
        }
    }

    /// Waits until the server says that it cannot go on.
    pub fn broken(&self) -> String {
        let b = self.server.as_ref().unwrap().broken();
        self.rt.block_on(async { tokio::time::timeout(Duration::from_secs(20), b).await.unwrap() })
    }

    pub fn raw(&self, m: &str, path: &str, body: &str, extra: &str) -> (u16, String, String) {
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

    pub fn req(&self, m: &str, path: &str, body: Value) -> (u16, Value) {
        let b = match &body {
            Value::Null => String::new(),
            Value::String(s) => s.clone(),
            v => v.to_string(),
        };
        let (st, _, b) = self.raw(m, path, &b, "Content-Type: application/json\r\n");
        (st, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    pub fn ok(&self, m: &str, path: &str, body: Value) -> Value {
        let (st, v) = self.req(m, path, body);
        assert!(st < 300, "{m} {path}: {st} {v}");
        v
    }

    pub fn bulk(&self, index: &str, docs: &[Value]) {
        let b: String = docs.iter().map(|d| format!("{{\"index\":{{}}}}\n{d}\n")).collect();
        let r = self.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
        assert_eq!(r["errors"], false, "{r}");
    }

    /// Ids or `n` values of the hits of a query, sorted.
    pub fn find(&self, index: &str, q: Value) -> Vec<i64> {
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

/// A port nobody has. Below those the system gives to outgoing connections, or one of these may
/// take it while the server that listens on it is being restarted.
pub fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let first = std::process::id().wrapping_mul(97);
    loop {
        let n = first.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        let port = 20_000 + (n % 12_000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let t = Instant::now();
    while !f() {
        assert!(t.elapsed() < Duration::from_secs(20), "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Where another system is, if there is one to test with.
pub fn target(var: &str) -> Option<String> {
    let v = std::env::var(var).ok();
    if v.is_none() {
        eprintln!("skipped, {var} is not set");
    }
    v
}

/// A server with a pipeline.
pub fn run(conf: &str) -> T {
    let d = dir();
    let f = d.join("p.conf");
    std::fs::write(&f, conf).unwrap();
    let mut cfg = config(&d);
    cfg.pipelines = vec![f];
    T::with(cfg, d)
}

pub fn unique(s: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("{s}-{t}")
}
