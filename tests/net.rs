//! TLS on every connection, and the outputs to other systems. Two servers talk to each other
//! here; `external.rs` has the systems that are not Pudu.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::path::PathBuf;
use std::time::Duration;

use common::{config, dir, free_port, wait, T};
use pudu::config::{Role, Tls, User};
use pudu::net::{ClientTls, Conn, Http};
use serde_json::{json, Value};

fn pem(f: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(f)
}

fn trust(client: bool) -> ClientTls {
    ClientTls {
        ca: Some(pem("ca.pem")),
        insecure: false,
        identity: client.then(|| (pem("client.pem"), pem("client.key"))),
    }
}

fn secure(client_ca: bool) -> T {
    let d = dir();
    let mut cfg = config(&d);
    cfg.tls = Tls {
        cert: Some(pem("server.pem")),
        key: Some(pem("server.key")),
        client_ca: client_ca.then(|| pem("ca.pem")),
    };
    T::with(cfg, d)
}

fn piped(conf: &str) -> T {
    let d = dir();
    let f = d.join("p.conf");
    std::fs::write(&f, conf).unwrap();
    let mut cfg = config(&d);
    cfg.pipelines = vec![f];
    T::with(cfg, d)
}

fn count(t: &T, index: &str) -> i64 {
    t.req("GET", &format!("/{index}/_count"), Value::Null).1["count"].as_i64().unwrap_or(0)
}

#[test]
fn https() {
    let t = secure(false);
    let url = format!("https://localhost:{}/", t.addr.port());
    let get = |c: ClientTls| Http::new(&c, Duration::from_secs(5)).unwrap().send("GET", &url, &[], b"");
    assert_eq!(get(trust(false)).unwrap().status, 200);
    assert_eq!(get(ClientTls { insecure: true, ..Default::default() }).unwrap().status, 200);
    let e = get(ClientTls::default()).err().expect("a certificate nobody vouches for");
    assert!(format!("{e:#}").to_lowercase().contains("certificate"), "{e:#}");
    // Plain HTTP on this port gets nothing.
    let mut s = std::net::TcpStream::connect(t.addr).unwrap();
    s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    assert!(!out.starts_with(b"HTTP"));

    let t = secure(true);
    let url = format!("https://localhost:{}/", t.addr.port());
    let get = |c: ClientTls| Http::new(&c, Duration::from_secs(5)).unwrap().send("GET", &url, &[], b"");
    assert!(get(trust(false)).is_err(), "a client certificate is required");
    assert_eq!(get(trust(true)).unwrap().status, 200);
}

#[test]
fn renewed_certificates_and_bad_files() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.tls = Tls { cert: Some(pem("server.pem")), key: Some(pem("client.key")), client_ca: None };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let e = rt.block_on(pudu::server::start(cfg.clone())).err().expect("key of another certificate");
    assert!(format!("{e:#}").contains("server.pem"), "{e:#}");
    cfg.tls.key = None;
    assert!(rt.block_on(pudu::server::start(cfg)).is_err());
    std::fs::remove_dir_all(d).unwrap();
}

#[test]
fn inputs_with_tls() {
    let (beats, tcp, http) = (free_port(), free_port(), free_port());
    let ssl = format!(
        "host => \"127.0.0.1\" ssl_enabled => true ssl_certificate => \"{}\" ssl_key => \"{}\"",
        pem("server.pem").display(),
        pem("server.key").display()
    );
    let ca = pem("ca.pem");
    let t = piped(&format!(
        r#"input {{
          beats {{ port => {beats} {ssl} type => "beats" ssl_client_authentication => "required" ssl_certificate_authorities => ["{}"] }}
          tcp {{ port => {tcp} {ssl} type => "tcp" }}
          http {{ port => {http} {ssl} type => "web" }}
        }}
        output {{ elasticsearch {{ index => "%{{type}}" }} }}"#,
        ca.display()
    ));
    let mut c = Conn::connect("localhost", tcp, Some(&trust(false))).unwrap();
    c.write_all(b"one\ntwo\n").unwrap();
    c.flush().unwrap();
    drop(c);
    let j = br#"{"message":"m"}"#;
    let window = [b"2W\0\0\0\x01", &b"2J\0\0\0\x01"[..], &(j.len() as u32).to_be_bytes(), j].concat();
    let mut c = Conn::connect("localhost", beats, Some(&trust(true))).unwrap();
    c.write_all(&window).unwrap();
    let mut ack = [0; 6];
    c.read_exact(&mut ack).unwrap();
    assert_eq!(&ack, b"2A\0\0\0\x01");
    // Without a client certificate the connection ends before any acknowledgement.
    let refused = Conn::connect("localhost", beats, Some(&trust(false))).and_then(|mut c| {
        c.write_all(&window)?;
        Ok(c.read_exact(&mut ack)?)
    });
    assert!(refused.is_err());
    let h = Http::new(&trust(false), Duration::from_secs(20)).unwrap();
    let a = h.json("POST", &format!("https://localhost:{http}/"), &[], &json!({"a": 1})).unwrap();
    assert_eq!(a.body, b"ok");
    wait("tcp", || count(&t, "tcp") == 2);
    assert_eq!((count(&t, "beats"), count(&t, "web")), (1, 1));
}

#[test]
fn to_another_server() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.tls = Tls { cert: Some(pem("server.pem")), key: Some(pem("server.key")), client_ca: None };
    let user = |name: &str, role| User {
        name: name.into(),
        password_hash: pudu::auth::hash("s3cret:x").unwrap(),
        role,
    };
    cfg.auth.users = vec![user("shipper", Role::Write), user("reader", Role::Read)];
    let far = T::with(cfg, d);
    let port = far.addr.port();
    let near = piped(&format!(
        r#"input {{ generator {{ lines => ["{{\"n\":1,\"id\":\"a\"}}", "{{\"n\":2,\"id\":\"_b\"}}", "{{\"n\":3,\"id\":\"a\"}}"] count => 1 codec => json }} }}
        filter {{ json {{ source => "message" }} mutate {{ remove_field => ["message", "sequence"] add_field => {{ "to" => "far" }} }}
          if [id] == "_b" {{ mutate {{ replace => {{ "to" => "_bad" }} }} }} }}
        output {{
          elasticsearch {{ hosts => ["https://localhost:{port}"] user => "shipper" password => "s3cret:x"
            ssl_certificate_authorities => ["{}"] index => "%{{to}}" document_id => "%{{id}}" }}
          elasticsearch {{ hosts => ["localhost:9200"] index => "near" }}
        }}"#,
        pem("ca.pem").display()
    ));
    let h = Http::new(&trust(false), Duration::from_secs(5)).unwrap();
    let auth = pudu::net::basic("reader", "s3cret:x");
    let get = |p: &str| -> Value {
        let a =
            h.send("GET", &format!("https://localhost:{port}{p}"), &[("authorization", &auth)], b"").unwrap();
        serde_json::from_slice(&a.body).unwrap()
    };
    wait("the event with id a", || get("/far/_doc/a")["_source"]["n"] == 3);
    assert_eq!(get("/far/_doc/a")["_version"], 2);
    // Refused for good: kept in a file, and not in the way of the others.
    let dead = std::fs::read_to_string(near.dir.join("data/dead_letter/p.ndjson")).unwrap();
    assert!(dead.lines().count() == 1 && dead.contains("invalid_index_name"), "{dead}");
    assert_eq!(count(&near, "near"), 0, "localhost:9200 is not this server");
}

#[test]
fn waits_for_a_server_that_is_down() {
    let port = free_port();
    let near = piped(&format!(
        r#"input {{ generator {{ lines => ["x"] count => 5 }} }}
        output {{ http {{ url => "http://127.0.0.1:{port}/in" format => "json_batch" headers => {{ "x-n" => "%{{message}}" }} }}
                 elasticsearch {{ index => "here" }} }}"#
    ));
    // The other output must not be repeated while this one is tried again.
    wait("the local output", || count(&near, "here") == 5);
    std::thread::sleep(Duration::from_millis(1500));
    let l = TcpListener::bind(("127.0.0.1", port)).unwrap();
    let mut got = String::new();
    // First a failure that is worth another try, then success.
    for status in ["503 Service Unavailable", "200 OK"] {
        let (mut s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut b = vec![0; 65536];
        got.clear();
        while !got.ends_with(']') {
            let n = s.read(&mut b).unwrap();
            assert!(n > 0, "cut short: {got}");
            got.push_str(std::str::from_utf8(&b[..n]).unwrap());
        }
        write!(s, "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").unwrap();
    }
    assert!(got.starts_with("POST /in HTTP/1.1") && got.contains("x-n: x"), "{got}");
    let v: Value = serde_json::from_str(got.split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 5);
    assert_eq!(count(&near, "here"), 5);
}

#[test]
fn sockets() {
    let (tcp, tls, sys) = (free_port(), free_port(), free_port());
    let far = piped(&format!(
        r#"input {{
          tcp {{ host => "127.0.0.1" port => {tcp} codec => json type => "tcp" }}
          tcp {{ host => "127.0.0.1" port => {tls} codec => json type => "tls" ssl_enabled => true ssl_certificate => "{}" ssl_key => "{}" }}
          syslog {{ host => "127.0.0.1" port => {sys} type => "syslog" }}
        }}
        output {{ elasticsearch {{ index => "%{{type}}" }} }}"#,
        pem("server.pem").display(),
        pem("server.key").display()
    ));
    let u = UdpSocket::bind("127.0.0.1:0").unwrap();
    u.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    let udp = u.local_addr().unwrap().port();
    let _near = piped(&format!(
        r#"input {{ generator {{ lines => ["hello"] count => 3 }} }}
        output {{
          tcp {{ host => "127.0.0.1" port => {tcp} }}
          tcp {{ host => "localhost" port => {tls} ssl_enabled => true ssl_certificate_authorities => ["{}"] }}
          udp {{ host => "127.0.0.1" port => {udp} codec => line {{ format => "<%{{message}} %{{sequence}}>" }} }}
          syslog {{ host => "127.0.0.1" port => {sys} protocol => "tcp" severity => "error" facility => "local1" appname => "gen" sourcehost => "h" }}
        }}"#,
        pem("ca.pem").display()
    ));
    let mut b = [0; 100];
    for i in 0..3 {
        let n = u.recv(&mut b).unwrap();
        assert_eq!(std::str::from_utf8(&b[..n]).unwrap(), format!("<hello {i}>"));
    }
    wait("everything", || ["tcp", "tls", "syslog"].iter().all(|i| count(&far, i) == 3));
    let r = far.ok("GET", "/syslog/_search?size=1", Value::Null);
    let s = &r["hits"]["hits"][0]["_source"];
    assert_eq!(
        (&s["severity_label"], &s["program"], &s["message"]),
        (&json!("error"), &json!("gen"), &json!("hello"))
    );
}

#[test]
fn mistakes_in_outputs_are_errors_at_startup() {
    for (conf, want) in [
        ("tcp { host => \"x\" }", "port"),
        ("http { url => \"http://x\" format => \"xml\" }", "xml"),
        ("kafka { topic_id => \"t\" acks => \"0\" }", "acks"),
        ("kafka { topic_id => \"t\" compression_type => \"snappy\" }", "snappy"),
        ("redis { host => \"x\" }", "key"),
        ("elasticsearch { hosts => [\"far:9200\"] ssl_certificate_authorities => [\"/nope\"] ssl_enabled => true }", "/nope"),
        ("email { }", "to"),
        ("s3 { bucket => \"b\" }", "not supported"),
    ] {
        let text = format!("input {{ stdin {{}} }} output {{ {conf} }}");
        let e = format!("{:#}", pudu::pipeline::check(&text, &Default::default()).err().unwrap_or_else(|| panic!("accepted: {conf}")));
        assert!(e.contains(want), "{conf}: {e}");
    }
}

#[test]
fn answers_without_a_body() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap());
    let all = [
        ("HEAD", "200 OK\r\nContent-Length: 648"),
        ("POST", "204 No Content"),
        ("GET", "304 Not Modified"),
        ("PUT", "200 OK\r\nContent-Length: 0"),
    ];
    let server = std::thread::spawn(move || {
        for (_, a) in all {
            let (mut s, _) = l.accept().unwrap();
            let _ = s.read(&mut [0; 4096]).unwrap();
            // Many servers say how they would have packed what is not there.
            write!(s, "HTTP/1.1 {a}\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n").unwrap();
        }
    });
    let http = Http::new(&ClientTls::default(), Duration::from_secs(5)).unwrap();
    for (method, a) in all {
        let r = http.send(method, &url, &[], b"").unwrap_or_else(|e| panic!("{method} {a}: {e:#}"));
        assert_eq!((r.status.to_string(), r.body.len()), (a[..3].to_string(), 0));
    }
    server.join().unwrap();
}
