//! Documents that come with a `routing`: it is kept with them, and says in which part of a divided index they are.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::nodes::{same, Nodes};
use common::{config, dir, wait, T};
use pudu::config::Config;
use serde_json::{json, Value};

fn get(t: &T, p: &str) -> Value {
    t.ok("GET", p, Value::Null)
}

/// Id, routing and `n` of all hits, by `n`.
fn found(t: &T, path: &str, q: Value) -> Vec<(String, Option<String>, i64)> {
    let r = t.ok("POST", path, json!({"query": q, "size": 1000, "sort": ["n"]}));
    assert_eq!(r["_shards"]["failed"], 0, "{r}");
    let one = |h: &Value| {
        let text = |k: &str| h[k].as_str().map(str::to_string);
        (text("_id").unwrap(), text("_routing"), h["_source"]["n"].as_i64().unwrap())
    };
    r["hits"]["hits"].as_array().unwrap().iter().map(one).collect()
}

fn all(t: &T, index: &str) -> Vec<(String, Option<String>, i64)> {
    t.ok("POST", &format!("/{index}/_refresh"), Value::Null);
    found(t, &format!("/{index}/_search"), json!({"match_all": {}}))
}

fn numbers(l: &[(String, Option<String>, i64)]) -> Vec<i64> {
    l.iter().map(|h| h.2).collect()
}

fn routing(t: &T, path: &str) -> Value {
    get(t, path)["_routing"].clone()
}

/// The type and the innermost reason of a refusal.
fn why(t: &T, m: &str, path: &str, b: Value) -> (String, String) {
    let (st, v) = t.req(m, path, b.clone());
    assert!((400..500).contains(&st), "{m} {path} {b}: {st} {v}");
    reason(&v["error"])
}

fn reason(e: &Value) -> (String, String) {
    let mut e = e;
    while e["caused_by"].is_object() {
        e = &e["caused_by"];
    }
    (e["type"].as_str().unwrap().into(), e["reason"].as_str().unwrap().into())
}

fn items(v: &Value) -> Vec<&Value> {
    let l = v["items"].as_array().unwrap();
    l.iter().map(|i| i.as_object().unwrap().values().next().unwrap()).collect()
}

fn lines(l: &[Value]) -> Value {
    json!(l.iter().map(|v| format!("{v}\n")).collect::<String>())
}

#[test]
fn it_is_kept_and_shown() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    t.ok("PUT", "/i/_doc/1?routing=a", json!({"n": 1}));
    // Not searchable yet, and it is there already.
    assert_eq!(routing(&t, "/i/_doc/1?routing=a"), "a");
    t.ok("PUT", "/i/_doc/2?routing=", json!({"n": 2}));
    let r = t.ok(
        "POST",
        "/i/_bulk?routing=usual&refresh=true",
        lines(&[
            json!({"index": {"_id": "3", "routing": "b"}}),
            json!({"n": 3}),
            json!({"create": {"_id": "4", "routing": 5}}),
            json!({"n": 4}),
            json!({"index": {"_id": "5"}}),
            json!({"n": 5}),
            json!({"index": {"_id": "6", "routing": ""}}),
            json!({"n": 6}),
            json!({"update": {"_id": "7", "routing": "u"}}),
            json!({"doc": {"n": 7}, "doc_as_upsert": true}),
        ]),
    );
    assert_eq!(r["errors"], false, "{r}");
    let some = |s: &str| Some(s.to_string());
    let routings = |t: &T| all(t, "i").into_iter().map(|h| h.1).collect::<Vec<_>>();
    let want = [some("a"), None, some("b"), some("5"), some("usual"), None, some("u")];
    assert_eq!(routings(&t), want);

    let q = |q: Value| numbers(&found(&t, "/i/_search", q));
    assert_eq!(q(json!({"term": {"_routing": "a"}})), [1]);
    assert_eq!(q(json!({"terms": {"_routing": ["a", "b"]}})), [1, 3]);
    assert_eq!(q(json!({"prefix": {"_routing": "u"}})), [5, 7]);
    assert_eq!(q(json!({"exists": {"field": "_routing"}})), [1, 3, 4, 5, 7]);
    assert_eq!(q(json!({"query_string": {"query": "_routing:b"}})), [3]);
    // Elasticsearch refuses that.
    let b = json!({"sort": [{"_routing": "desc"}], "aggs": {"r": {"terms": {"field": "_routing"}}}});
    let r = t.ok("POST", "/i/_search", b);
    assert_eq!(
        r["hits"]["hits"][0]["sort"],
        r["hits"]["hits"][0]["_routing"].as_str().map(|s| json!([s])).unwrap()
    );
    assert!(!r["aggregations"]["r"]["buckets"].as_array().unwrap().is_empty());
    let r = t.ok(
        "POST",
        "/i/_search",
        json!({"query": {"term": {"_routing": "a"}}, "fields": ["_routing"], "_source": false}),
    );
    assert_eq!(r["hits"]["hits"][0]["fields"], json!({"_routing": ["a"]}));
    assert_eq!(r["hits"]["hits"][0]["_routing"], "a");
    let r = t.ok("POST", "/i/_search", json!({"stored_fields": "_none_", "size": 1}));
    assert_eq!(r["hits"]["hits"][0], json!({"_index": "i", "_score": 1.0}));
    let caps = get(&t, "/i/_field_caps?fields=_routing")["fields"]["_routing"]["_routing"].clone();
    assert_eq!((&caps["searchable"], &caps["aggregatable"]), (&json!(true), &json!(false)));

    let l = t.ok(
        "POST",
        "/i/_mget",
        json!({"docs": [{"_id": "1", "routing": "a"}, {"_id": "2"}, {"_id": "3", "_source": false}]}),
    );
    let l: Vec<_> = l["docs"].as_array().unwrap().iter().map(|d| d["_routing"].clone()).collect();
    assert_eq!(l, [json!("a"), Value::Null, Value::Null]);
    assert_eq!(routing(&t, "/i/_doc/1?_source=false"), Value::Null);
    assert_eq!(routing(&t, "/i/_doc/1?stored_fields=_routing"), "a");

    // From the disk, and from what was not searchable yet.
    t.ok("PUT", "/i/_doc/8?routing=late", json!({"n": 8}));
    t.stop();
    let t = T::with(config(&d), d);
    assert_eq!(routings(&t), [&want[..], &[some("late")]].concat());
}

#[test]
fn changes_keep_it_or_not() {
    let t = T::new();
    let at = "/i/_doc/1";
    t.ok("PUT", "/i/_doc/1?routing=a", json!({"n": 1}));
    t.ok("POST", "/i/_update/1", json!({"doc": {"n": 2}}));
    assert_eq!(routing(&t, at), "a");
    t.ok("POST", "/i/_update/1", json!({"script": "ctx._source.n = ctx._routing.length() + 2"}));
    assert_eq!((routing(&t, at), get(&t, at)["_source"]["n"].clone()), (json!("a"), json!(3)));
    // With new values it moves, but not with a script or together with others.
    t.ok("POST", "/i/_update/1?routing=s", json!({"script": "ctx._source.n = 4"}));
    assert_eq!(routing(&t, at), "a");
    t.ok(
        "POST",
        "/i/_bulk",
        lines(&[json!({"update": {"_id": "1", "routing": "x"}}), json!({"doc": {"n": 5}})]),
    );
    assert_eq!(routing(&t, at), "a");
    t.ok("POST", "/i/_update/1?routing=b", json!({"doc": {"n": 6}}));
    assert_eq!(routing(&t, at), "b");
    let r = t.ok("POST", "/i/_update/1?routing=c", json!({"doc": {"n": 6}}));
    assert_eq!((&r["result"], routing(&t, at)), (&json!("noop"), json!("b")));
    t.ok("PUT", at, json!({"n": 7}));
    assert_eq!(routing(&t, at), Value::Null);

    t.ok("PUT", "/i/_doc/2?routing=r&refresh=true", json!({"n": 20}));
    let r = t.ok("POST", "/i/_update_by_query?refresh=true", json!({"script": "ctx._source.n += 1"}));
    assert_eq!(r["updated"], 2, "{r}");
    let two = [("1".into(), None, 8), ("2".into(), Some("r".to_string()), 21)];
    assert_eq!(all(&t, "i"), two);
    let r = t.ok("POST", "/i/_delete_by_query", json!({"query": {"term": {"_routing": "r"}}}));
    assert_eq!(r["deleted"], 1, "{r}");
    assert_eq!(numbers(&all(&t, "i")), [8]);
}

#[test]
fn scripts_cannot_change_what_a_document_is() {
    let t = T::new();
    t.ok("PUT", "/i/_doc/1?routing=a&refresh=true", json!({"n": 1}));
    for (script, m) in [
        ("ctx._id = '2'", "_id cannot be updated"),
        ("ctx._index = 'j'", "_index cannot be updated"),
        ("ctx._routing = 'b'", "_routing cannot be updated"),
        ("ctx.remove('_version')", "_version cannot be removed"),
        ("ctx.more = 1", "Cannot put key [more] with value [1] into ctx"),
    ] {
        for path in ["/i/_update/1", "/i/_update_by_query"] {
            let (kind, reason) = why(&t, "POST", path, json!({ "script": script }));
            assert_eq!(kind, "illegal_argument_exception");
            assert!(reason.ends_with(m), "{path} {script}: {reason}");
        }
    }
    // What is no operation is a mistake for many documents, and nothing for one.
    let b = json!({"script": "ctx.op = 'crate'"});
    assert!(why(&t, "POST", "/i/_update_by_query", b.clone()).1.ends_with("noop, not [crate]"));
    assert_eq!(t.ok("POST", "/i/_update/1", b)["result"], "noop");
    let new = |script: &str| json!({"scripted_upsert": true, "upsert": {"n": 2}, "script": script});
    let r = t.ok("POST", "/i/_update/2", new("ctx.op = 'none'"));
    assert_eq!(
        (&r["result"], &r["_version"], &r["get"]["found"]),
        (&json!("noop"), &json!(-1), &json!(false))
    );
    assert_eq!(t.ok("POST", "/i/_update/2", new("ctx._source.n = 3"))["result"], "created");
    assert_eq!(get(&t, "/i/_doc/1")["_version"], 1);
}

#[test]
fn copies_of_documents() {
    let t = T::new();
    for (id, r) in [("1", "routing=a"), ("2", "routing=b"), ("3", "")] {
        t.ok("PUT", &format!("/i/_doc/{id}?{r}&refresh=true"), json!({"n": id.parse::<i64>().unwrap()}));
    }
    let copy = |to: Value, script: Value| {
        let mut b = json!({"source": {"index": "i"}, "dest": to});
        if !script.is_null() {
            b["script"] = script;
        }
        t.req("POST", "/_reindex?refresh=true", b)
    };
    let routings = |i: &str| all(&t, i).into_iter().map(|h| h.1.unwrap_or_default()).collect::<Vec<_>>();
    for (n, (how, want)) in [
        (json!(null), ["a", "b", ""]),
        (json!("keep"), ["a", "b", ""]),
        (json!("discard"), ["", "", ""]),
        (json!("=all"), ["all", "all", "all"]),
    ]
    .into_iter()
    .enumerate()
    {
        let i = format!("to{n}");
        assert_eq!(copy(json!({"index": i, "routing": how}), Value::Null).0, 200);
        assert_eq!(routings(&i), want);
    }
    let (st, r) = copy(json!({"index": "x", "routing": "all"}), Value::Null);
    assert_eq!((st, &r["error"]["type"]), (400, &json!("action_request_validation_exception")));

    // A script can send each somewhere else.
    let script = "if (ctx._id == '1') { ctx._index = 'other'; ctx._id = 'one'; ctx._routing = null }
        else if (ctx._id == '2') { ctx._routing = ctx._index + ctx._version }
        else { ctx.op = 'noop' }";
    let (st, r) = copy(json!({"index": "s"}), json!({ "source": script }));
    assert_eq!((st, &r["created"], &r["noops"]), (200, &json!(2), &json!(1)), "{r}");
    assert_eq!(all(&t, "other"), [("one".to_string(), None, 1)]);
    assert_eq!(all(&t, "s"), [("2".to_string(), Some("i-1".to_string()), 2)]);
    let (_, r) = copy(json!({"index": "to0"}), json!({"source": "if (ctx._id != '3') ctx.op = 'delete'"}));
    assert_eq!((&r["deleted"], &r["updated"]), (&json!(2), &json!(1)), "{r}");
    assert_eq!(numbers(&all(&t, "to0")), [3]);
    let (st, r) = copy(json!({"index": "to0"}), json!({"source": "ctx._id = null"}));
    assert_eq!((st, &r["created"]), (200, &json!(3)), "{r}");
    for (script, m) in [
        ("ctx._index = null", "_index cannot be null"),
        ("ctx.op = 'create'", "[op] must be one of delete, index, noop, not [create]"),
        ("ctx._version = 3", "internal versioning can not be used"),
        ("ctx._routing = 5", "_routing [5] is wrong type"),
    ] {
        let (st, r) = copy(json!({"index": "to0"}), json!({ "source": script }));
        assert!(st == 400 && reason(&r["error"]).1.contains(m), "{script}: {r}");
    }

    // What somebody else wrote is only passed over if that was asked for.
    let (st, r) = copy(json!({"index": "to1", "op_type": "create"}), Value::Null);
    assert_eq!((st, &r["version_conflicts"], &r["failures"][0]["status"]), (409, &json!(3), &json!(409)));
    let b = json!({"conflicts": "proceed", "source": {"index": "i"}, "dest": {"index": "to1", "op_type": "create"}});
    let r = t.ok("POST", "/_reindex", b);
    assert_eq!((&r["version_conflicts"], &r["failures"]), (&json!(3), &json!([])));
    // With their own versions, only what is newer is written.
    t.ok("PUT", "/i/_doc/3?refresh=true", json!({"n": 30}));
    let b = json!({
        "conflicts": "proceed", "source": {"index": "i"}, "dest": {"index": "to1", "version_type": "external"}
    });
    let r = t.ok("POST", "/_reindex", b);
    assert_eq!((&r["updated"], &r["version_conflicts"]), (&json!(1), &json!(2)), "{r}");
    assert_eq!(get(&t, "/to1/_doc/3")["_version"], 2);
    let r = t.ok("POST", "/_reindex?max_docs=2", json!({"source": {"index": "i"}, "dest": {"index": "few"}}));
    assert_eq!(r["total"], 2);
}

#[test]
fn it_can_be_needed() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"_routing": {"required": true}}}));
    let missing = |r: (String, String), id: &str| {
        assert_eq!(r, ("routing_missing_exception".into(), format!("routing is required for [i]/[{id}]")));
    };
    missing(why(&t, "PUT", "/i/_doc/1", json!({"n": 1})), "1");
    t.ok("PUT", "/i/_doc/1?routing=a&refresh=true", json!({"n": 1}));
    missing(why(&t, "GET", "/i/_doc/1", Value::Null), "1");
    missing(why(&t, "POST", "/i/_update/1", json!({"doc": {"n": 2}})), "1");
    missing(why(&t, "DELETE", "/i/_doc/1", Value::Null), "1");
    let r = t.ok(
        "POST",
        "/i/_bulk?refresh=true",
        lines(&[
            json!({"index": {"_id": "2"}}),
            json!({"n": 2}),
            json!({"index": {"_id": "3", "routing": "b"}}),
            json!({"n": 3}),
            json!({"delete": {"_id": "1"}}),
        ]),
    );
    let l = items(&r);
    assert_eq!([&l[0]["status"], &l[1]["status"], &l[2]["status"]], [400, 201, 400], "{r}");
    missing(reason(&l[0]["error"]), "2");
    let r = t.ok("POST", "/i/_mget", json!({"docs": [{"_id": "1"}, {"_id": "1", "routing": "a"}]}));
    missing(reason(&r["docs"][0]["error"]), "1");
    assert_eq!(r["docs"][1]["found"], true);
    // What is there already is changed with the routing that it has.
    let r = t.ok("POST", "/i/_update_by_query?refresh=true", json!({"script": "ctx._source.n += 10"}));
    assert_eq!((&r["updated"], &r["failures"]), (&json!(2), &json!([])));
    let r = t.req("POST", "/_reindex", json!({"source": {"index": "i"}, "dest": {"index": "j"}}));
    assert_eq!((r.0, &r.1["created"]), (200, &json!(2)));
    let back = json!({"source": {"index": "j"}, "dest": {"index": "i", "routing": "discard"}});
    let (st, r) = t.req("POST", "/_reindex", back);
    assert_eq!((st, r["failures"].as_array().unwrap().len()), (400, 2), "{r}");

    for m in [json!({"required": false}), json!({"required": "yes"}), json!({"needed": true})] {
        assert_eq!(t.req("PUT", "/i/_mapping", json!({ "_routing": m })).0, 400);
    }
    t.ok(
        "PUT",
        "/i/_mapping",
        json!({"_routing": {"required": true}, "properties": {"k": {"type": "keyword"}}}),
    );
    assert_eq!(get(&t, "/i/_mapping")["i"]["mappings"]["_routing"], json!({"required": true}));
    let own = json!({"mappings": {"properties": {"_routing": {"type": "keyword"}}}});
    assert!(why(&t, "PUT", "/x", own).1.contains("defined more than once"));
}

#[test]
fn aliases_have_one() {
    let t = T::new();
    t.ok("PUT", "/i", Value::Null);
    t.ok("PUT", "/i/_alias/a", json!({"routing": "x"}));
    t.ok("PUT", "/a/_doc/1?refresh=true", json!({"n": 1}));
    assert_eq!(routing(&t, "/i/_doc/1"), "x");
    t.ok("PUT", "/a/_doc/1?routing=x", json!({"n": 2}));
    let m = "Alias [a] has index routing associated with it [x], and was provided with routing value [y], \
             rejecting operation";
    for (method, path, b) in [
        ("PUT", "/a/_doc/1?routing=y", json!({"n": 3})),
        ("GET", "/a/_doc/1?routing=y", Value::Null),
        ("POST", "/a/_update/1?routing=y", json!({"doc": {"n": 3}})),
        ("DELETE", "/a/_doc/1?routing=y", Value::Null),
    ] {
        assert_eq!(why(&t, method, path, b).1, m, "{method} {path}");
    }
    let r = t.ok(
        "POST",
        "/_bulk",
        lines(&[
            json!({"index": {"_index": "a", "_id": "2", "routing": "y"}}),
            json!({"n": 2}),
            json!({"index": {"_index": "a", "_id": "3"}}),
            json!({"n": 3}),
        ]),
    );
    let l = items(&r);
    assert_eq!((reason(&l[0]["error"]).1.as_str(), &l[1]["status"]), (m, &json!(201)), "{r}");
    assert_eq!(routing(&t, "/i/_doc/3"), "x");
}

#[test]
fn pipelines_see_it() {
    let t = T::new();
    let p = |l: Value| json!({ "processors": l });
    t.ok("PUT", "/_ingest/pipeline/set", p(json!([{"set": {"field": "_routing", "value": "{{k}}"}}])));
    t.ok("PUT", "/_ingest/pipeline/copy", p(json!([{"set": {"field": "was", "copy_from": "_routing"}}])));
    t.ok("PUT", "/_ingest/pipeline/drop", p(json!([{"remove": {"field": "_routing"}}])));
    t.ok("PUT", "/i/_doc/1?pipeline=set", json!({"n": 1, "k": "key"}));
    t.ok("PUT", "/i/_doc/2?pipeline=copy&routing=r", json!({"n": 2}));
    t.ok("PUT", "/i/_doc/3?pipeline=drop&routing=r", json!({"n": 3}));
    assert_eq!(routing(&t, "/i/_doc/1"), "key");
    let two = get(&t, "/i/_doc/2");
    assert_eq!((&two["_routing"], &two["_source"]["was"]), (&json!("r"), &json!("r")));
    assert_eq!(routing(&t, "/i/_doc/3"), Value::Null);

    // Those with a pipeline of their own are not done before others that are about the same document.
    let r = t.ok(
        "POST",
        "/i/_bulk",
        lines(&[
            json!({"index": {"_id": "9"}}),
            json!({"n": 1}),
            json!({"index": {"_id": "9", "pipeline": "set"}}),
            json!({"n": 2, "k": "z"}),
            json!({"delete": {"_id": "9"}}),
            json!({"index": {"_id": "9"}}),
            json!({"n": 4}),
        ]),
    );
    let l: Vec<_> = items(&r).iter().map(|i| i["result"].as_str().unwrap()).collect();
    assert_eq!(l, ["created", "updated", "deleted", "created"]);
    assert_eq!(get(&t, "/i/_doc/9")["_source"], json!({"n": 4}));
}

#[test]
fn what_is_not_known_is_refused() {
    let t = T::new();
    t.ok("PUT", "/i/_doc/1?refresh=true", json!({"n": 1, "o": {"x": 1}}));
    let bulk = |a: Value| why(&t, "POST", "/i/_bulk", lines(&[a, json!({"n": 2})])).1;
    assert_eq!(
        bulk(json!({"index": {"_id": "1", "_routing": "a"}})),
        "Action/metadata line [1] contains an unknown parameter [_routing]"
    );
    assert!(bulk(json!({"index": {"_id": "1", "routing": ["a"]}})).ends_with("but found [START_ARRAY]"));
    assert!(bulk(json!({"put": {"_id": "1"}})).contains("but found [put]"));
    // As older clients still ask.
    t.ok("POST", "/i/_bulk", lines(&[json!({"index": {"_id": "2", "_type": "_doc"}}), json!({"n": 2})]));
    let r = t.ok(
        "POST",
        "/i/_bulk",
        lines(&[json!({"index": {"_id": "1", "op_type": "create"}}), json!({"n": 2})]),
    );
    assert_eq!(items(&r)[0]["status"], 409);

    let mget = |d: Value| why(&t, "POST", "/i/_mget", json!({ "docs": [d] })).1;
    assert!(mget(json!({"_id": "1", "_routing": "a"})).ends_with("unknown field [_routing]"));
    assert!(mget(json!({})).ends_with("id is missing for doc 0;"));
    let update = |b: Value| why(&t, "POST", "/i/_update/1", b).1;
    assert_eq!(update(json!({"docs": {"n": 2}})), "[UpdateRequest] unknown field [docs]");
    assert!(update(json!({"doc": {}, "script": "1"})).contains("can't provide both script and doc"));
    let r =
        t.ok("POST", "/i/_mget", json!({"docs": [{"_id": "1", "version": 9}, {"_id": "1", "version": 1}]}));
    assert_eq!(r["docs"][0]["error"]["type"], "version_conflict_engine_exception");
    assert_eq!(r["docs"][1]["found"], true);
    assert_eq!(t.req("GET", "/i/_doc/1?version=9", Value::Null).0, 409);
}

/// Two of the nodes have each part.
fn two(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

/// The part that holds what comes with a routing.
fn part(t: &T, index: &str, routing: &str) -> u64 {
    let v = get(t, &format!("/{index}/_search_shards?routing={routing}"));
    let l = v["shards"].as_array().unwrap();
    assert_eq!((l.len(), l[0].as_array().unwrap().len()), (1, 2), "{v}");
    l[0][0]["shard"].as_u64().unwrap()
}

/// Everything of an index that can be asked for with its routing.
fn whole(l: &Nodes, index: &str, want: &BTreeMap<(String, String), i64>) {
    let t = l.up().next().unwrap();
    t.ok("POST", &format!("/{index}/_refresh"), Value::Null);
    for t in l.up() {
        let there = found(t, &format!("/{index}/_search"), json!({"match_all": {}}));
        let there: BTreeMap<_, _> = there.into_iter().map(|(id, r, n)| ((id, r.unwrap()), n)).collect();
        assert_eq!(there, *want);
        let docs: Vec<_> = want.keys().map(|(id, r)| json!({"_id": id, "routing": r})).collect();
        let v = t.ok("POST", &format!("/{index}/_mget"), json!({ "docs": docs }));
        let l = v["docs"].as_array().unwrap().iter();
        assert_eq!(
            l.map(|d| d["_source"]["n"].as_i64()).collect::<Vec<_>>(),
            want.values().map(|n| Some(*n)).collect::<Vec<_>>()
        );
    }
}

#[test]
fn it_says_which_part() {
    let mut l = Nodes::with(3, two);
    l[0].ok("PUT", "/i", Value::Null);
    let names: Vec<String> = (0..12).map(|n| format!("r{n}")).collect();
    let mut parts: BTreeMap<u64, Vec<&String>> = BTreeMap::new();
    names.iter().for_each(|r| parts.entry(part(&l[0], "i", r)).or_default().push(r));
    assert_eq!(parts.len(), 3, "{parts:?}");

    // The same ids with several routings are other documents if they are in other parts.
    let some: Vec<&String> = parts.values().map(|l| l[0]).collect();
    let mut want = BTreeMap::new();
    let mut b = Vec::new();
    for (n, (id, r)) in
        (0..30).flat_map(|i| some.iter().map(move |r| (i.to_string(), r.to_string()))).enumerate()
    {
        b.extend([json!({"index": {"_id": id, "routing": r}}), json!({"n": n, "k": r})]);
        want.insert((id, r), n as i64);
    }
    let r = l[1].ok("POST", "/i/_bulk?refresh=true", lines(&b));
    assert!(items(&r).iter().all(|i| i["result"] == "created"), "{r}");
    whole(&l, "i", &want);

    // A search with a routing asks one part, and finds all that came with it there.
    for (t, r) in l.up().zip(&some) {
        let v = t.ok("POST", &format!("/i/_search?routing={r}"), json!({"size": 100}));
        assert_eq!((&v["_shards"]["total"], &v["hits"]["total"]["value"]), (&json!(1), &json!(30)));
        assert!(v["hits"]["hits"].as_array().unwrap().iter().all(|h| h["_routing"] == json!(r)));
        assert_eq!(get(t, &format!("/i/_count?routing={r}"))["count"], 30);
        let two = get(t, &format!("/i/_count?routing={},{}", some[0], some[1]));
        assert_eq!((&two["count"], &two["_shards"]["total"]), (&json!(60), &json!(2)));
        let b = format!("{{\"routing\":\"{r}\"}}\n{{}}\n");
        assert_eq!(t.ok("POST", "/i/_msearch", json!(b))["responses"][0]["hits"]["total"]["value"], 30);
        let pit = t.ok("POST", &format!("/i/_pit?keep_alive=1m&routing={r}"), Value::Null)["id"].clone();
        let v = t.ok("POST", "/_search", json!({"pit": {"id": pit}}));
        assert_eq!(v["hits"]["total"]["value"], 30);
        let v = t.ok("POST", &format!("/i/_search?routing={r}&scroll=1m&size=7"), Value::Null);
        assert_eq!(v["hits"]["total"]["value"], 30);
        t.ok("PUT", &format!("/i/_alias/only-{r}"), json!({ "routing": r }));
    }
    for (t, r) in l.up().zip(&some) {
        wait("the alias", || t.req("HEAD", &format!("/_alias/only-{r}"), Value::Null).0 == 200);
        assert_eq!(found(t, &format!("/only-{r}/_search"), json!({"match_all": {}})).len(), 30);
        assert_eq!(get(t, &format!("/only-{r}/_doc/3"))["_source"]["k"], json!(r));
        let v = t.ok("POST", &format!("/only-{r}/_explain/3"), json!({"query": {"match_all": {}}}));
        assert_eq!(v["matched"], true);
    }

    // Without the right one a document is only found if its id says the same part.
    let own: BTreeSet<_> =
        (0..30).filter(|i| l[0].req("GET", &format!("/i/_doc/{i}"), Value::Null).0 == 200).collect();
    assert_eq!(own.len(), 30);
    let single = l[0].ok("PUT", "/one/_doc/1?routing=r0", json!({"n": 1}));
    assert_eq!(single["result"], "created");
    let elsewhere: Vec<_> =
        names.iter().filter(|r| part(&l[0], "one", r) != part(&l[0], "one", "r0")).collect();
    assert_eq!(l[2].req("GET", &format!("/one/_doc/1?routing={}", elsewhere[0]), Value::Null).0, 404);
    assert_eq!(l[2].req("DELETE", &format!("/one/_doc/1?routing={}", elsewhere[0]), Value::Null).0, 404);
    assert_eq!(routing(&l[1], "/one/_doc/1?routing=r0"), "r0");

    // One of them is changed, moved, deleted.
    let (a, c) = (some[0], some[2]);
    l[2].ok("POST", &format!("/i/_update/1?routing={a}"), json!({"doc": {"n": 1000}}));
    want.insert(("1".into(), a.clone()), 1000);
    l[1].ok("DELETE", &format!("/i/_doc/1?routing={c}"), Value::Null);
    want.remove(&("1".into(), c.clone()));
    whole(&l, "i", &want);
    // Many of them are, by the node that was asked.
    let r = l[0].ok("POST", "/i/_update_by_query?refresh=true", json!({"script": "ctx._source.n += 5000"}));
    assert_eq!((&r["updated"], &r["version_conflicts"]), (&json!(want.len()), &json!(0)), "{r}");
    want.values_mut().for_each(|n| *n += 5000);
    let q = json!({"query": {"match_all": {}}});
    let r = l[1].ok("POST", &format!("/i/_delete_by_query?refresh=true&routing={a}"), q.clone());
    assert_eq!(r["deleted"], 30, "{r}");
    want.retain(|k, _| k.1 != *a);
    whole(&l, "i", &want);
    let r = l[2].ok(
        "POST",
        "/_reindex?refresh=true",
        json!({"source": {"index": "i"}, "dest": {"index": "copy"}}),
    );
    assert_eq!(r["created"], json!(want.len()), "{r}");
    whole(&l, "copy", &want);
    let r = l[2].ok("POST", &format!("/only-{c}/_delete_by_query?refresh=true"), q);
    assert_eq!(r["deleted"], 29, "{r}");
    want.retain(|k, _| k.1 != *c);
    whole(&l, "i", &want);

    // It is still there after all nodes started again, and after a node was given everything anew.
    (0..3).for_each(|i| l.stop(i));
    std::fs::remove_dir_all(l.data(1)).unwrap();
    (0..3).for_each(|i| l.start(i));
    l.whole();
    whole(&l, "i", &want);
    same(&l);
}

/// A node with a new disk does not know what the others understand before it has heard from them. It is asked at once.
#[test]
fn a_new_disk_knows_it() {
    for change in [two, |_: &mut Config| {}] {
        let mut l = Nodes::with(3, change);
        l[0].ok("PUT", "/i", Value::Null);
        for n in 0..3 {
            l.stop(2);
            std::fs::remove_dir_all(l.data(2)).unwrap();
            l.start(2);
            let doc = lines(&[json!({"index": {"_id": n, "routing": "r"}}), json!({"n": n})]);
            let r = l[2].ok("POST", "/i/_bulk", doc);
            assert_eq!(r["errors"], false, "{r}");
            let join = json!({"properties": {"j": {"type": "join", "relations": {"a": "b"}}}});
            l[2].ok("PUT", &format!("/j{n}"), json!({"mappings": join}));
            l.whole();
        }
        l[0].ok("POST", "/i/_refresh", Value::Null);
        let want: Vec<_> = (0..3).map(|n| (n.to_string(), Some("r".to_string()), n)).collect();
        assert_eq!(all(&l[0], "i"), want);
        same(&l);
    }
}

fn with_backup(c: &mut Config) {
    two(c);
    c.snapshots.paths = vec![c.data.parent().unwrap().join("backup")];
}

#[test]
fn it_comes_back_from_a_snapshot() {
    let l = Nodes::with(3, with_backup);
    let mut want = BTreeMap::new();
    for n in 0..20 {
        let (id, r) = (format!("{}", n / 2), format!("r{}", n % 7));
        let v = l[0].ok("PUT", &format!("/i/_doc/{id}?routing={r}&refresh=true"), json!({"n": n}));
        if v["result"] == "updated" {
            want.retain(|k: &(String, String), _| k.0 != id);
        }
        want.insert((id, r), n);
    }
    whole(&l, "i", &want);
    let at = l.data(0).parent().unwrap().join("backup");
    l[0].ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": at}}));
    let s = l[1].ok("PUT", "/_snapshot/r/s?wait_for_completion=true", json!({"indices": "i"}));
    assert_eq!(s["snapshot"]["state"], "SUCCESS", "{s}");
    let b = json!({"rename_pattern": "i", "rename_replacement": "back"});
    l[2].ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", b);
    whole(&l, "back", &want);
}
