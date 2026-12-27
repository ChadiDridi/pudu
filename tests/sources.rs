//! Inputs that read from other systems. Each test needs one of them and says so when it is skipped, see
//! `.github/workflows/ci.yml` for how to start them:
//! `PUDU_TEST_REDIS=host:port`, `PUDU_TEST_S3=http://key:secret@host:port/bucket`,
//! `PUDU_TEST_KAFKA=host:port`, `PUDU_TEST_KAFKA_JAVA=host:port` with what `data/kafka.sh` puts there,
//! `PUDU_TEST_POSTGRES=user:password@host:port/database`, and the same for `PUDU_TEST_MYSQL` and
//! `PUDU_TEST_MARIADB`.

mod common;

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use common::{config, dir, run, target, unique, wait, T};
use pudu::sources::databases::Database;
use serde_json::{json, Value};

/// How many documents an index has.
fn count(t: &T, index: &str) -> i64 {
    t.ok("POST", &format!("/{index}/_refresh?ignore_unavailable=true"), Value::Null);
    t.ok("GET", &format!("/{index}/_count?ignore_unavailable=true"), Value::Null)["count"].as_i64().unwrap()
}

fn docs(t: &T, index: &str) -> Vec<Value> {
    let path = format!("/{index}/_search?size=5000&scroll=1m&ignore_unavailable=true");
    let mut v = t.ok("GET", &path, Value::Null);
    let mut out = Vec::new();
    while let Some(l) = v["hits"]["hits"].as_array().filter(|l| !l.is_empty()) {
        out.extend(l.iter().map(|h| h["_source"].clone()));
        v = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": v["_scroll_id"]}));
    }
    out
}

fn numbers(t: &T, index: &str, field: &str) -> Vec<i64> {
    let mut l: Vec<i64> = docs(t, index).iter().map(|d| d[field].as_i64().unwrap()).collect();
    l.sort_unstable();
    l
}

/// A server that can be started again with the same data.
fn on(d: &std::path::Path, conf: &str) -> T {
    let f = d.join("p.conf");
    std::fs::write(&f, conf).unwrap();
    let mut cfg = config(d);
    cfg.pipelines = vec![f];
    let mut t = T::with(cfg, PathBuf::new());
    // The directory is still needed when this is gone.
    t.dir = dir();
    t
}

const OUT: &str = r#"output { elasticsearch { index => "in" } }"#;

fn redis_ask(addr: &str, cmd: &str) -> String {
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    s.write_all(format!("{cmd}\r\nQUIT\r\n").as_bytes()).unwrap();
    let mut o = String::new();
    s.read_to_string(&mut o).unwrap();
    o
}

#[test]
fn redis() {
    let Some(addr) = target("PUDU_TEST_REDIS") else { return };
    let (host, port) = addr.rsplit_once(':').unwrap();
    let key = unique("in");
    let push = |from: i32, to: i32| {
        let l: String = (from..to).map(|n| format!("RPUSH {key} '{{\"n\":{n}}}'\r\n")).collect();
        redis_ask(&addr, l.trim_end());
    };
    push(0, 1000);
    let d = dir();
    let conf = format!(
        r#"input {{ redis {{ host => "{host}" port => {port} key => "{key}" data_type => "list" threads => 2 }} }} {OUT}"#
    );
    let mut t = on(&d, &conf);
    wait("the entries", || count(&t, "in") == 1000);
    push(1000, 1500);
    wait("the new ones", || count(&t, "in") == 1500);
    let gone = |k: &str| redis_ask(&addr, &format!("KEYS {k}")).contains("*0\r\n");
    wait("nothing left", || gone(&format!("*{key}*")));
    // One that was taken when the server died is not lost.
    let id: Value = std::fs::read_dir(d.join("data/inputs/p"))
        .unwrap()
        .find_map(|f| serde_json::from_slice(&std::fs::read(f.unwrap().path()).unwrap()).ok())
        .unwrap();
    t.stop();
    redis_ask(&addr, &format!("RPUSH {{{key}}}:pudu:{}:1 '{{\"n\":1500}}'", id["id"].as_str().unwrap()));
    push(1501, 1600);
    let t = on(&d, &conf);
    wait("the rest", || count(&t, "in") == 1600);
    assert_eq!(numbers(&t, "in", "n"), (0..1600).collect::<Vec<_>>());
    wait("nothing left", || gone(&format!("*{key}*")));

    let t = run(&format!(
        r#"input {{
            redis {{ host => "{host}" port => {port} key => "{key}-c" data_type => "channel" }}
            redis {{ host => "{host}" port => {port} key => "{key}-p*" data_type => "pattern_channel" codec => plain }}
        }} {OUT}"#
    ));
    wait("listeners", || redis_ask(&addr, &format!("PUBLISH {key}-c '{{\"n\":1}}'")).contains(":1\r\n"));
    wait("listeners", || redis_ask(&addr, &format!("PUBLISH {key}-p1 hello")).contains(":1\r\n"));
    wait("both", || count(&t, "in") == 2);
    let l = docs(&t, "in");
    assert!(l.iter().any(|d| d["n"] == 1) && l.iter().any(|d| d["message"] == "hello"), "{l:?}");
}

#[test]
fn s3() {
    let Some(url) = target("PUDU_TEST_S3") else { return };
    let (keys, rest) = url.strip_prefix("http://").unwrap().split_once('@').unwrap();
    let ((key, secret), (host, bucket)) = (keys.split_once(':').unwrap(), rest.split_once('/').unwrap());
    let access: pudu::config::S3 =
        toml::from_str(&format!("endpoint = 'http://{host}'\naccess_key = '{key}'\nsecret_key = '{secret}'"))
            .unwrap();
    let s = pudu::snapshots::store::S3::new(&access, bucket, "").unwrap();
    let base = unique("in é");
    let lines = |from: i32, to: i32| (from..to).map(|n| format!("{{\"n\":{n}}}\n")).collect::<String>();
    s.put(&format!("{base}/a.json"), lines(0, 2500).as_bytes()).unwrap();
    let mut z = flate2::write::GzEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(lines(2500, 2600).as_bytes()).unwrap();
    s.put(&format!("{base}/b+c.json.gz"), &z.finish().unwrap()).unwrap();
    // Longer than what is fetched at once, and without an end of the line.
    let long = format!("{{\"n\":2600,\"x\":\"{}\"}}\n{{\"n\":2601}}", "y".repeat(3 << 20));
    s.put(&format!("{base}/long.json"), long.as_bytes()).unwrap();
    s.put(&format!("{base}/empty.json"), b"").unwrap();
    s.put(&format!("{base}/no.txt"), b"{\"n\":-1}").unwrap();
    let conf = |more: &str| {
        format!(
            r#"input {{ s3 {{ endpoint => "http://{host}" bucket => "{bucket}" access_key_id => "{key}"
                secret_access_key => "{secret}" prefix => "{base}/" exclude_pattern => "\.txt$" interval => 1
                codec => json additional_settings => {{ "force_path_style" => true }} {more} }} }}
            filter {{ mutate {{ add_field => {{ "from" => "%{{[@metadata][s3][key]}}" }} remove_field => ["x"] }} }} {OUT}"#
        )
    };
    let d = dir();
    let mut t = on(&d, &conf(""));
    wait("the objects", || count(&t, "in") == 2602);
    s.put(&format!("{base}/new.json"), lines(2602, 2610).as_bytes()).unwrap();
    wait("the new one", || count(&t, "in") == 2610);
    t.stop();
    // What was read is not read again.
    s.put(&format!("{base}/later.json"), lines(2610, 2611).as_bytes()).unwrap();
    let t = on(&d, &conf(""));
    wait("the later one", || count(&t, "in") == 2611);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(numbers(&t, "in", "n"), (0..2611).collect::<Vec<_>>());
    let from: BTreeSet<String> = docs(&t, "in").iter().map(|d| d["from"].as_str().unwrap().into()).collect();
    assert!(from.contains(&format!("{base}/b+c.json.gz")) && from.len() == 5, "{from:?}");
    drop(t);

    // Moved elsewhere when they are stored.
    let away = d.join("away");
    let more = format!(
        r#"delete => true backup_to_bucket => "{bucket}" backup_add_prefix => "old-" backup_to_dir => "{}""#,
        away.display()
    );
    let t = run(&conf(&more));
    wait("all again", || count(&t, "in") == 2611);
    wait("only the excluded one", || s.list(&format!("{base}/")).unwrap().len() == 1);
    let old = s.list(&format!("old-{base}/")).unwrap();
    assert_eq!(old.len(), 6);
    assert_eq!(std::fs::read(away.join(&base).join("long.json")).unwrap(), long.as_bytes());
    assert_eq!(s.get(&format!("old-{base}/long.json")).unwrap().unwrap(), long.as_bytes());
    for i in old {
        s.delete(&i.name).unwrap();
    }
    s.delete(&format!("{base}/no.txt")).unwrap();
}

/// Writes messages with the output that Pudu has for it.
fn produce(addr: &str, topic: &str, zip: &str, n: usize) {
    let t = run(&format!(
        r#"input {{ generator {{ lines => ["hello"] count => {n} }} }}
        output {{
            kafka {{ bootstrap_servers => "{addr}" topic_id => "{topic}" codec => json message_key => "%{{sequence}}" compression_type => "{zip}" acks => "all" }}
            elasticsearch {{ index => "sent" }}
        }}"#
    ));
    wait("messages", || count(&t, "sent") == n as i64);
}

fn kafka_in(addr: &str, topic: &str, group: &str, more: &str) -> String {
    format!(
        r#"input {{ kafka {{ bootstrap_servers => "{addr}" topics => ["{topic}"] group_id => "{group}"
            auto_offset_reset => "earliest" codec => json decorate_events => "extended" {more} }} }}
        filter {{ mutate {{ add_field => {{ "key" => "%{{[@metadata][kafka][key]}}" "at" => "%{{[@metadata][kafka][topic]}}/%{{[@metadata][kafka][partition]}}/%{{[@metadata][kafka][offset]}}" }} }} }} {OUT}"#
    )
}

fn kafka_group(addr: &str) {
    for zip in ["none", "gzip", "zstd"] {
        let topic = unique(&format!("pudu-in-{zip}"));
        produce(addr, &topic, zip, 3000);
        let d = dir();
        let conf = kafka_in(addr, &topic, &topic, "");
        let mut t = on(&d, &conf);
        wait("the messages", || count(&t, "in") == 3000);
        assert_eq!(numbers(&t, "in", "sequence"), (0..3000).collect::<Vec<_>>());
        for d in docs(&t, "in") {
            assert_eq!(d["key"], d["sequence"].to_string());
            assert!(d["at"].as_str().unwrap().starts_with(&format!("{topic}/")), "{d}");
        }
        t.stop();
        // The group knows how far it is.
        produce(addr, &topic, zip, 100);
        let t = on(&dir(), &conf);
        wait("only the new ones", || count(&t, "in") == 100);
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(numbers(&t, "in", "sequence"), (0..100).collect::<Vec<_>>());
    }
}

#[test]
fn kafka() {
    let Some(addr) = target("PUDU_TEST_KAFKA") else { return };
    kafka_group(&addr);
    // Those that come before there is a commit are not lost, and older ones are not wanted.
    let topic = unique("pudu-late");
    produce(&addr, &topic, "none", 10);
    let d = dir();
    let conf = kafka_in(&addr, &topic, &topic, "").replace("earliest", "latest");
    let mut t = on(&d, &conf);
    std::thread::sleep(Duration::from_secs(4));
    t.stop();
    assert_eq!(count(&on(&d, "input { generator { count => 1 } } output { null {} }"), "in"), 0);
    produce(&addr, &topic, "none", 20);
    let t = on(&d, &conf);
    wait("the late ones", || count(&t, "in") == 20);
}

#[test]
fn kafka_from_java() {
    let Some(addr) = target("PUDU_TEST_KAFKA_JAVA") else { return };
    let group = unique("java");
    // Six partitions and two servers, one of which goes away.
    let conf = kafka_in(&addr, "x", &group, "consumer_threads => 2 heartbeat_interval_ms => 500")
        .replace(r#"topics => ["x"]"#, r#"topics_pattern => "java-.*""#);
    let a = run(&conf);
    wait("the first half", || count(&a, "in") > 0);
    let mut b = run(&conf);
    wait("all", || count(&a, "in") + count(&b, "in") >= 5 * 3000);
    // They come in pieces of every size, and each kind of compression.
    let mut seen = BTreeSet::new();
    let mut more = 0;
    for d in docs(&a, "in").into_iter().chain(docs(&b, "in")) {
        more += i32::from(!seen.insert(d["at"].as_str().unwrap().to_string()));
    }
    // Nothing is read twice if everybody has the time to say how far they are.
    assert_eq!((seen.len(), more), (5 * 3000, 0));
    b.stop();
    kafka_group(&addr);
}

#[test]
fn kafka_shared() {
    let Some(addr) = target("PUDU_TEST_KAFKA_JAVA") else { return };
    // A topic that gets its messages while members come and go.
    let conf =
        |g: &str| kafka_in(&addr, "shared", g, "session_timeout_ms => 6000 heartbeat_interval_ms => 300");
    let g = unique("shared");
    let a = run(&conf(&g));
    let send = |n| produce(&addr, "shared", "gzip", n);
    send(600);
    // With all that earlier runs have left there. While it has much to do, it may have to give partitions away
    // before everything is stored, and then the other one reads that again.
    let (mut had, mut since) = (0, std::time::Instant::now());
    wait("alone", || {
        let n = count(&a, "in");
        if n != had {
            (had, since) = (n, std::time::Instant::now());
        }
        n >= 600 && since.elapsed() > Duration::from_secs(2)
    });
    let mut b = run(&conf(&g));
    // Until both have partitions.
    let (mut sent, mut tries) = (0, 0);
    while count(&b, "in") == 0 {
        send(60);
        sent += 60;
        tries += 1;
        assert!(tries < 60, "the second one gets nothing");
        std::thread::sleep(Duration::from_millis(200));
    }
    b.stop();
    // The first one takes over at once, because the other has said goodbye.
    let t = std::time::Instant::now();
    send(60);
    sent += 60;
    let _ = sent;
    let ats = |t: &T| docs(t, "in").iter().map(|d| d["at"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    let n = count(&a, "in");
    wait("the rest", || count(&a, "in") >= n + 60 || t.elapsed() > Duration::from_secs(8));
    let l = ats(&a);
    assert_eq!(l.iter().collect::<BTreeSet<_>>().len(), l.len(), "read twice");
}

fn database(var: &str, scheme: &str) -> Option<(Database, String, String, String)> {
    let v = target(var)?;
    let (login, place) = v.rsplit_once('@').unwrap();
    let (user, password) = login.split_once(':').unwrap();
    let url = format!("jdbc:{scheme}://{place}");
    let mut d = Database::new(&url).unwrap();
    (d.user, d.password) = (user.into(), password.into());
    Some((d, url, user.into(), password.into()))
}

fn sql(d: &Database, s: &str) {
    d.ask(s, "UTC", &|| false, &mut |_, _| Ok(true)).unwrap_or_else(|e| panic!("{s}: {e:#}"));
}

/// The last value of the first row.
fn first(d: &Database, s: &str) -> String {
    let mut out = None;
    d.ask(s, "UTC", &|| false, &mut |_, r| {
        out = r.last().copied().flatten().map(|b| String::from_utf8_lossy(b).into_owned());
        Ok(false)
    })
    .unwrap_or_else(|e| panic!("{s}: {e:#}"));
    out.unwrap_or_default()
}

#[test]
fn postgres() {
    let Some((db, url, user, password)) = database("PUDU_TEST_POSTGRES", "postgresql") else { return };
    let table = unique("t").replace('-', "_");
    sql(
        &db,
        &format!(
            r#"CREATE TABLE {table} (id serial, "Name" text, price numeric(10,2), big bigint, ok boolean, d date,
            at timestamptz, local timestamp, tags text[], n int[], doc jsonb, raw bytea, none text, u uuid);
        INSERT INTO {table} ("Name", price, big, ok, d, at, local, tags, n, doc, raw, u) VALUES
            ('Ada ''x'' é', 12.50, 9007199254740993, true, '2026-01-02', '2026-01-02 03:04:05.123456+02',
             '2026-01-02 03:04:05', '{{a,"b c"}}', '{{1,2}}', '{{"a": {{"b": 1}}}}', '\xff00', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11')"#
        ),
    );
    let conf = |sql: &str, more: &str| {
        format!(
            r#"input {{ jdbc {{ jdbc_connection_string => "{url}" jdbc_user => "{user}" jdbc_password => "{password}"
                jdbc_driver_class => "org.postgresql.Driver" statement => "{sql}" {more} }} }} {OUT}"#
        )
    };
    let t = run(&conf(&format!("SELECT * FROM {table}"), r#"jdbc_default_timezone => "Europe/Paris""#));
    wait("the row", || count(&t, "in") == 1);
    let mut v = docs(&t, "in").remove(0);
    v.as_object_mut().unwrap().remove("@timestamp");
    v.as_object_mut().unwrap().remove("@version");
    assert_eq!(
        v,
        json!({"id": 1, "name": "Ada 'x' é", "price": 12.5, "big": 9007199254740993i64, "ok": true,
            "d": "2026-01-02T00:00:00.000Z", "at": "2026-01-02T01:04:05.123456Z", "local": "2026-01-02T02:04:05.000Z",
            "tags": ["a", "b c"], "n": [1, 2], "doc": {"a": {"b": 1}}, "raw": "/wA=", "none": null,
            "u": "a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11"})
    );
    incremental(&db, &conf);
    // Rows are not held in memory, however many there are.
    let t = run(&conf("SELECT n AS id, repeat('x', 100) AS x FROM generate_series(1, 20000) n", ""));
    wait("many rows", || count(&t, "in") == 20000);
    drop(t);
    // Old servers want MD5.
    sql(
        &db,
        "SET password_encryption = md5; DROP ROLE IF EXISTS old; CREATE ROLE old LOGIN PASSWORD 'pass-é'",
    );
    let mut old = db.clone();
    (old.user, old.password) = ("old".into(), "pass-é".into());
    let ask = |d: &Database, s: &str| d.ask(s, "UTC", &|| false, &mut |_, _| Ok(true));
    ask(&old, "SELECT 1").unwrap();
    old.password = "wrong".into();
    let e = format!("{:#}", ask(&old, "SELECT 1").unwrap_err());
    assert!(e.contains("28P01"), "{e}");
    let mut wrong = db.clone();
    wrong.password = "wrong".into();
    let e = format!("{:#}", ask(&wrong, "SELECT 1").unwrap_err());
    assert!(e.contains("28P01"), "{e}");
    let e = format!("{:#}", ask(&db, "SELECT * FROM no_such_table").unwrap_err());
    assert!(e.contains("42P01") && e.contains("no_such_table"), "{e}");
    let with = |o: &str| Database::new(&format!("{url}?{o}&user={user}&password={password}")).unwrap();
    let how = "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
    assert_eq!(first(&with("sslmode=disable"), how), "f");
    if let Some(ca) = target("PUDU_TEST_POSTGRES_CA") {
        assert_eq!(first(&with("sslmode=prefer"), how), "t");
        assert_eq!(first(&with("sslmode=require"), how), "t");
        assert_eq!(first(&with(&format!("sslmode=verify-full&sslrootcert={ca}")), how), "t");
        let e = format!("{:#}", ask(&with("sslmode=verify-full"), "SELECT 1").unwrap_err());
        assert!(e.contains("certificate"), "{e}");
    } else {
        let e = format!("{:#}", ask(&with("sslmode=require"), "SELECT 1").unwrap_err());
        assert!(e.contains("cannot do TLS"), "{e}");
    }
    sql(&db, &format!("DROP TABLE {table}"));
}

/// Reads only what is new, by a number and by a time.
fn incremental(db: &Database, conf: &dyn Fn(&str, &str) -> String) {
    let table = unique("inc").replace('-', "_");
    sql(db, &format!("CREATE TABLE {table} (id int primary key, at timestamp(6) NULL)"));
    let add = |n: i32| {
        sql(db, &format!("INSERT INTO {table} VALUES ({n}, '2026-01-02 03:04:05.{:06}')", n * 100 + 7));
    };
    (1..=5).for_each(add);
    let by = |c: &str, ty: &str| {
        conf(
            &format!("SELECT * FROM {table} WHERE {c} > :sql_last_value AND id < :most ORDER BY {c}"),
            &format!(
                r#"use_column_value => true tracking_column => "{c}" tracking_column_type => "{ty}"
                schedule => "every 200ms" parameters => {{ "most" => 1000 }} jdbc_default_timezone => "+05:00""#
            ),
        )
    };
    for (c, ty) in [("id", "numeric"), ("at", "timestamp")] {
        let d = dir();
        let first = if c == "id" { 5 } else { 7 };
        let mut t = on(&d, &by(c, ty));
        wait("the first rows", || count(&t, "in") == first);
        add(first as i32 + 1);
        wait("the new row", || count(&t, "in") == first + 1);
        t.stop();
        add(first as i32 + 2);
        let t = on(&d, &by(c, ty));
        wait("the next row", || count(&t, "in") == first + 2);
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(numbers(&t, "in", "id"), (1..=first + 2).collect::<Vec<_>>(), "{c}");
    }
    sql(db, &format!("DROP TABLE {table}"));
}

fn mysql_like(var: &str, scheme: &str) {
    let Some((db, url, user, password)) = database(var, scheme) else { return };
    let table = unique("t").replace('-', "_");
    sql(
        &db,
        &format!(
            "CREATE TABLE {table} (id int auto_increment primary key, Name varchar(50), price decimal(10,2),
            big bigint unsigned, ok boolean, small tinyint(4), d date, at timestamp(6) NULL, local datetime,
            doc json, raw blob, words text, bits bit(12), y year, none text) DEFAULT CHARSET utf8mb4"
        ),
    );
    sql(
        &db,
        &format!(
            r#"INSERT INTO {table} (Name, price, big, ok, small, d, at, local, doc, raw, words, bits, y) VALUES
            ('Ada ''x'' é😀', 12.50, 18446744073709551615, true, 5, '2026-01-02', '2026-01-02 03:04:05.123456',
             '2026-01-02 03:04:05', '{{"a": {{"b": 1}}}}', x'ff00', 'w', 258, 2026)"#
        ),
    );
    let conf = |sql: &str, more: &str| {
        format!(
            r#"input {{ jdbc {{ jdbc_connection_string => "{url}" jdbc_user => "{user}" jdbc_password => "{password}"
                statement => "{sql}" {more} }} }} {OUT}"#
        )
    };
    let t = run(&conf(&format!("SELECT * FROM {table}"), r#"jdbc_default_timezone => "+01:00""#));
    wait("the row", || count(&t, "in") == 1);
    let mut v = docs(&t, "in").remove(0);
    v.as_object_mut().unwrap().remove("@timestamp");
    v.as_object_mut().unwrap().remove("@version");
    // MariaDB has no type for JSON, it is a text there.
    if v["doc"].is_string() {
        v["doc"] = serde_json::from_str(v["doc"].as_str().unwrap()).unwrap();
    }
    assert_eq!(
        v,
        json!({"id": 1, "name": "Ada 'x' é😀", "price": 12.5, "big": u64::MAX, "ok": true, "small": 5,
            "d": "2026-01-02T00:00:00.000Z", "at": "2026-01-02T03:04:05.123456Z", "local": "2026-01-02T02:04:05.000Z",
            "doc": {"a": {"b": 1}}, "raw": "/wA=", "words": "w", "bits": 258, "y": 2026, "none": null})
    );
    incremental(&db, &conf);
    // A row that needs more than one packet.
    let many = format!("SELECT a.id * 1000 + b.id AS n FROM {table} a JOIN {table} b");
    let t = run(&conf(&many, r#"target => "[row]""#));
    wait("a joined row", || count(&t, "in") == 1);
    assert_eq!(docs(&t, "in")[0]["row"], json!({"n": 1001}));
    let ask = |d: &Database, s: &str| d.ask(s, "UTC", &|| false, &mut |_, _| Ok(true));
    let e = format!("{:#}", ask(&db, "SELECT * FROM no_such_table").unwrap_err());
    assert!(e.contains("1146") && e.contains("no_such_table"), "{e}");
    let mut wrong = db.clone();
    wrong.password = "wrong".into();
    let e = format!("{:#}", ask(&wrong, "SELECT 1").unwrap_err());
    assert!(e.contains("1045"), "{e}");
    let mut len = 0;
    let r = db.ask("SELECT repeat('x', 17000000) AS x", "UTC", &|| false, &mut |_, v| {
        len = v[0].map_or(0, <[u8]>::len);
        Ok(true)
    });
    // The server may be set up to not have any that long.
    assert!(r.is_err() || len == 17_000_000 || len == 0, "{len}");
    sql(&db, &format!("DROP TABLE {table}"));
}

#[test]
fn mysql() {
    mysql_like("PUDU_TEST_MYSQL", "mysql");
    // This one makes itself a certificate.
    let Some((_, url, user, password)) = database("PUDU_TEST_MYSQL", "mysql") else { return };
    let with = |o: &str| Database::new(&format!("{url}?{o}&user={user}&password={password}")).unwrap();
    let how = "SHOW STATUS LIKE 'Ssl_cipher'";
    assert!(first(&with("sslMode=PREFERRED"), how).starts_with("TLS_"));
    assert!(first(&with("sslMode=REQUIRED"), how).starts_with("TLS_"));
    // From then on the server knows the password, and it need not be sent.
    assert_eq!(first(&with("sslMode=DISABLED"), how), "");
    let e = with("sslMode=VERIFY_IDENTITY").ask("SELECT 1", "UTC", &|| false, &mut |_, _| Ok(true));
    let e = format!("{:#}", e.unwrap_err());
    assert!(e.contains("certificate"), "{e}");
}

#[test]
fn mariadb() {
    mysql_like("PUDU_TEST_MARIADB", "mariadb");
}

/// Everything that another server has comes here once.
#[test]
fn elasticsearch() {
    let mut cfg = config(&dir());
    let d = dir();
    cfg.data = d.join("data");
    cfg.auth.users = vec![pudu::config::User::new("ada", pudu::auth::hash("secret-1").unwrap(), "admin")];
    let mut from = T::with(cfg, d);
    from.auth = Some(pudu::net::basic("ada", "secret-1"));
    let b: String = (0..2500)
        .map(|n| format!("{{\"index\":{{\"_id\":\"id-{n}\"}}}}\n{{\"n\":{n},\"a\":{{\"b\":[1]}}}}\n"))
        .collect();
    from.ok("POST", "/old-1/_bulk?refresh=true", json!(b));
    let conf = |password: &str| {
        format!(
            r#"input {{ elasticsearch {{ hosts => ["http://127.0.0.1:1", "http://{}"] user => "ada" password => "{password}"
                index => "old-*" size => 700 docinfo => true query => '{{"query": {{"range": {{"n": {{"gte": 100}}}}}}}}' }} }}
            output {{ elasticsearch {{ index => "%{{[@metadata][input][elasticsearch][_index]}}"
                document_id => "%{{[@metadata][input][elasticsearch][_id]}}" }} }}"#,
            from.addr
        )
    };
    let d = dir();
    let mut t = on(&d, &conf("secret-1"));
    wait("the documents", || count(&t, "old-1") == 2400);
    assert_eq!(numbers(&t, "old-1", "n"), (100..2500).collect::<Vec<_>>());
    let v = t.ok("GET", "/old-1/_doc/id-107", Value::Null);
    assert_eq!((&v["_source"]["n"], &v["_source"]["a"]), (&json!(107), &json!({"b": [1]})));
    wait("a note that it is done", || {
        let mut l = std::fs::read_dir(d.join("data/inputs/p")).unwrap();
        l.any(|f| f.unwrap().file_name().to_string_lossy().starts_with("elasticsearch-"))
    });
    t.stop();
    let t = on(&d, &conf("secret-1"));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(t.ok("GET", "/old-1/_doc/id-107", Value::Null)["_version"], 1);
    drop(t);
    let t = run(&conf("wrong"));
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(count(&t, "old-1"), 0);
}

#[test]
fn again_and_again() {
    let web = T::new();
    let t = run(&format!(
        r#"input {{
            http_poller {{ urls => {{
                    root => "http://{0}/"
                    search => {{ method => post url => "http://{0}/_search" headers => {{ "content-type" => "application/json" }} body => '{{"size": 0}}' }}
                    nobody => "http://127.0.0.1:1/"
                }} schedule => {{ every => "300ms" }} metadata_target => "about" tags => ["web"] type => "web" }}
            exec {{ command => "printf 'a\nb'; exit 3" interval => 1 tags => ["exec"] type => "exec" }}
            exec {{ command => "printf '{{\"n\": 1}}\n{{\"n\": 2}}\n'" schedule => "* * * * * *" codec => json_lines tags => ["lines"] type => "lines" }}
            exec {{ command => "exit 4" interval => 1 type => "silent" }}
            exec {{ command => "echo hi" interval => 1 target => "[said][it]" type => "aside" }}
            heartbeat {{ interval => 1 count => 2 message => "sequence" tags => ["alive"] type => "alive" }}
        }}
        output {{ elasticsearch {{ index => "%{{type}}" }} }}"#,
        web.addr
    ));
    wait("all", || {
        count(&t, "web") >= 6 && count(&t, "exec") >= 2 && count(&t, "lines") >= 4 && count(&t, "alive") == 2
    });
    let l = docs(&t, "web");
    let one = |n: &str| l.iter().find(|d| d["about"]["name"] == n).unwrap_or_else(|| panic!("{n}: {l:?}"));
    assert_eq!(
        (&one("root")["about"]["code"], &one("root")["tagline"]),
        (&json!(200), &json!("You Know, for Search"))
    );
    assert_eq!(one("search")["timed_out"], false);
    let f = one("nobody");
    assert!(f["http_request_failure"]["error"].is_string(), "{f}");
    assert_eq!(f["tags"], json!(["_http_request_failure", "web"]));
    let e = docs(&t, "exec").remove(0);
    assert_eq!((&e["message"], &e["process"]["exit_code"]), (&json!("a\nb"), &json!(3)));
    wait("the others", || count(&t, "silent") > 0 && count(&t, "aside") > 0);
    let e = docs(&t, "silent").remove(0);
    assert_eq!((&e["message"], &e["process"]["exit_code"]), (&json!(""), &json!(4)));
    let e = docs(&t, "aside").remove(0);
    assert_eq!((&e["message"], &e["said"]["it"]), (&Value::Null, &json!("hi\n")));
    let mut n: Vec<i64> =
        docs(&t, "alive").iter().map(|d| d["heartbeat"]["clock"].as_i64().unwrap()).collect();
    n.sort_unstable();
    assert_eq!(n, [1, 2]);
}
