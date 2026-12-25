//! Outputs to systems that are not Pudu. Each test needs one of them and says so when it is
//! skipped, see `.github/workflows/ci.yml` for how to start them:
//! `PUDU_TEST_REDIS=host:port`, `PUDU_TEST_KAFKA=host:port`,
//! `PUDU_TEST_SMTP=host:port` with `PUDU_TEST_MAILPIT=http://host:port`.

mod common;

use std::io::{Read, Write};
use std::time::Duration;

use common::{config, dir, wait, T};
use pudu::net::{ClientTls, Http};
use serde_json::Value;

fn target(var: &str) -> Option<String> {
    let v = std::env::var(var).ok();
    if v.is_none() {
        eprintln!("skipped, {var} is not set");
    }
    v
}

fn run(conf: &str) -> T {
    let d = dir();
    let f = d.join("p.conf");
    std::fs::write(&f, conf).unwrap();
    let mut cfg = config(&d);
    cfg.pipelines = vec![f];
    T::with(cfg, d)
}

fn unique(s: &str) -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!("{s}-{t}")
}

#[test]
fn redis() {
    let Some(addr) = target("PUDU_TEST_REDIS") else { return };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let key = unique("pudu");
    let _t = run(&format!(
        r#"input {{ generator {{ lines => ["hello"] count => 2500 }} }}
        output {{ redis {{ host => "{host}" port => {port} db => 1 key => "{key}-%{{message}}" data_type => "list" }} }}"#
    ));
    let ask = |cmd: String| -> String {
        let mut s = std::net::TcpStream::connect(&addr).unwrap();
        s.write_all(format!("SELECT 1\r\n{cmd}\r\nQUIT\r\n").as_bytes()).unwrap();
        let mut o = String::new();
        s.read_to_string(&mut o).unwrap();
        o
    };
    wait("2500 entries", || ask(format!("LLEN {key}-hello")).contains(":2500\r\n"));
    let last = ask(format!("LINDEX {key}-hello -1"));
    assert!(last.contains(r#""sequence":2499"#), "{last}");
    ask(format!("DEL {key}-hello"));
}

#[test]
fn kafka() {
    let Some(addr) = target("PUDU_TEST_KAFKA") else { return };
    // The HTTP proxy of Redpanda reads the topics back, without a consumer of our own.
    let Some(proxy) = target("PUDU_TEST_KAFKA_PROXY") else { return };
    let h = Http::new(&ClientTls::default(), Duration::from_secs(10)).unwrap();
    for zip in ["none", "gzip", "zstd"] {
        let topic = unique(&format!("pudu-{zip}"));
        let _t = run(&format!(
            r#"input {{ generator {{ lines => ["hello"] count => 2500 }} }}
            output {{ kafka {{ bootstrap_servers => "{addr}" topic_id => "{topic}" codec => json message_key => "%{{sequence}}" compression_type => "{zip}" acks => "all" }} }}"#
        ));
        let mut seen = std::collections::BTreeSet::new();
        let accept = [("accept", "application/vnd.kafka.json.v2+json")];
        let t = std::time::Instant::now();
        while seen.len() < 2500 {
            assert!(t.elapsed() < Duration::from_secs(40), "{zip}: only {} records", seen.len());
            let url = format!(
                "{proxy}/topics/{topic}/partitions/0/records?offset={}&timeout=500&max_bytes=1000000",
                seen.len()
            );
            let a = h.send("GET", &url, &accept, b"").unwrap();
            let v: Value = serde_json::from_slice(&a.body).unwrap();
            for r in v.as_array().into_iter().flatten() {
                assert_eq!(r["value"]["message"], "hello");
                seen.insert(r["value"]["sequence"].as_i64().unwrap());
            }
            if v.as_array().is_none_or(Vec::is_empty) {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        assert_eq!(seen.last(), Some(&2499));
    }
}

#[test]
fn email() {
    let Some(addr) = target("PUDU_TEST_SMTP") else { return };
    let Some(web) = target("PUDU_TEST_MAILPIT") else { return };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let subject = unique("Störung");
    let _t = run(&format!(
        r#"input {{ generator {{ lines => ["disk full"] count => 1 }} }}
        output {{ email {{ address => "{host}" port => {port} from => "Pudu <pudu@example.org>" to => "ada@example.org, bob@example.org" bcc => "eve@example.org" subject => "{subject}" body => "Now: %{{message}} ü" }} }}"#
    ));
    let h = Http::new(&ClientTls::default(), Duration::from_secs(5)).unwrap();
    let get = |p: &str| -> Value {
        serde_json::from_slice(&h.send("GET", &format!("{web}{p}"), &[], b"").unwrap().body).unwrap()
    };
    let find = || {
        get("/api/v1/messages")["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["Subject"] == *subject)
            .cloned()
    };
    wait("the mail", || find().is_some());
    let m = find().unwrap();
    assert_eq!((m["To"].as_array().unwrap().len(), m["Bcc"].as_array().unwrap().len()), (2, 1), "{m}");
    let m = get(&format!("/api/v1/message/{}", m["ID"].as_str().unwrap()));
    assert_eq!(m["Text"].as_str().unwrap().trim(), "Now: disk full ü");
}
