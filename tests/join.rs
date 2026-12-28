//! Documents that are the parents and children of others, which a `join` field makes them. How this answers is
//! compared with a real Elasticsearch; this is about many of them, changes, several nodes and who may see what.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::nodes::Nodes;
use common::{config, dir, T};
use pudu::config::{Config, User};
use serde_json::{json, Value};

fn shop() -> Value {
    json!({"properties": {
        "kin": {"type": "join", "relations": {"shop": ["offer", "worker"], "offer": "sale"}},
        "n": {"type": "long"}, "k": {"type": "keyword"}, "t": {"type": "text"},
        "rooms": {"type": "nested", "properties": {"size": {"type": "long"}}},
    }})
}

/// The type and the reason of a refusal.
fn why(t: &T, m: &str, path: &str, b: Value) -> (String, String) {
    let (st, v) = t.req(m, path, b.clone());
    assert_eq!(st, 400, "{m} {path} {b}: {v}");
    let mut e = &v["error"];
    while e["caused_by"].is_object() {
        e = &e["caused_by"];
    }
    (e["type"].as_str().unwrap().into(), e["reason"].as_str().unwrap().into())
}

fn lines(l: &[Value]) -> Value {
    json!(l.iter().map(|v| format!("{v}\n")).collect::<String>())
}

#[derive(Clone, Debug)]
struct Doc {
    kind: &'static str,
    parent: String,
    routing: String,
    n: i64,
    k: &'static str,
}

/// What is in the index, by id.
type All = BTreeMap<String, Doc>;

fn body(d: &Doc) -> Value {
    let kin = match d.kind {
        "shop" => json!("shop"),
        k => json!({"name": k, "parent": d.parent}),
    };
    json!({"kin": kin, "n": d.n, "k": d.k, "rooms": [{"size": d.n}, {"size": d.n + 1}]})
}

/// Shops with offers and workers, and sales of the offers, that are written in an order that has nothing to do with
/// who belongs to whom.
fn town(shops: usize) -> All {
    let mut out = All::new();
    let mut seed = 7u64;
    let mut any = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    let mut n = 0;
    let mut add = |out: &mut All, id: String, kind, parent: &str, routing: &str, k: usize| {
        n += 1;
        let d = Doc { kind, parent: parent.into(), routing: routing.into(), n, k: ["x", "y", "z"][k] };
        out.insert(id, d);
    };
    for s in 0..shops {
        let shop = format!("s{s}");
        // Some children have no parent.
        if s % 7 != 3 {
            add(&mut out, shop.clone(), "shop", "", &shop, any(3));
        }
        for o in 0..any(5) {
            let offer = format!("o{s}-{o}");
            add(&mut out, offer.clone(), "offer", &shop, &shop, any(3));
            for x in 0..any(3) {
                add(&mut out, format!("x{s}-{o}-{x}"), "sale", &offer, &shop, any(3));
            }
        }
        for w in 0..any(3) {
            add(&mut out, format!("w{s}-{w}"), "worker", &shop, &shop, any(3));
        }
    }
    out
}

/// Writes them in several segments.
fn write(t: &T, index: &str, all: &All) {
    let mut l: Vec<_> = all.iter().collect();
    l.sort_by_key(|(_, d)| d.n * 7919 % 1009);
    for some in l.chunks(l.len() / 4 + 1) {
        let mut b = Vec::new();
        for (id, d) in some {
            b.push(json!({"index": {"_id": id, "routing": d.routing}}));
            b.push(body(d));
        }
        let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), lines(&b));
        assert_eq!(r["errors"], false, "{r}");
    }
}

fn found(t: &T, index: &str, q: &Value) -> Vec<(String, f64)> {
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"query": q, "size": 5000}));
    let l = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(r["hits"]["total"]["value"], l.len(), "{q}");
    let mut l: Vec<_> =
        l.iter().map(|h| (h["_id"].as_str().unwrap().to_string(), h["_score"].as_f64().unwrap())).collect();
    l.sort_by(|a, b| a.0.cmp(&b.0));
    l
}

fn ids(t: &T, index: &str, q: Value) -> Vec<String> {
    found(t, index, &q).into_iter().map(|h| h.0).collect()
}

/// Compares what is found with what is known of the documents.
fn check(t: &T, index: &str, all: &All) {
    let own = |q: Value, wanted: &dyn Fn(&str, &Doc) -> bool| {
        let want: Vec<_> = all.iter().filter(|(id, d)| wanted(id, d)).map(|(id, _)| id.clone()).collect();
        assert_eq!(ids(t, index, q.clone()), want, "{index} {q}");
    };
    let children = |id: &str, kind: &str, k: &str| -> Vec<i64> {
        let l = all.values().filter(|c| c.kind == kind && c.parent == id && (k == "*" || c.k == k));
        l.map(|c| c.n).collect()
    };
    own(json!({"term": {"kin": "offer"}}), &|_, d| d.kind == "offer");
    own(json!({"term": {"kin#shop": "s5"}}), &|id, d| id == "s5" || d.parent == "s5" && d.kind != "sale");
    own(json!({"parent_id": {"type": "offer", "id": "s4"}}), &|_, d| d.kind == "offer" && d.parent == "s4");
    for kind in ["offer", "worker"] {
        let q = json!({"has_child": {"type": kind, "query": {"match_all": {}}}});
        own(q, &|id, d| d.kind == "shop" && !children(id, kind, "*").is_empty());
        let q = json!({"has_child": {"type": kind, "query": {"term": {"k": "x"}}}});
        own(q, &|id, d| d.kind == "shop" && !children(id, kind, "x").is_empty());
    }
    let q = json!({"has_child": {"type": "offer", "query": {"match_all": {}}, "min_children": 2, "max_children": 3}});
    own(q, &|id, d| d.kind == "shop" && (2..4).contains(&children(id, "offer", "*").len()));
    let q = json!({"has_child": {"type": "offer", "query": {"has_child": {"type": "sale", "query": {"term": {"k": "y"}}}}}});
    let sold = |id: &str| !children(id, "sale", "y").is_empty();
    own(q, &|id, d| {
        d.kind == "shop" && all.iter().any(|(o, c)| c.kind == "offer" && c.parent == id && sold(o))
    });
    let q = json!({"has_parent": {"parent_type": "shop", "query": {"term": {"k": "z"}}}});
    let of_z = |d: &Doc| all.get(&d.parent).is_some_and(|p| p.k == "z");
    own(q, &|_, d| ["offer", "worker"].contains(&d.kind) && of_z(d));
    let q = json!({"bool": {"must": {"term": {"kin": "shop"}}, "must_not": {"has_child": {"type": "offer", "query": {"match_all": {}}}}}});
    own(q, &|id, d| d.kind == "shop" && children(id, "offer", "*").is_empty());
    let q = json!({"has_child": {"type": "offer", "query": {"nested": {"path": "rooms", "query": {"range": {"rooms.size": {"lte": 40}}}}}}});
    own(q, &|id, d| d.kind == "shop" && children(id, "offer", "*").iter().any(|n| *n <= 40));
    // What the children count.
    let by_n = json!({"function_score": {"query": {"match_all": {}}, "field_value_factor": {"field": "n"}, "boost_mode": "replace"}});
    for (mode, f) in [
        ("sum", (|l| l.iter().sum::<i64>() as f64) as fn(&[i64]) -> f64),
        ("min", |l| *l.iter().min().unwrap() as f64),
        ("max", |l| *l.iter().max().unwrap() as f64),
        ("avg", |l| l.iter().sum::<i64>() as f64 / l.len() as f64),
        ("none", |_| 1.0),
    ] {
        let q = json!({"has_child": {"type": "offer", "query": by_n, "score_mode": mode}});
        for (id, s) in found(t, index, &q) {
            let want = f(&children(&id, "offer", "*"));
            assert!((s - want).abs() < want * 1e-5, "{mode} {id}: {s} {want}");
        }
    }
    let q = json!({"has_parent": {"parent_type": "shop", "query": by_n, "score": true}});
    let l = found(t, index, &q);
    assert!(!l.is_empty() && l.iter().all(|(id, s)| *s == all[&all[id].parent].n as f64), "{l:?}");
    // The same in aggregations.
    let aggs = json!({
        "shops": {"filter": {"term": {"kin": "shop"}}, "aggs": {"k": {"terms": {"field": "k"}, "aggs": {
            "offers": {"children": {"type": "offer"}, "aggs": {
                "k": {"terms": {"field": "k"}, "aggs": {"n": {"sum": {"field": "n"}}}},
                "sales": {"children": {"type": "sale"}},
            }},
        }}}},
        "sales": {"filter": {"term": {"kin": "sale"}}, "aggs": {
            "offers": {"parent": {"type": "sale"}, "aggs": {"n": {"sum": {"field": "n"}}}},
        }},
    });
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"size": 0, "aggs": aggs}));
    let a = &r["aggregations"];
    for k in ["x", "y", "z"] {
        let l = a["shops"]["k"]["buckets"].as_array().unwrap();
        let b = l.iter().find(|b| b["key"] == k).unwrap_or_else(|| panic!("{r}"));
        let offers: Vec<_> = all
            .iter()
            .filter(|(_, d)| d.kind == "offer" && all.get(&d.parent).is_some_and(|p| p.k == k))
            .collect();
        assert_eq!(b["offers"]["doc_count"], offers.len(), "{b}");
        let sales = offers.iter().map(|(id, _)| children(id, "sale", "*").len()).sum::<usize>();
        assert_eq!(b["offers"]["sales"]["doc_count"], sales, "{b}");
        for x in b["offers"]["k"]["buckets"].as_array().unwrap() {
            let own: Vec<_> = offers.iter().filter(|(_, d)| x["key"] == d.k).map(|o| o.1.n).collect();
            assert_eq!(
                (&x["doc_count"], &x["n"]["value"]),
                (&json!(own.len()), &json!(own.iter().sum::<i64>() as f64))
            );
        }
    }
    let sold: Vec<_> =
        all.iter().filter(|(id, d)| d.kind == "offer" && !children(id, "sale", "*").is_empty()).collect();
    let want = (json!(sold.len()), json!(sold.iter().map(|o| o.1.n).sum::<i64>() as f64));
    assert_eq!((&a["sales"]["offers"]["doc_count"], &a["sales"]["offers"]["n"]["value"]), (&want.0, &want.1));
}

#[test]
fn many_of_them() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    t.ok("PUT", "/i", json!({"mappings": shop()}));
    let mut all = town(120);
    write(&t, "i", &all);
    check(&t, "i", &all);
    // Some go, others are of another kind or have another parent now.
    for (n, id) in all.keys().cloned().collect::<Vec<_>>().into_iter().enumerate() {
        let path = |d: &Doc| format!("/i/_doc/{id}?routing={}", d.routing);
        if n % 9 == 0 {
            t.ok("DELETE", &path(&all[&id]), Value::Null);
            all.remove(&id);
        } else if n % 11 == 0 && all[&id].kind == "worker" {
            let d = all.get_mut(&id).unwrap();
            (d.kind, d.n) = ("offer", d.n + 1000);
            t.ok("PUT", &path(d), body(d));
        }
    }
    t.ok("POST", "/i/_refresh", Value::Null);
    check(&t, "i", &all);
    t.stop();
    let t = T::with(config(&d), d);
    check(&t, "i", &all);
    t.ok("POST", "/i/_forcemerge?max_num_segments=1", Value::Null);
    check(&t, "i", &all);
}

fn divided(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
    c.snapshots.paths = vec![c.data.parent().unwrap().join("backup")];
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, divided);
    let mut fields = shop();
    fields["properties"]["t"]["analyzer"] = json!("own");
    let own = json!({"analyzer": {"own": {"tokenizer": "keyword", "filter": ["reverse"]}}});
    l[0].ok("PUT", "/i", json!({"mappings": fields, "settings": {"number_of_shards": 3, "analysis": own}}));
    let all = town(60);
    l[2].ok("PUT", "/i/_doc/t?refresh=true", json!({"t": "word"}));
    let reversed = |i: &str| ids(&l[0], i, json!({"term": {"t": "drow"}}));
    assert_eq!(reversed("i"), ["t"]);
    write(&l[1], "i", &all);
    l.up().for_each(|t| check(t, "i", &all));
    // Children are where their parents are only if their routing says so.
    let (st, v) = l[2].req("PUT", "/i/_doc/lost", json!({"kin": {"name": "offer", "parent": "s1"}}));
    assert!(st == 400 && v.to_string().contains("[routing] is missing for join field [kin]"), "{v}");
    let at = l.data(0).parent().unwrap().join("backup");
    l[0].ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": at}}));
    let s = l[1].ok("PUT", "/_snapshot/r/s?wait_for_completion=true", json!({"indices": "i"}));
    assert_eq!(s["snapshot"]["state"], "SUCCESS", "{s}");
    let b = json!({"rename_pattern": "i", "rename_replacement": "back"});
    l[2].ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", b);
    l.up().for_each(|t| check(t, "back", &all));
    assert_eq!(reversed("back"), ["t"]);
    l[0].ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "i"}, "dest": {"index": "copy"}}));
    // That one has no such field.
    assert_eq!(ids(&l[1], "copy", json!({"match_all": {}})).len(), all.len() + 1);
    assert_eq!(
        why(
            &l[1],
            "POST",
            "/copy/_search",
            json!({"query": {"has_child": {"type": "offer", "query": {"match_all": {}}}}})
        )
        .1,
        "[has_child] no join field has been configured"
    );
}

#[test]
fn definitions() {
    let t = T::new();
    let new = |d: Value| why(&t, "PUT", "/x", json!({"mappings": {"properties": d}}));
    let parse = "mapper_parsing_exception";
    for (d, m) in [
        (
            json!({"a": {"type": "join", "relations": {"x": "y"}}, "b": {"type": "join", "relations": {"z": "w"}}}),
            "Only one [parent-join] field can be defined per index, got [a, b]",
        ),
        (
            json!({"a": {"type": "join", "relations": {"x": ["y"], "z": ["y"]}}}),
            "Failed to parse mapping: [y] cannot have multiple parents",
        ),
        (
            json!({"a": {"type": "join", "relations": "x"}}),
            "Failed to parse mapping: relations should be a map but was of type: class java.lang.String",
        ),
        (
            json!({"o": {"properties": {"a": {"type": "join", "relations": {"x": "y"}}}}}),
            "Failed to parse mapping: join field [o.a] cannot be added inside an object or in a multi-field",
        ),
    ] {
        let (ty, own) = new(d);
        assert!(own == m && [parse, "illegal_argument_exception"].contains(&&*ty), "{ty} {own}");
    }
    t.ok("PUT", "/i", json!({"mappings": shop()}));
    let m = |t: &T| t.ok("GET", "/i/_mapping", Value::Null)["i"]["mappings"]["properties"]["kin"].clone();
    let want = json!({"type": "join", "eager_global_ordinals": true, "relations": {"shop": ["offer", "worker"], "offer": "sale"}});
    assert_eq!(m(&t), want);
    let put = |r: Value| json!({"properties": {"kin": {"type": "join", "relations": r}}});
    let (ty, e) = why(&t, "PUT", "/i/_mapping", put(json!({"shop": ["offer"], "offer": "sale"})));
    assert!(ty == "illegal_argument_exception" && e.starts_with("Mapper for [kin] conflicts with existing mapper:\n\tConflict in parameter [relations]: Cannot remove child [worker]"), "{ty} {e}");
    let (_, e) = why(
        &t,
        "PUT",
        "/i/_mapping",
        json!({"properties": {"more": {"type": "join", "relations": {"a": "b"}}}}),
    );
    assert!(e.starts_with("Only one [parent-join] field"), "{e}");
    assert_eq!(m(&t), want);
    t.ok(
        "PUT",
        "/i/_mapping",
        put(json!({"shop": ["offer", "worker", "guest"], "offer": "sale", "club": "member"})),
    );
    assert_eq!(m(&t)["relations"]["club"], "member");
    t.ok("PUT", "/i/_doc/g?routing=s&refresh=true", json!({"kin": {"name": "guest", "parent": "s"}, "n": 1}));
    assert_eq!(t.find("i", json!({"parent_id": {"type": "guest", "id": "s"}})), [1]);
    let v = t.ok("GET", "/i/_field_caps?fields=kin*", Value::Null);
    assert_eq!(v["fields"]["kin"]["join"]["aggregatable"], true, "{v}");
    assert_eq!(v["fields"]["kin#shop"]["parent"]["aggregatable"], true, "{v}");
    assert_eq!(v["fields"]["kin#worker"], Value::Null);
}

#[test]
fn documents() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": shop()}));
    let no = |path: &str, kin: Value| why(&t, "PUT", &format!("/i/_doc/{path}"), json!({ "kin": kin })).1;
    assert_eq!(no("1", json!("nope")), "failed to parse: unknown join name [nope] for field [kin]");
    assert_eq!(no("1", json!("offer")), "failed to parse: [parent] is missing for join field [kin]");
    assert!(no("1", json!({"name": "offer", "parent": "2"}))
        .contains("[routing] is missing for join field [kin]"));
    assert!(
        no("1?routing=2", json!({"name": "offer", "parent": "x".repeat(40_000)})).contains("immense term")
    );
    assert!(no("1?routing=2", json!(["shop", {"name": "offer", "parent": "2"}]))
        .contains("appears more than once"));
    assert_eq!(t.find("i", json!({"match_all": {}})).len(), 0);
    // Those that were refused left nothing behind, not even a field.
    let bad = json!({"kin": "nope", "fresh": 1});
    assert_eq!(t.req("PUT", "/i/_doc/1", bad).0, 400);
    assert_eq!(t.ok("GET", "/i/_mapping", Value::Null)["i"]["mappings"]["properties"]["fresh"], Value::Null);
    t.ok("PUT", "/i/_doc/1", json!({"kin": {"name": "shop"}, "n": 1}));
    t.ok("PUT", "/i/_doc/2?routing=1", json!({"kin.name": "offer", "kin.parent": 1, "n": 2}));
    t.ok("PUT", "/i/_doc/3?refresh=true", json!({"n": 3}));
    let all = json!({"match_all": {}});
    assert_eq!(t.find("i", json!({"has_child": {"type": "offer", "query": all}})), [1]);
    assert_eq!(t.find("i", json!({"has_parent": {"parent_type": "shop", "query": all}})), [2]);
    assert_eq!(t.find("i", json!({"exists": {"field": "kin"}})), [1, 2]);
    // An update moves it to another kind, and keeps its routing.
    t.ok("POST", "/i/_update/2?routing=1&refresh=true", json!({"doc": {"kin.name": "worker"}}));
    assert_eq!(t.find("i", json!({"has_child": {"type": "worker", "query": all}})), [1]);
    assert_eq!(t.find("i", json!({"has_child": {"type": "offer", "query": all}})), Vec::<i64>::new());
}

#[test]
fn what_is_shown_with_hits() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": shop()}));
    write(&t, "i", &town(12));
    let (id, offers) = {
        let mut by: BTreeMap<String, Vec<i64>> = BTreeMap::new();
        for d in town(12).values().filter(|d| d.kind == "offer") {
            by.entry(d.parent.clone()).or_default().push(d.n);
        }
        by.retain(|s, l| l.len() > 2 && town(12).contains_key(s));
        by.into_iter().next().unwrap()
    };
    let one = |q: Value| {
        let q = json!({"bool": {"must": q, "filter": {"ids": {"values": [id]}}}});
        t.ok("POST", "/i/_search", json!({"query": q}))["hits"]["hits"][0]["inner_hits"].clone()
    };
    let inner = json!({"size": 2, "sort": [{"n": "desc"}], "_source": ["n"], "name": "best"});
    let v = one(json!({"has_child": {"type": "offer", "query": {"match_all": {}}, "inner_hits": inner}}));
    let mut want = offers.clone();
    want.sort_by(|a, b| b.cmp(a));
    let l = v["best"]["hits"]["hits"].as_array().unwrap();
    assert_eq!(l.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect::<Vec<_>>(), want[..2]);
    assert_eq!((&v["best"]["hits"]["total"]["value"], &l[0]["_routing"]), (&json!(offers.len()), &json!(id)));
    let q = json!({"has_child": {"type": "offer", "query": {"has_parent": {"parent_type": "shop", "query": {"match_all": {}}, "inner_hits": {}}}, "inner_hits": {}}});
    let v = one(q);
    assert_eq!(
        v["offer"]["hits"]["hits"][0]["inner_hits"]["shop"]["hits"]["hits"][0]["_id"],
        json!(id),
        "{v}"
    );
    let ask = |q: Value| why(&t, "POST", "/i/_search", json!({ "query": q })).1;
    let all = json!({"match_all": {}});
    assert_eq!(
        ask(json!({"has_child": {"type": "shop", "query": all}})),
        "[has_child] join field [kin] doesn't hold [shop] as a child"
    );
    assert_eq!(
        ask(json!({"has_parent": {"parent_type": "worker", "query": all}})),
        "[has_parent] join field [kin] doesn't hold [worker] as a parent"
    );
    assert_eq!(
        ask(json!({"has_child": {"type": "offer", "query": all, "min_children": 0}})),
        "[has_child] requires positive 'min_children' field"
    );
    assert_eq!(
        ask(json!({"has_child": {"type": "offer", "query": {}}})),
        "query malformed, empty clause found"
    );
    assert!(ids(&t, "i", json!({"has_child": {"type": "nope", "query": all, "ignore_unmapped": true}}))
        .is_empty());
}

const PW: &str = "pass-word:1";

fn asks(t: &T, user: &str, m: &str, path: &str, b: Value) -> Value {
    let h = format!("Authorization: {}\r\nContent-Type: application/json\r\n", pudu::net::basic(user, PW));
    let (st, _, text) = t.raw(m, path, &if b.is_null() { String::new() } else { b.to_string() }, &h);
    assert!(st < 300, "{user} {m} {path}: {st} {text}");
    serde_json::from_str(&text).unwrap()
}

#[test]
fn hidden_kin() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.auth.users = vec![User::new("root", pudu::auth::hash(PW).unwrap(), "admin")];
    let t = T::with(cfg, d);
    asks(&t, "root", "PUT", "/i", json!({"mappings": shop()}));
    let all = town(40);
    let mut b = String::new();
    for (id, d) in &all {
        b += &format!("{}\n{}\n", json!({"index": {"_id": id, "routing": d.routing}}), body(d));
    }
    let h = format!("Authorization: {}\r\nContent-Type: application/json\r\n", pudu::net::basic("root", PW));
    let (st, _, r) = t.raw("POST", "/i/_bulk?refresh=true", &b, &h);
    assert!(st == 200 && r.contains("\"errors\":false"), "{r}");
    // Ann does not know that there is anything with an `x`.
    let role = json!({"indices": [{"names": ["i"], "privileges": ["read"], "query": {"bool": {"must_not": {"term": {"k": "x"}}}}}]});
    asks(&t, "root", "PUT", "/_security/role/some", role);
    asks(&t, "root", "PUT", "/_security/user/ann", json!({"password": PW, "roles": ["some"]}));
    let seen: All = all.iter().filter(|(_, d)| d.k != "x").map(|(id, d)| (id.clone(), d.clone())).collect();
    let find = |q: Value| {
        let r = asks(&t, "ann", "POST", "/i/_search", json!({"query": q, "size": 5000}));
        let l = r["hits"]["hits"].as_array().unwrap();
        let mut l: Vec<_> = l.iter().map(|h| h["_id"].as_str().unwrap().to_string()).collect();
        l.sort();
        (l, r)
    };
    let every = json!({"match_all": {}});
    let has = |id: &str| seen.values().any(|c| c.kind == "offer" && c.parent == *id);
    let want: Vec<_> =
        seen.iter().filter(|(id, d)| d.kind == "shop" && has(id)).map(|s| s.0.clone()).collect();
    let q =
        |inner: &Value| json!({"has_child": {"type": "offer", "query": inner, "inner_hits": {"size": 100}}});
    let (l, r) = find(q(&every));
    assert_eq!(l, want);
    // Nothing shown with these is hidden, and it is not counted either.
    for h in r["hits"]["hits"].as_array().unwrap() {
        let own = &h["inner_hits"]["offer"]["hits"];
        let n = seen.values().filter(|c| c.kind == "offer" && h["_id"] == *c.parent).count();
        assert_eq!((&own["total"]["value"], own["hits"].as_array().unwrap().len()), (&json!(n), n), "{h}");
        assert!(!own.to_string().contains(r#""k":"x""#), "{own}");
    }
    assert!(find(q(&json!({"term": {"k": "x"}}))).0.is_empty());
    // Nor does a script get to see one.
    let trap = json!({"script": {"script": "if (doc['k'].value == 'x') { throw new Exception('there is one') } return true"}});
    assert_eq!(find(q(&trap)).0, want);
    let known = |d: &Doc| ["offer", "worker"].contains(&d.kind) && seen.contains_key(&d.parent);
    let want: Vec<_> = seen.iter().filter(|(_, d)| known(d)).map(|s| s.0.clone()).collect();
    let up = |q: &Value| json!({"has_parent": {"parent_type": "shop", "query": q, "score": true, "inner_hits": {}}});
    assert_eq!(find(up(&every)).0, want);
    assert_eq!(find(up(&trap)).0, want);
    assert!(find(up(&json!({"term": {"k": "x"}}))).0.is_empty());
    let aggs = json!({
        "s": {"filter": {"term": {"kin": "shop"}}, "aggs": {"o": {"children": {"type": "offer"}, "aggs": {"k": {"terms": {"field": "k"}}}}}},
        "o": {"filter": {"term": {"kin": "offer"}}, "aggs": {"s": {"parent": {"type": "offer"}, "aggs": {"k": {"terms": {"field": "k"}}}}}},
    });
    let r = asks(&t, "ann", "POST", "/i/_search", json!({"size": 0, "aggs": aggs}));
    let (a, x) = (&r["aggregations"], json!("x"));
    for (b, n) in [
        (&a["s"]["o"], seen.values().filter(|d| d.kind == "offer" && known(d)).count()),
        (&a["o"]["s"], seen.iter().filter(|(id, d)| d.kind == "shop" && has(id)).count()),
    ] {
        assert_eq!(b["doc_count"], n, "{b}");
        assert!(b["k"]["buckets"].as_array().unwrap().iter().all(|b| b["key"] != x), "{b}");
    }
    // What somebody may see can itself be up to the others: here shops that have an offer with an `x`, and people.
    let own = json!({"has_child": {"type": "offer", "query": {"term": {"k": "x"}}, "ignore_unmapped": true}});
    let own = json!({"bool": {"should": [own, {"term": {"kin": "worker"}}]}});
    let role = json!({"indices": [{"names": ["i"], "privileges": ["read"], "query": own}]});
    asks(&t, "root", "PUT", "/_security/role/some", role);
    let shops: BTreeSet<_> =
        all.values().filter(|d| d.kind == "offer" && d.k == "x").map(|d| d.parent.clone()).collect();
    let shops: BTreeSet<_> = shops.into_iter().filter(|s| all.contains_key(s)).collect();
    let staff = all.iter().filter(|(_, d)| d.kind == "worker");
    let mut want: Vec<_> = shops.iter().cloned().chain(staff.clone().map(|x| x.0.clone())).collect();
    want.sort();
    assert!(!shops.is_empty() && find(every.clone()).0 == want);
    assert!(find(q(&every)).0.is_empty(), "the offers themselves are hidden");
    let known: Vec<_> = staff.filter(|(_, d)| shops.contains(&d.parent)).map(|x| x.0.clone()).collect();
    assert_eq!(find(up(&every)).0, known);
}
