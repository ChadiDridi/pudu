//! Outputs to systems that are not Pudu, and snapshots in one. Each test needs one of them and says so when it is
//! skipped, see `.github/workflows/ci.yml` for how to start them:
//! `PUDU_TEST_REDIS=host:port`, `PUDU_TEST_KAFKA=host:port`,
//! `PUDU_TEST_SMTP=host:port` with `PUDU_TEST_MAILPIT=http://host:port`,
//! `PUDU_TEST_S3=http://key:secret@host:port/bucket`.

mod common;

use std::io::{Read, Write};
use std::time::Duration;

use common::{config, dir, wait, T};
use pudu::net::{ClientTls, Http};
use serde_json::{json, Value};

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

#[test]
fn alerts_by_mail() {
    let Some(addr) = target("PUDU_TEST_SMTP") else { return };
    let Some(web) = target("PUDU_TEST_MAILPIT") else { return };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let d = dir();
    let mut cfg = config(&d);
    cfg.smtp = Some(
        toml::from_str(&format!(
            "host = {host:?}\nport = {port}\nstarttls = false\nfrom = \"Pudu <pudu@example.org>\""
        ))
        .unwrap(),
    );
    let t = T::with(cfg, d);
    let name = unique("Fehler im Büro");
    let rule = json!({
        "name": name, "index": "app", "above": 1, "window": "1h", "every": "1s", "documents": 1,
        "actions": [{"type": "email", "to": ["ada@example.org", "bob@example.org"]}]
    });
    t.ok("PUT", "/_pudu/alert/mail", rule);
    let ago = |s: i64| (chrono::Utc::now() - chrono::Duration::seconds(s)).to_rfc3339();
    t.bulk(
        "app",
        &[json!({"@timestamp": ago(9), "message": "one"}), json!({"@timestamp": ago(1), "message": "ü"})],
    );
    let h = Http::new(&ClientTls::default(), Duration::from_secs(5)).unwrap();
    let get = |p: &str| -> Value {
        serde_json::from_slice(&h.send("GET", &format!("{web}{p}"), &[], b"").unwrap().body).unwrap()
    };
    let find = |s: &str| {
        let l = get("/api/v1/messages");
        l["messages"].as_array().unwrap().iter().find(|m| m["Subject"] == *s).cloned()
    };
    wait("the mail", || find(&format!("[ALERT] {name}")).is_some());
    let m = find(&format!("[ALERT] {name}")).unwrap();
    assert_eq!(m["To"].as_array().unwrap().len(), 2, "{m}");
    let text = get(&format!("/api/v1/message/{}", m["ID"].as_str().unwrap()))["Text"].to_string();
    assert!(text.contains("2 documents in 1h, above 1") && text.contains("> ü"), "{text}");
    t.ok("POST", "/app/_delete_by_query", json!({"query": {"match": {"message": "one"}}}));
    wait("the end", || find(&format!("[OK] {name}")).is_some());
}

#[test]
fn snapshots_in_s3() {
    let Some(url) = target("PUDU_TEST_S3") else { return };
    let (keys, rest) = url.strip_prefix("http://").unwrap().split_once('@').unwrap();
    let ((key, secret), (host, bucket)) = (keys.split_once(':').unwrap(), rest.split_once('/').unwrap());
    let d = dir();
    let mut cfg = config(&d);
    let access = |secret: &str| -> pudu::config::S3 {
        toml::from_str(&format!("endpoint = 'http://{host}'\naccess_key = '{key}'\nsecret_key = '{secret}'"))
            .unwrap()
    };
    cfg.snapshots.s3.insert("default".into(), access(secret));
    cfg.snapshots.s3.insert("wrong".into(), access("not-the-secret"));
    let t = T::with(cfg, d);
    let base = unique("some/where é+ x");
    let repo = |client: &str, bucket: &str| json!({"type": "s3", "settings": {"bucket": bucket, "client": client, "base_path": base}});
    let (st, v) = t.req("PUT", "/_snapshot/bad", repo("wrong", bucket));
    assert!(st == 500 && v.to_string().contains("SignatureDoesNotMatch"), "{v}");
    let (st, v) = t.req("PUT", "/_snapshot/bad", repo("default", "no-such-bucket"));
    assert!(st == 500 && v.to_string().contains("NoSuchBucket"), "{v}");
    t.ok("PUT", "/_snapshot/r", repo("default", bucket));
    // More pieces than one page of a listing or one request to delete has.
    for i in 0..12 {
        t.bulk(
            &format!("i{i}"),
            &(0..150).map(|n| json!({"n": n, "i": i, "t": format!("{}", n * i)})).collect::<Vec<_>>(),
        );
    }
    for n in 0..3 {
        t.bulk("i1", &[json!({"n": 1000 + n})]);
        t.ok("PUT", &format!("/_snapshot/r/s{n}?wait_for_completion=true"), Value::Null);
    }
    t.ok("DELETE", "/_snapshot/r/s0,s1", Value::Null);
    let names: Vec<String> = (0..12).map(|i| format!("i{i}")).collect();
    t.ok("DELETE", &format!("/{}", names.join(",")), Value::Null);
    t.ok("POST", "/_snapshot/r/s2/_restore?wait_for_completion=true", Value::Null);
    assert_eq!(t.ok("GET", "/i*/_count", Value::Null)["count"], 12 * 150 + 3);
    let l = t.ok("GET", "/_snapshot/r/_all", Value::Null);
    assert_eq!((&l["total"], &l["snapshots"][0]["snapshot"]), (&json!(1), &json!("s2")));
    t.ok("DELETE", "/_snapshot/r/s2", Value::Null);
    assert_eq!(t.ok("GET", "/_snapshot/r/_all", Value::Null)["total"], 0);
}
