//! Enrich policies, the processor that uses them, and `ENRICH` in ES|QL. A server alone and the nodes of a divided
//! cluster have to give the same answers. What is expected here is what Elasticsearch 8.17 says.

mod common;

use common::nodes::*;
use common::*;
use serde_json::{json, Value};

/// Asks a server alone, and the last of three nodes that share the work.
fn both(f: impl Fn(&T)) {
    f(&T::new());
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    f(&l[2]);
}

fn send(t: &T, index: &str, l: &[Value]) {
    let line = |(n, d): (usize, &Value)| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{d}\n");
    let b: String = l.iter().enumerate().map(line).collect();
    let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
    assert_eq!(r["errors"], false, "{r}");
}

fn policy(t: &T, name: &str, kind: &str, def: Value) {
    t.ok("PUT", &format!("/_enrich/policy/{name}"), json!({ kind: def }));
    let r = t.ok("PUT", &format!("/_enrich/policy/{name}/_execute"), Value::Null);
    assert_eq!(r, json!({"status": {"phase": "COMPLETE"}}));
}

fn why(r: (u16, Value), status: u16) -> String {
    assert_eq!(r.0, status, "{}", r.1);
    r.1["error"]["root_cause"][0]["reason"].as_str().unwrap_or_else(|| panic!("{}", r.1)).into()
}

/// What a processor makes of a document.
fn enriched(t: &T, processor: Value, doc: Value) -> Value {
    let b = json!({"pipeline": {"processors": [{"enrich": processor}]}, "docs": [{"_source": doc}]});
    let r = t.ok("POST", "/_ingest/pipeline/_simulate", b);
    let d = &r["docs"][0];
    if d["error"].is_object() {
        return d["error"]["reason"].clone();
    }
    d["doc"]["_source"].clone()
}

/// The names of the columns and the rows.
fn esql(t: &T, q: &str) -> (Vec<String>, Value) {
    let r = t.ok("POST", "/_query", json!({ "query": q }));
    let l = r["columns"].as_array().unwrap().iter();
    (l.map(|c| format!("{}:{}", c["name"].as_str().unwrap(), c["type"].as_str().unwrap())).collect(), {
        r["values"].clone()
    })
}

fn users(t: &T) {
    let p = json!({"email": {"type": "keyword"}, "name": {"type": "text"}, "age": {"type": "integer"},
                   "o": {"properties": {"city": {"type": "keyword"}}}});
    t.ok("PUT", "/users", json!({"mappings": {"properties": p}}));
    send(
        t,
        "users",
        &[
            json!({"email": "ann@x.org", "name": "Ann", "age": 30, "o": {"city": "Tunis"}, "secret": 1}),
            json!({"email": "bob@x.org", "name": "Bob", "age": 40}),
            json!({"email": ["bob@x.org", "robert@x.org"], "name": "Bobby", "age": 41}),
        ],
    );
    let def = json!({"indices": "users", "match_field": "email", "enrich_fields": ["name", "age", "o.city"]});
    policy(t, "users", "match", def);
}

fn copy_of(t: &T, policy: &str) -> String {
    let r = t.ok("GET", &format!("/.enrich-{policy}/_alias"), Value::Null);
    let l: Vec<&String> = r.as_object().unwrap().keys().collect();
    assert_eq!(l.len(), 1, "{r}");
    l[0].clone()
}

#[test]
fn matches() {
    both(|t| {
        users(t);
        let with = |more: Value| {
            let mut p = json!({"policy_name": "users", "field": "mail", "target_field": "u"});
            more.as_object().unwrap().iter().for_each(|(k, v)| p[k] = v.clone());
            p
        };
        let ann = json!({"email": "ann@x.org", "name": "Ann", "age": 30, "o": {"city": "Tunis"}});
        let bob = json!({"email": "bob@x.org", "name": "Bob", "age": 40});
        let bobby = json!({"email": ["bob@x.org", "robert@x.org"], "name": "Bobby", "age": 41});
        let r = enriched(t, with(json!({})), json!({"mail": "ann@x.org"}));
        assert_eq!(r, json!({"mail": "ann@x.org", "u": ann}));
        // The first in the order of the documents, or all in a list.
        if t.ok("GET", "/users", Value::Null)["users"]["settings"]["index"]["number_of_shards"] == "1" {
            let r = enriched(t, with(json!({})), json!({"mail": "bob@x.org"}));
            assert_eq!(r["u"], bob);
            let r = enriched(t, with(json!({"max_matches": 5})), json!({"mail": ["bob@x.org", "ann@x.org"]}));
            assert_eq!(r["u"], json!([ann, bob, bobby]));
        }
        let r = enriched(t, with(json!({"max_matches": 5})), json!({"mail": "robert@x.org"}));
        assert_eq!(r["u"], json!([bobby]));
        let r = enriched(t, with(json!({"max_matches": 5})), json!({"mail": "bob@x.org"}));
        assert_eq!(r["u"].as_array().unwrap().len(), 2);
        // Nothing is found, or nothing is asked for.
        for d in [json!({"mail": "zed"}), json!({"mail": null}), json!({"mail": "ann@x.or"})] {
            assert_eq!(enriched(t, with(json!({})), d.clone()), d);
        }
        assert_eq!(enriched(t, with(json!({"ignore_missing": true})), json!({"a": 1})), json!({"a": 1}));
        assert_eq!(
            enriched(t, with(json!({})), json!({"a": 1})),
            "field [mail] not present as part of path [mail]"
        );
        // What is there already.
        let d = json!({"mail": "ann@x.org", "u": 7});
        assert_eq!(enriched(t, with(json!({})), d.clone())["u"], ann);
        assert_eq!(enriched(t, with(json!({"override": false})), d.clone()), d);
        // Names that depend on the document.
        let p = json!({"policy_name": "users", "field": "{{which}}", "target_field": "to.{{which}}"});
        let r = enriched(t, p, json!({"which": "m", "m": "ann@x.org"}));
        assert_eq!(r["to"]["m"], ann);
        // Nothing else is lost.
        let r = enriched(t, with(json!({"target_field": "a.b"})), json!({"mail": "ann@x.org", "a": "text"}));
        assert!(r.as_str().unwrap().contains("as part of path [a.b]"), "{r}");

        let bad = |p: Value| {
            let b = json!({"processors": [{"enrich": p}]});
            why(t.req("PUT", "/_ingest/pipeline/bad", b), 400)
        };
        assert!(bad(with(json!({"max_matches": 0}))).contains("should be between 1 and 128"));
        assert!(bad(with(json!({"max_matches": 129}))).contains("should be between 1 and 128"));
        assert!(bad(json!({"policy_name": "users", "field": "a"})).contains("[target_field] required"));
        assert!(bad(json!({"policy_name": "no", "field": "a", "target_field": "b"}))
            .contains("no enrich index exists for policy with name [no]"));
    });
}

#[test]
fn ranges() {
    both(|t| {
        let p = json!({"ip": {"type": "ip_range"}, "n": {"type": "integer_range"}, "f": {"type": "double_range"},
                       "d": {"type": "date_range", "format": "yyyy-MM-dd"}, "who": {"type": "keyword"}});
        t.ok("PUT", "/nets", json!({"mappings": {"properties": p}, "settings": {"number_of_shards": 1}}));
        send(
            t,
            "nets",
            &[
                json!({"who": "office", "ip": "10.0.0.0/8", "n": {"gte": 0, "lt": 10}, "f": {"gt": 0.5, "lte": 1},
                       "d": {"gte": "2026-01-01", "lte": "2026-01-31"}}),
                json!({"who": "lab", "ip": {"gte": "10.1.0.0", "lte": "10.1.0.9"}, "n": [{"gte": 5, "lte": 6}, {"gte": 100}],
                       "f": {"gte": -1.5, "lt": 0}, "d": {"gt": "2026-01-15"}}),
                json!({"who": "six", "ip": "2001:db8::/32", "n": {"lt": 0}}),
            ],
        );
        for f in ["ip", "n", "f", "d"] {
            policy(
                t,
                &format!("by_{f}"),
                "range",
                json!({"indices": ["nets"], "match_field": f, "enrich_fields": ["who"]}),
            );
        }
        let who = |f: &str, v: Value| -> Vec<String> {
            let p = json!({"policy_name": format!("by_{f}"), "field": "v", "target_field": "to", "max_matches": 9});
            let r = enriched(t, p, json!({ "v": v }));
            let l = r["to"].as_array().cloned().unwrap_or_default();
            l.iter().map(|o| o["who"].as_str().unwrap().into()).collect()
        };
        assert_eq!(who("ip", json!("10.9.9.9")), ["office"]);
        assert_eq!(who("ip", json!("10.1.0.9")), ["office", "lab"]);
        assert_eq!(who("ip", json!("10.1.0.10")), ["office"]);
        assert_eq!(who("ip", json!("11.0.0.0")), [""; 0]);
        assert_eq!(who("ip", json!("2001:db8::1")), ["six"]);
        assert_eq!(who("n", json!(9)), ["office"]);
        assert_eq!(who("n", json!(10)), [""; 0]);
        assert_eq!(who("n", json!(6)), ["office", "lab"]);
        assert_eq!(who("n", json!("1000000")), ["lab"]);
        assert_eq!(who("n", json!(-1)), ["six"]);
        assert_eq!(who("n", json!([-1, 100])), ["lab", "six"]);
        assert_eq!(who("f", json!(0.5)), [""; 0]);
        assert_eq!(who("f", json!(0.500001)), ["office"]);
        assert_eq!(who("f", json!(-0.0)), [""; 0]);
        assert_eq!(who("f", json!(-1.5)), ["lab"]);
        assert_eq!(who("d", json!("2026-01-10")), ["office"]);
        assert_eq!(who("d", json!("2026-01-20")), ["office", "lab"]);
        assert_eq!(who("d", json!("2027-01-20")), ["lab"]);
        let p = json!({"policy_name": "by_ip", "field": "v", "target_field": "to"});
        let r = enriched(t, p, json!({"v": "no address"}));
        assert!(r.as_str().unwrap().contains("'no address' is not an IP string literal."), "{r}");

        // The same for tables.
        let (c, v) = esql(t, "ROW a = TO_IP(\"10.1.0.9\") | ENRICH by_ip ON a WITH w = who");
        assert_eq!(
            (c, v),
            (vec!["a:ip".into(), "w:keyword".into()], json!([["10.1.0.9", ["office", "lab"]]]))
        );
        assert_eq!(esql(t, "ROW a = 9 | ENRICH by_n ON a WITH who").1, json!([[9, "office"]]));
        assert_eq!(esql(t, "ROW a = 0.75 | ENRICH by_f ON a WITH who").1, json!([[0.75, "office"]]));
        assert_eq!(
            esql(t, "ROW a = \"2026-02-01\" | ENRICH by_d ON a WITH who | KEEP who").1,
            json!([["lab"]])
        );
        let r = t.req("POST", "/_query", json!({"query": "ROW a = 1.5 | ENRICH by_ip ON a"}));
        assert!(why(r, 400).contains("ENRICH range and input types are incompatible"));
    });
}

#[test]
fn tables() {
    both(|t| {
        users(t);
        let l: Vec<Value> = (0..90)
            .map(
                |n| json!({"n": n, "mail": (["ann@x.org", "robert@x.org", "nobody"][n % 3]), "email": "old"}),
            )
            .collect();
        t.ok(
            "PUT",
            "/log",
            json!({"mappings": {"properties": {"mail": {"type": "keyword"}, "n": {"type": "long"}}}}),
        );
        send(t, "log", &l);
        let (c, v) = esql(t, "FROM log | KEEP n, mail | ENRICH users ON mail | SORT n | LIMIT 3");
        assert_eq!(c, ["n:long", "mail:keyword", "name:text", "age:integer", "o.city:keyword"]);
        let expected = json!([
            [0, "ann@x.org", "Ann", 30, "Tunis"],
            [1, "robert@x.org", "Bobby", 41, null],
            [2, "nobody", null, null, null],
        ]);
        assert_eq!(v, expected);
        let (c, v) = esql(t, "FROM log | ENRICH users ON mail WITH who = name, age | STATS c = COUNT(*), a = MAX(age) BY who | SORT who");
        assert_eq!(c, ["c:long", "a:integer", "who:text"]);
        assert_eq!(v, json!([[30, 30, "Ann"], [30, 41, "Bobby"], [30, null, null]]));
        // The field of the policy is the one that is looked for, unless another is given.
        assert_eq!(esql(t, "FROM log | ENRICH users WITH name | KEEP name | LIMIT 1").1, json!([[null]]));
        assert_eq!(
            esql(t, "ROW email = \"ann@x.org\" | ENRICH _any:users WITH age").1,
            json!([["ann@x.org", 30]])
        );
        // What nobody asks for is not looked up, but has to be there.
        assert_eq!(esql(t, "FROM log | ENRICH users ON mail | STATS c = COUNT(*)").1, json!([[90]]));

        let no = |q: &str| why(t.req("POST", "/_query", json!({ "query": q })), 400);
        assert_eq!(
            no("ROW a = \"x\" | ENRICH user ON a"),
            "Found 1 problem\nline 1:22: cannot find enrich policy [user], did you mean [users]?"
        );
        assert_eq!(no("ROW a = \"x\" | ENRICH users ON b"), "Found 1 problem\nline 1:31: Unknown column [b]");
        assert!(no("ROW a = \"x\" | ENRICH users ON a WITH mail").contains("Enrich field [mail] not found"));
        assert!(no("ROW a = true | ENRICH users ON a").contains("Unsupported type [boolean]"));
        assert!(no("ROW a = \"x\" | ENRICH _all:users ON a").contains("[_ANY, _COORDINATOR, _REMOTE]"));
        assert!(no("ROW a = \"x\" | ENRICH users ON a WITH n*").contains("Using wildcards [*]"));
    });
}

#[test]
fn from_the_beginning_to_the_end() {
    both(|t| {
        users(t);
        let first = copy_of(t, "users");
        let r = t.ok("GET", "/_enrich/policy/users", Value::Null);
        let def = json!({"name": "users", "indices": ["users"], "match_field": "email",
                         "enrich_fields": ["name", "age", "o.city"]});
        assert_eq!(r, json!({"policies": [{"config": {"match": def}}]}));
        assert_eq!(t.ok("GET", "/_enrich/policy", Value::Null), r);
        assert_eq!(t.ok("GET", "/_enrich/policy/nope", Value::Null), json!({"policies": []}));

        // The copy is hidden, holds only what is needed and cannot be changed.
        let l = t.ok("GET", "/*/_search?size=20", Value::Null);
        assert_eq!(l["hits"]["total"]["value"], 3, "{l}");
        let l = t.ok("GET", "/.enrich-users/_search?size=20", Value::Null);
        assert_eq!(l["hits"]["total"]["value"], 3);
        assert!(!l.to_string().contains("secret"), "{l}");
        let r = t.req("PUT", "/.enrich-users/_doc/x", json!({"email": "x"}));
        assert_eq!((r.0, &r.1["error"]["type"]), (403, &json!("cluster_block_exception")), "{}", r.1);

        // Documents are changed by it as they are written.
        let p = json!({"enrich": {"policy_name": "users", "field": "mail", "target_field": "u"}});
        t.ok("PUT", "/_ingest/pipeline/add", json!({"processors": [p.clone()]}));
        let ann = |id: &str| {
            t.ok("PUT", &format!("/out/_doc/{id}?pipeline=add"), json!({"mail": "ann@x.org"}));
            t.ok("GET", &format!("/out/_doc/{id}"), Value::Null)["_source"]["u"]["age"].clone()
        };
        assert_eq!(ann("1"), 30);
        // What is changed in the source shows after the next execution.
        t.ok("PUT", "/users/_doc/0?refresh=true", json!({"email": "ann@x.org", "name": "Ann", "age": 31}));
        assert_eq!(ann("2"), 30);
        t.ok("POST", "/_enrich/policy/users/_execute", Value::Null);
        assert_eq!(ann("3"), 31);
        assert_eq!(esql(t, "ROW email = \"ann@x.org\" | ENRICH users | KEEP age").1, json!([[31]]));
        let second = copy_of(t, "users");
        assert!(second > first, "{first} {second}");
        assert_eq!(t.req("GET", &format!("/{first}"), Value::Null).0, 404);

        // Policies are not changed, only made anew.
        let again = json!({"match": {"indices": "users", "match_field": "email", "enrich_fields": ["name"]}});
        let r = t.req("PUT", "/_enrich/policy/users", again.clone());
        assert_eq!(why(r, 400), "policy [users] already exists");
        let r = t.req("DELETE", "/_enrich/policy/users", Value::Null);
        assert!(why(r, 409).contains("because a pipeline is referencing it [add]"));
        assert_eq!(ann("4"), 31);
        t.ok("DELETE", "/_ingest/pipeline/add", Value::Null);
        t.ok("DELETE", "/_enrich/policy/users", Value::Null);
        assert_eq!(
            why(t.req("DELETE", "/_enrich/policy/users", Value::Null), 404),
            "policy [users] not found"
        );
        assert_eq!(t.req("GET", &format!("/{second}"), Value::Null).0, 404);
        let r = t.req("PUT", "/_ingest/pipeline/add", json!({"processors": [p]}));
        assert!(why(r, 400).contains("no enrich index exists for policy with name [users]"));
        t.ok("PUT", "/_enrich/policy/users", again);
        let r = t.req("POST", "/_query", json!({"query": "ROW email = \"x\" | ENRICH users"}));
        assert!(why(r, 400)
            .contains("failed to resolve enrich policy [users]; reason [Unknown index [.enrich-users]]"));

        // In the background.
        let r = t.ok("PUT", "/_enrich/policy/users/_execute?wait_for_completion=false", Value::Null);
        let task = r["task"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
        wait("the task", || t.ok("GET", &format!("/_tasks/{task}"), Value::Null)["completed"] == true);
        assert_eq!(esql(t, "ROW email = \"ann@x.org\" | ENRICH users | KEEP name").1, json!([["Ann"]]));
        let r = t.ok("GET", "/_enrich/_stats", Value::Null);
        assert_eq!(r["executing_policies"], json!([]), "{r}");
    });
}

#[test]
fn refused() {
    let t = T::new();
    users(&t);
    let no = |b: Value, status| why(t.req("PUT", "/_enrich/policy/p", b), status);
    let of = |k: &str, i: &str, m: &str, e: &str| json!({ k: {"indices": i, "match_field": m, "enrich_fields": [e]} });
    assert!(no(json!({"match": {"indices": "users"}}), 400).contains("Required [match_field, enrich_fields]"));
    assert!(no(json!({"match": {"indices": "users", "nope": 1}}), 400).contains("unknown field [nope]"));
    assert!(no(of("match", "users", "nope", "name"), 400).contains("could not find the [nope] field"));
    assert!(no(of("range", "users", "email", "name"), 400).contains("doesn't appear to be a range type"));
    assert!(no(of("geo_match", "users", "email", "name"), 400).contains("need a [geo_shape]"));
    let kinds = "supported types are [match, geo_match, range]";
    assert!(no(of("nope", "users", "email", "name"), 400).contains(kinds));
    for (name, m) in
        [("A", "must be lowercase"), ("_a", "must not start with"), ("a%2Cb", "must not contain")]
    {
        let r = t.req("PUT", &format!("/_enrich/policy/{name}"), of("match", "users", "email", "name"));
        assert!(why(r, 400).contains(m));
    }
    // Nothing is left behind by an execution that fails.
    t.ok("PUT", "/_enrich/policy/later", of("match", "later*", "email", "name"));
    let r = t.req("PUT", "/_enrich/policy/later/_execute", Value::Null);
    assert_eq!(r.0, 404, "{}", r.1);
    assert_eq!(t.req("PUT", "/_enrich/policy/none/_execute", Value::Null).0, 404);
    let r = t.ok("GET", "/_cat/indices/.enrich-*?format=json&expand_wildcards=all", Value::Null);
    assert_eq!(r.as_array().unwrap().len(), 1, "{r}");
    // Several indices, of which some come later.
    send(&t, "later-1", &[json!({"email": "zoe@x.org", "name": "Zoe"})]);
    send(&t, "later-2", &[json!({"email": "yan@x.org", "name": "Yan"})]);
    t.ok("PUT", "/_enrich/policy/later/_execute", Value::Null);
    let q = "ROW email = \"yan@x.org\" | ENRICH later | KEEP name";
    assert_eq!(esql(&t, q).1, json!([["Yan"]]));
    // Only some of the documents.
    let q = json!({"term": {"age": 40}});
    policy(
        &t,
        "some",
        "match",
        json!({"indices": "users", "match_field": "email", "enrich_fields": ["name"], "query": q}),
    );
    assert_eq!(t.ok("GET", "/.enrich-some/_count", Value::Null)["count"], 1);
}

/// The squares `n` to `n + 2` on both axes for all even numbers, and a road through all of them.
#[test]
fn areas() {
    both(|t| {
        let p = json!({"area": {"type": "geo_shape"}, "name": {"type": "keyword"}});
        t.ok("PUT", "/areas", json!({"mappings": {"properties": p}}));
        let area = |n: i32| {
            let m = n + 2;
            json!({"area": format!("POLYGON (({n} {n}, {m} {n}, {m} {m}, {n} {m}, {n} {n}))"), "name": format!("a{n}")})
        };
        let mut l: Vec<Value> = (0..80).step_by(2).map(area).collect();
        l.push(json!({"area": "LINESTRING (1 1, 60 60)", "name": "road"}));
        l.push(json!({"name": "nowhere"}));
        send(t, "areas", &l);
        policy(
            t,
            "areas",
            "geo_match",
            json!({"indices": "areas", "match_field": "area", "enrich_fields": ["name"]}),
        );
        let found = |at: Value, how: Option<&str>| -> Value {
            let mut p =
                json!({"policy_name": "areas", "field": "at", "target_field": "to", "max_matches": 100});
            if let Some(h) = how {
                p["shape_relation"] = json!(h);
            }
            let d = enriched(t, p, json!({ "at": at }));
            if d.is_string() {
                return d;
            }
            let l = d["to"].as_array().cloned().unwrap_or_default();
            let mut l: Vec<String> = l.iter().map(|d| d["name"].as_str().unwrap().into()).collect();
            l.sort();
            json!(l)
        };
        // All ways to write a place, twice because answers are remembered.
        for _ in 0..2 {
            for at in [
                json!("3.5,3"),
                json!([3, 3.5]),
                json!({"lat": 3.5, "lon": 3}),
                json!("POINT (3 3.5)"),
                json!({"type": "Point", "coordinates": [3, 3.5]}),
                json!(["3.5,3", "70,-5"]),
            ] {
                assert_eq!(found(at.clone(), None), json!(["a2"]), "{at}");
            }
            let block = "POLYGON ((-1 -1, 6.5 -1, 6.5 6.5, -1 6.5, -1 -1))";
            assert_eq!(found(json!(block), None), json!(["a0", "a2", "a4", "a6", "road"]));
            assert_eq!(found(json!(block), Some("INTERSECTS")), json!(["a0", "a2", "a4", "a6", "road"]));
            // The same value with another relation is another question.
            assert_eq!(found(json!(block), Some("within")), json!(["a0", "a2", "a4"]));
            assert_eq!(found(json!(block), Some("disjoint")).as_array().unwrap().len(), 36);
            assert_eq!(found(json!("POINT (2.5 3)"), Some("CONTAINS")), json!(["a2"]));
            assert_eq!(found(json!("POINT (-5 3)"), None), json!([]));
        }
        for (at, why) in [
            (json!("nope"), "unsupported symbol [o] in geohash [nope]"),
            (json!([]), "the list of shapes cannot be null or empty"),
            (json!(5), "shape must be an object consisting of type and coordinates"),
            (json!({"a": 1}), "Required [type]"),
        ] {
            assert_eq!(found(at, None), why);
        }
        assert!(found(json!("LINESTRING (0 0, 1 1)"), Some("within")).as_str().unwrap().contains("Line"));
        let p = json!({"enrich": {"policy_name": "areas", "field": "at", "target_field": "to", "shape_relation": "near"}});
        let r = t.req("PUT", "/_ingest/pipeline/areas", json!({"processors": [p]}));
        assert_eq!(why(r, 400), "[shape_relation] unknown relation [near]");

        let q = "ROW at = TO_GEOPOINT(\"POINT(2.5 3)\") | ENRICH areas ON at | KEEP name";
        assert_eq!(esql(t, q), (vec!["name:keyword".into()], json!([["a2"]])));
        let q = "FROM areas | WHERE name IN (\"a4\", \"nowhere\", \"road\") | SORT name | KEEP name, area | RENAME name AS n \
                 | ENRICH areas ON area | EVAL c = MV_COUNT(name) | KEEP n, c";
        assert_eq!(esql(t, q).1, json!([["a4", 4], ["nowhere", null], ["road", 32]]));
        let r = t.req("POST", "/_query", json!({"query": "ROW at = \"3,3\" | ENRICH areas ON at"}));
        assert!(why(r, 400).contains("only [geo_point, geo_shape] allowed for type [geo_match]"));
    });
}

#[test]
fn many_documents() {
    let t = T::new();
    let l: Vec<Value> = (0..5000).map(|n| json!({"k": n, "v": format!("value {n}")})).collect();
    send(&t, "many", &l);
    policy(&t, "many", "match", json!({"indices": "many", "match_field": "k", "enrich_fields": ["v"]}));
    let q = "FROM many | EVAL x = TO_STRING(4999 - k) | ENRICH many ON x WITH w = v \
             | WHERE w == CONCAT(\"value \", x) | STATS COUNT(*), COUNT_DISTINCT(w)";
    let v = esql(&t, q).1;
    assert_eq!(v[0][0], 5000, "{v}");
    let p = json!({"enrich": {"policy_name": "many", "field": "k", "target_field": "to"}});
    t.ok("PUT", "/_ingest/pipeline/many", json!({"processors": [p]}));
    let b: String =
        (0..5000).map(|n| format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n{{\"k\":{n}}}\n")).collect();
    let r = t.ok("POST", "/out/_bulk?pipeline=many&refresh=true", json!(b));
    assert_eq!(r["errors"], false);
    for n in [0, 1234, 4999] {
        let d = t.ok("GET", &format!("/out/_doc/{n}"), Value::Null);
        assert_eq!(d["_source"]["to"]["v"], format!("value {n}"));
    }
    let r = t.ok("GET", "/out/_count?q=_exists_:to.v", Value::Null);
    assert_eq!(r["count"], 5000);
}

/// More than is kept in memory.
#[test]
fn long_documents() {
    let t = T::new();
    let long = |n: usize| format!("{n} {}", "lorem ipsum ".repeat(200));
    for part in 0..3 {
        let l: Vec<Value> = (0..1000)
            .map(|i| part * 1000 + i)
            .map(|n| json!({"k": [format!("k{n}"), format!("m{}", n % 1000)], "v": long(n)}))
            .collect();
        t.bulk("long", &l);
    }
    policy(&t, "long", "match", json!({"indices": "long", "match_field": "k", "enrich_fields": ["v"]}));
    let p = json!({"policy_name": "long", "field": "k", "target_field": "to", "max_matches": 3});
    let found = |k: &str| -> Vec<usize> {
        let r = enriched(&t, p.clone(), json!({ "k": k }));
        let l = r["to"].as_array().cloned().unwrap_or_default();
        let number = |d: &Value| d["v"].as_str().unwrap().split(' ').next().unwrap().parse().unwrap();
        l.iter().map(number).collect()
    };
    for _ in 0..2 {
        assert_eq!(found("k0"), [0]);
        assert_eq!(found("k2999"), [2999]);
        assert_eq!(found("m7"), [7, 1007, 2007]);
        assert_eq!(found("k3000"), [0; 0]);
    }
    let r = &t.ok("GET", "/_enrich/_stats", Value::Null)["cache_stats"][0];
    assert_eq!((&r["count"], &r["hits"], &r["misses"]), (&json!(4), &json!(4), &json!(4)), "{r}");
    let v =
        esql(&t, "ROW k = \"m7\" | ENRICH long ON k WITH v | MV_EXPAND v | EVAL v = LEFT(v, 4) | KEEP v").1;
    assert_eq!(v, json!([["7 lo"], ["1007"], ["2007"]]));
}

#[test]
fn after_a_restart() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    users(&t);
    let p = json!({"enrich": {"policy_name": "users", "field": "mail", "target_field": "u"}});
    t.ok("PUT", "/_ingest/pipeline/add", json!({"processors": [p]}));
    t.stop();
    let t = T::with(config(&d), d);
    t.ok("PUT", "/out/_doc/1?pipeline=add", json!({"mail": "ann@x.org"}));
    assert_eq!(t.ok("GET", "/out/_doc/1", Value::Null)["_source"]["u"]["name"], "Ann");
    t.ok("PUT", "/_enrich/policy/users/_execute", Value::Null);
    assert_eq!(esql(&t, "ROW email = \"ann@x.org\" | ENRICH users | KEEP name").1, json!([["Ann"]]));
}

#[test]
fn on_every_node() {
    let mut l = Nodes::new(3);
    users(&l[1]);
    let p = json!({"enrich": {"policy_name": "users", "field": "mail", "target_field": "u"}});
    l[0].ok("PUT", "/_ingest/pipeline/add", json!({"processors": [p]}));
    let age = |t: &T, id: &str| {
        t.ok("PUT", &format!("/out/_doc/{id}?pipeline=add"), json!({"mail": "ann@x.org"}));
        t.ok("GET", &format!("/out/_doc/{id}"), Value::Null)["_source"]["u"]["age"].clone()
    };
    for i in 0..3 {
        wait("the copy", || {
            esql(&l[i], "ROW email = \"ann@x.org\" | ENRICH users | KEEP age").1 == json!([[30]])
        });
        assert_eq!(age(&l[i], &format!("a{i}")), 30);
    }
    // While one is away, the policy is executed again. That one has the new copy when it is back.
    l.stop(0);
    wait("a leader", || {
        l[1].req("PUT", "/users/_doc/0?refresh=true", json!({"email": "ann@x.org", "age": 32})).0 == 200
    });
    l[2].ok("PUT", "/_enrich/policy/users/_execute", Value::Null);
    assert_eq!(age(&l[1], "b"), 32);
    l.start(0);
    l.whole();
    wait("the new copy", || copy_of(&l[0], "users") == copy_of(&l[2], "users"));
    wait("its content", || {
        esql(&l[0], "ROW email = \"ann@x.org\" | ENRICH users | KEEP age").1 == json!([[32]])
    });
    assert_eq!(age(&l[0], "c"), 32);
    same(&l);
}
