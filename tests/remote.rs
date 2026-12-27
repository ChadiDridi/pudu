//! Searches in other clusters.

mod common;

use std::io::Write;
use std::net::TcpStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::nodes::Nodes;
use common::*;
use pudu::cluster::wire::pack;
use pudu::config::{Config, Tls, User};
use pudu::net::{ClientTls, Http};
use pudu::remote::{Remote, PATH};
use pudu::shards::abroad::{Ask, Find, Letter, Said, Wish};
use pudu::shards::read::Found;
use serde_json::{json, Value};

const PW: &str = "pass-word:1";

fn remotes(toml: &str) -> Config {
    toml::from_str(toml).unwrap()
}

/// A server that knows others.
fn knows(toml: &str, change: impl Fn(&mut Config)) -> T {
    let d = dir();
    let mut cfg = Config { remote: remotes(toml).remote, ..config(&d) };
    change(&mut cfg);
    T::with(cfg, d)
}

fn at(name: &str, t: &T, more: &str) -> String {
    format!("[remote.{name}]\nurl = \"http://{}\"\n{more}\n", t.addr)
}

fn with_root(cfg: &mut Config) {
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let hash = HASH.get_or_init(|| pudu::auth::hash(PW).unwrap());
    cfg.auth.users = vec![User::new("root", hash.clone(), "admin")];
}

fn basic(user: &str) -> Option<String> {
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{PW}"));
    Some(format!("Basic {b}"))
}

/// Does something as another user.
fn by<R>(t: &mut T, user: &str, f: impl FnOnce(&T) -> R) -> R {
    let old = std::mem::replace(&mut t.auth, basic(user));
    let r = f(t);
    t.auth = old;
    r
}

fn docs(from: i64, n: i64) -> Vec<Value> {
    let colors = ["red", "blue", "green"];
    (from..from + n)
        .map(|n| json!({"n": n, "text": format!("{} fox {n}", colors[n as usize % 3]), "g": n % 4}))
        .collect()
}

/// Writes documents that have the same ids everywhere.
fn write(t: &T, index: &str, docs: &[Value]) {
    let one = |d: &Value| format!("{{\"index\":{{\"_id\":\"{}\"}}}}\n{d}\n", d["n"]);
    let b: String = docs.iter().map(one).collect();
    assert_eq!(t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b))["errors"], false);
}

/// `n` of the hits, in their order.
#[track_caller]
fn ns(v: &Value) -> Vec<i64> {
    let l = v["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{v}"));
    l.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect()
}

fn places(v: &Value) -> Vec<(&str, i64)> {
    let l = v["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{v}"));
    l.iter().map(|h| (h["_index"].as_str().unwrap(), h["_source"]["n"].as_i64().unwrap())).collect()
}

fn search(t: &T, index: &str, b: Value) -> Value {
    t.ok("POST", &format!("/{index}/_search"), b)
}

fn state<'a>(v: &'a Value, cluster: &str) -> &'a str {
    v["_clusters"]["details"][cluster]["status"].as_str().unwrap_or_else(|| panic!("{v}"))
}

/// The same questions about indices of which one is here and one there, and about two that are here.
#[test]
fn as_if_they_were_here() {
    let far = T::new();
    let near = knows(&at("r1", &far, ""), |_| {});
    let one = T::new();
    write(&near, "a", &docs(0, 40));
    write(&far, "b", &docs(30, 40));
    write(&one, "a", &docs(0, 40));
    write(&one, "b", &docs(30, 40));
    let strip = |mut v: Value| {
        for k in ["took", "_clusters", "_scroll_id"] {
            v.as_object_mut().unwrap().shift_remove(k);
        }
        let s = v.to_string().replace("r1:b", "b");
        serde_json::from_str::<Value>(&s).unwrap()
    };
    let color = json!({"match": {"text": "red"}});
    let by_n = json!([{"n": "desc"}, "_index"]);
    for b in [
        json!({"size": 100}),
        json!({"size": 100, "query": color, "sort": by_n}),
        json!({"size": 7, "from": 5, "query": color, "track_scores": true, "sort": by_n}),
        json!({"size": 30, "query": {"range": {"n": {"gte": 25, "lt": 45}}}, "sort": by_n, "search_after": [40, "a"]}),
        json!({"size": 3, "query": color, "highlight": {"fields": {"text": {}}}, "fields": ["g"], "_source": ["n"],
            "explain": false, "version": true, "seq_no_primary_term": true, "sort": by_n}),
        json!({"size": 50, "collapse": {"field": "g", "inner_hits": {"name": "x", "size": 2, "sort": by_n}}, "sort": by_n}),
        json!({"size": 5, "query": color, "post_filter": {"term": {"g": 1}}, "sort": by_n,
            "script_fields": {"twice": {"script": "doc['n'].value * 2"}}}),
        json!({"size": 0, "aggs": {
            "g": {"terms": {"field": "g"}, "aggs": {"top": {"top_hits": {"size": 2, "sort": by_n}}, "m": {"avg": {"field": "n"}}}},
            "i": {"terms": {"field": "_index"}},
            "p": {"percentiles": {"field": "n"}},
            "s": {"significant_text": {"field": "text", "min_doc_count": 2}},
            "all": {"global": {}, "aggs": {"n": {"cardinality": {"field": "n"}}}}}, "query": color}),
        json!({"suggest": {"s": {"text": "rad fux", "term": {"field": "text"}}}}),
        json!({"size": 4, "runtime_mappings": {"r": {"type": "long", "script": "emit(doc['n'].value % 7)"}},
            "sort": [{"r": "desc"}, {"n": "asc"}, "_index"], "fields": ["r"]}),
        json!({"size": 3, "query": {"terms": {"_index": ["b", "r1:b"]}}, "sort": by_n}),
        json!({"query": {"nonsense": {}}}),
        json!({"query": {"match": {"g": "word"}}}),
    ] {
        let (st, v) = near.req("POST", "/a,r1:b/_search", b.clone());
        let (st1, v1) = one.req("POST", "/a,b/_search", b.clone());
        assert_eq!(st, st1, "{b}: {v}");
        assert_eq!(strip(v), strip(v1), "{b}");
    }
    // Pages of both kinds, and how it is told where they come from.
    let pages = |t: &T, index: &str| {
        let b = json!({"size": 9, "query": {"match": {"text": "fox"}}, "sort": by_n});
        let mut v = t.ok("POST", &format!("/{index}/_search?scroll=1m"), b);
        let mut all = vec![];
        while !ns(&v).is_empty() {
            all.extend(ns(&v));
            v = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": v["_scroll_id"]}));
        }
        all
    };
    let all = pages(&one, "a,b");
    assert_eq!(all.len(), 80);
    assert_eq!(pages(&near, "a,r1:b"), all);
    let id = near.ok("POST", "/a,r1:b/_pit?keep_alive=1m", Value::Null)["id"].clone();
    write(&far, "b", &docs(1000, 5));
    let (mut found, mut after) = (vec![], None);
    loop {
        let mut b = json!({"size": 13, "sort": by_n, "pit": {"id": id, "keep_alive": "1m"}});
        if let Some(a) = after {
            b["search_after"] = a;
        }
        let v = near.ok("POST", "/_search", b);
        let l = ns(&v);
        if l.is_empty() {
            break;
        }
        after = Some(v["hits"]["hits"][l.len() - 1]["sort"].clone());
        found.extend(l);
    }
    assert_eq!(found, all);
    near.ok("DELETE", "/_pit", json!({ "id": id }));
    assert_eq!(near.ok("GET", "/a,r1:b/_count", Value::Null)["count"], 85);
}

#[test]
fn what_else_reaches_them() {
    let far = T::new();
    let near = knows(&at("r1", &far, ""), |_| {});
    near.bulk("a", &docs(0, 3));
    far.bulk("b", &docs(10, 3));
    far.bulk("c", &[json!({"n": 20, "own": "x"})]);
    far.ok(
        "POST",
        "/_aliases",
        json!({"actions": [
        {"add": {"index": "b", "alias": "some", "filter": {"range": {"n": {"gte": 11}}}}}]}),
    );
    assert_eq!(near.ok("GET", "/_remote/info", Value::Null)["r1"]["connected"], true);
    let v = search(&near, "a,r1:b,r1:c", json!({"sort": ["n"]}));
    assert_eq!(
        places(&v),
        [("a", 0), ("a", 1), ("a", 2), ("r1:b", 10), ("r1:b", 11), ("r1:b", 12), ("r1:c", 20)]
    );
    let c = &v["_clusters"];
    assert_eq!((&c["total"], &c["successful"], &c["skipped"]), (&json!(2), &json!(2), &json!(0)), "{v}");
    assert_eq!(c["details"]["r1"]["indices"], "b,c");
    assert_eq!(c["details"]["r1"]["_shards"]["total"], 2);
    // Without another cluster nothing is told about them.
    assert_eq!(search(&near, "a", json!({}))["_clusters"], Value::Null);
    let only = |i: &str| ns(&search(&near, i, json!({"sort": ["n"]})));
    assert_eq!(only("r1:some"), [11, 12]);
    assert_eq!(only("*:c"), [20]);
    assert_eq!(only("r1:*,-r1:*"), [0i64; 0]);
    assert_eq!(only("r1:*,r1:-b"), [20]);
    assert_eq!(only("a,r1:nothing*"), [0, 1, 2]);
    let l: String = [
        json!({"index": "r1:b"}),
        json!({"size": 1, "sort": ["n"]}),
        json!({"index": "a"}),
        json!({"size": 1, "sort": ["n"]}),
    ]
    .iter()
    .map(|l| format!("{l}\n"))
    .collect();
    let v = near.ok("POST", "/_msearch", json!(l));
    assert_eq!((ns(&v["responses"][0]), ns(&v["responses"][1])), (vec![10], vec![0]));
    let v = near.ok("POST", "/a,r1:b/_async_search?wait_for_completion_timeout=10s", json!({"sort": ["n"]}));
    assert_eq!(ns(&v["response"]), [0, 1, 2, 10, 11, 12]);
    let v = near.ok("GET", "/a,r1:c/_field_caps?fields=n,own", Value::Null);
    assert_eq!((&v["indices"], v["fields"]["own"].is_object()), (&json!(["a", "r1:c"]), true), "{v}");
    let v = near.ok("GET", "/_resolve/index/a,r1:s*", Value::Null);
    assert_eq!((&v["indices"][0]["name"], &v["aliases"][0]["name"]), (&json!("a"), &json!("r1:some")), "{v}");
    let l = v["aliases"][0]["indices"].as_array().unwrap();
    assert!(!l.is_empty() && l.iter().all(|i| !i.as_str().unwrap().contains(':')), "{v}");
    let v = near.ok("GET", "/_resolve/cluster/none,r1:b", Value::Null);
    assert_eq!((&v["(local)"]["version"], &v["r1"]["matching_indices"]), (&Value::Null, &json!(true)), "{v}");
    let b = json!({"fields": ["_index", "_id", "_version", "_tier", "_i*"], "size": 1, "sort": ["n"]});
    let v = near.ok("POST", "/r1:b/_search", b)["hits"]["hits"][0].take();
    let shown = json!({"_index": ["r1:b"], "_id": [v["_id"]], "_version": [1], "_tier": ["data_content"]});
    assert_eq!(v["fields"], shown);
    let sql = |q: &str| near.ok("POST", "/_sql", json!({ "query": q }))["rows"].clone();
    assert_eq!(sql("SELECT n FROM \"a,r1:b\" WHERE n > 1 ORDER BY n"), json!([[2], [10], [11], [12]]));
    assert_eq!(sql("SELECT SUM(n) FROM r1:\"b\""), json!([[33]]));
    let esql = |q: &str| near.ok("POST", "/_query", json!({ "query": q }))["values"].clone();
    assert_eq!(
        esql("FROM a,r1:b METADATA _index | STATS s = SUM(n) BY _index | SORT _index | KEEP _index, s"),
        json!([["a", 3], ["r1:b", 33]])
    );
    let v = near.ok("POST", "/a,r1:b/_terms_enum", json!({"field": "text.keyword", "string": "blue"}));
    assert_eq!(v["terms"], json!(["blue fox 1", "blue fox 10"]), "{v}");
    near.ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": ["r1:b", "r1:c"]}, "dest": {"index": "copy"}}),
    );
    assert_eq!(only("copy"), [10, 11, 12, 20]);
    // A field that is added there is known here at once.
    far.bulk("c", &[json!({"n": 21, "new": 5})]);
    assert_eq!(ns(&search(&near, "r1:c", json!({"query": {"range": {"new": {"gt": 4}}}}))), [21]);
}

/// What can only be done with the indices of this cluster.
#[test]
fn what_does_not_reach_them() {
    let far = T::new();
    let near = knows(&at("r1", &far, ""), |_| {});
    far.bulk("b", &docs(0, 3));
    let text =
        "Cross-cluster calls are not supported in this context but remote indices were requested: [r1:b]";
    for (m, p, b) in [
        ("GET", "/r1:b/_doc/1", Value::Null),
        ("GET", "/r1:b", Value::Null),
        ("GET", "/r1:b/_mapping", Value::Null),
        ("GET", "/r1:b/_settings", Value::Null),
        ("GET", "/r1:b/_stats", Value::Null),
        ("POST", "/r1:b/_refresh", Value::Null),
        ("DELETE", "/r1:b", Value::Null),
        ("POST", "/r1:b/_delete_by_query", json!({"query": {"match_all": {}}})),
        ("POST", "/r1:b/_update_by_query", json!({"query": {"match_all": {}}})),
        ("GET", "/r1:b/_validate/query", Value::Null),
        ("GET", "/_cat/indices/r1:b", Value::Null),
    ] {
        let (st, v) = near.req(m, p, b);
        assert_eq!((st, &v["error"]["reason"]), (400, &json!(text)), "{m} {p}: {v}");
    }
    for (m, p) in [("PUT", "/r1:b"), ("PUT", "/r1:b/_doc/1"), ("POST", "/r1:new/_doc")] {
        let (st, v) = near.req(m, p, if p == "/r1:b" { Value::Null } else { json!({"a": 1}) });
        assert_eq!((st, &v["error"]["type"]), (400, &json!("invalid_index_name_exception")), "{m} {p}: {v}");
    }
    let b = format!("{}\n{}\n", json!({"index": {"_index": "r1:b"}}), json!({"n": 1}));
    let v = near.ok("POST", "/_bulk", json!(b));
    assert_eq!(v["items"][0]["index"]["status"], 400, "{v}");
    let (st, v) = near.req("GET", "/other:b/_search", Value::Null);
    assert_eq!((st, &v["error"]["type"]), (404, &json!("no_such_remote_cluster_exception")), "{v}");
    assert_eq!(far.ok("GET", "/b/_count", Value::Null)["count"], 3);
}

#[test]
fn clusters_that_are_gone() {
    let mut far = T::new();
    let nobody = free_port();
    let more = format!(
        "[remote.gone]\nurl = \"http://127.0.0.1:{nobody}\"\n\
         [remote.must]\nurl = [\"http://127.0.0.1:{nobody}\"]\nskip_unavailable = false\n"
    );
    let near = knows(&(at("r1", &far, "") + &more), |_| {});
    near.bulk("a", &docs(0, 20));
    far.bulk("b", &docs(20, 20));
    let v = search(&near, "a,gone:x,r1:b", json!({"size": 50}));
    assert_eq!(ns(&v).len(), 40);
    assert_eq!(
        (state(&v, "gone"), state(&v, "r1"), state(&v, "(local)")),
        ("skipped", "successful", "successful")
    );
    let why = &v["_clusters"]["details"]["gone"]["failures"][0]["reason"];
    // Nobody is told where it is.
    assert_eq!(why["reason"], "Unable to connect to [gone]");
    assert_eq!(v["_shards"], json!({"total": 2, "successful": 2, "skipped": 0, "failed": 0}));
    let v = search(&near, "gone:x", json!({}));
    assert_eq!((v["hits"]["total"]["value"].as_i64(), state(&v, "gone")), (Some(0), "skipped"));
    let (st, v) = near.req("POST", "/a,must:x/_search", json!({}));
    assert_eq!((st, &v["error"]["type"]), (500, &json!("connect_transport_exception")), "{v}");
    let v = near.ok("GET", "/a,gone:x/_field_caps?fields=n", Value::Null);
    assert_eq!((&v["failed_indices"], &v["failures"][0]["indices"]), (&json!(1), &json!(["gone:x"])), "{v}");
    let v = near.ok("GET", "/a,gone:x/_count", Value::Null);
    assert_eq!((&v["count"], state(&v, "gone")), (&json!(20), "skipped"));
    // Something would be missing without a word.
    for (p, b) in [
        ("/_sql", json!({"query": "SELECT COUNT(*) FROM \"a,gone:x\""})),
        ("/_query", json!({"query": "FROM a,gone:x"})),
        ("/_reindex", json!({"source": {"index": "a,gone:x"}, "dest": {"index": "c"}})),
    ] {
        let (st, v) = near.req("POST", p, b);
        assert_eq!((st, &v["error"]["type"]), (500, &json!("connect_transport_exception")), "{p}: {v}");
    }
    // One that is not there while it is needed again.
    let v = near.ok("POST", "/a,r1:b/_search?scroll=1m", json!({"size": 25, "sort": ["n"]}));
    let scroll = json!({"scroll": "1m", "scroll_id": v["_scroll_id"]});
    let pit = near.ok("POST", "/a,r1:b/_pit?keep_alive=1m", Value::Null)["id"].clone();
    far.stop();
    let (st, v) = near.req("POST", "/_search/scroll", scroll);
    assert!(st >= 500, "{v}");
    let (st, v) = near.req("POST", "/_search", json!({"size": 50, "pit": {"id": pit}}));
    // Those of the other index are there, and it is told that some are missing.
    assert!(st >= 500 || v["_shards"]["failed"] == 1 && ns(&v).len() == 20, "{st} {v}");
    let v = search(&near, "a,r1:b", json!({"size": 50}));
    assert_eq!((ns(&v).len(), state(&v, "r1")), (20, "skipped"));
}

/// Two servers with users.
fn guarded() -> (T, T, String) {
    let d = dir();
    let mut cfg = config(&d);
    with_root(&mut cfg);
    let mut far = T::with(cfg, d);
    far.auth = basic("root");
    far.bulk("open", &docs(0, 10));
    far.bulk("half", &docs(10, 10));
    far.bulk("shut", &docs(20, 10));
    let key = |names: Value, privileges: Value, q: Value| {
        let mut i = json!({"names": names, "privileges": privileges});
        if !q.is_null() {
            i["query"] = q;
        }
        i
    };
    let make = |indices: Value| {
        let b = json!({"name": "ccs", "role_descriptors": {"r": {"indices": indices}}});
        far.ok("POST", "/_security/api_key", b)["encoded"].as_str().unwrap().to_string()
    };
    let both = json!(["read", "read_cross_cluster", "view_index_metadata"]);
    let good = make(json!([
        key(json!(["open"]), both.clone(), Value::Null),
        key(json!(["half"]), both, json!({"range": {"n": {"gte": 15}}})),
    ]));
    let local = make(json!([key(json!(["open", "half"]), json!(["read"]), Value::Null)]));
    let l =
        at("r1", &far, &format!("api_key = \"{good}\"")) + &at("no", &far, &format!("api_key = \"{local}\""));
    let mut near = knows(&(l + &at("nobody", &far, "")), with_root);
    near.auth = basic("root");
    near.bulk("a", &docs(100, 5));
    (far, near, good)
}

fn person(t: &T, name: &str, role: Value) {
    t.ok("PUT", &format!("/_security/role/{name}"), role);
    t.ok("PUT", &format!("/_security/user/{name}"), json!({"password": PW, "roles": [name]}));
}

/// What the key may do there and what the roles here allow are both needed.
#[test]
fn rights_on_both_sides() {
    let (_far, mut near, _) = guarded();
    let all = json!({"size": 100, "sort": ["n"]});
    let v = search(&near, "r1:*", all.clone());
    assert_eq!(ns(&v), (0..10).chain(15..20).collect::<Vec<_>>());
    let v = search(&near, "r1:shut", all.clone());
    assert_eq!((ns(&v).len(), state(&v, "r1")), (0, "skipped"));
    // This key is only for those who come to that cluster themselves, and nobody comes without one.
    for c in ["no", "nobody"] {
        let v = search(&near, &format!("a,{c}:open"), all.clone());
        assert_eq!((ns(&v).len(), state(&v, c)), (5, "skipped"), "{v}");
    }
    let remote = |clusters: Value, names: Value, q: Value| {
        let mut i =
            json!({"clusters": clusters, "names": names, "privileges": ["read", "read_cross_cluster"]});
        if !q.is_null() {
            i["query"] = q;
        }
        i
    };
    let a = json!([{"names": ["a"], "privileges": ["read"]}]);
    person(&near, "none", json!({"indices": a}));
    // Rights for local indices, whatever they are called, say nothing about those of others.
    person(&near, "wide", json!({"indices": [{"names": ["*"], "privileges": ["all"]}]}));
    person(
        &near,
        "some",
        json!({"indices": a, "remote_indices": [remote(json!(["r*"]), json!(["open"]), json!({"term": {"g": 1}}))]}),
    );
    person(
        &near,
        "half",
        json!({"remote_indices": [remote(json!(["r1"]), json!(["ha*"]), json!({"range": {"n": {"lt": 17}}}))]}),
    );
    person(&near, "other", json!({"remote_indices": [remote(json!(["x*"]), json!(["*"]), Value::Null)]}));
    let mut find =
        |who: &str, i: &str| by(&mut near, who, |t| t.req("POST", &format!("/{i}/_search"), all.clone()));
    for who in ["none", "wide"] {
        let (st, v) = find(who, "a,r1:open");
        assert_eq!((st, ns(&v), state(&v, "r1")), (200, (100..105).collect(), "skipped"), "{who}");
        assert_eq!(v["_clusters"]["details"]["r1"]["failures"][0]["reason"]["type"], "security_exception");
    }
    assert_eq!(ns(&find("some", "r1:*").1), [1, 5, 9]);
    assert_eq!(ns(&find("some", "a,r1:open").1), [1, 5, 9, 100, 101, 102, 103, 104]);
    assert_eq!(ns(&find("half", "r1:*").1), [15, 16]);
    let (_, v) = find("other", "r1:*");
    assert_eq!((ns(&v).len(), state(&v, "r1")), (0, "skipped"));
    // Whatever shows something of the others shows nothing of what is hidden.
    let ask = |t: &mut T, who: &str, p: &str, b: Value| by(t, who, |t| t.req("POST", p, b));
    let (_, v) = ask(&mut near, "some", "/r1:open/_count", Value::Null);
    assert_eq!(v["count"], 3, "{v}");
    let (_, v) = ask(
        &mut near,
        "some",
        "/r1:open/_search",
        json!({"size": 0, "aggs": {"g": {"terms": {"field": "g"}},
        "a": {"global": {}, "aggs": {"m": {"max": {"field": "n"}}}}}}),
    );
    assert_eq!(v["aggregations"]["g"]["buckets"], json!([{"key": 1, "doc_count": 3}]), "{v}");
    assert_eq!(v["aggregations"]["a"]["m"]["value"], 9.0);
    let (_, v) = ask(&mut near, "some", "/_sql", json!({"query": "SELECT SUM(n) FROM \"r1:open\""}));
    assert_eq!(v["rows"], json!([[15]]), "{v}");
    let (_, v) = ask(&mut near, "some", "/_query", json!({"query": "FROM r1:open | STATS c = COUNT(*)"}));
    assert_eq!(v["values"], json!([[3]]), "{v}");
    let (st, v) = ask(
        &mut near,
        "some",
        "/r1:open/_search",
        json!({"suggest": {"s": {"text": "rad", "term": {"field": "text"}}}}),
    );
    assert!(st == 400 || state(&v, "r1") == "skipped", "{v}");
    let (st, _) = ask(&mut near, "none", "/_sql", json!({"query": "SELECT * FROM \"r1:open\""}));
    assert_eq!(st, 403);
}

fn letter(ask: Ask) -> Vec<u8> {
    let l = postcard::to_stdvec(&Letter { name: "test".into(), ask }).unwrap();
    [vec![1], pack(l)].concat()
}

/// Somebody who has a key and writes the questions by hand.
#[test]
fn questions_that_are_made_up() {
    let (mut far, _near, key) = guarded();
    let ways = remotes(&(at("k", &far, &format!("api_key = \"{key}\"")) + &at("nobody", &far, "")));
    let l = Remote::all(&ways);
    let (own, nobody): (&Arc<Remote>, &Arc<Remote>) = (&l[0], &l[1]);
    let find = |expr: &str| Find {
        name: "k".into(),
        expr: expr.into(),
        lenient: true,
        hidden: true,
        fields: false,
        roles: None,
    };
    let send = |r: &Remote, path: &str, ask: Ask| {
        let (_, b) = r.send(None, path, &letter(ask))?;
        let b = pudu::cluster::wire::unpack_most(&b, 1 << 20).unwrap();
        Ok::<Said, pudu::error::EsError>(postcard::from_bytes(&b).unwrap())
    };
    for ask in [Ask::Hello, Ask::Find(find("*")), Ask::Halt] {
        assert_eq!(send(nobody, PATH, ask).err().unwrap().status, 403);
    }
    let Said::There(l) = send(own, PATH, Ask::Find(find("*"))).unwrap() else { panic!() };
    let mut names: Vec<&str> = l.iter().map(|t| t.name.as_str()).collect();
    names.sort();
    assert_eq!(names, ["half", "open"]);
    let uuid = |n: &str| l.iter().find(|t| t.name == n).unwrap().uuid.clone();
    let half = vec![(0, uuid("half"))];
    let search = |body: Value| Wish::Search { body: body.to_string(), now: 0, near: vec![], show: true };
    let begin = |parts, wish| Ask::Begin { find: find("*"), parts, keep: 60_000, wish };
    // Limits that are not those of the key do not count.
    let q = json!({"query": {"pudu_only": {"indices": {"k:half": null, "*": null}, "query": {"match_all": {}}}}, "size": 50});
    let Said::Found(Some(id), Found::Search(f, docs, texts), _) =
        send(own, PATH, begin(half.clone(), search(q))).unwrap()
    else {
        panic!()
    };
    assert_eq!((f.hits.len(), docs, texts.len()), (5, 5, 5));
    // An index that is not allowed cannot be named, not even by its number.
    far.auth = basic("root");
    let s = far.ok("GET", "/shut/_settings", Value::Null);
    let shut = vec![(0, s["shut"]["settings"]["index"]["uuid"].as_str().unwrap().to_string())];
    let Said::Found(_, Found::Search(f2, ..), _) = send(own, PATH, begin(shut, search(json!({})))).unwrap()
    else {
        panic!()
    };
    assert_eq!(f2.hits.len(), 0);
    // Places of documents that are hidden, or of none at all.
    let go =
        |wish| send(own, &format!("{PATH}/{}", pudu::api::url_encode(&id)), Ask::Go { keep: 60_000, wish });
    let hits = |doc: u32, segment: u32, index: usize| {
        let mut h = f.hits[0].clone();
        (h.addr.doc_id, h.addr.segment_ord, h.index) = (doc, segment, index);
        vec![h]
    };
    let show = |hits| Wish::Show { body: "{}".into(), now: 0, top: None, hits };
    assert!(matches!(go(show(f.hits.clone())), Ok(Said::Found(_, Found::Texts(l), _)) if l.len() == 5));
    let seen: Vec<_> = f.hits.iter().map(|h| (h.addr.segment_ord, h.addr.doc_id)).collect();
    let mut refused = 0;
    for doc in (0..12).chain([u32::MAX - 1, u32::MAX]) {
        for (segment, index) in [(0, 0), (1, 0), (77, 0), (u32::MAX, 0), (0, 1), (0, usize::MAX)] {
            let known = index == 0 && seen.contains(&(segment, doc));
            let h = hits(doc, segment, index);
            let read = Wish::Read(vec![(index, h[0].addr)]);
            for wish in [show(h), read] {
                let r = go(wish);
                assert_eq!(r.is_ok(), known, "{segment} {doc} {index}");
                refused += usize::from(r.is_err());
            }
        }
    }
    assert!(refused > 100);
    // What was opened by one user is nothing for another one, and a plan cannot be made to nest.
    let e = go(Wish::Table("[".repeat(100_000), "{}".into())).err().unwrap();
    assert!(e.status < 500, "{e}");
    let deep = format!("{}{}", "{\"bool\":{\"must\":".repeat(5000), "}}".repeat(5000));
    let e = go(Wish::Count(deep, "null".into(), 0)).err().unwrap();
    assert!(e.status < 500, "{e}");
    // Garbage of all kinds.
    let good = letter(begin(half, search(json!({"size": 1}))));
    let mut x = 7u32;
    for n in 0..300 {
        let mut b = good.clone();
        for _ in 0..1 + n % 4 {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            let at = x as usize / 7 % b.len();
            b[at] ^= 1 << (x >> 16 & 7);
        }
        b.truncate(if n % 5 == 0 { x as usize % b.len() } else { b.len() });
        if let Err(e) = own.send(None, PATH, &b) {
            assert!(e.status < 500, "{e}");
        }
    }
    assert!(send(own, PATH, Ask::Hello).is_ok());
}

/// Indices that are divided over several nodes, there and here.
#[test]
fn divided_ones() {
    let there = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    there[0].ok("PUT", "/b", json!({"settings": {"number_of_shards": 3}}));
    there[1].bulk("b", &docs(0, 300));
    there[1].bulk("c", &docs(300, 20));
    let url = there.urls.values().map(|u| format!("\"{u}\"")).collect::<Vec<_>>().join(", ");
    let near = knows(&format!("[remote.r1]\nurl = [{url}]\n"), |_| {});
    near.bulk("a", &docs(320, 30));
    let v = search(&near, "a,r1:*", json!({"size": 1000, "sort": ["n"]}));
    assert_eq!(ns(&v), (0..350).collect::<Vec<_>>());
    let parts = v["_clusters"]["details"]["r1"]["_shards"]["total"].as_i64().unwrap();
    assert!(parts >= 4, "{}", v["_clusters"]);
    let b = json!({"size": 4, "query": {"match": {"text": "blue"}}, "sort": [{"n": "desc"}], "aggs": {
        "g": {"terms": {"field": "g"}, "aggs": {"t": {"top_hits": {"size": 1, "sort": [{"n": "desc"}]}}}}}});
    let v = search(&near, "a,r1:*", b);
    assert_eq!(ns(&v), [349, 346, 343, 340]);
    assert_eq!(v["hits"]["total"]["value"], 117);
    let g = v["aggregations"]["g"]["buckets"].as_array().unwrap();
    assert_eq!(g.iter().map(|b| b["doc_count"].as_i64().unwrap()).sum::<i64>(), 117);
    assert_eq!(ns(&g[0]["t"]).len(), 1);
    let mut v = near.ok("POST", "/a,r1:b/_search?scroll=1m", json!({"size": 50, "sort": [{"n": "desc"}]}));
    let mut all = vec![];
    while !ns(&v).is_empty() {
        all.extend(ns(&v));
        v = near.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": v["_scroll_id"]}));
    }
    assert_eq!(all, (320..350).rev().chain((0..300).rev()).collect::<Vec<_>>());
    let v = near.ok("POST", "/_query", json!({"query": "FROM a,r1:b | STATS s = SUM(n), c = COUNT(*)"}));
    assert_eq!(v["values"], json!([[(0..300).sum::<i64>() + (320..350).sum::<i64>(), 330]]));
    // One node less makes no difference: another one answers.
    let mut there = there;
    there.stop(0);
    wait("the others to answer", || {
        let (st, v) = near.req("POST", "/r1:b/_search", json!({"size": 1000, "sort": ["n"]}));
        st == 200 && v["_shards"]["failed"] == 0 && v["hits"]["total"]["value"] == 300
    });
}

/// Each of them asks the other one, with more searches than either does at once.
#[test]
fn clusters_that_ask_each_other() {
    let ports = [free_port(), free_port()];
    let start = |n: usize| {
        let d = dir();
        let l = format!("[remote.o]\nurl = \"http://127.0.0.1:{}\"\ntimeout_secs = 60\n", ports[1 - n]);
        let cfg =
            Config { listen: format!("127.0.0.1:{}", ports[n]), remote: remotes(&l).remote, ..config(&d) };
        T::with(cfg, d)
    };
    let l = [start(0), start(1)];
    l.iter().for_each(|t| t.bulk("a", &docs(0, 200)));
    let begin = Instant::now();
    std::thread::scope(|s| {
        for t in &l {
            for _ in 0..100 {
                s.spawn(move || {
                    let v = search(t, "a,o:a", json!({"size": 0, "aggs": {"m": {"sum": {"field": "n"}}}}));
                    assert_eq!(v["hits"]["total"]["value"], 400, "{v}");
                });
            }
        }
    });
    assert!(begin.elapsed() < Duration::from_secs(40), "{:?}", begin.elapsed());
}

/// A search that nobody waits for any more stops there too.
#[test]
fn searches_that_are_given_up() {
    let far = T::new();
    let near = knows(&at("r1", &far, ""), |_| {});
    far.bulk("b", &(0..3000).map(|n| json!({ "n": n })).collect::<Vec<_>>());
    let wait_a_bit = "int x = 0; for (int i = 0; i < 12000; i++) { x += i % 7 } return x >= 0";
    let b = json!({"query": {"script": {"script": wait_a_bit}}, "timeout": "300ms"});
    let begin = Instant::now();
    let v = search(&near, "r1:b", b);
    assert_eq!(v["timed_out"], true, "{v}");
    assert!(begin.elapsed() < Duration::from_secs(8), "{:?}", begin.elapsed());
    let busy = || {
        let v = far.ok("GET", "/_nodes/stats", Value::Null);
        let l = v["nodes"].as_object().unwrap();
        l.values().filter_map(|n| n["indices"]["search"]["query_current"].as_i64()).sum::<i64>()
    };
    let b = json!({"query": {"script": {"script": wait_a_bit}}}).to_string();
    let mut s = TcpStream::connect(near.addr).unwrap();
    let h = "Content-Type: application/json\r\n";
    write!(
        s,
        "POST /r1:b/_search HTTP/1.1\r\nHost: {}\r\n{h}Content-Length: {}\r\n\r\n{b}",
        near.addr,
        b.len()
    )
    .unwrap();
    wait("the other cluster to begin", || busy() > 0);
    drop(s);
    let begin = Instant::now();
    wait("the other cluster to stop", || busy() == 0);
    assert!(begin.elapsed() < Duration::from_secs(5), "{:?}", begin.elapsed());
}

#[test]
fn over_https() {
    let pem = |f: &str| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/tls").join(f);
    let trust = |identity| ClientTls { ca: Some(pem("ca.pem")), insecure: false, identity };
    let own = (pem("client.pem"), pem("client.key"));
    for asks in [false, true] {
        let d = dir();
        let client_ca = asks.then(|| pem("ca.pem"));
        let tls = Tls { cert: Some(pem("server.pem")), key: Some(pem("server.key")), client_ca };
        let far = T::with(Config { tls, ..config(&d) }, d);
        let url = format!("https://localhost:{}", far.addr.port());
        let http = Http::new(&trust(Some(own.clone())), Duration::from_secs(5)).unwrap();
        let json = [("content-type", "application/json")];
        let r = http.send("PUT", &format!("{url}/b/_doc/1?refresh=true"), &json, br#"{"n": 7}"#).unwrap();
        assert_eq!(r.status, 201);
        let remotes = format!(
            "[remote.r1]\nurl = \"{url}\"\nca = \"{}\"\n[remote.any]\nurl = \"{url}\"\ninsecure = true\n\
             [remote.wary]\nurl = \"{url}\"\n",
            pem("ca.pem").display()
        );
        // If the other one asks for a certificate, that of this server is shown.
        let mut near = knows(&remotes, |_| {});
        if asks {
            let v = search(&near, "r1:b", json!({}));
            assert_eq!((ns(&v).len(), state(&v, "r1")), (0, "skipped"));
            near = knows(&remotes, |c| {
                c.tls = Tls { cert: Some(own.0.clone()), key: Some(own.1.clone()), client_ca: None }
            });
        }
        let ask = |i: &str| {
            let b = json!({"seq_no_primary_term": true}).to_string();
            if !asks {
                return search(&near, i, json!({}));
            }
            let u = format!("https://localhost:{}/{i}/_search", near.addr.port());
            let http = Http::new(&ClientTls { insecure: true, ..Default::default() }, Duration::from_secs(5));
            let r = http.unwrap().send("POST", &u, &json, b.as_bytes()).unwrap();
            serde_json::from_slice(&r.body).unwrap()
        };
        for r in ["r1", "any"] {
            assert_eq!(ns(&ask(&format!("{r}:b"))), [7], "{r}");
        }
        let v = ask("wary:b");
        assert_eq!((ns(&v).len(), state(&v, "wary")), (0, "skipped"), "a certificate nobody vouches for");
    }
}
