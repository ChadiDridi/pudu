//! Pudu together with other systems. Each test needs one of them and says so when it is
//! skipped, see `.github/workflows/ci.yml` for how to start them:
//! `PUDU_TEST_REDIS=host:port`, `PUDU_TEST_KAFKA=host:port`,
//! `PUDU_TEST_SMTP=host:port` with `PUDU_TEST_MAILPIT=http://host:port`,
//! `PUDU_TEST_S3=http://key:secret@host:port/bucket`,
//! `PUDU_TEST_LDAP=host:port` and `PUDU_TEST_LDAPS=host:port` with what is in `data/people.ldif`,
//! `PUDU_TEST_KEYCLOAK=host:port` with the administrator admin and the password admin.

mod common;

use std::io::{Read, Write};
use std::time::Duration;

use common::{config, dir, free_port, wait, T};
use pudu::config::{Ldap, Oidc, User};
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

/// A server that knows nobody itself.
fn with_auth(change: impl FnOnce(&mut pudu::config::Config)) -> T {
    let d = dir();
    let mut cfg = config(&d);
    change(&mut cfg);
    T::with(cfg, d)
}

fn asks(t: &T, auth: &str) -> (u16, Value) {
    let (st, _, b) = t.raw("GET", "/_security/_authenticate", "", &format!("Authorization: {auth}\r\n"));
    (st, serde_json::from_str(&b).unwrap())
}

#[test]
fn directory_server() {
    let Some(plain) = target("PUDU_TEST_LDAP") else { return };
    let Some(tls) = target("PUDU_TEST_LDAPS") else { return };
    let base: Ldap = serde_json::from_value(json!({
        "url": format!("ldap://{plain}"), "starttls": true, "insecure": true,
        "roles": {"cn=ops,ou=groups,dc=example,dc=org": ["admin"], "CN=readers,ou=groups,dc=example,dc=org": ["read"], "ops": ["write"]}
    }))
    .unwrap();
    let people = "ou=people,dc=example,dc=org";
    let ways = [
        // As the user, who may see which groups they are in.
        Ldap { user_dn: Some(format!("uid={{0}},{people}")), ..base.clone() },
        // As somebody who may look for others.
        Ldap {
            url: format!("ldaps://{tls}"),
            starttls: false,
            user_base: Some(people.into()),
            bind_dn: Some("cn=admin,dc=example,dc=org".into()),
            bind_password: Some("admin-password".into()),
            group_base: Some("ou=groups,dc=example,dc=org".into()),
            group_filter: "(&(objectClass=groupOfUniqueNames)(uniqueMember={0}))".into(),
            ..base.clone()
        },
    ];
    for (n, l) in ways.into_iter().enumerate() {
        let t = with_auth(|c| {
            c.auth.ldap = Some(l);
            c.auth.users = vec![User::new("root", pudu::auth::hash("root-password").unwrap(), "admin")];
        });
        let basic = |u: &str, p: &str| asks(&t, &pudu::net::basic(u, p));
        for _ in 0..2 {
            let (st, v) = basic("ann", "ann-password");
            assert_eq!(st, 200, "{n}: {v}");
            assert_eq!(
                (&v["roles"], &v["authentication_realm"]["name"]),
                (&json!(["admin", "read"]), &json!("ldap"))
            );
        }
        assert_eq!(basic("bob", "bob-password").1["roles"], json!(["read"]));
        assert_eq!(basic("root", "root-password").1["authentication_realm"]["name"], "file");
        for (u, p) in [
            ("ann", "bob-password"),
            // Servers take this for somebody who does not want to say who they are.
            ("ann", ""),
            ("", ""),
            ("", "ann-password"),
            ("*", "ann-password"),
            ("a*", "ann-password"),
            ("ann)(uid=*", "ann-password"),
            ("ann,ou=people", "ann-password"),
            ("ann\0", "ann-password"),
            ("nobody", "ann-password"),
            // Only what is here, if it is here.
            ("root", "ann-password"),
        ] {
            assert_eq!(basic(u, p).0, 401, "{n}: {u:?} {p:?}");
        }
    }
    // Neither certificates nobody vouches for, nor passwords without encryption.
    for l in [
        Ldap { user_dn: Some(format!("uid={{0}},{people}")), insecure: false, ..base.clone() },
        Ldap { url: "ldap://127.0.0.1:1".into(), user_dn: Some("uid={0}".into()), ..base.clone() },
    ] {
        let t = with_auth(|c| c.auth.ldap = Some(l));
        assert_eq!(asks(&t, &pudu::net::basic("ann", "ann-password")).0, 401);
    }
    let l = Ldap { starttls: false, user_dn: Some(format!("uid={{0}},{people}")), ..base };
    let d = dir();
    let mut cfg = config(&d);
    cfg.auth.ldap = Some(l);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let e = rt.block_on(pudu::server::start(cfg)).err().unwrap();
    assert!(format!("{e:#}").contains("allow_plain"), "{e:#}");
}

/// Status, head and body of an answer, without following it anywhere.
fn fetch(addr: &str, m: &str, path: &str, head: &str, body: &str) -> (u16, String, String) {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    // This version has no answers in parts.
    write!(s, "{m} {path} HTTP/1.0\r\nHost: {addr}\r\n{head}Content-Length: {}\r\n\r\n{body}", body.len())
        .unwrap();
    let mut o = Vec::new();
    s.read_to_end(&mut o).unwrap();
    let o = String::from_utf8_lossy(&o).to_string();
    let (h, b) = o.split_once("\r\n\r\n").unwrap();
    (h[9..12].parse().unwrap(), h.into(), b.into())
}

fn header<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    let l = head.lines().filter_map(|l| l.split_once(": "));
    l.filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v).collect()
}

/// What a browser sends back of the cookies in an answer.
fn cookies(head: &str) -> String {
    let l: Vec<&str> = header(head, "set-cookie").iter().filter_map(|c| c.split(';').next()).collect();
    format!("Cookie: {}\r\n", l.join("; "))
}

#[test]
fn single_sign_on() {
    let Some(kc) = target("PUDU_TEST_KEYCLOAK") else { return };
    let form = "Content-Type: application/x-www-form-urlencoded\r\n";
    let token = |realm: &str, body: &str| -> Value {
        let p = format!("/realms/{realm}/protocol/openid-connect/token");
        serde_json::from_str(&fetch(&kc, "POST", &p, form, body).2).unwrap()
    };
    let admin = token("master", "grant_type=password&client_id=admin-cli&username=admin&password=admin");
    let admin = format!(
        "Authorization: Bearer {}\r\nContent-Type: application/json\r\n",
        admin["access_token"].as_str().unwrap()
    );
    let realm = unique("pudu");
    let port = free_port();
    let back = format!("http://127.0.0.1:{port}/_security/oidc/callback");
    let user = |name: &str, groups: Value| {
        json!({
            "username": name, "enabled": true, "email": format!("{name}@example.org"), "firstName": name, "lastName": name,
            "groups": groups, "credentials": [{"type": "password", "value": format!("{name}-password")}]
        })
    };
    let client = |id: &str| {
        json!({
            "clientId": id, "secret": "client-secret", "redirectUris": [back], "directAccessGrantsEnabled": true,
            "protocolMappers": [{"name": "groups", "protocol": "openid-connect", "protocolMapper": "oidc-group-membership-mapper",
                "config": {"claim.name": "groups", "full.path": "false", "id.token.claim": "true", "access.token.claim": "true"}}]
        })
    };
    let r = json!({
        "realm": realm, "enabled": true, "sslRequired": "none", "groups": [{"name": "ops"}, {"name": "readers"}],
        "users": [user("ann", json!(["/ops", "/readers"])), user("bob", json!(["/readers"]))],
        "clients": [client("pudu"), client("other")]
    });
    let r = fetch(&kc, "POST", "/admin/realms", &admin, &r.to_string());
    assert_eq!(r.0, 201, "{}", r.2);
    let cfg: Oidc = serde_json::from_value(json!({
        "issuer": format!("http://{kc}/realms/{realm}"), "client_id": "pudu", "client_secret": "client-secret",
        "redirect_url": back, "title": "Keycloak", "roles": {"ops": ["admin"], "readers": ["read"]}
    }))
    .unwrap();
    let t = with_auth(|c| {
        c.listen = format!("127.0.0.1:{port}");
        c.auth.oidc = Some(cfg);
    });
    let here = t.addr.to_string();
    let get = |p: &str, h: &str| fetch(&here, "GET", p, h, "");
    assert!(get("/_pudu/login", "").2.contains("\"sso\":\"Keycloak\""));

    // What a browser does.
    let login = |name: &str| {
        let r = get("/_security/oidc/login", "");
        assert_eq!(r.0, 302, "{}", r.2);
        let trip = cookies(&r.1);
        let page = header(&r.1, "location")[0].strip_prefix(&format!("http://{kc}")).unwrap().to_string();
        let r = fetch(&kc, "GET", &page, "", "");
        let action = r.2.split("action=\"").nth(1).unwrap().split('"').next().unwrap().replace("&amp;", "&");
        let action = action.strip_prefix(&format!("http://{kc}")).unwrap().to_string();
        let body = format!("username={name}&password={name}-password");
        let r = fetch(&kc, "POST", &action, &(cookies(&r.1) + form), &body);
        assert_eq!(r.0, 302, "{}", r.2);
        let to = header(&r.1, "location")[0].strip_prefix(&format!("http://{here}")).unwrap().to_string();
        (trip, to)
    };
    let (trip, to) = login("ann");
    // Neither without the cookie, nor with that of another login.
    let other = cookies(&get("/_security/oidc/login", "").1);
    for h in ["", "Cookie: pudu_trip=x.y\r\n", &other] {
        let r = get(&to, h);
        assert!(r.0 == 302 && header(&r.1, "location")[0].starts_with("/_ui/?sso_error="), "{}", r.1);
        assert!(!r.1.contains("pudu_session"), "{}", r.1);
    }
    let r = get(&to, &trip);
    assert_eq!((r.0, header(&r.1, "location")), (302, vec!["/_ui/"]), "{}", r.1);
    let session = cookies(&r.1);
    let me: Value = serde_json::from_str(&get("/_security/_authenticate", &session).2).unwrap();
    assert_eq!((&me["username"], &me["roles"]), (&json!("ann"), &json!(["admin", "read"])));
    assert_eq!(get("/_nodes", &session).0, 200);
    // A code is good for once.
    assert!(!get(&to, &trip).1.contains("pudu_session"));
    let (trip, to) = login("bob");
    let r = get(&to, &trip);
    let me: Value = serde_json::from_str(&get("/_security/_authenticate", &cookies(&r.1)).2).unwrap();
    assert_eq!(me["roles"], json!(["read"]), "{}", r.1);

    // Programs that have a token.
    let ask = |client: &str, kind: &str| {
        let b = format!("grant_type=password&scope=openid&client_id={client}&client_secret=client-secret&username=bob&password=bob-password");
        token(&realm, &b)[kind].as_str().unwrap().to_string()
    };
    let good = ask("pudu", "id_token");
    assert_eq!(asks(&t, &format!("Bearer {good}")).1["roles"], json!(["read"]));
    let cut = &good[..good.len() - 8];
    let mut parts: Vec<&str> = good.split('.').collect();
    let foreign = ask("other", "id_token");
    parts[1] = foreign.split('.').nth(1).unwrap();
    // Made for another program, or by nobody.
    for bad in [&foreign, &ask("other", "access_token"), cut, &parts.join("."), "a.b.c", ""] {
        assert_eq!(asks(&t, &format!("Bearer {bad}")).0, 401, "{bad}");
    }
    let r = fetch(&kc, "DELETE", &format!("/admin/realms/{realm}"), &admin, "");
    assert_eq!(r.0, 204);
}
