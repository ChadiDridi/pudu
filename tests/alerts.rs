//! Alert rules against a real server, with a small HTTP server that takes the messages.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::*;
use pudu::config::{Role, User};
use serde_json::{json, Value};

/// Takes requests and keeps them.
struct Hook {
    url: String,
    status: Arc<AtomicU16>,
    got: Arc<Mutex<Vec<(String, String, String)>>>,
}

impl Hook {
    fn new() -> Hook {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let status = Arc::new(AtomicU16::new(200));
        let got = Arc::new(Mutex::new(vec![]));
        let (st, g) = (status.clone(), got.clone());
        std::thread::spawn(move || {
            for s in l.incoming().map_while(Result::ok) {
                let mut r = BufReader::new(s);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    if r.read_line(&mut head).unwrap_or(0) == 0 {
                        break;
                    }
                }
                let low = head.to_lowercase();
                let len = low.split("content-length: ").nth(1).and_then(|l| l.lines().next());
                let mut body = vec![0; len.map_or(0, |l| l.trim().parse().unwrap())];
                r.read_exact(&mut body).unwrap();
                let line = head.lines().next().unwrap_or_default().to_string();
                let n = st.load(Ordering::Relaxed);
                if n < 300 {
                    g.lock().unwrap().push((line, head, String::from_utf8(body).unwrap()));
                }
                let _ =
                    write!(r.get_mut(), "HTTP/1.1 {n} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\nno");
            }
        });
        Hook { url, status, got }
    }

    fn all(&self) -> Vec<(String, String, String)> {
        self.got.lock().unwrap().clone()
    }

    fn json(&self) -> Vec<Value> {
        self.all().iter().map(|g| serde_json::from_str(&g.2).unwrap()).collect()
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339()
}

fn add(t: &T, docs: &[Value]) {
    let docs: Vec<Value> = docs
        .iter()
        .map(|d| {
            let mut d = d.clone();
            d["@timestamp"] = json!(now());
            d
        })
        .collect();
    t.bulk("app", &docs);
}

fn status(t: &T, id: &str) -> String {
    t.ok("GET", &format!("/_pudu/alert/{id}"), Value::Null)["status"].as_str().unwrap().to_string()
}

fn history(t: &T, q: Value) -> Vec<Value> {
    let b = json!({"query": q, "size": 100, "sort": [{"@timestamp": "asc"}]});
    let r = t.ok("POST", "/pudu-alerts/_search?ignore_unavailable=true", b);
    r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_source"].clone()).collect()
}

#[test]
fn from_beginning_to_end() {
    let mut t = T::new();
    let h = Hook::new();
    let rule = json!({
        "name": "Slow hosts", "index": "app", "query": "env:prod", "metric": "avg", "field": "took",
        "group_by": "host.keyword", "above": 100, "window": "1h", "every": "1s", "documents": 1,
        "actions": [
            {"type": "webhook", "url": format!("{}/a?key=secret", h.url), "headers": {"X-Key": "k1"}},
            {"type": "webhook", "url": format!("{}/b", h.url), "method": "PUT", "on": ["recovered"],
             "body": {"title": "{{rule.name}}: {{status}}", "n": 1, "hosts": "{{group}}"}},
            {"type": "webhook", "url": format!("{}/c", h.url), "body": "{{message}}"},
        ]
    });
    // The index does not exist yet, which is no error.
    assert_eq!(t.ok("PUT", "/_pudu/alert/slow", rule.clone())["result"], "created");
    wait("the first run", || status(&t, "slow") == "ok");
    add(
        &t,
        &[
            json!({"env": "prod", "host": "a", "took": 300, "message": "slow \"one\""}),
            json!({"env": "prod", "host": "a", "took": 100, "message": "slow \"two\""}),
            json!({"env": "prod", "host": "b", "took": 90}),
            json!({"env": "test", "host": "c", "took": 900}),
        ],
    );
    wait("the messages", || h.all().len() == 2);
    let l = h.all();
    let a = l.iter().find(|g| g.0.contains("/a")).unwrap();
    assert!(a.0.starts_with("POST /a?key=secret ") && a.1.to_lowercase().contains("x-key: k1"), "{}", a.1);
    let v: Value = serde_json::from_str(&a.2).unwrap();
    assert_eq!(
        (&v["status"], &v["rule"]["id"], &v["limit"]),
        (&json!("firing"), &json!("slow"), &json!("above 100"))
    );
    assert_eq!(v["alerts"][0]["group"], json!({"host.keyword": "a"}));
    assert_eq!((&v["alerts"][0]["value"], v["alerts"].as_array().unwrap().len()), (&json!(200.0), 1));
    let c = l.iter().find(|g| g.0.contains("/c")).unwrap();
    assert!(c.1.to_lowercase().contains("content-type: text/plain"));
    let text = "Slow hosts: average of took in 1h, above 100\n- a: 200\n> slow ";
    assert!(c.2.starts_with(text), "{}", c.2);

    let s = t.ok("GET", "/_pudu/alert", Value::Null);
    let s = &s["alerts"][0];
    assert_eq!((&s["status"], &s["firing"][0]["group"]), (&json!("firing"), &json!(["a"])));
    assert_eq!((&s["last"]["value"], &s["last"]["groups"]), (&json!(200.0), &json!(2)));

    // It is known after a restart, and not told again.
    let cfg = config(&t.dir);
    t.stop();
    let t = T::with(cfg, t.dir.clone());
    wait("a run", || !t.ok("GET", "/_pudu/alert/slow", Value::Null)["last"].is_null());
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!((status(&t, "slow"), h.all().len()), ("firing".into(), 2));

    add(&t, &(0..9).map(|_| json!({"env": "prod", "host": "a", "took": 1})).collect::<Vec<_>>());
    wait("the end", || h.all().len() == 5);
    let l = h.all();
    let b = l.iter().find(|g| g.0.starts_with("PUT /b")).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&b.2).unwrap(),
        json!({"title": "Slow hosts: recovered", "n": 1, "hosts": "a"})
    );
    wait("the record", || history(&t, json!({"match_all": {}})).len() == 2);
    let l = history(&t, json!({"term": {"rule.id": "slow"}}));
    assert_eq!((&l[0]["status"], &l[1]["status"]), (&json!("firing"), &json!("recovered")));
    assert_eq!((&l[0]["group"], l[0]["actions"].as_array().unwrap().len()), (&json!(["a"]), 2));
    let ds = t.ok("GET", "/_data_stream/pudu-alerts", Value::Null);
    assert_eq!(ds["data_streams"][0]["lifecycle"]["data_retention"], "90d", "{ds}");

    t.ok("DELETE", "/_pudu/alert/slow", Value::Null);
    assert_eq!(t.req("GET", "/_pudu/alert/slow", Value::Null).0, 404);
    assert_eq!(t.ok("GET", "/_pudu/alert", Value::Null)["alerts"], json!([]));
}

#[test]
fn silence_and_failures() {
    let t = T::new();
    let h = Hook::new();
    let hook = json!([{"type": "webhook", "url": format!("{}/s3cret", h.url)}]);
    add(&t, &[json!({"host": "a"}), json!({"host": "b"})]);
    // `b` stops sending.
    let rule = |more: Value| {
        let mut r = json!({"index": "app", "every": "1s", "actions": hook});
        r.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        r
    };
    t.ok("PUT", "/_pudu/alert/gone", rule(json!({"group_by": "host.keyword", "below": 1, "window": "3s"})));
    wait("b to be missed", || {
        add(&t, &[json!({"host": "a"})]);
        !h.all().is_empty()
    });
    let v = &h.json()[0];
    assert_eq!(
        (&v["alerts"][0]["group"]["host.keyword"], &v["alerts"][0]["value"]),
        (&json!("b"), &json!(0.0)),
        "{v}"
    );
    assert_eq!(v["alerts"].as_array().unwrap().len(), 1);
    t.ok("DELETE", "/_pudu/alert/gone", Value::Null);
    // Its own messages are not what a rule about everything is meant to count.
    let all = |i: &str| json!({"index": i, "above": 0, "window": "1h", "query": "rule.id:gone"});
    wait("the record", || !history(&t, json!({"match_all": {}})).is_empty());
    assert_eq!(t.ok("POST", "/_pudu/alert/_test", all("*"))["value"], 0.0);
    assert_eq!(t.ok("POST", "/_pudu/alert/_test", all("pudu-alerts"))["value"], 1.0);

    // A receiver that is down gets the message later, and the address stays out of the history.
    std::thread::sleep(Duration::from_millis(1200));
    h.status.store(503, Ordering::Relaxed);
    h.got.lock().unwrap().clear();
    t.ok("PUT", "/_pudu/alert/count", rule(json!({"above": 0, "window": "1h"})));
    let count = json!({"term": {"rule.id": "count"}});
    wait("the failure", || !history(&t, count.clone()).is_empty());
    let l = history(&t, count.clone());
    let a = &l[0]["actions"][0];
    assert_eq!((&a["ok"], a["error"].as_str().unwrap()), (&json!(false), "status 503: no"), "{l:?}");
    assert_eq!(t.ok("GET", "/_pudu/alert/count", Value::Null)["undelivered"], 1);
    h.status.store(200, Ordering::Relaxed);
    wait("the second try", || h.all().len() == 1);
    wait("its record", || history(&t, count.clone()).len() == 2);
    assert_eq!(history(&t, count.clone())[1]["actions"][0]["ok"], true);
    assert_eq!(t.ok("GET", "/_pudu/alert/count", Value::Null)["undelivered"], 0);
    let r = json!({"index": "app", "above": 0, "window": "1h",
        "actions": [{"type": "slack", "url": format!("http://127.0.0.1:{}/s3cret", free_port())}]});
    let r = t.ok("POST", "/_pudu/alert/_test?send=true", r);
    let e = r["actions"][0]["error"].as_str().unwrap();
    assert!(!e.contains("s3cret"), "{e}");

    // A rule that cannot work says so.
    t.ok("PUT", "/_pudu/alert/count", rule(json!({"above": 0, "metric": "avg", "field": "host"})));
    wait("the error", || status(&t, "count") == "error");
    let s = t.ok("GET", "/_pudu/alert/count", Value::Null);
    assert!(s["last"]["error"].as_str().unwrap().contains("host"), "{s}");
    wait("its record", || history(&t, count.clone()).len() == 3);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(history(&t, count.clone()).len(), 3);
}

#[test]
fn trying_muting_and_names() {
    let t = T::new();
    let h = Hook::new();
    add(&t, &[json!({"code": 200}), json!({"code": 200}), json!({"code": 500}), json!({"code": 200})]);
    let rule = json!({"name": "Error rate", "index": "app", "metric": "share", "match": "code:>=500", "above": 20,
        "window": "1h", "every": "1s", "actions": [{"type": "slack", "url": h.url}]});
    let r = t.ok("POST", "/_pudu/alert/_test", rule.clone());
    assert_eq!((&r["crossed"], &r["value"], &r["actions"]), (&json!(true), &json!(25.0), &json!([])));
    assert!(h.all().is_empty());
    let r = t.ok("POST", "/_pudu/alert/_test?send=true", rule.clone());
    assert_eq!(r["actions"], json!([{"type": "slack", "ok": true}]));
    assert_eq!(
        h.json(),
        [json!({"text": ":red_circle: Error rate: 25 percent of documents in 1h, above 20"})]
    );
    let mut high = rule.clone();
    high["above"] = json!(30);
    let r = t.ok("POST", "/_pudu/alert/_test", high);
    assert_eq!((&r["crossed"], &r["results"][0]["crossed"]), (&json!(false), &json!(false)));
    assert!(t.ok("GET", "/_pudu/alert", Value::Null)["alerts"].as_array().unwrap().is_empty());

    // Muted from the start, and told once that is over.
    h.got.lock().unwrap().clear();
    let mut quiet = rule.clone();
    quiet["muted_until"] = json!(chrono::Utc::now().timestamp_millis() + 3_600_000);
    assert_eq!(t.ok("POST", "/_pudu/alert", quiet.clone())["id"], "error-rate");
    assert_eq!(t.ok("POST", "/_pudu/alert", rule.clone())["id"], "error-rate-2");
    wait("the second one", || h.all().len() == 1);
    wait("the first one", || status(&t, "error-rate") == "firing");
    wait("the record", || history(&t, json!({"term": {"muted": true}})).len() == 1);
    assert_eq!(h.all().len(), 1);
    t.ok("DELETE", "/_pudu/alert/error-rate/_mute", Value::Null);
    wait("the message", || h.all().len() == 2);
    t.ok("POST", "/_pudu/alert/error-rate/_mute?for=1h", Value::Null);
    assert!(t.ok("GET", "/_pudu/alert/error-rate", Value::Null)["muted_until"].is_string());
    let mut off = rule;
    off["enabled"] = json!(false);
    t.ok("PUT", "/_pudu/alert/error-rate", off);
    assert_eq!(status(&t, "error-rate"), "disabled");

    let (st, r) = t.req("PUT", "/_pudu/alert/x", json!({"index": "app", "above": 1, "colour": "red"}));
    assert_eq!(st, 400);
    assert!(r["error"]["reason"].as_str().unwrap().contains("colour"), "{r}");
    assert_eq!(t.req("PUT", "/_pudu/alert/_x", json!({"index": "app", "above": 1})).0, 400);
}

#[test]
fn readers_see_no_secrets() {
    let d = dir();
    let mut cfg = config(&d);
    for (name, role) in [("root", Role::Admin), ("eye", Role::Read)] {
        cfg.auth.users.push(User {
            name: name.into(),
            password_hash: pudu::auth::hash("pw-1234567").unwrap(),
            role,
        });
    }
    let mut t = T::with(cfg, d);
    let login = |u: &str| Some(pudu::net::basic(u, "pw-1234567"));
    t.auth = login("root");
    let rule = json!({"index": "app", "above": 1, "actions": [{"type": "slack", "url": "https://hooks.example.org/T/s3cret"}]});
    t.ok("PUT", "/_pudu/alert/x", rule.clone());
    assert!(t.ok("GET", "/_pudu/alert", Value::Null).to_string().contains("s3cret"));
    t.auth = login("eye");
    let l = t.ok("GET", "/_pudu/alert", Value::Null).to_string();
    assert!(l.contains("hooks.example.org") && !l.contains("s3cret"), "{l}");
    for (m, p) in [
        ("PUT", "/_pudu/alert/x"),
        ("POST", "/_pudu/alert/_test"),
        ("POST", "/_pudu/alert/x/_mute"),
        ("DELETE", "/_pudu/alert/x"),
    ] {
        assert_eq!(t.req(m, p, rule.clone()).0, 403, "{m} {p}");
    }
}
