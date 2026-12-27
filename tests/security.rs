//! Who may do what, and see what.

mod common;

use std::time::Duration;

use common::nodes::Nodes;
use common::*;
use pudu::config::{Audit, Config, User, Watch};
use serde_json::{json, Value};

const PW: &str = "pass-word:1";

/// Somebody who uses a server.
struct As<'a>(&'a T, String);

impl As<'_> {
    fn raw(&self, m: &str, p: &str, b: Value) -> (u16, String) {
        let b = match b {
            Value::Null => String::new(),
            Value::String(s) => s,
            v => v.to_string(),
        };
        let h = format!("Authorization: {}\r\nContent-Type: application/json\r\n", self.1);
        let (st, _, b) = self.0.raw(m, p, &b, &h);
        (st, b)
    }

    fn req(&self, m: &str, p: &str, b: Value) -> (u16, Value) {
        let (st, b) = self.raw(m, p, b);
        (st, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    #[track_caller]
    fn ok(&self, m: &str, p: &str, b: Value) -> Value {
        let (st, v) = self.req(m, p, b);
        assert!(st < 300, "{m} {p}: {st} {v}");
        v
    }

    #[track_caller]
    fn no(&self, m: &str, p: &str, b: Value) {
        let (st, v) = self.req(m, p, b.clone());
        assert_eq!(st, 403, "{m} {p} {b}: {v}");
        assert_eq!(v["error"]["type"], "security_exception", "{v}");
    }

    /// The `n` of what a search finds.
    #[track_caller]
    fn find(&self, i: &str, b: Value) -> Vec<i64> {
        ns(&self.ok("POST", &format!("/{i}/_search"), b))
    }
}

fn ns(r: &Value) -> Vec<i64> {
    let l = r["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{r}"));
    let mut l: Vec<i64> = l.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect();
    l.sort();
    l
}

fn of<'a>(t: &'a T, user: &str) -> As<'a> {
    As(t, pudu::net::basic(user, PW))
}

fn with_root(cfg: &mut Config) {
    // Making one takes a while.
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let hash = HASH.get_or_init(|| pudu::auth::hash(PW).unwrap());
    cfg.auth.users = vec![User::new("root", hash.clone(), "admin")];
}

fn server(change: impl Fn(&mut Config)) -> T {
    let d = dir();
    let mut cfg = config(&d);
    with_root(&mut cfg);
    change(&mut cfg);
    T::with(cfg, d)
}

/// Makes a user with a role of the same name.
fn add(t: &T, name: &str, role: Value) {
    let root = of(t, "root");
    root.ok("PUT", &format!("/_security/role/{name}"), role);
    root.ok("PUT", &format!("/_security/user/{name}"), json!({"password": PW, "roles": [name]}));
}

fn can(names: &[&str], privileges: &[&str]) -> Value {
    json!({"indices": [{"names": names, "privileges": privileges}]})
}

fn keys(v: &Value) -> Vec<&str> {
    let mut l: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    l.sort();
    l
}

#[test]
fn roles_and_indices() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for i in ["logs-1", "logs-2", "secret"] {
        root.ok("POST", &format!("/{i}/_doc?refresh=true"), json!({"n": 1, "of": i}));
    }
    root.ok("PUT", "/logs-1/_alias/both", Value::Null);
    root.ok("PUT", "/secret/_alias/both", Value::Null);
    root.ok("PUT", "/secret/_alias/logs-alias", Value::Null);
    add(&t, "ann", can(&["logs-*"], &["read"]));
    let ann = of(&t, "ann");
    assert_eq!(ann.ok("GET", "/_security/_authenticate", Value::Null)["roles"], json!(["ann"]));
    // What is not named exactly is narrowed to what is allowed.
    for p in ["_search", "*/_search", "_all/_search", "logs-*/_search", "*,-nope/_search"] {
        let r = ann.raw("GET", &format!("/{p}"), Value::Null);
        assert!(r.0 == 200 && r.1.contains("logs-1") && r.1.contains("logs-2"), "{p}: {r:?}");
    }
    assert_eq!(ann.ok("GET", "/logs-1,logs-2/_count", Value::Null)["count"], 2);
    // An alias that somebody may read is worth as much as the index.
    assert_eq!(ann.ok("GET", "/logs-alias/_count", Value::Null)["count"], 1);
    for p in ["secret/_search", "logs-1,secret/_search", "both/_search", "secret/_count", "nope/_search"] {
        ann.no("GET", &format!("/{p}"), Value::Null);
    }
    for p in [
        "%3Csecret%3E",
        "logs-1%2Csecret",
        "%3Csec%7Bnow%2Fd%7Bret%7D%7D%3E,secret",
        "logs-*,secret",
        "*,secret",
    ] {
        let (st, v) = ann.raw("GET", &format!("/{p}/_search"), Value::Null);
        assert!(matches!(st, 400 | 403), "{p}: {st} {v}");
    }
    let r = ann.ok("GET", "/secret,logs-1/_search?ignore_unavailable=true", Value::Null);
    assert_eq!(r["hits"]["total"]["value"], 1);
    let id = root.ok("GET", "/secret/_search", Value::Null)["hits"]["hits"][0]["_id"].clone();
    let id = id.as_str().unwrap();
    for p in ["_doc", "_source"] {
        ann.no("GET", &format!("/secret/{p}/{id}"), Value::Null);
        assert_eq!(ann.raw("HEAD", &format!("/secret/{p}/{id}"), Value::Null).0, 403);
    }
    // One part of a request that asks for many.
    let r = ann.ok("POST", "/_mget", json!({"docs": [{"_index": "secret", "_id": id}]}));
    assert!(
        r["docs"][0].get("_source").is_none() && r["docs"][0]["error"]["type"] == "security_exception",
        "{r}"
    );
    let r = ann.ok(
        "POST",
        "/_msearch",
        json!("{\"index\":\"secret\"}\n{}\n{\"index\":\"logs-1\"}\n{}\n{}\n{\"size\":9}\n"),
    );
    assert_eq!((&r["responses"][0]["status"], ns(&r["responses"][1])), (&json!(403), vec![1]));
    assert_eq!(r["responses"][2]["hits"]["total"]["value"], 3, "{r}");
    let made = json!({"source": {"size": "{{n}}"}, "params": {"n": 9}});
    assert_eq!(ns(&ann.ok("POST", "/logs-1/_search/template", made.clone())), [1]);
    ann.no("POST", "/secret/_search/template", made.clone());
    let l = format!("{{\"index\":\"secret\"}}\n{made}\n{{\"index\":\"logs-1\"}}\n{made}\n");
    let r = ann.ok("POST", "/_msearch/template", json!(l));
    assert_eq!((&r["responses"][0]["status"], ns(&r["responses"][1])), (&json!(403), vec![1]));
    ann.ok("POST", "/_render/template", made.clone());
    ann.no("POST", "/logs-1,secret/_async_search", json!({}));
    ann.no("POST", "/secret/_pit?keep_alive=1m", Value::Null);
    ann.no("GET", "/secret/_field_caps?fields=*", Value::Null);
    // Reading is not seeing how things are set up.
    for p in ["logs-1", "logs-1/_mapping", "logs-1/_settings", "logs-1/_stats", "logs-1/_alias"] {
        ann.no("GET", &format!("/{p}"), Value::Null);
    }
    for p in ["_mapping", "_alias", "_settings"] {
        assert_eq!(ann.ok("GET", &format!("/{p}"), Value::Null), json!({}), "{p}");
    }
    assert_eq!(ann.raw("GET", "/_cat/indices", Value::Null), (200, String::new()));
    let r = ann.raw("GET", "/_resolve/index/*", Value::Null).1;
    assert!(r.contains("logs-1") && !r.contains("name\":\"secret") && !r.contains("both"), "{r}");
    for (m, p) in [
        ("PUT", "/logs-3"),
        ("DELETE", "/logs-1"),
        ("POST", "/logs-1/_doc"),
        ("PUT", "/logs-1/_doc/1"),
        ("PUT", "/logs-1/_create/1"),
        ("POST", "/logs-1/_update/1"),
        ("DELETE", "/logs-1/_doc/1"),
        ("POST", "/logs-1/_delete_by_query"),
        ("POST", "/logs-1/_update_by_query"),
        ("PUT", "/logs-1/_mapping"),
        ("PUT", "/logs-1/_settings"),
        ("PUT", "/logs-1/_alias/logs-x"),
        ("POST", "/logs-1/_refresh"),
        ("POST", "/logs-1/_forcemerge"),
        ("POST", "/logs-1/_rollover"),
        ("PUT", "/_index_template/x"),
        ("PUT", "/_ingest/pipeline/x"),
        ("PUT", "/_ilm/policy/x"),
        ("PUT", "/_scripts/x"),
        ("POST", "/_scripts/painless/_execute"),
        ("PUT", "/_cluster/settings"),
        ("GET", "/_cluster/state"),
        ("GET", "/_nodes"),
        ("GET", "/_pudu/status"),
        ("PUT", "/_pudu/saved/dashboard/x"),
        ("GET", "/_pudu/alert"),
        ("PUT", "/_pudu/alert/x"),
        ("GET", "/_snapshot"),
        ("PUT", "/_snapshot/x"),
        ("PUT", "/_security/user/ann"),
        ("PUT", "/_security/role/ann"),
        ("GET", "/_security/user"),
        ("GET", "/_security/role/ann"),
        ("POST", "/_security/api_key"),
        ("PUT", "/_pudu/snapshots/_state/user/ann"),
    ] {
        ann.no(m, p, json!({"query": {"match_all": {}}}));
    }
    let r = ann.ok("POST", "/logs-9/_bulk", json!("{\"create\":{}}\n{\"n\":2}\n"));
    assert_eq!((&r["errors"], &r["items"][0]["create"]["status"]), (&json!(true), &json!(403)));
    assert_eq!(root.req("GET", "/logs-9", Value::Null).0, 404);

    // What is asked for in advance, as Kibana does.
    let r = ann.ok("POST", "/_security/user/_has_privileges", json!({
        "cluster": ["monitor"], "index": [{"names": ["logs-1", "secret"], "privileges": ["read", "write"]}]
    }));
    assert_eq!(r["has_all_requested"], false);
    assert_eq!(
        r["index"],
        json!({"logs-1": {"read": true, "write": false}, "secret": {"read": false, "write": false}})
    );

    // A role that changes does so at once.
    root.ok("PUT", "/_security/role/ann", can(&["secret"], &["read", "view_index_metadata", "monitor"]));
    ann.no("GET", "/logs-1/_search", Value::Null);
    assert_eq!(ann.ok("GET", "/secret/_count", Value::Null)["count"], 1);
    assert_eq!(keys(&ann.ok("GET", "/_mapping", Value::Null)), ["secret"]);
    // Only the aliases that they may know of.
    assert_eq!(ann.ok("GET", "/_alias", Value::Null)["secret"]["aliases"], json!({}));
    let l = ann.raw("GET", "/_cat/indices", Value::Null).1;
    assert!(l.contains("secret") && !l.contains("logs"), "{l}");
    root.ok("DELETE", "/_security/role/ann", Value::Null);
    ann.no("GET", "/secret/_search", Value::Null);
    ann.no("POST", "/_render/template", made);
    root.ok("PUT", "/_security/user/ann/_disable", Value::Null);
    assert_eq!(ann.req("GET", "/", Value::Null).0, 401);
    root.ok("PUT", "/_security/user/ann/_enable", Value::Null);
    assert_eq!(ann.req("GET", "/", Value::Null).0, 200);
    root.ok("DELETE", "/_security/user/ann", Value::Null);
    assert_eq!(ann.req("GET", "/", Value::Null).0, 401);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &str| std::fs::metadata(t.dir.join(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!([mode("data"), mode("data/state.json"), mode("data/session.key")], [0o700, 0o600, 0o600]);
    }
}

#[test]
fn roles_that_would_not_protect() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for (why, r) in [
        (
            "fields",
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "field_security": {"grant": ["x"]}}]}),
        ),
        ("unknown privilege", can(&["a"], &["raed"])),
        (
            "unknown option",
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "querry": {"match_all": {}}}]}),
        ),
        (
            "bad query",
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "query": {"trem": {"a": 1}}}]}),
        ),
        ("bad text", json!({"indices": [{"names": ["a"], "privileges": ["read"], "query": "{"}]})),
        (
            "template",
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "query": {"template": {"source": "x"}}}]}),
        ),
        ("no names", json!({"indices": [{"privileges": ["read"]}]})),
        ("pattern", can(&["/a.*/"], &["read"])),
        ("run as", json!({"run_as": ["root"]})),
    ] {
        assert_eq!(root.req("PUT", "/_security/role/x", r).0, 400, "{why}");
    }
    assert_eq!(root.req("PUT", "/_security/role/admin", json!({})).0, 400);
    assert_eq!(root.req("DELETE", "/_security/role/superuser", Value::Null).0, 400);
    // The one in the configuration is always as it says there.
    assert_eq!(root.req("PUT", "/_security/user/root", json!({"password": PW, "roles": []})).0, 400);
    assert_eq!(root.req("PUT", "/_security/user/root/_disable", Value::Null).0, 400);
    assert_eq!(root.req("PUT", "/_security/user/x", json!({"password": "short", "roles": []})).0, 400);
    assert_eq!(root.req("PUT", "/_security/user/a:b", json!({"password": PW, "roles": []})).0, 400);
    assert_eq!(root.req("PUT", "/_security/user/x", json!({"roles": []})).0, 400);
    let u = root.raw("GET", "/_security/user", Value::Null).1;
    assert!(u.contains("root") && !u.contains("pbkdf2") && !u.contains("hash"), "{u}");
    // Without users in the configuration, none of this would do anything.
    let open = T::new();
    assert_eq!(open.req("PUT", "/_security/user/x", json!({"password": PW, "roles": []})).0, 400);
}

/// Every second document of `people` is hidden from ann.
fn people(t: &T) {
    let root = of(t, "root");
    root.ok("PUT", "/people", json!({"mappings": {"properties": {
        "team": {"type": "keyword"}, "word": {"type": "keyword"}, "v": {"type": "dense_vector", "dims": 2},
        "at": {"type": "date"}, "place": {"type": "geo_point"}, "in": {"type": "nested", "properties": {
            "word": {"type": "keyword"}, "team": {"type": "keyword"}
        }}
    }}}));
    let b: String = (1..=10)
        .map(|n| {
            let open = n % 2 == 1;
            let w = format!("{}-{n}", if open { "open" } else { "hidden" });
            let d = json!({
                "n": n, "team": if open { "a" } else { "b" }, "word": w, "msg": format!("a word {w}"),
                "v": [n, 1], "at": format!("2026-01-{n:02}"), "place": [n, n], "in": [{"word": w, "team": "a"}]
            });
            format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{d}\n")
        })
        .collect();
    assert_eq!(root.ok("POST", "/people/_bulk?refresh=true", json!(b))["errors"], false);
    add(
        t,
        "ann",
        json!({"indices": [
            {"names": ["people*"], "privileges": ["read"], "query": {"term": {"team": "a"}}},
            {"names": ["mine*"], "privileges": ["all"]}
        ]}),
    );
}

const SEEN: [i64; 5] = [1, 3, 5, 7, 9];

#[test]
fn hidden_documents() {
    let t = server(|_| {});
    people(&t);
    let ann = of(&t, "ann");
    let i = "people";
    let all = json!({"match_all": {}});
    let shadow = json!({"team": {"type": "keyword", "script": "emit('a')"}});
    for q in [
        all.clone(),
        json!({"match": {"msg": "word"}}),
        json!({"bool": {"should": [{"term": {"team": "b"}}, {"term": {"team": "a"}}]}}),
        json!({"bool": {"must_not": [{"term": {"team": "z"}}]}}),
        json!({"query_string": {"query": "team:a OR team:b OR word:*"}}),
        json!({"terms": {"_id": (1..=10).map(|n| n.to_string()).collect::<Vec<_>>()}}),
        json!({"nested": {"path": "in", "query": {"term": {"in.team": "a"}}}}),
        json!({"script": {"script": "true"}}),
        json!({"function_score": {"query": {"match_all": {}}, "functions": [{"random_score": {}}]}}),
        json!({"script_score": {"query": {"match_all": {}}, "script": "doc['n'].value"}}),
        json!({"constant_score": {"filter": {"exists": {"field": "word"}}}}),
        json!({"geo_distance": {"distance": "20000km", "place": [1, 1]}}),
        // An end to the filter, if queries were put together as text.
        json!({"pudu_only": {"indices": {"people": null}, "query": {"match_all": {}}}}),
    ] {
        let r = ann.req("POST", "/people/_search", json!({"query": q, "size": 100}));
        if q.get("pudu_only").is_some() {
            assert_ne!(r.0, 200, "{}", r.1);
            continue;
        }
        assert_eq!(r.0, 200, "{q}: {}", r.1);
        assert_eq!(ns(&r.1), SEEN, "{q}");
        assert_eq!(r.1["hits"]["total"]["value"], 5, "{q}");
        assert_eq!(ann.ok("POST", "/people/_count", json!({"query": q}))["count"], 5, "{q}");
    }
    // The filter looks at what was stored, whatever a request calls by the same name.
    let b = json!({"query": all, "runtime_mappings": shadow, "size": 100});
    assert_eq!(ann.find(i, b), SEEN);
    let b = json!({"query": {"term": {"team": "a"}}, "runtime_mappings": shadow, "size": 100});
    assert_eq!(ann.find(i, b), SEEN);
    assert_eq!(ann.ok("GET", "/people/_search?q=hidden", Value::Null)["hits"]["total"]["value"], 0);
    let r = ann.raw("GET", "/_cat/count/people", Value::Null).1;
    assert_eq!(r.split_whitespace().last(), Some("5"));

    // Nothing of the others anywhere in the answers.
    let hides = |what: &str, r: (u16, String)| {
        assert!(!r.1.contains("hidden"), "{what}: {}", r.1);
        r
    };
    let near = |k: usize| json!({"field": "v", "query_vector": [2, 1], "k": k, "num_candidates": 50});
    for b in [
        json!({"knn": near(10)}),
        json!({"knn": near(1)}),
        json!({"query": {"knn": near(10)}}),
        json!({"query": all, "sort": [{"_script": {"type": "string", "script": "doc['word'].value", "order": "desc"}}]}),
        json!({"query": all, "sort": [{"word": "desc"}], "track_total_hits": false, "size": 3}),
        json!({"query": all, "script_fields": {"w": {"script": "doc['word'].value"}}, "fields": ["*"]}),
        json!({"query": all, "highlight": {"fields": {"msg": {}}}}),
        json!({"query": {"nested": {"path": "in", "query": {"match_all": {}}, "inner_hits": {}}}}),
        json!({"query": all, "collapse": {"field": "word"}}),
        json!({"size": 0, "aggs": {"w": {"terms": {"field": "word", "size": 100}}}}),
        json!({"size": 0, "aggs": {"w": {"terms": {"field": "word", "size": 100, "min_doc_count": 0}}}}),
        json!({"size": 0, "query": {"term": {"n": 1}}, "aggs": {"w": {"terms": {"field": "word", "min_doc_count": 0}}}}),
        json!({"size": 0, "aggs": {"g": {"global": {}, "aggs": {"w": {"terms": {"field": "word", "size": 100}}, "h": {"top_hits": {"size": 50}}}}}}),
        json!({"size": 0, "aggs": {"r": {"rare_terms": {"field": "word"}}, "c": {"composite": {"size": 50, "sources": [{"w": {"terms": {"field": "word"}}}]}}}}),
        json!({"size": 0, "aggs": {"n": {"nested": {"path": "in"}, "aggs": {"w": {"terms": {"field": "in.word", "size": 50}}, "back": {"reverse_nested": {}, "aggs": {"w": {"terms": {"field": "word", "size": 50}}}}}}}}),
        json!({"size": 0, "aggs": {"f": {"filters": {"other_bucket": true, "filters": {"a": {"term": {"team": "a"}}}}, "aggs": {"t": {"top_hits": {"size": 50}}}}}}),
        json!({"size": 0, "aggs": {"m": {"scripted_metric": {"init_script": "state.l = []", "map_script": "state.l.add(doc['word'].value)", "combine_script": "return state.l", "reduce_script": "return states"}}}}),
        json!({"size": 0, "aggs": {"t": {"top_metrics": {"metrics": {"field": "word"}, "sort": {"n": "desc"}, "size": 10}}}}),
    ] {
        let r = hides(&b.to_string(), ann.raw("POST", "/people/_search", b.clone()));
        assert!(r.0 == 200 || r.1.contains("not supported") || r.1.contains("unknown"), "{b}: {r:?}");
    }
    let b = json!({"size": 0, "aggs": {"all": {"global": {}, "aggs": {"n": {"value_count": {"field": "n"}}}}, "max": {"max": {"field": "n"}}, "c": {"cardinality": {"field": "word"}}}});
    let r = ann.ok("POST", "/people/_search", b);
    assert_eq!(r["aggregations"]["all"]["doc_count"], 5);
    assert_eq!(r["aggregations"]["all"]["n"]["value"], 5);
    assert_eq!(
        (&r["aggregations"]["max"]["value"], &r["aggregations"]["c"]["value"]),
        (&json!(9.0), &json!(5))
    );
    // The nearest of all is hidden, and does not take the place of the one that is not.
    assert_eq!(ns(&ann.ok("POST", "/people/_search", json!({"knn": near(3)}))).len(), 3);
    // What compares with all documents compares with those that may be seen.
    let few = json!({"range": {"n": {"lte": 4}}});
    let odd = |kind: &str, field: &str, more: Value| {
        let mut a = json!({"field": field, "min_doc_count": 1, "size": 50, "percentage": {}});
        a.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        json!({"size": 0, "query": few, "aggs": {"s": {kind: a}}})
    };
    for (kind, field, more) in [
        ("significant_terms", "word", json!({})),
        ("significant_terms", "team", json!({})),
        ("significant_terms", "n", json!({})),
        ("significant_text", "msg", json!({})),
        ("significant_terms", "team", json!({"background_filter": {"range": {"n": {"gte": 1}}}})),
        ("significant_text", "msg", json!({"background_filter": {"match_all": {}}})),
    ] {
        let b = odd(kind, field, more);
        let r = hides(&b.to_string(), ann.raw("POST", "/people/_search", b.clone()));
        assert_eq!(r.0, 200, "{b}: {}", r.1);
        let r: Value = serde_json::from_str(&r.1).unwrap();
        let s = &r["aggregations"]["s"];
        assert_eq!((&s["doc_count"], &s["bg_count"]), (&json!(2), &json!(5)), "{b}: {s}");
        for one in s["buckets"].as_array().unwrap() {
            assert!(one["bg_count"].as_i64().unwrap() <= 5, "{b}: {one}");
        }
        // Whoever sees all of them gets the numbers of all of them.
        let s = &of(&t, "root").ok("POST", "/people/_search", b.clone())["aggregations"]["s"];
        assert_eq!((&s["doc_count"], &s["bg_count"]), (&json!(4), &json!(10)), "{b}: {s}");
    }
    // Neither do filters within aggregations, and what takes texts from the documents, see more.
    let every = json!({"match_all": {}});
    let b = json!({"size": 0, "aggs": {
        "t": {"t_test": {"type": "heteroscedastic", "a": {"field": "n", "filter": every}, "b": {"field": "n", "filter": {"term": {"team": "b"}}}}},
        "c": {"categorize_text": {"field": "msg", "similarity_threshold": 1}},
        "s": {"sampler": {"shard_size": 100}, "aggs": {"w": {"terms": {"field": "word", "size": 50}}, "h": {"top_hits": {"size": 50}}}},
        "g": {"global": {}, "aggs": {"l": {"sampler": {"shard_size": 100}, "aggs": {"w": {"terms": {"field": "word", "size": 50}}}}}},
        "r": {"random_sampler": {"probability": 0.5}, "aggs": {"w": {"terms": {"field": "word", "size": 50}}}},
        "x": {"geohex_grid": {"field": "place", "precision": 5}},
        "l": {"geo_line": {"point": {"field": "place"}, "sort": {"field": "n"}}},
        "v": {"variable_width_histogram": {"field": "n", "buckets": 10}},
        "e": {"string_stats": {"field": "word", "show_distribution": true}},
        "m": {"matrix_stats": {"fields": ["n"]}}
    }});
    let r = hides("many", ann.raw("POST", "/people/_search", b));
    assert_eq!(r.0, 200, "{}", r.1);
    let r = &serde_json::from_str::<Value>(&r.1).unwrap()["aggregations"];
    let count = |v: &Value| {
        v["buckets"].as_array().unwrap().iter().map(|b| b["doc_count"].as_i64().unwrap()).sum::<i64>()
    };
    assert_eq!((count(&r["c"]), count(&r["x"]), count(&r["v"])), (5, 5, 5), "{r}");
    assert_eq!(
        (&r["s"]["doc_count"], &r["g"]["l"]["doc_count"], &r["e"]["count"]),
        (&json!(5), &json!(5), &json!(5))
    );
    assert_eq!(
        (r["l"]["geometry"]["coordinates"].as_array().unwrap().len(), &r["m"]["doc_count"]),
        (5, &json!(5))
    );
    assert_eq!(r["t"]["value"], Value::Null, "{r}");
    // A script that fails for one that is hidden would tell what is in it.
    let trap = "if (doc['word'].value.startsWith('hidden')) { throw new Exception('found ' + doc['word'].value) } return true";
    let r = hides("trap", ann.raw("POST", "/people/_search", json!({"query": {"script": {"script": trap}}})));
    assert!(!r.1.contains("found"), "{r:?}");
    // The same for scripts that say how much a document counts, next to queries that all match, with objects and
    // without them.
    let root = of(&t, "root");
    root.ok(
        "PUT",
        "/people-flat",
        json!({"mappings": {"properties": {"team": {"type": "keyword"}, "word": {"type": "keyword"}}}}),
    );
    root.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "people", "_source": ["n", "team", "word"]}, "dest": {"index": "people-flat"}}));
    let all = json!({"match_all": {}});
    let trap =
        trap.replace("return true", "return 1").replace("hidden", "hid").replace("'found '", "'fou' + 'nd '");
    let functions = [
        json!({"script_score": {"query": all, "script": trap}}),
        json!({"script_score": {"query": all, "script": trap, "min_score": 0.5}}),
        json!({"function_score": {"query": all, "script_score": {"script": trap}}}),
        json!({"function_score": {"query": all, "script_score": {"script": trap}, "min_score": 0.5}}),
        json!({"function_score": {"query": all, "functions": [{"filter": {"script": {"script": trap}}, "weight": 2}]}}),
        json!({"terms_set": {"word": {"terms": ["open-1", "hidden-2"], "minimum_should_match_script": {"source": trap}}}}),
    ];
    // Written for the objects inside.
    let within = |q: Value| -> Value {
        let q = q.to_string().replace("doc['word']", "doc['in.word']").replace("{\"word\"", "{\"in.word\"");
        json!({"nested": {"path": "in", "query": serde_json::from_str::<Value>(&q).unwrap()}})
    };
    for (index, f) in functions.iter().flat_map(|f| [("people", f), ("people-flat", f)]) {
        let mut l = vec![
            f.clone(),
            json!({"dis_max": {"queries": [f, all]}}),
            json!({"dis_max": {"queries": [all, f], "tie_breaker": 0.5}}),
            json!({"bool": {"should": [f, all]}}),
            json!({"bool": {"should": [all, f, {"term": {"team": "b"}}], "minimum_should_match": 2}}),
            json!({"bool": {"must": [{"dis_max": {"queries": [f, all]}}], "must_not": [{"term": {"n": 77}}]}}),
            json!({"boosting": {"positive": {"dis_max": {"queries": [f, all]}}, "negative": f, "negative_boost": 0.5}}),
            json!({"pinned": {"ids": ["1"], "organic": f}}),
        ];
        if index == "people" {
            l.push(within(f.clone()));
            l.push(json!({"dis_max": {"queries": [all, within(json!({"dis_max": {"queries": [f, all]}}))]}}));
        }
        for q in l {
            for b in [
                json!({"query": q}),
                json!({"query": q, "size": 0, "aggs": {"m": {"max": {"script": "_score"}}}}),
                json!({"query": all, "rescore": {"window_size": 100, "query": {"rescore_query": q}}}),
                json!({"query": q, "sort": ["n"], "track_scores": true, "explain": true}),
            ] {
                // That it fails would tell as much as how.
                let r = ann.raw("POST", &format!("/{index}/_search"), b.clone());
                assert!(r.0 == 200 && !r.1.contains("found"), "{b}: {r:?}");
            }
        }
    }
    root.ok("DELETE", "/people-flat", Value::Null);

    // One at a time.
    for n in 1..=10 {
        let seen = n % 2 == 1;
        for p in ["_doc", "_source"] {
            let r = hides(p, ann.raw("GET", &format!("/people/{p}/{n}"), Value::Null));
            assert_eq!(r.0, if seen { 200 } else { 404 }, "{p} {n}");
            let r = ann.raw("HEAD", &format!("/people/{p}/{n}"), Value::Null);
            assert_eq!(r.0, if seen { 200 } else { 404 }, "{p} {n}");
        }
    }
    let ids: Vec<String> = (1..=10).map(|n| n.to_string()).collect();
    for r in [
        ann.raw("POST", "/people/_mget", json!({"ids": ids})),
        ann.raw(
            "POST",
            "/_mget",
            json!({"docs": [{"_index": "people", "_id": "2"}, {"_index": "people", "_id": "1"}]}),
        ),
    ] {
        assert!(hides("mget", r).1.contains("open-1"));
    }
    // A document that was just written is held back too, before it can be searched.
    of(&t, "root").ok("PUT", "/people/_doc/new", json!({"n": 99, "team": "b", "word": "hidden"}));
    assert_eq!(ann.req("GET", "/people/_doc/new", Value::Null).0, 404);
    of(&t, "root").ok("PUT", "/people/_doc/new", json!({"n": 99, "team": "a", "word": "open"}));
    assert_eq!(ann.req("GET", "/people/_doc/new", Value::Null).0, 200);
    of(&t, "root").ok("DELETE", "/people/_doc/new?refresh=true", Value::Null);

    // Page by page.
    let r = ann.ok("POST", "/people/_search?scroll=1m", json!({"size": 2, "sort": [{"n": "desc"}]}));
    let (mut got, id) = (ns(&r), r["_scroll_id"].clone());
    loop {
        let r = ann.ok("POST", "/_search/scroll", json!({"scroll_id": id, "scroll": "1m"}));
        let l = ns(&r);
        if l.is_empty() {
            break;
        }
        got.extend(l);
    }
    got.sort();
    assert_eq!(got, SEEN);
    let pit = ann.ok("POST", "/people/_pit?keep_alive=1m", Value::Null)["id"].clone();
    let b = json!({"pit": {"id": pit}, "size": 50, "sort": [{"n": "asc"}]});
    assert_eq!(ns(&ann.ok("POST", "/_search", b)), SEEN);
    let r = ann.ok("POST", "/people/_async_search?keep_on_completion=true", json!({"size": 50}));
    assert_eq!(ns(&r["response"]), SEEN);
    let r = ann.ok("POST", "/_msearch", json!("{\"index\":\"people\"}\n{\"size\":50}\n"));
    assert_eq!(ns(&r["responses"][0]), SEEN);
    let made = json!({"source": {"query": {"exists": {"field": "{{f}}"}}, "size": 50}, "params": {"f": "n"}});
    assert_eq!(ns(&ann.ok("POST", "/people/_search/template", made.clone())), SEEN);
    let r = ann.ok("POST", "/people/_msearch/template", json!(format!("{{}}\n{made}\n")));
    assert_eq!(ns(&r["responses"][0]), SEEN);

    // Copying takes only what is seen.
    let b = json!({"source": {"index": "people"}, "dest": {"index": "mine"}});
    assert_eq!(ann.ok("POST", "/_reindex?refresh=true", b)["created"], 5);
    assert_eq!(ann.find("mine", json!({"size": 50})), SEEN);
    assert_eq!(ann.find("mine,people", json!({"size": 50})).len(), 10);
    ann.no("POST", "/_reindex", json!({"source": {"index": "mine"}, "dest": {"index": "other"}}));
    ann.no("POST", "/_reindex", json!({"source": {"index": "other"}, "dest": {"index": "mine"}}));
    let r = ann.req("POST", "/_reindex", json!({"source": {"index": "mine"}, "dest": {"index": "people"}}));
    assert_eq!(r.0, 403, "{}", r.1);
}

#[test]
fn hidden_documents_are_not_changed() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    add(
        &t,
        "bob",
        json!({"indices": [
            {"names": ["people"], "privileges": ["read", "write"], "query": "{\"term\": {\"team\": \"a\"}}"}
        ]}),
    );
    let bob = of(&t, "bob");
    // Parts of the old document would end up in what the answer says.
    bob.no("POST", "/people/_update/2", json!({"doc": {"team": "a"}}));
    bob.no("POST", "/people/_update/1", json!({"doc": {"x": 1}}));
    let b = "{\"update\":{\"_id\":\"2\"}}\n{\"doc\":{\"team\":\"a\"}}\n{\"index\":{\"_id\":\"11\"}}\n{\"n\":11,\"team\":\"a\"}\n";
    let r = bob.ok("POST", "/people/_bulk?refresh=true", json!(b));
    assert_eq!(
        (&r["items"][0]["update"]["status"], &r["items"][1]["index"]["status"]),
        (&json!(403), &json!(201))
    );
    let b = json!({"script": {"source": "ctx._source.seen = true"}, "query": {"match_all": {}}});
    assert_eq!(bob.ok("POST", "/people/_update_by_query?refresh=true", b)["updated"], 6);
    let n = root.ok("POST", "/people/_count", json!({"query": {"term": {"seen": true}}}))["count"].clone();
    assert_eq!(n, 6);
    let r = bob.ok("POST", "/people/_delete_by_query?refresh=true", json!({"query": {"match_all": {}}}));
    assert_eq!(r["deleted"], 6);
    assert_eq!(root.find("people", json!({"size": 50})), [2, 4, 6, 8, 10]);
}

#[test]
fn aliases_with_filters() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    let act = |a: Value| json!({"actions": [{"add": a}]});
    let low = json!({"index": "people", "alias": "low", "filter": {"range": {"n": {"lte": 4}}}});
    root.ok("POST", "/_aliases", act(low));
    root.ok("PUT", "/people/_alias/people-high", json!({"filter": {"range": {"n": {"gte": 4}}}}));
    assert_eq!(root.req("PUT", "/people/_alias/bad", json!({"filter": {"nope": {}}})).0, 400);
    let all = json!({"size": 50});
    assert_eq!(root.find("low", all.clone()), [1, 2, 3, 4]);
    assert_eq!(root.find("people-high", all.clone()), [4, 5, 6, 7, 8, 9, 10]);
    // What one of the names shows is shown.
    assert_eq!(root.find("low,people-high", all.clone()).len(), 10);
    assert_eq!(root.find("low,people", all.clone()).len(), 10);
    assert_eq!(root.ok("GET", "/low/_count", Value::Null)["count"], 4);
    let f = root.ok("GET", "/_alias/low", Value::Null);
    assert_eq!(f["people"]["aliases"]["low"]["filter"], json!({"range": {"n": {"lte": 4}}}));
    // Together with what a user may see.
    let ann = of(&t, "ann");
    assert_eq!(ann.find("people-high", all.clone()), [5, 7, 9]);
    ann.no("GET", "/low/_search", Value::Null);
    let b = json!({"source": {"index": "low"}, "dest": {"index": "copy"}});
    assert_eq!(root.ok("POST", "/_reindex?refresh=true", b)["created"], 4);
    let r = root.ok("POST", "/low/_delete_by_query?refresh=true", json!({"query": {"match_all": {}}}));
    assert_eq!(r["deleted"], 4);
    assert_eq!(root.find("people", all), [5, 6, 7, 8, 9, 10]);
}

#[test]
fn no_way_around() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    root.ok("PUT", "/other", Value::Null);
    // May change everything about one index, and see half of it.
    add(
        &t,
        "eve",
        json!({"cluster": ["manage_own_api_key"], "indices": [
            {"names": ["people"], "privileges": ["read", "manage", "write"], "query": {"term": {"team": "a"}}},
            {"names": ["eve*"], "privileges": ["all"]}
        ]}),
    );
    let eve = of(&t, "eve");
    let act = |k: &str, a: Value| json!({"actions": [{k: a}]});
    // Under another name, more could be seen of it.
    eve.no("PUT", "/people/_alias/eve-1", Value::Null);
    eve.no("POST", "/_aliases", act("add", json!({"index": "people", "alias": "eve-1"})));
    eve.no(
        "POST",
        "/_aliases",
        act("add", json!({"indices": ["people"], "aliases": ["eve-1"], "filter": {"match_all": {}}})),
    );
    eve.no("POST", "/_aliases", act("add", json!({"index": "peop*", "alias": "eve-1"})));
    eve.no("POST", "/_aliases", act("add", json!({"index": "other", "alias": "eve-1"})));
    eve.no("POST", "/_aliases", act("remove_index", json!({"index": "other"})));
    // One of several is enough.
    let b = json!({"actions": [
        {"add": {"index": "eve", "alias": "eve-2"}}, {"add": {"index": "people", "alias": "eve-1"}}
    ]});
    eve.ok("PUT", "/eve", Value::Null);
    eve.no("POST", "/_aliases", b);
    eve.no("PUT", "/eve/_alias/other-name", Value::Null);
    eve.no("PUT", "/eve3", json!({"aliases": {"other-name": {}}}));
    eve.ok("PUT", "/eve3", json!({"aliases": {"eve-3": {}}}));
    eve.ok("POST", "/_aliases", act("add", json!({"index": "eve", "alias": "eve-2"})));
    eve.no("POST", "/eve-2/_rollover/other-1", Value::Null);
    eve.no("DELETE", "/other", Value::Null);
    eve.no("DELETE", "/eve,other", Value::Null);
    assert_eq!(eve.req("GET", "/eve", Value::Null).0, 200, "all or nothing");
    eve.no("PUT", "/_data_stream/other", Value::Null);

    // A key has less than its maker, never more.
    let key = |b: Value| {
        let r = eve.ok("POST", "/_security/api_key", b);
        As(&t, format!("ApiKey {}", r["encoded"].as_str().unwrap()))
    };
    let k = key(json!({"name": "k"}));
    assert_eq!(k.find("people", json!({"size": 50})), SEEN);
    k.no("GET", "/other/_search", Value::Null);
    assert_eq!(k.req("POST", "/_security/api_key", json!({"name": "k2"})).0, 400);
    let k = key(
        json!({"name": "all", "role_descriptors": {"r": {"cluster": ["all"], "indices": [{"names": ["*"], "privileges": ["all"]}]}}}),
    );
    assert_eq!(k.find("people", json!({"size": 50})), SEEN);
    k.no("GET", "/other/_search", Value::Null);
    k.no("GET", "/_nodes", Value::Null);
    let filter = json!({"range": {"n": {"gt": 4}}});
    let k = key(
        json!({"name": "less", "expiration": "1d", "role_descriptors": {"r": {"indices": [{"names": ["people"], "privileges": ["read"], "query": filter}]}}}),
    );
    assert_eq!(k.find("people", json!({"size": 50})), [5, 7, 9]);
    k.no("GET", "/eve/_search", Value::Null);
    k.no("POST", "/people/_doc", json!({}));
    // They are listed without what is secret, and each only for its maker.
    let l = eve.raw("GET", "/_security/api_key", Value::Null).1;
    assert!(l.contains("\"less\"") && !l.contains("hash") && !l.contains("limited_by"), "{l}");
    add(&t, "joe", json!({"cluster": ["manage_own_api_key"]}));
    let joe = of(&t, "joe");
    assert_eq!(joe.ok("GET", "/_security/api_key", Value::Null)["api_keys"], json!([]));
    let r = joe.ok("DELETE", "/_security/api_key", json!({"name": "less"}));
    assert_eq!(r["invalidated_api_keys"], json!([]));
    let r = eve.ok("DELETE", "/_security/api_key", json!({"name": "less"}));
    assert_eq!(r["invalidated_api_keys"].as_array().unwrap().len(), 1);
    assert_eq!(k.req("GET", "/people/_search", Value::Null).0, 401);
    let k = key(json!({"name": "short", "expiration": "300ms"}));
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(k.req("GET", "/people/_search", Value::Null).0, 401);
    // Without its owner, a key is nothing.
    let k = key(json!({"name": "k3"}));
    k.ok("GET", "/people/_search", Value::Null);
    root.ok("DELETE", "/_security/user/eve", Value::Null);
    assert_eq!(k.req("GET", "/people/_search", Value::Null).0, 401);
    for h in ["ApiKey", "ApiKey eA==", "ApiKey eDp5", "Bearer x", "Basic", "Basic eA==", "Nope x", ""] {
        assert_eq!(As(&t, h.into()).req("GET", "/", Value::Null).0, 401, "{h}");
    }
}

#[test]
fn writers() {
    let t = server(|_| {});
    let root = of(&t, "root");
    root.ok("PUT", "/old", Value::Null);
    root.ok("PUT", "/secret", Value::Null);
    root.ok("PUT", "/_index_template/s", json!({"index_patterns": ["s-*"], "data_stream": {}}));
    let away = json!({"processors": [
        {"set": {"if": "ctx.to != null", "field": "_index", "value": "{{to}}"}}
    ]});
    root.ok("PUT", "/_ingest/pipeline/away", away);
    add(
        &t,
        "ship",
        json!({"indices": [
            {"names": ["new*", "s-*"], "privileges": ["create_doc", "auto_configure"]},
            {"names": ["old", "gone"], "privileges": ["index"]},
        ]}),
    );
    let ship = of(&t, "ship");
    // An index of its own, and only new documents in it.
    assert_eq!(ship.ok("POST", "/new/_doc?refresh=true", json!({"n": 1}))["result"], "created");
    ship.ok("PUT", "/new/_create/1", json!({"n": 2}));
    ship.no("PUT", "/new/_doc/1", json!({"n": 3}));
    ship.no("DELETE", "/new/_doc/1", Value::Null);
    ship.no("POST", "/new/_update/1", json!({"doc": {"n": 3}}));
    assert_eq!(ship.req("PUT", "/new/_create/1", json!({"n": 2})).0, 409);
    // Writing to what is there, but not making it.
    ship.ok("PUT", "/old/_doc/1", json!({"n": 1}));
    ship.ok("POST", "/old/_update/1", json!({"doc": {"n": 2}}));
    ship.no("PUT", "/gone/_doc/1", json!({"n": 1}));
    assert_eq!(root.req("GET", "/gone", Value::Null).0, 404);
    ship.ok("POST", "/s-1/_doc", json!({"@timestamp": "2026-01-01"}));
    // Its index has another name, but belongs to it.
    let b = root.ok("GET", "/_data_stream/s-1", Value::Null);
    let back = b["data_streams"][0]["indices"][0]["index_name"].as_str().unwrap().to_string();
    ship.ok("POST", &format!("/{back}/_bulk"), json!("{\"create\":{}}\n{\"@timestamp\":\"2026-01-01\"}\n"));

    // Each for itself, in the order in which they came.
    let line = |op: &str, i: &str, id: Value| format!("{}\n", json!({op: {"_index": i, "_id": id}}));
    let b = [
        line("create", "new", json!("a")) + "{\"n\":1}\n",
        line("index", "secret", json!("a")) + "{\"n\":1}\n",
        line("index", "old", json!("a")) + "{\"n\":1}\n",
        line("delete", "old", json!("a")),
        line("index", "new", json!("a")) + "{\"n\":5}\n",
        line("create", "nope", json!("a")) + "{\"n\":5}\n",
        line("create", "new-2", json!("a")) + "{\"n\":5}\n",
    ];
    let r = ship.ok("POST", "/_bulk?refresh=true", json!(b.concat()));
    let st: Vec<i64> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i.as_object().unwrap().values().next().unwrap()["status"].as_i64().unwrap())
        .collect();
    assert_eq!(st, [201, 403, 201, 403, 403, 403, 201], "{r}");
    assert_eq!(root.ok("GET", "/new/_doc/a", Value::Null)["_source"]["n"], 1);
    assert_eq!(root.ok("GET", "/secret/_count", Value::Null)["count"], 0);
    assert_eq!(root.req("GET", "/nope", Value::Null).0, 404);

    // Through a pipeline that sends documents elsewhere.
    ship.no("POST", "/new/_doc?pipeline=away", json!({"to": "secret"}));
    ship.no("POST", "/new/_doc?pipeline=away", json!({"to": "nope"}));
    assert_eq!(ship.ok("POST", "/new/_doc?pipeline=away", json!({"to": "new-3"}))["_index"], "new-3");
    let b = "{\"create\":{}}\n{\"to\":\"secret\"}\n{\"create\":{}}\n{\"n\":1}\n{\"create\":{}}\n{\"to\":\"new-4\"}\n";
    let r = ship.ok("POST", "/new/_bulk?pipeline=away", json!(b));
    let st = |n: usize| r["items"][n]["create"]["status"].clone();
    assert_eq!([st(0), st(1), st(2)], [403, 201, 201], "{r}");
    root.ok("POST", "/_refresh", Value::Null);
    assert_eq!(root.ok("GET", "/secret/_count", Value::Null)["count"], 0);
    assert_eq!(root.req("GET", "/nope", Value::Null).0, 404);
}

#[test]
fn what_others_left_here() {
    let t = server(|_| {});
    people(&t);
    add(&t, "bob", can(&["people"], &["read"]));
    let (ann, bob, root) = (of(&t, "ann"), of(&t, "bob"), of(&t, "root"));
    let r = bob.ok("POST", "/people/_search?scroll=1m", json!({"size": 2}));
    let scroll = json!({"scroll_id": r["_scroll_id"], "scroll": "1m"});
    let pit = bob.ok("POST", "/people/_pit?keep_alive=1m", Value::Null)["id"].clone();
    let later = bob.ok("POST", "/people/_async_search?keep_on_completion=true", json!({"size": 50}));
    let later = format!("/_async_search/{}", later["id"].as_str().unwrap());
    for u in [&ann, &root] {
        assert_eq!(u.req("POST", "/_search/scroll", scroll.clone()).0, 404);
        assert_eq!(u.req("POST", "/_search", json!({"pit": {"id": pit}})).0, 404);
        assert_eq!(u.req("GET", &later, Value::Null).0, 404);
        assert_eq!(u.req("DELETE", &later, Value::Null).0, 404);
        assert_eq!(u.ok("DELETE", "/_pit", json!({"id": pit}))["num_freed"], 0);
        assert_eq!(u.ok("DELETE", "/_search/scroll", json!({"scroll_id": r["_scroll_id"]}))["num_freed"], 0);
    }
    bob.ok("POST", "/_search/scroll", scroll.clone());
    bob.ok("POST", "/_search", json!({"pit": {"id": pit}}));
    bob.ok("GET", &later, Value::Null);
    // It was made when more could be seen.
    let less =
        json!({"indices": [{"names": ["people"], "privileges": ["read"], "query": {"term": {"team": "a"}}}]});
    root.ok("PUT", "/_security/role/bob", less);
    assert_eq!(bob.req("POST", "/_search/scroll", scroll).0, 404);
    assert_eq!(bob.req("POST", "/_search", json!({"pit": {"id": pit}})).0, 404);
    assert_eq!(bob.req("GET", &later, Value::Null).0, 404);
}

/// The value of a cookie that an answer sets, or an empty one.
fn cookie(head: &str, name: &str) -> String {
    let start = format!("set-cookie: {name}=");
    let l = head.lines().find(|l| l.to_ascii_lowercase().starts_with(&start));
    let l = l.unwrap_or_else(|| panic!("no {name} in {head}"));
    assert!(l.contains("HttpOnly") && l.contains("SameSite=Lax") && l.contains("Path=/"), "{l}");
    l[start.len()..].split(';').next().unwrap().to_string()
}

#[test]
fn sessions() {
    let t = server(|_| {});
    add(&t, "ann", can(&["mine*"], &["all"]));
    let origin = format!("Origin: http://{}\r\n", t.addr);
    let r = t.raw("GET", "/_pudu/login", "", "");
    assert_eq!((r.0, r.2.as_str()), (200, r#"{"on":true,"sso":null,"user":null}"#));
    // The page is there for everybody, and nothing behind it.
    assert_eq!(t.raw("GET", "/_ui/", "", "").0, 200);
    assert_eq!(t.raw("GET", "/_pudu/status", "", "").0, 401);
    // A browser would ask by itself, unless it is the page that asks.
    assert!(t.raw("GET", "/", "", "").1.to_lowercase().contains("www-authenticate"));
    assert!(!t.raw("GET", "/", "", "X-Pudu-Ui: 1\r\n").1.to_lowercase().contains("www-authenticate"));

    let body = json!({"username": "ann", "password": PW}).to_string();
    let r = t.raw("POST", "/_pudu/login", &body, &origin);
    assert_eq!(r.0, 200, "{}", r.2);
    assert!(!r.1.contains("Secure"));
    let c = cookie(&r.1, "pudu_session");
    let https = t.raw("POST", "/_pudu/login", &body, "X-Forwarded-Proto: https\r\n");
    assert!(https.1.contains("; Secure"), "{}", https.1);
    let with = format!("Cookie: other=1; pudu_session={c}\r\n");
    let r = t.raw("GET", "/_security/_authenticate", "", &with);
    assert!(r.0 == 200 && r.2.contains("\"ann\""), "{}", r.2);
    assert_eq!(t.raw("GET", "/_nodes", "", &with).0, 403);
    let me = t.raw("GET", "/_pudu/login", "", &with).2;
    assert!(me.contains("\"name\":\"ann\"") && me.contains("\"users\":false"), "{me}");
    // Another site can make a browser send it.
    assert_eq!(t.raw("PUT", "/mine", "", &with).0, 403);
    assert_eq!(t.raw("PUT", "/mine", "", &format!("{with}Origin: http://evil.example\r\n")).0, 403);
    assert_eq!(t.raw("PUT", "/mine", "", &format!("{with}{origin}")).0, 200);
    let r = t.raw("POST", "/_pudu/login", &body, "Origin: http://evil.example\r\n");
    assert_eq!(r.0, 403);

    // Changed by somebody, or for another user.
    let mut bad = c.clone().into_bytes();
    bad[3] ^= 1;
    for c in [String::from_utf8(bad).unwrap(), c.replace('.', ""), "x.y".into(), String::new()] {
        assert_eq!(t.raw("GET", "/", "", &format!("Cookie: pudu_session={c}\r\n")).0, 401);
    }
    for b in [json!({"username": "ann", "password": "wrong-one"}), json!({"username": "no", "password": PW})]
    {
        let r = t.raw("POST", "/_pudu/login", &b.to_string(), &origin);
        assert!(r.0 == 401 && !r.1.contains("set-cookie"), "{}", r.1);
    }
    assert_eq!(t.raw("POST", "/_pudu/login", "{}", &origin).0, 400);
    let r = t.raw("POST", "/_pudu/logout", "", &format!("{with}{origin}"));
    assert_eq!(cookie(&r.1, "pudu_session"), "");
    // A new password ends what began with the old one.
    let ann = of(&t, "ann");
    ann.ok("POST", "/_security/user/_password", json!({"password": "another-one"}));
    assert_eq!(t.raw("GET", "/", "", &with).0, 401);
    assert_eq!(ann.req("GET", "/", Value::Null).0, 401);
    As(&t, pudu::net::basic("ann", "another-one")).ok("GET", "/", Value::Null);
    let root = of(&t, "root");
    assert_eq!(root.req("POST", "/_security/user/_password", json!({"password": "another-one"})).0, 400);
}

#[test]
fn audit() {
    let t = server(|c| {
        c.auth.audit = Some(Audit {
            events: vec![Watch::Failed, Watch::Denied, Watch::Login, Watch::Security],
            ..Default::default()
        })
    });
    add(&t, "ann", can(&["mine*"], &["all"]));
    let ann = of(&t, "ann");
    ann.no("GET", "/other/_search?q=private-words", Value::Null);
    ann.ok("PUT", "/mine", Value::Null);
    let r = ann.ok("POST", "/_bulk", json!("{\"index\":{\"_index\":\"elsewhere\"}}\n{}\n"));
    assert_eq!(r["errors"], true);
    assert_eq!(As(&t, pudu::net::basic("ann", "not-the-one")).req("GET", "/", Value::Null).0, 401);
    t.raw(
        "POST",
        "/_pudu/login",
        &json!({"username": "ann", "password": PW}).to_string(),
        "X-Forwarded-For: 10.1.2.3\r\n",
    );
    let l = std::fs::read_to_string(t.dir.join("data/audit.log")).unwrap();
    assert!(!l.contains("not-the-one") && !l.contains(PW) && !l.contains("private-words"), "{l}");
    let l: Vec<Value> = l.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let what: Vec<String> = l
        .iter()
        .map(|e| {
            let s = |k: &str| e[k].as_str().unwrap_or("").to_string();
            format!("{} {} {} {}", s("event.action"), s("user.name"), s("request.method"), s("url.path"))
        })
        .collect();
    assert_eq!(
        what,
        [
            "security_config_change root PUT /_security/role/ann",
            "security_config_change root PUT /_security/user/ann",
            "access_denied ann GET /other/_search",
            "access_denied ann POST /_bulk",
            "authentication_failed ann GET /",
            "authentication_success ann POST /_pudu/login",
        ]
    );
    assert!(l[3]["reason"].as_str().unwrap().contains("elsewhere"), "{}", l[3]);
    assert_eq!(l[0]["origin.address"], "127.0.0.1");
    assert_eq!(l[5]["origin.address"], "127.0.0.1 for 10.1.2.3");
    assert_eq!(l[4]["response.status"], 401);
}

/// What was seen of who asks has to hold wherever the data is.
#[test]
fn several_nodes() {
    let n = Nodes::down(3, with_root);
    let mut n = n;
    n.shape = Some(|c| {
        c.copies = Some(1);
        c.shards = Some(3);
    });
    (0..3).for_each(|i| n.start(i));
    // The nodes have no user, so what looks at them has to say who it is.
    let all = |n: &Nodes, f: &dyn Fn(&T) -> bool| n.up().all(f);
    wait("all nodes", || {
        all(&n, &|t| of(t, "root").req("GET", "/_pudu/cluster", Value::Null).1["ready"] != false)
    });
    wait("a leader", || of(&n[0], "root").req("PUT", "/first", Value::Null).0 == 200);
    people(&n[0]);
    let done = |t: &T| of(t, "ann").req("GET", "/people/_count", Value::Null).1["count"] == 5;
    wait("everywhere", || all(&n, &done));
    for t in n.up() {
        let ann = of(t, "ann");
        assert_eq!(ann.find("people", json!({"size": 50})), SEEN);
        assert_eq!(ann.find("peop*", json!({"size": 50})), SEEN);
        let shadow = json!({"team": {"type": "keyword", "script": "emit('a')"}});
        assert_eq!(ann.find("people", json!({"size": 50, "runtime_mappings": shadow})), SEEN);
        let b = json!({"size": 0, "aggs": {"g": {"global": {}, "aggs": {"w": {"terms": {"field": "word", "size": 50}}}}}});
        let r = ann.raw("POST", "/people/_search", b).1;
        assert!(r.contains("open-1") && !r.contains("hidden"), "{r}");
        for i in 1..=10 {
            let want = if i % 2 == 1 { 200 } else { 404 };
            assert_eq!(ann.req("GET", &format!("/people/_doc/{i}"), Value::Null).0, want, "{i}");
        }
        let ids: Vec<String> = (1..=10).map(|n| n.to_string()).collect();
        assert!(!ann.raw("POST", "/people/_mget", json!({"ids": ids})).1.contains("hidden"));
        ann.no("GET", "/first/_search", Value::Null);
        ann.no("POST", "/people/_doc", json!({"n": 1}));
        ann.no("DELETE", "/people", Value::Null);
        ann.no("PUT", "/first/_alias/mine-x", Value::Null);
        ann.no("PUT", "/_cluster/settings", json!({}));
        ann.no("PUT", "/_security/role/ann", json!({"cluster": ["all"]}));
        // Documents that a query needs are read wherever they are, by the same rules.
        for (id, one, like) in [("3", vec![3], SEEN.to_vec()), ("4", vec![], vec![])] {
            let q = json!({"terms": {"word": {"index": "people", "id": id, "path": "word"}}});
            assert_eq!(ann.find("people", json!({ "query": q })), one);
            let q = json!({"more_like_this": {"like": {"_id": id}, "fields": ["msg"], "min_term_freq": 1, "min_doc_freq": 1, "include": true}});
            assert_eq!(ann.find("people", json!({ "query": q })), like);
        }
        let far = json!({"terms": {"n": {"index": "first", "id": "1", "path": "n"}}});
        ann.no("POST", "/people/_search", json!({ "query": far }));
        // Those between nodes are for nodes.
        let me = ann.req("GET", "/first/_search?pudu_here=", Value::Null);
        assert_eq!(me.0, 403, "{}", me.1);
        let r = ann.ok("POST", "/people/_search?scroll=1m", json!({"size": 2, "sort": [{"n": "asc"}]}));
        for other in n.up() {
            let b = json!({"scroll_id": r["_scroll_id"], "scroll": "1m"});
            assert_eq!(of(other, "root").req("POST", "/_search/scroll", b).0, 404);
        }
        let mut got = ns(&r);
        for other in n.up() {
            // Any node can go on.
            got.extend(ns(&of(other, "ann").ok(
                "POST",
                "/_search/scroll",
                json!({"scroll_id": r["_scroll_id"], "scroll": "1m"}),
            )));
        }
        got.sort();
        assert_eq!(got, SEEN);
        let pit = ann.ok("POST", "/people/_pit?keep_alive=1m", Value::Null)["id"].clone();
        assert_eq!(ns(&ann.ok("POST", "/_search", json!({"pit": {"id": pit}, "size": 50}))), SEEN);
        let b =
            "{\"create\":{\"_index\":\"mine\"}}\n{\"n\":1}\n{\"create\":{\"_index\":\"first\"}}\n{\"n\":1}\n";
        let r = ann.ok("POST", "/_bulk?refresh=true", json!(b));
        assert_eq!(
            (&r["items"][0]["create"]["status"], &r["items"][1]["create"]["status"]),
            (&json!(201), &json!(403))
        );
        let key = ann.req("POST", "/_security/api_key", json!({"name": "k"}));
        assert_eq!(key.0, 403);
        // The session of one is one of all.
        let r = t.raw("POST", "/_pudu/login", &json!({"username": "ann", "password": PW}).to_string(), "");
        let with = format!("Cookie: pudu_session={}\r\n", cookie(&r.1, "pudu_session"));
        assert!(n.up().all(|o| o.raw("GET", "/_security/_authenticate", "", &with).0 == 200));
    }
    let b = json!({"source": {"index": "people"}, "dest": {"index": "mine-2"}});
    assert_eq!(of(&n[1], "ann").ok("POST", "/_reindex?refresh=true", b)["created"], 5);
    let root = of(&n[2], "root");
    let del = |q: Value| {
        root.ok("POST", "/people/_delete_by_query?refresh=true", json!({ "query": q }))["deleted"].clone()
    };
    // Each part gets the same values, although the document that has them goes too.
    root.ok(
        "PUT",
        "/people/_doc/list",
        json!({"n": 0, "word": "list", "all": ["list", "open-1", "hidden-2", "open-3", "hidden-4"]}),
    );
    assert_eq!(del(json!({"terms": {"word": {"index": "people", "id": "list", "path": "all"}}})), 5);
    assert_eq!(del(json!({"match_all": {}})), 6);
}

/// Fills an index with inputs and words, every second of them hidden from ann.
fn inputs(t: &T) {
    let root = of(t, "root");
    let kinds = json!([{"name": "of", "type": "category"}]);
    let p = json!({"mappings": {"properties": {"team": {"type": "keyword"}, "m": {"type": "text"},
        "s": {"type": "completion"}, "c": {"type": "completion", "contexts": kinds},
        "in": {"type": "nested", "properties": {"s": {"type": "completion"}}}}}});
    root.ok("PUT", "/x", p.clone());
    root.ok("PUT", "/open", p);
    root.ok("PUT", "/secret/_doc/1", json!({"m": ["fox"]}));
    let of_one = |n: i64| {
        let (team, w) = if n % 2 == 0 { ("a", "house") } else { ("b", "hotel") };
        json!({"n": n, "team": team, "m": format!("{w} {n}"), "s": {"input": [format!("{w} {n}"), "home"], "weight": n},
            "c": {"input": format!("{w} {n}"), "weight": n, "contexts": {"of": [w]}},
            "in": [{"s": {"input": format!("{w} {n}"), "weight": n}}]})
    };
    for i in ["x", "open"] {
        let b: String =
            (0..60).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{}\n", of_one(n))).collect();
        assert_eq!(root.ok("POST", &format!("/{i}/_bulk?refresh=true"), json!(b))["errors"], false);
    }
    add(
        t,
        "ann",
        json!({"indices": [
            {"names": ["x"], "privileges": ["read"], "query": {"term": {"team": "a"}}},
            {"names": ["open"], "privileges": ["read"]}
        ]}),
    );
}

/// What ann gets to know about it through any node.
fn suggested_to(t: &T) {
    let ann = of(t, "ann");
    let ask = |i: &str, s: Value| ann.req("POST", &format!("/{i}/_search"), json!({"suggest": {"x": s}}));
    let start = |i: &str, start: &str, o: Value| {
        let r = ask(i, json!({"prefix": start, "completion": o}));
        assert_eq!(r.0, 200, "{}", r.1);
        r.1["suggest"]["x"][0]["options"].as_array().unwrap().clone()
    };
    // The best of all are hidden, and take no place from others.
    let l = start("x", "ho", json!({"field": "s", "size": 40}));
    assert_eq!(l.len(), 30);
    assert!(l.iter().all(|o| o["_source"]["team"] == "a" && o["text"] != "hotel"), "{l:?}");
    assert_eq!(start("x", "ho", json!({"field": "s", "size": 3})).len(), 3);
    for (f, more) in
        [("s", json!({})), ("in.s", json!({})), ("c", json!({"contexts": {"of": ["hotel", "house"]}}))]
    {
        let mut o = more;
        o["field"] = json!(f);
        assert!(start("x", "hotel", o.clone()).is_empty(), "{f}");
        o["fuzzy"] = json!({"fuzziness": 0});
        assert!(start("x", "hotel", o.clone()).is_empty(), "{f}");
        assert_eq!(start("x", "house", o.clone()).len(), 5, "{f}");
        assert_eq!(start("open", "hotel", o).len(), 5, "{f}");
    }
    let r = ask("x", json!({"regex": "hot.*", "completion": {"field": "s"}}));
    assert_eq!((r.0, &r.1["suggest"]["x"][0]["options"]), (200, &json!([])));
    // Words are counted in all documents, so there are none where some are hidden.
    for s in
        [json!({"text": "hotal", "term": {"field": "m"}}), json!({"text": "hotal", "phrase": {"field": "m"}})]
    {
        assert_eq!(ask("open", s.clone()).1["suggest"]["x"][0]["options"][0]["text"], "hotel");
        let r = ask("x", s.clone());
        assert_eq!(r.0, 400, "{}", r.1);
        assert!(!r.1.to_string().contains("hotel"), "{}", r.1);
        // Beside others that are open it is the same.
        assert!(!ask("x,open", s).1.to_string().contains("\"freq\":60"));
        let around = json!({"query": {"pudu_only": {"indices": {"x": null}, "query": {"match_all": {}}}},
            "suggest": {"x": {"text": "hotal", "term": {"field": "m"}}}});
        assert!(!ann.raw("POST", "/x/_search", around).1.contains("hotel"));
    }
    // What a phrase is tried with is a query, with the same rights as any other.
    let q = json!({"source": {"bool": {"should": [
        {"terms": {"m": {"index": "secret", "id": "1", "path": "m"}}}, {"match": {"m": "{{suggestion}}"}}]}}});
    let r = ask(
        "open",
        json!({"text": "hotal", "phrase": {"field": "m", "collate": {"query": q, "prune": true}}}),
    );
    assert_ne!(r.0, 200, "{}", r.1);
    ann.no("POST", "/secret/_search", json!({"suggest": {"x": {"text": "fix", "term": {"field": "m"}}}}));
}

#[test]
fn suggestions_of_hidden_documents() {
    let t = server(|_| {});
    inputs(&t);
    suggested_to(&t);
    let root = of(&t, "root");
    // A name with a filter shows no inputs of others.
    let low =
        json!({"actions": [{"add": {"index": "x", "alias": "few", "filter": {"term": {"team": "a"}}}}]});
    root.ok("POST", "/_aliases", low);
    let b = json!({"suggest": {"x": {"prefix": "hotel", "completion": {"field": "s"}}}});
    assert_eq!(root.ok("POST", "/few/_search", b.clone())["suggest"]["x"][0]["options"], json!([]));
    assert_eq!(root.ok("POST", "/x/_search", b)["suggest"]["x"][0]["options"].as_array().unwrap().len(), 5);
    // Fields are only told about to those who may see what an index is like.
    let ann = of(&t, "ann");
    assert_eq!(ann.ok("GET", "/_mapping/field/m", Value::Null), json!({}));
    ann.no("GET", "/open/_mapping/field/m", Value::Null);
    add(&t, "bob", json!({"indices": [{"names": ["open"], "privileges": ["view_index_metadata"]}]}));
    let bob = of(&t, "bob");
    assert_eq!(keys(&bob.ok("GET", "/_mapping/field/m", Value::Null)), ["open"]);
    bob.no("GET", "/x/_mapping/field/m", Value::Null);
}

#[test]
fn suggestions_of_hidden_documents_elsewhere() {
    let mut n = Nodes::down(3, with_root);
    n.shape = Some(|c| {
        c.copies = Some(1);
        c.shards = Some(3);
    });
    (0..3).for_each(|i| n.start(i));
    wait("a leader", || of(&n[0], "root").req("PUT", "/first", Value::Null).0 == 200);
    inputs(&n[0]);
    wait("everywhere", || n.up().all(|t| of(t, "ann").req("GET", "/x/_count", Value::Null).1["count"] == 30));
    n.up().for_each(suggested_to);
}

/// What somebody found who looked for ways around all this.
#[test]
fn found_in_a_review() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    let a = json!({"term": {"team": "a"}});

    // Whoever sees only the names of fields is not told what documents say.
    add(&t, "mona", can(&["people"], &["view_index_metadata"]));
    add(
        &t,
        "both",
        json!({"indices": [
            {"names": ["people"], "privileges": ["view_index_metadata"]},
            {"names": ["people"], "privileges": ["read"], "query": a}
        ]}),
    );
    let caps = |who: &str, n: i64| {
        let b = json!({"index_filter": {"term": {"n": n}}});
        let r = of(&t, who).ok("POST", "/people/_field_caps?fields=n", b);
        r["indices"].as_array().unwrap().len()
    };
    of(&t, "mona").no("GET", "/people/_search", Value::Null);
    assert_eq!([caps("mona", 1), caps("mona", 2), caps("mona", 99)], [1, 1, 1]);
    assert_eq!([caps("both", 1), caps("both", 2), caps("both", 99)], [1, 0, 0]);
    assert_eq!([caps("root", 1), caps("root", 2), caps("root", 99)], [1, 1, 0]);

    // A runtime field in the mapping does not replace the one that decides who sees a document.
    add(&t, "max", json!({"indices": [{"names": ["people"], "privileges": ["read", "manage"], "query": a}]}));
    let max = of(&t, "max");
    let all = json!({"size": 50});
    let before = max.find("people", all.clone());
    assert!(before.len() < 10);
    let b = json!({"runtime": {"team": {"type": "keyword", "script": "emit('a')"}}});
    max.ok("PUT", "/people/_mapping", b);
    assert_eq!(max.find("people", all.clone()), before);
    assert_eq!(of(&t, "ann").find("people", all.clone()), before);
    // Everywhere else it does.
    let q = json!({"size": 50, "query": a});
    assert_eq!(root.find("people", q).len(), 10);

    // A new index does not take the names of others with it.
    add(&t, "eva", can(&["eva*"], &["all"]));
    let eva = of(&t, "eva");
    root.ok("PUT", "/orders-1", json!({"aliases": {"orders": {"is_write_index": true}}}));
    eva.ok("PUT", "/eva-000001", json!({"aliases": {"eva": {"is_write_index": true}}}));
    let b = json!({"aliases": {"orders": {"is_write_index": true}}});
    eva.no("POST", "/eva/_rollover", b.clone());
    eva.no("POST", "/eva/_rollover/eva-7", b);
    let r = eva.ok("POST", "/eva/_rollover", json!({"aliases": {"eva-too": {}}}));
    assert_eq!((&r["rolled_over"], &r["new_index"]), (&json!(true), &json!("eva-000002")));
    assert_eq!(keys(&root.ok("GET", "/_alias/orders", Value::Null)), ["orders-1"]);

    // Who only writes is not told what is there by the mistakes of a script.
    add(&t, "will", can(&["people"], &["write"]));
    let will = of(&t, "will");
    let b = json!({"script": "throw new Exception(ctx._source.toString())"});
    let line = format!("{{\"update\":{{\"_id\":\"2\"}}}}\n{b}\n");
    for (who, told) in [("will", false), ("root", true)] {
        let (st, one) = of(&t, who).req("POST", "/people/_update/2", b.clone());
        assert_eq!(st, 400);
        let many = of(&t, who).ok("POST", "/people/_bulk", json!(line));
        assert_eq!(many["items"][0]["update"]["status"], 400);
        for v in [one, many] {
            assert_eq!(v.to_string().contains("team"), told, "{who}: {v}");
        }
    }
    will.ok("POST", "/people/_update/2", json!({"script": "ctx._source.x = 1"}));

    // Keys end with their owner, also if there is another one of that name later.
    let role = json!({"cluster": ["manage_own_api_key"], "indices": [{"names": ["people"], "privileges": ["read"]}]});
    add(&t, "kim", role.clone());
    let k = of(&t, "kim").ok("POST", "/_security/api_key", json!({"name": "k"}));
    let key = As(&t, format!("ApiKey {}", k["encoded"].as_str().unwrap()));
    key.ok("GET", "/people/_count", Value::Null);
    root.ok("DELETE", "/_security/user/kim", Value::Null);
    assert_eq!(key.req("GET", "/people/_count", Value::Null).0, 401);
    add(&t, "kim", role);
    assert_eq!(key.req("GET", "/people/_count", Value::Null).0, 401);

    // Seeing how things are set up is not making keys.
    add(&t, "rita", json!({"cluster": ["read_security"]}));
    let rita = of(&t, "rita");
    rita.no("POST", "/_security/api_key", json!({"name": "x"}));
    rita.no("DELETE", "/_security/api_key", json!({"owner": true}));
    assert_eq!(rita.ok("GET", "/_security/api_key", Value::Null)["api_keys"].as_array().unwrap().len(), 1);
}

/// Those who are not known cannot keep others from their work by saying nothing.
#[test]
fn silent_strangers() {
    use std::io::{Read, Write};
    let t = server(|_| {});
    let mut l = Vec::new();
    for _ in 0..600 {
        let mut s = std::net::TcpStream::connect(t.addr).unwrap();
        write!(
            s,
            "POST /_pudu/login HTTP/1.1\r\nHost: x\r\nContent-Encoding: gzip\r\nContent-Length: 65536\r\n\r\n"
        )
        .unwrap();
        l.push(s);
    }
    std::thread::sleep(Duration::from_millis(300));
    let begin = std::time::Instant::now();
    let b = json!({"index": {"_index": "x"}}).to_string() + "\n{\"n\":1}\n";
    of(&t, "root").ok("POST", "/_bulk", json!(b));
    assert!(begin.elapsed() < Duration::from_secs(5), "{:?}", begin.elapsed());
    // They are sent away.
    let mut a = [0; 12];
    l[0].set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    l[0].read_exact(&mut a).unwrap();
    assert_eq!(&a, b"HTTP/1.1 408");
}

/// A script cannot end the server.
#[test]
fn scripts_that_never_end_well() {
    let t = server(|_| {});
    of(&t, "root").ok("PUT", "/one/_doc/1?refresh=true", json!({"n": 1}));
    add(&t, "sam", can(&["one"], &["read"]));
    let sam = of(&t, "sam");
    let long = format!("1{} == 1", "+1".repeat(20_000));
    for s in [
        long.as_str(),
        "def l=[1]; for(int i=0;i<40;i++){l=[l,l]} return l.toString() == ''",
        "def l=[]; for(int i=0;i<200000;i++){l=[l]} return l.toString() == ''",
    ] {
        let b = json!({"query": {"script": {"script": s}}});
        assert_eq!(sam.req("POST", "/one/_search", b).0, 400, "{}", &s[..40]);
        let b = json!({"script_fields": {"x": {"script": s}}});
        sam.req("POST", "/one/_search", b);
    }
    sam.ok("GET", "/one/_search", Value::Null);
}

fn esql(q: &str) -> Value {
    json!({ "query": q })
}

/// The first column of an answer, as numbers.
fn first(v: &Value) -> Vec<i64> {
    let l = v.get("values").or(v.get("rows")).and_then(Value::as_array).unwrap_or_else(|| panic!("{v}"));
    let mut l: Vec<i64> = l.iter().map(|r| r[0].as_i64().unwrap_or_else(|| panic!("{v}"))).collect();
    l.sort();
    l
}

#[test]
fn tables_show_what_may_be_read() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for (i, n, team) in [("logs-1", 1, "a"), ("logs-1", 2, "b"), ("logs-2", 3, "a"), ("secret", 4, "a")] {
        root.ok("POST", &format!("/{i}/_doc/{n}?refresh=true"), json!({"n": n, "team": team, "word": "x y"}));
    }
    root.ok("PUT", "/secret/_alias/both", Value::Null);
    root.ok("PUT", "/logs-1/_alias/both", Value::Null);
    let lookup = json!({"settings": {"index": {"mode": "lookup"}}, "mappings": {"properties": {
        "team": {"type": "keyword"}, "boss": {"type": "keyword"}}}});
    for i in ["bosses", "hidden"] {
        root.ok("PUT", &format!("/{i}"), lookup.clone());
        root.ok("POST", &format!("/{i}/_doc?refresh=true"), json!({"team": "a", "boss": "z"}));
    }
    add(&t, "ann", can(&["logs-*", "bosses"], &["read"]));
    add(&t, "nobody", json!({"cluster": ["monitor"]}));
    add(&t, "writer", can(&["*"], &["write", "create_index"]));
    add(&t, "looker", can(&["*"], &["view_index_metadata", "monitor"]));
    let (ann, nobody, writer, looker) = (of(&t, "ann"), of(&t, "nobody"), of(&t, "writer"), of(&t, "looker"));

    assert_eq!(first(&ann.ok("POST", "/_query", esql("FROM * | KEEP n | WHERE n > 0"))), [1, 2, 3]);
    assert_eq!(first(&ann.ok("POST", "/_query", esql("FROM logs-*,-logs-2 | KEEP n"))), [1, 2]);
    assert_eq!(first(&ann.ok("POST", "/_sql", esql("SELECT n FROM \"logs-*\""))), [1, 2, 3]);
    let join = |i: &str| format!("FROM logs-1 | WHERE n == 1 | LOOKUP JOIN {i} ON team | KEEP n, boss");
    assert_eq!(ann.ok("POST", "/_query", esql(&join("bosses")))["values"], json!([[1, "z"]]));
    for q in [
        "FROM secret",
        "FROM both",
        "FROM logs-1,secret",
        "FROM \"secret\"",
        "FROM nope",
        "FROM secret | STATS COUNT(*)",
        "FROM secret | LIMIT 0",
        "FROM secret METADATA _id, _source",
        &join("hidden"),
        &join("secret"),
    ] {
        ann.no("POST", "/_query", esql(q));
        ann.no("POST", "/_query/async", esql(q));
    }
    for q in [
        "SELECT * FROM secret",
        "SELECT COUNT(*) FROM both",
        "SELECT * FROM \"logs-1,secret\"",
        "SELECT * FROM (SELECT n FROM secret)",
        "DESCRIBE secret",
        "SHOW COLUMNS FROM secret",
    ] {
        ann.no("POST", "/_sql", esql(q));
        ann.no("GET", "/_sql", esql(q));
    }
    // A filter cannot fetch from elsewhere what the query may not read.
    let far = json!({"terms": {"n": {"index": "secret", "id": "4", "path": "n"}}});
    for p in ["_query", "_sql"] {
        let q = if p == "_sql" { "SELECT n FROM \"logs-1\"" } else { "FROM logs-1 | KEEP n" };
        let (st, v) = ann.req("POST", &format!("/{p}"), json!({"query": q, "filter": far}));
        assert!(st >= 400, "{v}");
        let near = json!({"term": {"n": 2}});
        assert_eq!(first(&ann.ok("POST", &format!("/{p}"), json!({"query": q, "filter": near}))), [2]);
    }
    // Which tables there are is only told about those.
    let names = |u: &As| -> Vec<String> {
        let v = u.ok("POST", "/_sql", esql("SHOW TABLES"));
        let mut l: Vec<String> =
            v["rows"].as_array().unwrap().iter().map(|r| r[1].as_str().unwrap().to_string()).collect();
        l.sort();
        l
    };
    assert_eq!(names(&ann), ["bosses", "logs-1", "logs-2"]);
    assert!(names(&root).contains(&"secret".to_string()));
    let told = |q: &str| ann.raw("POST", "/_sql", esql(q)).1;
    assert!(told("DESCRIBE \"*\"").contains("\"boss\"") && told("DESCRIBE \"*\"").contains("\"word\""));
    for q in [
        "DESCRIBE \"sec*\"",
        "SHOW COLUMNS FROM \"sec*\"",
        "SHOW COLUMNS FROM \"hid*\"",
        "SHOW TABLES LIKE 'sec%'",
    ] {
        let v = told(q);
        assert!(!["\"word\"", "\"boss\"", "\"secret\""].iter().any(|w| v.contains(w)), "{q}: {v}");
    }
    // Neither those who only write nor those who only look at settings read rows.
    for (who, u) in [("nobody", &nobody), ("writer", &writer), ("looker", &looker)] {
        for q in ["FROM logs-1", "FROM secret | STATS COUNT(*)", "FROM logs-1 | KEEP n | LIMIT 0"] {
            let (st, v) = u.req("POST", "/_query", esql(q));
            assert_eq!(st, 403, "{who} {q}: {v}");
        }
        for q in ["SELECT * FROM \"logs-1\"", "SELECT COUNT(*) FROM secret", "DESCRIBE \"logs-1\""] {
            let (st, v) = u.req("POST", "/_sql", esql(q));
            assert_eq!(st, 403, "{who} {q}: {v}");
        }
        let (st, v) = u.req("POST", "/_sql", esql("SHOW TABLES"));
        assert!(st == 403 || v["rows"] == json!([]), "{who}: {v}");
        let (st, v) = u.req("POST", "/_query", esql("FROM *"));
        assert!(st >= 400 || v["values"] == json!([]), "{who}: {v}");
    }
    assert_eq!(t.req("POST", "/_query", esql("ROW a = 1")).0, 401);
    assert_eq!(t.req("POST", "/_sql", esql("SELECT 1")).0, 401);
}

#[test]
fn tables_show_some_of_the_documents() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for n in 0..60 {
        let team = if n % 3 == 0 { "a" } else { "b" };
        let refresh = if n % 20 == 19 { "?refresh=true" } else { "" };
        let d = json!({"n": n, "team": team, "boss": format!("boss {n}"), "tags": [n, n + 1]});
        root.ok("PUT", &format!("/people/_doc/{n}{refresh}"), d);
    }
    let lookup = json!({"settings": {"index": {"mode": "lookup"}}, "mappings": {"properties": {
        "n": {"type": "long"}, "team": {"type": "keyword"}, "pay": {"type": "long"}}}});
    root.ok("PUT", "/people-pay", lookup);
    for (n, team) in [(0, "a"), (1, "b"), (3, "b")] {
        root.ok(
            "PUT",
            &format!("/people-pay/_doc/{n}?refresh=true"),
            json!({"n": n, "team": team, "pay": 100 + n}),
        );
    }
    add(
        &t,
        "ann",
        json!({"indices": [{"names": ["people*"], "privileges": ["read"], "query": {"term": {"team": "a"}}}]}),
    );
    let ann = of(&t, "ann");
    let mine: Vec<i64> = (0..60).filter(|n| n % 3 == 0).collect();
    for q in [
        "FROM people | KEEP n",
        "FROM people | WHERE team == \"a\" OR team == \"b\" | KEEP n",
        "FROM people | WHERE NOT team == \"zzz\" | KEEP n",
        "FROM people | WHERE LENGTH(team) == 1 | KEEP n",
        "FROM people | SORT boss DESC | KEEP n",
        "FROM people | STATS c = COUNT(*) BY n | KEEP n",
        "FROM people METADATA _id | WHERE _id IS NOT NULL | KEEP n",
        "FROM people | WHERE team IS NULL OR n >= 0 | KEEP n",
    ] {
        assert_eq!(first(&ann.ok("POST", "/_query", esql(q))), mine, "{q}");
    }
    for (q, n) in [
        ("FROM people | STATS COUNT(*)", 20),
        ("FROM people | WHERE team == \"b\" | STATS COUNT(*)", 0),
        ("FROM people | STATS COUNT_DISTINCT(boss)", 20),
        ("FROM people | STATS MAX(n)", 57),
        ("FROM people | WHERE QSTR(\"team:b\") | STATS COUNT(*)", 0),
        ("FROM people | WHERE KQL(\"NOT team:a\") | STATS COUNT(*)", 0),
    ] {
        assert_eq!(first(&ann.ok("POST", "/_query", esql(q))), [n], "{q}");
    }
    for (q, n) in [
        ("SELECT COUNT(*) FROM people", 20),
        ("SELECT COUNT(*) FROM people WHERE team <> 'a'", 0),
        ("SELECT COUNT(*) FROM people WHERE NOT (n BETWEEN 0 AND 2)", 19),
        ("SELECT COUNT(DISTINCT boss) FROM people", 20),
        ("SELECT COUNT(*) FROM people WHERE QUERY('team:b')", 0),
    ] {
        assert_eq!(first(&ann.ok("POST", "/_sql", esql(q))), [n], "{q}");
    }
    // Nor does the filter of a request widen it, nor another index that is looked up.
    let all = json!({"query": "FROM people | KEEP n", "filter": {"bool": {"should": [{"match_all": {}}]}}});
    assert_eq!(first(&ann.ok("POST", "/_query", all)), mine);
    let q = "FROM people | WHERE n < 4 | DROP team | LOOKUP JOIN people-pay ON n | KEEP n, pay | SORT n";
    let seen = |u: &As| u.ok("POST", "/_query", esql(q))["values"].clone();
    assert_eq!(seen(&root), json!([[0, 100], [1, 101], [2, null], [3, 103]]));
    assert_eq!(seen(&ann), json!([[0, 100], [3, null]]));
    // Page after page.
    let mut v = ann.ok("POST", "/_sql", json!({"query": "SELECT n FROM people", "fetch_size": 7}));
    let mut l = first(&v);
    while let Some(c) = v["cursor"].as_str() {
        v = ann.ok("POST", "/_sql", json!({ "cursor": c }));
        l.extend(first(&v));
    }
    l.sort();
    assert_eq!(l, mine);
    // What is waiting belongs to who asked for it.
    add(&t, "bob", can(&["people*"], &["read"]));
    let bob = of(&t, "bob");
    for fetch in ["SELECT n FROM people", "SELECT n FROM people ORDER BY boss"] {
        let v = bob.ok("POST", "/_sql", json!({"query": fetch, "fetch_size": 7}));
        let c = json!({"cursor": v["cursor"]});
        for (p, b) in [("_sql", &c), ("_sql/close", &c)] {
            let (st, v) = ann.req("POST", &format!("/{p}"), b.clone());
            assert!(st == 404 || st == 403 || v["succeeded"] == false, "{p}: {st} {v}");
        }
        assert_eq!(bob.ok("POST", "/_sql", c.clone())["rows"].as_array().unwrap().len(), 7);
        assert_eq!(bob.ok("POST", "/_sql/close", c)["succeeded"], true);
    }
    let b = json!({"query": "FROM people | KEEP n", "keep_on_completion": true});
    let id = bob.ok("POST", "/_query/async", b)["id"].as_str().unwrap().to_string();
    for (m, p) in [("GET", "_query/async"), ("DELETE", "_query/async"), ("GET", "_sql/async")] {
        assert!(matches!(ann.req(m, &format!("/{p}/{id}"), Value::Null).0, 403 | 404), "{m} {p}");
    }
    assert_eq!(
        bob.ok("GET", &format!("/_query/async/{id}"), Value::Null)["values"].as_array().unwrap().len(),
        60
    );
    // Rights that were taken away end what was still to be read.
    let v = bob.ok("POST", "/_sql", json!({"query": "SELECT n FROM people", "fetch_size": 7}));
    root.ok("PUT", "/_security/role/bob", can(&["other"], &["read"]));
    let (st, v) = bob.req("POST", "/_sql", json!({"cursor": v["cursor"]}));
    assert!(matches!(st, 403 | 404), "{st} {v}");
}

/// A filter that cannot be asked about shows nothing, instead of everything.
#[test]
fn filters_and_what_mappings_say() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let p = json!({
        "n": {"type": "long"}, "team": {"type": "keyword", "index": false, "doc_values": false}, "slow": {"type": "keyword", "index": false},
        "even": {"type": "boolean", "script": "emit(doc['n'].value % 2 == 0)"}, "bad": {"type": "long", "script": "emit(10 / (doc['n'].value - 1))"},
        "low": {"type": "keyword", "normalizer": "lowercase"}, "day": {"type": "date", "format": "dd/MM/yyyy"}});
    root.ok("PUT", "/x", json!({"mappings": {"_source": {"excludes": ["slow"]}, "properties": p}}));
    for n in 0..4 {
        let d = json!({"n": n, "team": "a", "slow": if n < 2 { "a" } else { "b" }, "low": if n < 1 { "Me" } else { "You" }, "day": format!("0{}/02/2024", n + 1)});
        root.ok("PUT", &format!("/x/_doc/{n}?refresh=true"), d);
    }
    let who = |name: &str, q: Value| {
        add(&t, name, json!({"indices": [{"names": ["x"], "privileges": ["read"], "query": q}]}));
        let u = of(&t, name);
        let r = u.req("POST", "/x/_search", json!({"size": 10, "sort": ["n"]}));
        let l = (r.0 == 200).then(|| ns(&r.1));
        // The same for a single document, and in SQL.
        let one = |n: &i64| u.req("GET", &format!("/x/_doc/{n}"), Value::Null).0 == 200;
        let seen: Vec<i64> = (0..4).filter(one).collect();
        if name == "bad" {
            assert_eq!(seen, [0, 2, 3]);
        } else {
            assert_eq!(seen, l.clone().unwrap_or_default(), "{name}");
        }
        let q = u.req("POST", "/_sql", json!({"query": "SELECT n FROM x ORDER BY n"}));
        let s = (q.0 == 200)
            .then(|| q.1["rows"].as_array().unwrap().iter().map(|r| r[0].as_i64().unwrap()).collect());
        assert_eq!(s, l, "{name}: {}", q.1);
        l
    };
    assert_eq!(who("even", json!({"term": {"even": true}})), Some(vec![0, 2]));
    assert_eq!(who("slow", json!({"term": {"slow": "a"}})), Some(vec![0, 1]));
    assert_eq!(who("low", json!({"term": {"low": "ME"}})), Some(vec![0]));
    assert_eq!(
        who("day", json!({"range": {"day": {"gte": "02/02/2024", "lt": "04/02/2024"}}})),
        Some(vec![1, 2])
    );
    // No index, so no answer.
    assert_eq!(who("team", json!({"term": {"team": "a"}})), None);
    assert_eq!(who("noteam", json!({"bool": {"must_not": [{"term": {"team": "a"}}]}})), None);
    // Without the script of one document it is not known who may see it.
    assert_eq!(who("bad", json!({"bool": {"must_not": [{"range": {"bad": {"gte": 100}}}]}})), None);
}

#[test]
fn analyzers_read_no_files() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let at = "/etc/passwd";
    let parts = [
        ("filter", json!({"type": "stop", "stopwords_path": at})),
        ("filter", json!({"type": "synonym", "synonyms_path": at})),
        ("filter", json!({"type": "synonym_graph", "synonyms_path": at})),
        ("filter", json!({"type": "synonym", "synonyms_set": "own"})),
        ("filter", json!({"type": "keep", "keep_words_path": at})),
        ("filter", json!({"type": "keyword_marker", "keywords_path": at})),
        ("filter", json!({"type": "stemmer_override", "rules_path": at})),
        ("filter", json!({"type": "common_grams", "common_words_path": at})),
        ("filter", json!({"type": "elision", "articles_path": at})),
        ("filter", json!({"type": "dictionary_decompounder", "word_list_path": at})),
        ("filter", json!({"type": "word_delimiter", "protected_words_path": at})),
        ("filter", json!({"type": "word_delimiter_graph", "type_table_path": at})),
        ("filter", json!({"type": "hunspell", "locale": "../../etc"})),
        ("char_filter", json!({"type": "mapping", "mappings_path": at})),
    ];
    for (kind, part) in &parts {
        let mut a = json!({"tokenizer": "standard"});
        a[*kind] = json!(["p"]);
        let own = json!({"settings": {"analysis": {*kind: {"p": part}, "analyzer": {"a": a}}}});
        let r = root.req("PUT", "/files", own.clone());
        assert_eq!(r.0, 400, "{part}: {}", r.1);
        assert!(!r.1.to_string().contains("root:"), "{}", r.1);
        assert_eq!(
            root.req("PUT", "/_index_template/files", json!({"index_patterns": ["f*"], "template": own})).0,
            400
        );
        let mut ask = json!({"tokenizer": "standard", "text": "root"});
        ask[*kind] = json!([part]);
        let r = root.req("POST", "/_analyze", ask);
        assert_eq!(r.0, 400, "{part}: {}", r.1);
        assert!(!r.1.to_string().contains("root:"), "{}", r.1);
    }
    let own =
        json!({"settings": {"analysis": {"analyzer": {"a": {"type": "english", "stopwords_path": at}}}}});
    assert_eq!(root.req("PUT", "/files", own).0, 400);
}

#[test]
fn who_may_analyze() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let own = json!({"analysis": {"analyzer": {"a": {"type": "stop", "stopwords": ["secret"]}}}});
    root.ok("PUT", "/x", json!({"settings": own}));
    add(&t, "reader", can(&["x"], &["read"]));
    add(&t, "looker", can(&["x"], &["view_index_metadata"]));
    add(&t, "other", can(&["y"], &["all"]));
    let ask = json!({"analyzer": "a", "text": "a secret word"});
    let words =
        |v: Value| v["tokens"].as_array().unwrap().iter().map(|t| t["token"].clone()).collect::<Vec<_>>();
    assert_eq!(words(of(&t, "looker").ok("POST", "/x/_analyze", ask.clone())), ["a", "word"]);
    // What it leaves out is a matter of the settings, which these cannot see.
    of(&t, "reader").no("POST", "/x/_analyze", ask.clone());
    of(&t, "other").no("POST", "/x/_analyze", ask.clone());
    let plain = json!({"analyzer": "standard", "text": "A Word"});
    assert_eq!(words(of(&t, "other").ok("POST", "/_analyze", plain)), ["a", "word"]);
}

#[test]
fn words_of_hidden_documents() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let p = json!({
        "n": {"type": "long"}, "team": {"type": "keyword"}, "secret": {"type": "text"},
        "m": {"type": "text", "fielddata": true, "analyzer": "english"},
        "l": {"type": "nested", "properties": {"w": {"type": "text", "fielddata": true}}}});
    root.ok("PUT", "/x", json!({"mappings": {"properties": p}}));
    for n in 0..40 {
        let (team, m) = match n % 4 {
            0 => ("a", "foxes jumped over apples"),
            _ => ("b", "foxes buried treasures"),
        };
        let d =
            json!({"n": n, "team": team, "m": m, "secret": "blue apples", "l": [{"w": m}, {"w": "both"}]});
        root.ok("PUT", &format!("/x/_doc/{n}"), d);
    }
    root.ok("POST", "/x/_refresh", Value::Null);
    let filter = json!({"bool": {"must": [{"term": {"team": "a"}}, {"match": {"secret": "apples"}}]}});
    add(&t, "a", json!({"indices": [{"names": ["x"], "privileges": ["read"], "query": filter}]}));
    let u = of(&t, "a");
    let ask = |b: Value| u.ok("POST", "/x/_search", b);
    let words = |v: &Value| {
        let l = v["buckets"].as_array().unwrap_or_else(|| panic!("{v}"));
        l.iter()
            .map(|b| (b["key"].as_str().unwrap().to_string(), b["doc_count"].as_i64().unwrap()))
            .collect::<Vec<_>>()
    };
    let own = [("appl", 10), ("fox", 10), ("jump", 10), ("over", 10)].map(|(w, n)| (w.to_string(), n));
    let aggs = json!({
        "w": {"terms": {"field": "m", "size": 50}},
        "s": {"significant_text": {"field": "m", "size": 50, "min_doc_count": 1}},
        "c": {"cardinality": {"field": "m"}},
        "g": {"global": {}, "aggs": {"w": {"terms": {"field": "m", "size": 50}}}},
        "l": {"nested": {"path": "l"}, "aggs": {"w": {"terms": {"field": "l.w", "size": 50}}}}});
    let r = ask(json!({"size": 0, "aggs": aggs}));
    let a = &r["aggregations"];
    assert_eq!(words(&a["w"]), own);
    assert_eq!(words(&a["g"]["w"]), own);
    assert_eq!(a["c"]["value"], 4);
    assert!(!r.to_string().contains("buri") && !r.to_string().contains("treasure"), "{r}");
    assert_eq!(words(&a["l"]["w"]).len(), 5, "{r}");
    // Sorted by their first word, and seen by scripts, there are only those that may be seen.
    let r = ask(
        json!({"size": 50, "sort": [{"m": "asc"}], "script_fields": {"w": {"script": "doc['m'].size()"}}}),
    );
    let hits = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 10);
    assert!(hits.iter().all(|h| h["sort"] == json!(["appl"]) && h["fields"]["w"] == json!([4])), "{r}");
    // All kinds of queries for words.
    for q in [
        json!({"match": {"m": "treasure"}}),
        json!({"match_phrase": {"m": "foxes buried"}}),
        json!({"match_phrase_prefix": {"m": "foxes bur"}}),
        json!({"match_bool_prefix": {"m": "bur"}}),
        json!({"fuzzy": {"m": "burx"}}),
        json!({"prefix": {"m": "bur"}}),
        json!({"query_string": {"query": "m:(bur* OR /treas.*/)"}}),
        json!({"simple_query_string": {"query": "treasure buried", "fields": ["m"]}}),
        json!({"combined_fields": {"query": "treasure", "fields": ["m"]}}),
        json!({"nested": {"path": "l", "query": {"match": {"l.w": "treasures"}}}}),
    ] {
        assert_eq!(ask(json!({"query": q}))["hits"]["total"]["value"], 0, "{q}");
        let all = root.ok("POST", "/x/_search", json!({"query": q}));
        assert_eq!(all["hits"]["total"]["value"], 30, "{q}");
    }
    // What the filter looks for is not marked, only what was asked for.
    let marks = json!({"fields": {"*": {}}, "require_field_match": false});
    let r = ask(json!({"query": {"match": {"m": "jumping"}}, "highlight": marks, "size": 1}));
    let h = &r["hits"]["hits"][0]["highlight"];
    assert_eq!(h["m"], json!(["foxes <em>jumped</em> over apples"]), "{r}");
    assert!(h.get("secret").is_none() && h.get("team").is_none(), "{r}");
}

#[test]
fn reasons_and_values_of_hidden_documents() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let p = json!({
        "n": {"type": "long"}, "team": {"type": "keyword"}, "m": {"type": "text"}, "k": {"type": "keyword"},
        "l": {"type": "nested", "properties": {"w": {"type": "text"}}}});
    root.ok("PUT", "/x", json!({"mappings": {"properties": p}}));
    root.ok("PUT", "/open", json!({"mappings": {"properties": p}}));
    for n in 0..12 {
        let (team, m) = if n % 2 == 0 { ("a", "fox jumped") } else { ("sesame", "foxglove burned fog") };
        let d = json!({"n": n, "team": team, "m": m, "k": m, "l": [{"w": m}]});
        root.ok("PUT", &format!("/x/_doc/{n}"), d.clone());
        root.ok("PUT", &format!("/open/_doc/{n}"), d);
    }
    root.ok("POST", "/x,open/_refresh", Value::Null);
    let filter = json!({"bool": {"must_not": [{"term": {"team": "sesame"}}]}});
    add(
        &t,
        "ann",
        json!({"indices": [
            {"names": ["x"], "privileges": ["read"], "query": filter},
            {"names": ["open"], "privileges": ["read"]}
        ]}),
    );
    let ann = of(&t, "ann");
    let all = json!({"match_all": {}});
    // Neither other words nor the filter are told.
    let quiet = |v: &Value, about: &str| {
        let s = v.to_string();
        assert!(!["foxglove", "burned", "fog", "sesame"].iter().any(|w| s.contains(w)), "{about}: {s}");
    };
    for q in [
        all.clone(),
        json!({"match": {"m": "fox"}}),
        json!({"match": {"m": {"query": "fox", "fuzziness": 1}}}),
        json!({"match": {"m": {"query": "fxx", "fuzziness": 2}}}),
        json!({"match_phrase_prefix": {"m": "fo"}}),
        json!({"match_phrase_prefix": {"m": "fox ju"}}),
        json!({"match_bool_prefix": {"m": "jumped fo"}}),
        json!({"multi_match": {"query": "fo", "fields": ["m", "l.w"], "type": "phrase_prefix"}}),
        json!({"multi_match": {"query": "fxx", "fields": ["m"], "fuzziness": "AUTO"}}),
        json!({"fuzzy": {"m": "fxx"}}),
        json!({"fuzzy": {"k": {"value": "fox jumpee", "fuzziness": 2}}}),
        json!({"prefix": {"m": "fo"}}),
        json!({"wildcard": {"m": "f*"}}),
        json!({"regexp": {"m": "f.*"}}),
        json!({"query_string": {"query": "m:fo* OR m:fxx~ OR m:/f.x/"}}),
        json!({"query_string": {"query": "\"fox jum\"~2 fo*", "default_field": "m"}}),
        json!({"simple_query_string": {"query": "fo* fxx~1", "fields": ["m"]}}),
        json!({"span_multi": {"match": {"prefix": {"m": "fo"}}}}),
        json!({"span_near": {"clauses": [{"span_multi": {"match": {"prefix": {"m": "fo"}}}}, {"span_term": {"m": "jumped"}}], "slop": 1}}),
        json!({"intervals": {"m": {"prefix": {"prefix": "fo"}}}}),
        json!({"intervals": {"m": {"fuzzy": {"term": "fxx"}}}}),
        json!({"more_like_this": {"fields": ["m"], "like": "fox jumped", "min_term_freq": 1, "min_doc_freq": 1}}),
        json!({"nested": {"path": "l", "query": {"match_phrase_prefix": {"l.w": "fo"}}}}),
        json!({"function_score": {"query": {"fuzzy": {"m": "fxx"}}, "functions": [{"weight": 2}], "min_score": 0}}),
        json!({"script_score": {"query": {"prefix": {"m": "fo"}}, "script": "1", "min_score": 0.5}}),
        json!({"script": {"script": "doc['n'].value >= 0"}}),
    ] {
        let r = ann.ok("POST", "/x/_search", json!({"query": q, "explain": true, "size": 20}));
        assert!(r["hits"]["total"]["value"] == 6, "{q}: {r}");
        assert!(r["hits"]["hits"][0]["_explanation"].is_object(), "{q}: {r}");
        quiet(&r, &q.to_string());
        let r = ann.ok("POST", "/x/_explain/2", json!({ "query": q }));
        assert_eq!(r["matched"], true, "{q}");
        quiet(&r, &q.to_string());
        // As if it was not there.
        for id in ["3", "99"] {
            let r = ann.req("POST", &format!("/x/_explain/{id}?_source=true"), json!({ "query": q }));
            assert_eq!(r, (404, json!({"_index": "x", "_id": id, "matched": false})), "{q}");
        }
        let r = ann.ok("POST", "/x/_validate/query?explain=true&rewrite=true", json!({ "query": q }));
        assert_eq!(r["valid"], true, "{q}: {r}");
        quiet(&r, &q.to_string());
        // Where nothing is hidden, everything is told.
        let r = ann.ok("POST", "/open/_explain/3", json!({ "query": q }));
        assert!(r["explanation"].is_object(), "{q}: {r}");
    }
    // Nobody else has to ask in this way, and it helps nobody.
    let b = json!({"query": {"pudu_about": {"id": "3", "query": all}}, "explain": true});
    assert_eq!(ann.ok("POST", "/x/_search", b)["hits"]["total"]["value"], 0);

    let values = |i: &str, b: Value| ann.ok("POST", &format!("/{i}/_terms_enum"), b)["terms"].clone();
    assert_eq!(values("x", json!({"field": "k", "string": "fo"})), json!(["fox jumped"]));
    assert_eq!(values("x", json!({"field": "team"})), json!(["a"]));
    assert_eq!(values("open", json!({"field": "team"})), json!(["a", "sesame"]));
    assert_eq!(
        values("x*", json!({"field": "team", "index_filter": {"term": {"team": "sesame"}}})),
        json!([])
    );

    add(&t, "bob", can(&["y"], &["read"]));
    add(&t, "eve", can(&["x"], &["view_index_metadata", "monitor", "write"]));
    for who in ["bob", "eve"] {
        let u = of(&t, who);
        u.no("POST", "/x/_explain/2", json!({ "query": all }));
        u.no("POST", "/x/_validate/query", json!({ "query": all }));
        u.no("POST", "/x/_terms_enum", json!({"field": "k"}));
        assert_eq!(
            u.req("POST", "/_validate/query?explain=true", json!({ "query": all })).1["explanations"],
            Value::Null
        );
    }

    // The pages of a scroll belong to whoever began it, and are narrowed as well.
    let first = ann.ok(
        "POST",
        "/x/_search?scroll=1m",
        json!({"size": 4, "sort": ["n"], "aggs": {"t": {"terms": {"field": "team"}}}}),
    );
    assert_eq!(ns(&first), [0, 2, 4, 6]);
    quiet(&first["aggregations"], "aggregations");
    let id = json!({"scroll_id": first["_scroll_id"], "scroll": "1m"});
    for who in ["bob", "root"] {
        assert_eq!(of(&t, who).req("POST", "/_search/scroll", id.clone()).0, 404, "{who}");
        assert_eq!(of(&t, who).ok("DELETE", "/_search/scroll", id.clone())["num_freed"], 0, "{who}");
    }
    assert_eq!(ns(&ann.ok("POST", "/_search/scroll", id.clone())), [8, 10]);
    for n in 0..2 {
        let b = json!({"slice": {"id": n, "max": 2}, "size": 20});
        assert!(ns(&ann.ok("POST", "/x/_search?scroll=1m", b)).iter().all(|n| n % 2 == 0));
    }
    let r = ann.ok("POST", "/x/_search", json!({"query": all, "rescore": {"query": {"rescore_query": {"script_score": {"query": all, "script": "doc['n'].value"}}}}, "size": 20}));
    assert_eq!(ns(&r), [0, 2, 4, 6, 8, 10]);
    let r = ann.ok(
        "POST",
        "/x/_search",
        json!({"query": {"pinned": {"ids": ["3", "4"], "organic": all}}, "size": 20}),
    );
    assert_eq!((ns(&r), &r["hits"]["hits"][0]["_id"]), (vec![0, 2, 4, 6, 8, 10], &json!("4")));
    let groups = json!({"collapse": {"field": "k", "inner_hits": {"name": "i", "size": 20}}});
    let r = ann.ok("POST", "/x/_search", groups);
    assert_eq!(ns(&r["hits"]["hits"][0]["inner_hits"]["i"]), [0, 2, 4, 6, 8, 10]);
    quiet(&r, "groups");
}

#[test]
fn scores_with_and_without_a_filter() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let p = json!({"n": {"type": "long"}, "at": {"type": "date"}, "m": {"type": "text"}, "team": {"type": "keyword"}});
    root.ok("PUT", "/x", json!({"mappings": {"properties": p}}));
    for n in 1..9 {
        let d = json!({"n": n, "m": "a word", "at": format!("2024-01-0{n}"), "team": "a"});
        root.ok("PUT", &format!("/x/_doc/{n}"), d);
    }
    root.ok("POST", "/x/_refresh", Value::Null);
    add(
        &t,
        "a",
        json!({"indices": [{"names": ["x"], "privileges": ["read"], "query": {"term": {"team": "a"}}}]}),
    );
    let own = |q: &Value, u: &str| -> Vec<(i64, f64)> {
        let r = of(&t, u).ok("POST", "/x/_search", json!({"query": q}));
        let l = r["hits"]["hits"].as_array().unwrap();
        let mut l: Vec<_> =
            l.iter().map(|h| (h["_source"]["n"].as_i64().unwrap(), h["_score"].as_f64().unwrap())).collect();
        l.sort_by_key(|h| h.0);
        l
    };
    let near = json!({"distance_feature": {"field": "at", "origin": "2024-01-08T00:00:00.000Z", "pivot": "1d", "boost": 4}});
    let script = json!({"script": {"script": "doc['n'].value > 2", "boost": 3}});
    let score = json!({"script_score": {"query": script, "script": "_score + doc['n'].value", "boost": 2}});
    let sum = json!({"function_score": {"query": {"match": {"m": {"query": "word", "boost": 2}}}, "field_value_factor": {"field": "n"}, "boost_mode": "replace", "boost": 5}});
    for q in [&near, &script, &score, &sum] {
        let all = own(q, "root");
        assert_eq!(all, own(q, "a"), "{q}");
        let more = json!({"bool": {"must": [q], "boost": 2}});
        assert_eq!(own(&more, "root"), own(&more, "a"), "{q}");
    }
    assert_eq!(own(&near, "a")[7], (8, 4.0));
    assert_eq!(own(&script, "a")[0], (3, 3.0));
    assert_eq!(own(&score, "a")[0], (3, 12.0));
    // A boost is for the query in it, whose score is not used here.
    assert_eq!(own(&sum, "a")[0], (1, 1.0));
}

/// Queries can take values and words from other documents, but only from those that the user may read.
#[test]
fn what_queries_look_up() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    root.ok("PUT", "/secret/_doc/1?refresh=true", json!({"n": 1, "word": "open-3", "msg": "a word open"}));
    root.ok("PUT", "/people2/_doc/1?refresh=true", json!({"n": 21, "team": "a", "word": "open-5"}));
    let act = |a: Value| json!({"actions": [{"add": a}]});
    let odd = json!({"index": "people", "alias": "people-low", "filter": {"range": {"n": {"lte": 4}}}});
    root.ok("POST", "/_aliases", act(odd));
    let ann = of(&t, "ann");
    let values = |i: &str, id: &str| json!({"terms": {"word": {"index": i, "id": id, "path": "word"}}});
    let like = |i: &str, id: &str| json!({"more_like_this": {"fields": ["msg"], "like": {"_index": i, "_id": id}, "min_term_freq": 1, "min_doc_freq": 1, "include": true, "minimum_should_match": 3}});
    let ask = |q: &Value| json!({"query": q, "size": 50});
    // What is hidden is as if it was not there.
    for (q, own, all) in [
        (values("people", "1"), vec![1], vec![1]),
        (values("people", "2"), vec![], vec![2]),
        (values("people", "99"), vec![], vec![]),
        (values("people2", "1"), vec![5], vec![5]),
        (values("people-low", "3"), vec![3], vec![3]),
        (values("people-low", "5"), vec![], vec![]),
        (like("people", "1"), vec![1, 3, 5, 7, 9], vec![1, 3, 5, 7, 9]),
        (like("people", "2"), vec![], vec![2, 4, 6, 8, 10]),
    ] {
        assert_eq!(ann.find("people", ask(&q)), own, "{q}");
        assert_eq!(root.find("people", ask(&q)), all, "{q}");
        let n = ann.ok("POST", "/people/_count", json!({ "query": q }))["count"].clone();
        assert_eq!(n, own.len(), "{q}");
        let a = json!({"size": 0, "aggs": {"a": {"filter": q}}});
        assert_eq!(ann.ok("POST", "/people/_search", a)["aggregations"]["a"]["doc_count"], own.len());
        let b = json!({"query": "FROM people | KEEP n | SORT n", "filter": q});
        assert_eq!(first(&ann.ok("POST", "/_query", b)), own);
        let b = json!({"query": "SELECT n FROM people ORDER BY n", "filter": q});
        assert_eq!(first(&ann.ok("POST", "/_sql", b)), own);
    }
    // Another index that may not be read is refused, by its name alone.
    for i in ["secret", "nothing"] {
        let q = values(i, "1");
        ann.no("POST", "/people/_search", ask(&q));
        ann.no("POST", "/people/_count", json!({ "query": q }));
        ann.no("POST", "/people/_async_search", ask(&q));
        ann.no("POST", "/people/_search", json!({"size": 0, "aggs": {"a": {"filter": q}}}));
        let deep = json!({"bool": {"must_not": [{"nested": {"path": "in", "query": q}}]}});
        ann.no("POST", "/people/_search", ask(&deep));
        ann.no("POST", "/_query", json!({"query": "FROM people | KEEP n", "filter": q}));
        ann.no("POST", "/_sql", json!({"query": "SELECT n FROM people", "filter": q}));
        ann.no(
            "POST",
            "/_reindex",
            json!({"source": {"index": "people", "query": q}, "dest": {"index": "mine"}}),
        );
        let r = ann.ok("POST", "/_msearch", json!(format!("{{\"index\":\"people\"}}\n{}\n", ask(&q))));
        assert_eq!(r["responses"][0]["status"], 403, "{r}");
        // Here there are just no words, as with a document that is missing.
        let r = ann.req("POST", "/people/_search", ask(&like(i, "1")));
        assert_eq!((r.0, ns(&r.1)), (200, vec![]));
    }
    // Nobody can say what the words of a document are.
    let mut own = like("people", "2");
    own["more_like_this"]["like"]["_words"] = json!({"": {"msg": {"a": 1, "word": 1, "hidden": 1}}});
    let (st, v) = ann.req("POST", "/people/_search", ask(&own));
    assert_eq!((st, &v["error"]["type"]), (400, &json!("parse_exception")), "{v}");
    // What is stored would be asked with the rights of somebody else, so it takes no values from elsewhere.
    for q in [values("people", "2"), like("people", "2")] {
        let r =
            root.req("POST", "/_aliases", act(json!({"index": "people", "alias": "people-x", "filter": q})));
        assert_eq!(r.0, 400, "{}", r.1);
        let role = json!({"indices": [{"names": ["people"], "privileges": ["read"], "query": q}]});
        let r = root.req("PUT", "/_security/role/odd", role);
        assert_eq!(r.0, 400, "{}", r.1);
        let rule = json!({"index": "people", "every": "1h", "window": "1d", "above": 0, "query": q});
        let r = root.req("PUT", "/_pudu/alert/odd", rule);
        assert_eq!(r.0, 400, "{}", r.1);
    }
    // Those who change what they find need the same rights.
    add(&t, "bob", can(&["people"], &["read", "write"]));
    let bob = of(&t, "bob");
    for p in ["/people/_delete_by_query", "/people/_update_by_query"] {
        bob.no("POST", p, json!({"query": values("secret", "1")}));
    }
    let r = bob.ok("POST", "/people/_delete_by_query?refresh=true", json!({"query": values("people", "3")}));
    assert_eq!(r["deleted"], 1);
    assert_eq!(root.find("people", json!({"size": 50})), [1, 2, 4, 5, 6, 7, 8, 9, 10]);
}

#[test]
fn what_policies_copy() {
    let t = server(|_| {});
    people(&t);
    let root = of(&t, "root");
    let def = json!({"match": {"indices": "people", "match_field": "team", "enrich_fields": ["word"]}});
    root.ok("PUT", "/_enrich/policy/teams", def.clone());
    root.ok("PUT", "/_enrich/policy/teams/_execute", Value::Null);
    root.ok("GET", "/.enrich-teams/_search", Value::Null);

    // Those who do not see all documents cannot have them copied.
    let some = json!({"names": ["people"], "privileges": ["read", "view_index_metadata"],
                      "query": {"term": {"team": "a"}}});
    add(&t, "few", json!({"cluster": ["manage_enrich"], "indices": [some]}));
    add(&t, "blind", json!({"cluster": ["manage_enrich"], "indices": []}));
    add(
        &t,
        "half",
        json!({"cluster": ["manage_enrich"], "indices": [{"names": ["people"], "privileges": ["read"]}]}),
    );
    for who in ["few", "blind", "half"] {
        let u = of(&t, who);
        u.no("PUT", "/_enrich/policy/mine", def.clone());
        u.no("PUT", "/_enrich/policy/teams/_execute", Value::Null);
        u.no("GET", "/.enrich-teams/_search", Value::Null);
        assert_eq!(u.ok("GET", "/_enrich/policy/mine", Value::Null), json!({"policies": []}));
    }
    let all = json!({"names": ["people"], "privileges": ["read", "view_index_metadata"]});
    add(&t, "whole", json!({"cluster": ["manage_enrich"], "indices": [all]}));
    let whole = of(&t, "whole");
    whole.ok("PUT", "/_enrich/policy/mine", def.clone());
    whole.ok("PUT", "/_enrich/policy/mine/_execute", Value::Null);
    whole.ok("DELETE", "/_enrich/policy/mine", Value::Null);

    // The copy is not among the indices of a pattern.
    let every = json!([{"names": ["*"], "privileges": ["read", "view_index_metadata"]}]);
    add(&t, "every", json!({ "indices": every }));
    let u = of(&t, "every");
    for p in [
        "/*/_search?expand_wildcards=all",
        "/_all/_search?expand_wildcards=all",
        "/_search?expand_wildcards=all",
    ] {
        let r = u.ok("GET", &format!("{p}&size=100"), Value::Null);
        assert!(!r.to_string().contains(".enrich-"), "{p}: {r}");
        assert_eq!(ns(&r).len(), 10, "{r}");
        assert!(root.raw("GET", &format!("{p}&size=100"), Value::Null).1.contains(".enrich-teams-"));
    }
    let copy = root.ok("GET", "/.enrich-teams/_alias", Value::Null);
    let copy = keys(&copy)[0].to_string();
    for p in [
        ".enrich-teams/_search",
        &format!("{copy}/_search"),
        &format!("{copy}/_mapping"),
        &format!("{copy}/_doc/00000001"),
    ] {
        u.no("GET", &format!("/{p}"), Value::Null);
    }
    add(&t, "exact", can(&[".enrich-*"], &["read"]));
    of(&t, "exact").ok("GET", "/.enrich-teams/_search", Value::Null);

    // Nor do others show what is in it.
    let q = json!({"query": "ROW team = \"b\" | ENRICH teams"});
    u.no("POST", "/_query", q.clone());
    u.no("GET", "/_enrich/policy", Value::Null);
    u.no("GET", "/_enrich/_stats", Value::Null);
    let b = json!({
        "pipeline": {"processors": [{"enrich": {"policy_name": "teams", "field": "team", "target_field": "x"}}]},
        "docs": [{"_source": {"team": "b"}}]
    });
    add(&t, "pipes", json!({"cluster": ["read_pipeline"], "indices": every}));
    let r = of(&t, "pipes").ok("POST", "/_ingest/pipeline/_simulate", b.clone());
    assert!(!r.to_string().contains("hidden-") && r.to_string().contains("[monitor_enrich]"), "{r}");
    root.ok("PUT", "/_ingest/pipeline/teams", b["pipeline"].clone());
    let call = json!({"pipeline": {"processors": [{"pipeline": {"name": "teams"}}]}, "docs": b["docs"]});
    let r = of(&t, "pipes").ok("POST", "/_ingest/pipeline/_simulate", call);
    assert!(!r.to_string().contains("hidden-") && r.to_string().contains("[monitor_enrich]"), "{r}");
    add(&t, "seer", json!({"cluster": ["read_pipeline", "monitor_enrich"], "indices": every}));
    let u = of(&t, "seer");
    assert!(u.ok("POST", "/_ingest/pipeline/_simulate", b).to_string().contains("hidden-"));
    assert!(u.ok("POST", "/_query", q.clone()).to_string().contains("hidden-"));
    u.ok("GET", "/_enrich/policy", Value::Null);
    u.no("PUT", "/_enrich/policy/mine", def.clone());
    u.no("PUT", "/_enrich/policy/teams/_execute", Value::Null);
    u.no("DELETE", "/_enrich/policy/teams", Value::Null);
    for who in ["viewer", "enrich_user"] {
        root.ok("PUT", &format!("/_security/user/a_{who}"), json!({"password": PW, "roles": [who]}));
        of(&t, &format!("a_{who}")).ok("POST", "/_query", q.clone());
    }
    // How nodes tell each other is nothing for users.
    let b = json!({"index": copy, "uuid": "x", "policy": def});
    assert_eq!(root.req("PUT", "/_pudu/enrich/teams", b.clone()).0, 404);
    assert!(matches!(whole.req("PUT", "/_pudu/enrich/teams", b).0, 403 | 404));
}

#[test]
fn what_pipelines_and_tables_tell() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let p = json!({"processors": [{"convert": {"field": "word", "type": "integer"}}]});
    root.ok("PUT", "/_ingest/pipeline/numbers", p);
    let away = json!({"processors": [{"reroute": {"if": "ctx.to != null", "destination": "{{to}}"}}]});
    root.ok("PUT", "/_ingest/pipeline/away", away);
    for i in ["mine", "secret"] {
        root.ok("PUT", &format!("/{i}/_doc/1?refresh=true"), json!({"n": 1, "word": "hidden-word"}));
    }

    // Who may write but not read is told that it failed, not what is in the document.
    root.ok("PUT", "/mine/_settings", json!({"index": {"default_pipeline": "numbers"}}));
    add(&t, "blind", can(&["mine"], &["write"]));
    add(&t, "sees", can(&["mine"], &["write", "read"]));
    let up = || json!({"doc": {"n": 2}});
    let (st, e) = of(&t, "blind").req("POST", "/mine/_update/1", up());
    assert!(st == 400 && !e.to_string().contains("hidden-"), "{st} {e}");
    let (st, e) = of(&t, "sees").req("POST", "/mine/_update/1", up());
    assert!(st == 400 && e.to_string().contains("hidden-word"), "{st} {e}");

    // An update does not bring documents to where somebody may not write.
    root.ok("PUT", "/mine/_settings", json!({"index": {"default_pipeline": "away"}}));
    let u = of(&t, "sees");
    u.ok("POST", "/mine/_update/1", up());
    let (st, e) = u.req("POST", "/mine/_update/1", json!({"doc": {"to": "secret"}}));
    assert_eq!((st, &e["error"]["type"]), (403, &json!("security_exception")), "{e}");
    // One among many does not go through pipelines, only what is new does, and it stays in its index.
    let b = "{\"update\":{\"_id\":\"1\"}}\n{\"doc\":{\"to\":\"secret\"}}\n\
             {\"update\":{\"_id\":\"9\"}}\n{\"doc\":{\"to\":\"secret\"},\"doc_as_upsert\":true}\n";
    let r = u.ok("POST", "/mine/_bulk", json!(b));
    let one = |i: usize| (&r["items"][i]["update"]["status"], &r["items"][i]["update"]["_index"]);
    assert_eq!((one(0), one(1)), ((&json!(200), &json!("mine")), (&json!(201), &json!("mine"))), "{r}");
    root.ok("POST", "/_refresh", Value::Null);
    assert_eq!(root.ok("GET", "/secret/_count", Value::Null)["count"], 1);

    // Tables show the indices of whoever asks, and the machine only to those who watch it.
    add(&t, "looks", can(&["mine"], &["monitor"]));
    let u = of(&t, "looks");
    for table in ["indices", "shards", "segments"] {
        let (st, b) = u.raw("GET", &format!("/_cat/{table}?h=index"), Value::Null);
        assert!(st == 200 && b.contains("mine") && !b.contains("secret"), "{table}: {st} {b}");
        u.no("GET", &format!("/_cat/{table}/secret"), Value::Null);
    }
    let all =
        ["nodes", "allocation", "master", "thread_pool", "tasks", "templates", "repositories", "snapshots"];
    for table in all {
        u.no("GET", &format!("/_cat/{table}"), Value::Null);
    }
    for p in ["/_pudu/node", "/_pudu/node/segments/mine", "/_nodes/stats", "/_cluster/health"] {
        u.no("GET", p, Value::Null);
    }
    add(&t, "watches", json!({"cluster": ["monitor"]}));
    let u = of(&t, "watches");
    for p in ["/_cat/nodes", "/_cat/allocation", "/_cat/templates", "/_pudu/node", "/_nodes/stats"] {
        assert_eq!(u.raw("GET", p, Value::Null).0, 200, "{p}");
    }
}
