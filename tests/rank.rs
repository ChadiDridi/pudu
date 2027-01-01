//! How good searches are, by what somebody thinks of the documents.

mod common;

use common::nodes::Nodes;
use common::who::{add, of, server};
use common::T;
use serde_json::{json, Value};

const NO: Value = Value::Null;

/// Documents 1 to 6. A search for `x` finds 1 to 5, in this order.
fn fill(t: &T, i: &str, parts: usize) {
    let props = json!({"n": {"type": "integer"}, "t": {"type": "text"}, "k": {"type": "keyword"}});
    t.ok(
        "PUT",
        &format!("/{i}"),
        json!({"settings": {"number_of_shards": parts}, "mappings": {"properties": props}}),
    );
    for n in 1..=6 {
        let d =
            json!({"n": n, "t": if n < 6 { "x" } else { "y" }, "k": if n % 2 == 0 { "even" } else { "odd" }});
        t.ok("PUT", &format!("/{i}/_doc/{n}"), d);
    }
    t.ok("POST", &format!("/{i}/_refresh"), NO);
}

fn rated(i: &str, l: &[(&str, i64)]) -> Value {
    l.iter().map(|(id, n)| json!({"_index": i, "_id": id, "rating": n})).collect()
}

/// One question with its ratings.
fn ask(id: &str, i: &str, word: &str, l: &[(&str, i64)]) -> Value {
    let search = json!({"query": {"match": {"t": word}}, "sort": [{"n": "asc"}]});
    json!({"id": id, "request": search, "ratings": rated(i, l)})
}

fn eval(t: &T, i: &str, requests: Value, metric: Value) -> Value {
    t.ok("POST", &format!("/{i}/_rank_eval"), json!({"requests": requests, "metric": metric}))
}

fn about(r: &Value, k: &str) -> f64 {
    r[k].as_f64().unwrap_or_else(|| panic!("{k}: {r}"))
}

#[test]
fn metrics() {
    let t = T::new();
    fill(&t, "a", 1);
    // Found are 1 to 5, with these ratings. 6 is good, but not found.
    let q = json!([ask("q", "a", "x", &[("2", 3), ("3", 0), ("4", 1), ("6", 2)])]);
    for (m, want) in [
        (json!({"precision": {"k": 5}}), 2.0 / 5.0),
        (json!({"precision": {"k": 5, "ignore_unlabeled": true}}), 2.0 / 3.0),
        (json!({"precision": {"k": 2, "relevant_rating_threshold": 2}}), 0.5),
        (json!({"recall": {"k": 5}}), 2.0 / 3.0),
        (json!({"recall": {"k": 2}}), 1.0 / 3.0),
        (json!({"mean_reciprocal_rank": {}}), 0.5),
        (json!({"mean_reciprocal_rank": {"k": 1}}), 0.0),
        (json!({"dcg": {"k": 4}}), 7.0 / 3f64.log2() + 1.0 / 5f64.log2()),
        // The best that there is: first the one with 3, then the one with 2, which is not found.
        (json!({"dcg": {"k": 2, "normalize": true}}), (7.0 / 3f64.log2()) / (7.0 + 3.0 / 3f64.log2())),
        // The second one is seen with 7/8, and the fourth with 1/8 of what is left.
        (
            json!({"expected_reciprocal_rank": {"maximum_relevance": 3, "k": 5}}),
            7.0 / 8.0 / 2.0 + 1.0 / 64.0 / 4.0,
        ),
    ] {
        let r = eval(&t, "a", q.clone(), m.clone());
        assert!((about(&r, "metric_score") - want).abs() < 1e-12, "{m}: {r}");
        assert_eq!(r["details"]["q"]["metric_score"], r["metric_score"]);
        assert_eq!(r["failures"], json!({}));
    }
    let r = eval(&t, "a", q, json!({"precision": {"k": 3}}));
    let q = &r["details"]["q"];
    assert_eq!(q["unrated_docs"], json!([{"_index": "a", "_id": "1"}]));
    assert_eq!(
        q["metric_details"],
        json!({"precision": {"relevant_docs_retrieved": 1, "docs_retrieved": 3}})
    );
    let l = q["hits"].as_array().unwrap();
    let ids: Vec<(&Value, &Value)> = l.iter().map(|h| (&h["hit"]["_id"], &h["rating"])).collect();
    let want = [(json!("1"), NO), (json!("2"), json!(3)), (json!("3"), json!(0))];
    assert_eq!(ids, want.iter().map(|(a, b)| (a, b)).collect::<Vec<_>>());
}

/// The score of several is that of an average one. One that does not work is told, and does not count.
#[test]
fn several_questions() {
    let t = T::new();
    fill(&t, "a", 1);
    fill(&t, "b", 1);
    let mut wrong = ask("wrong", "a", "x", &[]);
    wrong["request"] = json!({"query": {"range": {"n": {"gte": "what"}}}});
    let l = json!([ask("all", "a", "x", &[("1", 1), ("2", 1)]), ask("none", "a", "y", &[("1", 1)]), wrong]);
    let r = eval(&t, "a", l, json!({"precision": {"k": 2}}));
    assert_eq!((about(&r, "metric_score"), about(&r["details"]["all"], "metric_score")), (0.5, 1.0));
    assert!(r["failures"]["wrong"]["error"]["type"].is_string(), "{r}");

    // A document is meant with its index.
    let q = json!({"query": {"ids": {"values": ["1"]}}});
    let both = json!([{"id": "q", "request": q, "ratings": rated("b", &[("1", 1)])}]);
    for (i, want) in [("a", 0.0), ("b", 1.0), ("a,b", 0.5), ("*", 0.5)] {
        assert_eq!(about(&eval(&t, i, both.clone(), json!({"precision": {}})), "metric_score"), want, "{i}");
    }
    assert_eq!(
        about(
            &t.ok("GET", "/_rank_eval", json!({"requests": both, "metric": {"precision": {}}})),
            "metric_score"
        ),
        0.5
    );
}

#[test]
fn templates() {
    let t = T::new();
    fill(&t, "a", 1);
    let source = json!({"query": {"match": {"t": "{{word}}"}}, "sort": ["n"]});
    t.ok("PUT", "/_scripts/kept", json!({"script": {"lang": "mustache", "source": source}}));
    for own in [json!({"source": source}), json!({"id": "kept"})] {
        let b = json!({
            "templates": [{"id": "t", "template": own}],
            "requests": [
                {"id": "x", "template_id": "t", "params": {"word": "x"}, "ratings": rated("a", &[("1", 1)])},
                {"id": "y", "template_id": "t", "params": {"word": "y"}, "ratings": rated("a", &[("6", 1)])},
            ],
            "metric": {"mean_reciprocal_rank": {}}
        });
        let r = t.ok("POST", "/a/_rank_eval", b);
        assert_eq!((about(&r, "metric_score"), keys(&r["details"])), (1.0, vec!["x", "y"]), "{r}");
    }
}

fn keys(v: &Value) -> Vec<&str> {
    v.as_object().unwrap().keys().map(String::as_str).collect()
}

#[test]
fn what_is_refused() {
    let t = T::new();
    fill(&t, "a", 1);
    let (q, m) = (ask("q", "a", "x", &[("1", 1)]), json!({"precision": {}}));
    let with = |k: &str, v: Value| {
        let mut q = q.clone();
        q["request"][k] = v;
        json!({"requests": [q], "metric": m})
    };
    let twice = json!([{"_index": "a", "_id": "1", "rating": 1}, {"_index": "a", "_id": "1", "rating": 2}]);
    for (b, why) in [
        (json!({"metric": m}), "requests"),
        (json!({"requests": [q]}), "metric"),
        (json!({"requests": [], "metric": m}), "no search requests with rated results"),
        (json!({"requests": [q], "metric": {"nope": {}}}), "nope"),
        (json!({"requests": [q], "metric": {"precision": {"k": 0}}}), ""),
        (json!({"requests": [q], "metric": {"expected_reciprocal_rank": {}}}), "maximum_relevance"),
        (
            json!({"requests": [{"id": "q", "template_id": "t", "params": {}, "ratings": []}], "metric": m}),
            "template",
        ),
        (json!({"requests": [{"id": "q", "request": {}, "ratings": twice}], "metric": m}), "uplicate"),
        (with("aggs", json!({"a": {"max": {"field": "n"}}})), "aggregations"),
        (with("highlight", json!({"fields": {"t": {}}})), "highlighter"),
        (with("explain", json!(true)), "explain"),
        (with("profile", json!(true)), "profile"),
    ] {
        let (st, r) = t.req("POST", "/a/_rank_eval", b.clone());
        assert!(st == 400 && r.to_string().contains(why), "{b}: {st} {r}");
    }
    assert_eq!(t.req("POST", "/nope/_rank_eval", json!({"requests": [q], "metric": m})).0, 200);
}

/// Nobody gets to know about documents and fields that they may not see.
#[test]
fn for_those_who_may() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for n in 1..=4 {
        let d = json!({"n": n, "t": "x", "k": if n < 3 { "mine" } else { "theirs" }, "secret": n});
        root.ok("PUT", &format!("/a/_doc/{n}?refresh=true"), d);
    }
    let sees = json!({"names": ["a"], "privileges": ["read"], "query": {"match": {"k": "mine"}},
                      "field_security": {"grant": ["*"], "except": ["secret"]}});
    add(&t, "ann", json!({"indices": [sees]}));
    add(&t, "bob", json!({"indices": [{"names": ["b"], "privileges": ["read"]}]}));
    let good = [("1", 1), ("2", 1), ("3", 1), ("4", 1)];
    let mut q = ask("q", "a", "x", &good);
    q["summary_fields"] = json!(["n", "secret"]);
    let b = json!({"requests": [q], "metric": {"recall": {}}});
    let root = root.ok("POST", "/a/_rank_eval", b.clone());
    let ann = of(&t, "ann").ok("POST", "/a/_rank_eval", b.clone());
    assert_eq!((about(&root, "metric_score"), about(&ann, "metric_score")), (1.0, 0.5));
    assert!(root.to_string().contains("secret") && !ann.to_string().contains("secret"), "{ann}");
    of(&t, "bob").no("POST", "/a/_rank_eval", b);
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    fill(&l[0], "a", 3);
    for t in l.up() {
        let q = json!([ask("q", "a", "x", &[("2", 3), ("4", 1), ("6", 2)])]);
        let r = eval(t, "a", q, json!({"recall": {"k": 3}}));
        let d = &r["details"]["q"];
        assert!((about(&r, "metric_score") - 1.0 / 3.0).abs() < 1e-12, "{r}");
        assert_eq!(
            d["metric_details"],
            json!({"recall": {"relevant_docs_retrieved": 1, "relevant_docs": 3}})
        );
    }
}
