//! Searches made of templates, stored scripts, and several searches in one request.

mod common;

use common::nodes::Nodes;
use common::T;
use serde_json::{json, Value};

fn docs(t: &T) {
    let one = |(n, k): (usize, &str)| json!({"n": n, "k": k, "t": format!("the {k} one")});
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"k": {"type": "keyword"}}}}));
    t.bulk("i", &["a", "b", "a", "c"].into_iter().enumerate().map(one).collect::<Vec<_>>());
}

fn ns(r: &Value) -> Vec<i64> {
    let l = r["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{r}"));
    let mut l: Vec<i64> = l.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect();
    l.sort();
    l
}

fn fails(t: &T, m: &str, path: &str, body: Value) -> (u16, String, String) {
    let (st, v) = t.req(m, path, body.clone());
    assert!(st >= 400, "{m} {path} {body}: {v}");
    let of = |k: &str| v["error"][k].as_str().unwrap().to_string();
    (st, of("type"), of("reason"))
}

fn by_kind() -> Value {
    json!({"query": {"term": {"k": "{{kind}}"}}, "size": "{{size}}{{^size}}10{{/size}}"})
}

#[test]
fn searches_made_of_templates() {
    let t = T::new();
    docs(&t);
    let ask = |b: Value| ns(&t.ok("POST", "/i/_search/template", b));
    assert_eq!(ask(json!({"source": by_kind(), "params": {"kind": "a"}})), [0, 2]);
    assert_eq!(ask(json!({"source": by_kind(), "params": {"kind": "a", "size": 1}})).len(), 1);
    assert_eq!(ask(json!({"source": by_kind()})), [0i64; 0]);
    // As text it need not be JSON before the values are in it.
    let text = r#"{"query": {"terms": {"k": {{#toJson}}kinds{{/toJson}} }} {{#few}}, "size": 1{{/few}} }"#;
    let b = json!({"source": text, "params": {"kinds": ["a", "c"]}});
    assert_eq!(ask(b), [0, 2, 3]);
    let b = json!({"source": text, "params": {"kinds": ["a", "c"], "few": true}});
    assert_eq!(ask(b).len(), 1);
    // A value cannot become a part of the query.
    let b = json!({"source": by_kind(), "params": {"kind": "a\"}}, \"query\": {\"match_all\": {"}});
    assert_eq!(ask(b), [0i64; 0]);
    // What is in the URL shapes the answer, but does not change the search.
    let b = json!({"source": by_kind(), "params": {"kind": "a"}});
    let r = t.ok("POST", "/i/_search/template?rest_total_hits_as_int=true&size=1&q=c", b.clone());
    assert_eq!((&r["hits"]["total"], ns(&r)), (&json!(2), vec![0, 2]));
    let mut b = b;
    b["explain"] = json!(true);
    let r = t.ok("GET", "/_search/template", b.clone());
    assert!(r["hits"]["hits"][0]["_explanation"].is_object(), "{r}");
    b["params"]["size"] = json!(1);
    let r = t.ok("POST", "/i/_search/template?scroll=1m", b);
    let r = t.ok("POST", "/_search/scroll", json!({"scroll_id": r["_scroll_id"]}));
    assert_eq!((&r["hits"]["total"]["value"], ns(&r).len()), (&json!(2), 1));

    let r = t.ok("POST", "/_render/template", json!({"source": by_kind(), "params": {"kind": "z"}}));
    assert_eq!(r, json!({"template_output": {"query": {"term": {"k": "z"}}, "size": "10"}}));

    let e = |b: Value| fails(&t, "POST", "/i/_search/template", b);
    assert_eq!(e(json!({"id": "nope"})).0, 404);
    assert_eq!(e(json!({"source": by_kind(), "nope": 1})).2, "[search_template] unknown field [nope]");
    assert_eq!(e(json!({"params": {}})).1, "action_request_validation_exception");
    assert_eq!(e(json!({"source": "{{#a}}"})).1, "script_exception");
    assert_eq!(e(json!({"source": "{\"size\": {{size}} }"})).1, "x_content_parse_exception");
    assert_eq!(e(json!({"source": "[1]"})).1, "parsing_exception");
    assert_eq!(e(json!({"source": {"nope": 1}})).1, "parsing_exception");
    assert_eq!(e(Value::Null).1, "parse_exception");
    assert_eq!(fails(&t, "POST", "/nope/_search/template", json!({"source": {}})).0, 404);
}

#[test]
fn templates_and_scripts_with_a_name() {
    let t = T::new();
    docs(&t);
    let put = |id: &str, s: Value| t.ok("PUT", &format!("/_scripts/{id}"), json!({ "script": s }));
    put("kind", json!({"lang": "mustache", "source": by_kind()}));
    let s = t.ok("GET", "/_scripts/kind", Value::Null)["script"].clone();
    assert_eq!(s["source"], by_kind().to_string());
    assert_eq!(s["options"]["content_type"], "application/json;charset=utf-8");
    let b = json!({"id": "kind", "params": {"kind": "a"}});
    assert_eq!(ns(&t.ok("POST", "/i/_search/template", b)), [0, 2]);
    let r = t.ok("GET", "/_render/template/kind", json!({"params": {"kind": "q", "size": 3}}));
    assert_eq!(r["template_output"]["size"], "3");

    let e = |s: Value| fails(&t, "PUT", "/_scripts/x", s).2;
    assert_eq!(e(json!({"script": {"source": "1"}})), "must specify lang for stored script");
    assert_eq!(e(json!({"script": {"lang": "painless"}})), "must specify source for stored script");
    let m = "unable to put stored script with unsupported lang [nope]";
    assert_eq!(e(json!({"script": {"lang": "nope", "source": "1"}})), m);
    assert_eq!(e(json!({"template": {}})), "unexpected field [template], expected [script]");
    // It is only looked at if somebody says what it is for.
    let bad = json!({"script": {"lang": "painless", "source": "1 +"}});
    t.ok("PUT", "/_scripts/x", bad.clone());
    assert_eq!(fails(&t, "PUT", "/_scripts/x/score", bad).0, 400);
    let good = json!({"script": {"lang": "painless", "source": "doc['n'].value * 2"}});
    t.ok("PUT", "/_scripts/x/score", good.clone());
    assert!(fails(&t, "PUT", "/_scripts/x/nope", good).2.contains("Unknown context [nope]"));
    assert_eq!(fails(&t, "POST", "/i/_search/template", json!({"id": "x"})).1, "script_exception");
    assert_eq!(fails(&t, "DELETE", "/_scripts/nope", Value::Null).0, 404);

    // Trying one out stores nothing.
    let b = json!({"script": {"source": "params.a + 1", "params": {"a": 2}}});
    assert_eq!(t.ok("POST", "/_scripts/painless/_execute", b), json!({"result": "3"}));
    assert_eq!(t.req("GET", "/_scripts/painless", Value::Null).0, 404);
    let b = json!({"script": {"source": "nope"}});
    assert_eq!(fails(&t, "POST", "/_scripts/painless/_execute", b).1, "script_exception");
}

#[test]
fn many_searches_at_once() {
    let t = T::new();
    docs(&t);
    t.ok("PUT", "/_scripts/kind", json!({"script": {"lang": "mustache", "source": by_kind()}}));
    let lines = |l: &[Value]| json!(l.iter().map(|v| format!("{v}\n")).collect::<String>());
    let ask = |path: &str, l: &[Value]| t.ok("POST", path, lines(l))["responses"].clone();
    let what = |k: &str| json!({"query": {"term": {"k": k}}});
    // Each line before a search says where and how.
    let r = ask(
        "/_msearch",
        &[
            json!({"index": "i"}),
            what("a"),
            json!({"index": "gone"}),
            what("a"),
            json!({"index": "gone", "ignore_unavailable": true}),
            what("a"),
            json!({"indices": ["i", "gone"], "ignoreUnavailable": "true", "preference": "x"}),
            what("c"),
            json!({"index": "gone*", "allow_no_indices": false}),
            what("c"),
        ],
    );
    assert_eq!((ns(&r[0]), ns(&r[2]), ns(&r[3])), (vec![0, 2], vec![], vec![3]));
    let st: Vec<_> = r.as_array().unwrap().iter().map(|r| r["status"].as_u64().unwrap()).collect();
    assert_eq!(st, [200, 404, 200, 200, 404]);
    let r = ask(
        "/i/_msearch?ignore_unavailable=true",
        &[json!({}), what("b"), json!({"index": "gone"}), what("b")],
    );
    assert_eq!((ns(&r[0]), ns(&r[1])), (vec![1], vec![]));
    // A script that does not work is only wrong for its own search.
    let bad = json!({"script_fields": {"x": {"script": "1 +"}}});
    let r = ask("/i/_msearch", &[json!({}), bad, json!({}), what("b")]);
    assert_eq!((&r[0]["status"], ns(&r[1])), (&json!(400), vec![1]));

    // Other mistakes make all of it wrong.
    let e = |path: &str, l: &[Value]| fails(&t, "POST", path, lines(l)).2;
    let m = "key [nope] is not supported in the metadata section";
    assert_eq!(e("/_msearch", &[json!({"nope": 1}), what("a")]), m);
    let m = "Could not convert [ignore_unavailable] to boolean";
    assert_eq!(e("/_msearch", &[json!({"ignore_unavailable": "x"}), what("a")]), m);
    assert_eq!(e("/_msearch", &[json!({"search_type": "x"}), what("a")]), "No search type for [x]");
    e("/i/_msearch", &[json!({}), json!({"nope": 1}), json!({}), what("a")]);
    assert_eq!(e("/i/_msearch", &[json!({})]), "Validation Failed: 1: no requests added;");
    assert_eq!(fails(&t, "POST", "/i/_msearch", Value::Null).1, "parse_exception");

    let by = |k: &str| json!({"id": "kind", "params": {"kind": k}});
    let r = ask(
        "/i/_msearch/template",
        &[
            json!({}),
            by("a"),
            json!({}),
            json!({"id": "nope"}),
            json!({}),
            json!({"source": what("{{x}}"), "params": {"x": "c"}}),
        ],
    );
    assert_eq!((ns(&r[0]), &r[1]["status"], ns(&r[2])), (vec![0, 2], &json!(404), vec![3]));
    assert_eq!(e("/i/_msearch/template", &[json!({}), json!({"params": {}})]), "Malformed search template");
}

/// The node that keeps a view is asked, whichever way the search comes.
#[test]
fn views_of_other_nodes() {
    let l = Nodes::new(2);
    docs(&l[0]);
    let pit = l[0].ok("POST", "/i/_pit?keep_alive=1m", Value::Null)["id"].clone();
    l[0].bulk("i", &[json!({"n": 9, "k": "a"})]);
    l[1].ok(
        "PUT",
        "/_scripts/kept",
        json!({"script": {"lang": "mustache", "source": {"pit": {"id": "{{id}}"}}}}),
    );
    for t in l.up() {
        let b = json!({"pit": {"id": pit}, "query": {"term": {"k": "a"}}});
        let r = t.ok("POST", "/_msearch?rest_total_hits_as_int=true", json!(format!("{{}}\n{b}\n")));
        assert_eq!((ns(&r["responses"][0]), &r["responses"][0]["status"]), (vec![0, 2], &json!(200)), "{r}");
        assert_eq!(r["responses"][0]["hits"]["total"], 2);
        let r = t.ok("POST", "/_search/template", json!({"id": "kept", "params": {"id": pit}}));
        assert_eq!(ns(&r), [0, 1, 2, 3]);
        let r = t.req("POST", "/i/_search", b.clone());
        assert_eq!((r.0, &r.1["error"]["type"]), (400, &json!("action_request_validation_exception")));
    }
}
