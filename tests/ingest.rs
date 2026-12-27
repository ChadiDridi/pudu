//! Ingest pipelines: what happens when something goes wrong, where documents go, and which writes go through them.

mod common;

use common::T;
use serde_json::{json, Value};

/// Runs documents through a pipeline without storing them.
fn simulate(t: &T, pipeline: Value, docs: &[Value]) -> Vec<Value> {
    let docs: Vec<Value> = docs.iter().map(|d| json!({"_index": "i", "_id": "1", "_source": d})).collect();
    let r = t.ok("POST", "/_ingest/pipeline/_simulate", json!({"pipeline": pipeline, "docs": docs}));
    r["docs"].as_array().unwrap().clone()
}

/// What is left of one document.
fn one(t: &T, steps: Value, doc: Value) -> Value {
    let r = simulate(t, json!({"processors": steps}), &[doc]).remove(0);
    if r.get("doc").is_some() {
        r["doc"]["_source"].clone()
    } else {
        r
    }
}

fn source(t: &T, path: &str) -> Value {
    t.ok("GET", path, Value::Null)["_source"].clone()
}

#[test]
fn failures() {
    let t = T::new();
    let note = "{{_ingest.on_failure_message}}|{{_ingest.on_failure_processor_type}}|{{_ingest.on_failure_processor_tag}}";
    // The handler of a pipeline runs, and then the pipeline ends.
    let p = json!({
        "processors": [
            {"set": {"field": "before", "value": 1}},
            {"rename": {"field": "nope", "target_field": "x", "tag": "R"}},
            {"set": {"field": "after", "value": 1}}
        ],
        "on_failure": [{"set": {"field": "why", "value": note}}]
    });
    let r = simulate(&t, p, &[json!({})]).remove(0);
    let want = json!({"before": 1, "why": "field [nope] doesn't exist|rename|R"});
    assert_eq!(r["doc"]["_source"], want);
    // The one of a processor runs, and the pipeline goes on. Nothing about the failure is left.
    let own = json!([
        {"convert": {"field": "a", "type": "integer", "on_failure": [{"set": {"field": "why", "value": note}}]}},
        {"set": {"field": "after", "value": "[{{_ingest.on_failure_message}}]"}}
    ]);
    let r = one(&t, own, json!({"a": "x"}));
    assert_eq!(r, json!({"a": "x", "why": "For input string: \\\"x\\\"|convert|", "after": "[]"}));
    // What failed deep inside is known outside, and nothing is lost.
    let inner = json!({"processors": [
        {"set": {"field": "inner", "value": 1}}, {"fail": {"message": "no {{a}}", "tag": "F"}}
    ]});
    t.ok("PUT", "/_ingest/pipeline/inner", inner);
    let p = json!({
        "processors": [{"pipeline": {"name": "inner"}}],
        "on_failure": [{"set": {"field": "why", "value": format!("{note}|{{{{_ingest.on_failure_pipeline}}}}")}}]
    });
    let r = simulate(&t, p, &[json!({"a": 5})]).remove(0);
    assert_eq!(r["doc"]["_source"], json!({"a": 5, "inner": 1, "why": "no 5|fail|F|inner"}));
    // Without a handler the document is refused, others are stored.
    let p = json!({"processors": [{"fail": {"if": "ctx.a == 2", "message": "not two"}}]});
    t.ok("PUT", "/_ingest/pipeline/two", p);
    let b = "{\"index\":{}}\n{\"a\":1}\n{\"index\":{}}\n{\"a\":2}\n{\"index\":{}}\n{\"a\":3}\n";
    let r = t.ok("POST", "/i/_bulk?pipeline=two&refresh=true", json!(b));
    let status: Vec<&Value> = r["items"].as_array().unwrap().iter().map(|i| &i["index"]["status"]).collect();
    assert_eq!(status, [201, 500, 201]);
    assert_eq!(r["items"][1]["index"]["error"]["reason"], "not two");
    assert_eq!(t.ok("GET", "/i/_count", Value::Null)["count"], 2);
}

#[test]
fn stops_and_other_indices() {
    let t = T::new();
    let set = |f: &str| json!({"set": {"field": f, "value": 1}});
    // Only the pipeline that is running ends.
    t.ok("PUT", "/_ingest/pipeline/short", json!({"processors": [{"terminate": {}}, set("no")]}));
    let r = one(&t, json!([{"pipeline": {"name": "short"}}, set("yes")]), json!({}));
    assert_eq!(r, json!({"yes": 1}));
    // The other index has its own pipelines.
    let reroute = json!({"processors": [{"reroute": {"dataset": "{{kind}}", "namespace": "x"}}, set("no")]});
    t.ok("PUT", "/_ingest/pipeline/away", reroute);
    t.ok("PUT", "/_ingest/pipeline/there", json!({"processors": [set("there")]}));
    t.ok("PUT", "/_ingest/pipeline/last", json!({"processors": [set("last")]}));
    let s = |s: Value| json!({"settings": {"index": s}});
    t.ok("PUT", "/logs-a-b", s(json!({"default_pipeline": "away", "final_pipeline": "last"})));
    t.ok("PUT", "/logs-web-x", s(json!({"default_pipeline": "there"})));
    let r = t.ok("PUT", "/logs-a-b/_doc/1?refresh=true", json!({"kind": "web"}));
    assert_eq!(r["_index"], "logs-web-x");
    let d = source(&t, "/logs-web-x/_doc/1");
    assert_eq!((&d["there"], &d["no"], &d["last"]), (&json!(1), &Value::Null, &Value::Null), "{d}");
    // The last pipeline of an index may not send documents away.
    let p = json!({"processors": [{"set": {"field": "_index", "value": "elsewhere"}}]});
    t.ok("PUT", "/_ingest/pipeline/flees", p);
    t.ok("PUT", "/strict", s(json!({"final_pipeline": "flees"})));
    let (st, e) = t.req("PUT", "/strict/_doc/1", json!({}));
    assert!(
        st == 500 && e.to_string().contains("final pipeline [flees] can't change the target index"),
        "{e}"
    );
}

#[test]
fn updates_go_through_pipelines() {
    let t = T::new();
    let p = json!({"processors": [
        {"script": "ctx.sum = ctx.a + ctx.b; ctx.seen = (ctx.seen == null ? 0 : ctx.seen) + 1"},
        {"drop": {"if": "ctx.a == 99"}}
    ]});
    t.ok("PUT", "/_ingest/pipeline/sum", p);
    t.ok("PUT", "/i", json!({"settings": {"index": {"default_pipeline": "sum"}}}));
    t.ok("PUT", "/i/_doc/1", json!({"a": 1, "b": 2}));
    assert_eq!(source(&t, "/i/_doc/1"), json!({"a": 1, "b": 2, "sum": 3, "seen": 1}));
    // All of the new document is seen, not only what changes.
    let r = t.ok("POST", "/i/_update/1", json!({"doc": {"a": 10}}));
    assert_eq!((&r["result"], &r["_version"]), (&json!("updated"), &json!(2)));
    assert_eq!(source(&t, "/i/_doc/1"), json!({"a": 10, "b": 2, "sum": 12, "seen": 2}));
    let r = t.ok("POST", "/i/_update/1", json!({"doc": {"a": 10}}));
    assert_eq!((&r["result"], &r["_version"]), (&json!("noop"), &json!(2)));
    t.ok("POST", "/i/_update/1", json!({"script": "ctx._source.b = 5"}));
    assert_eq!(source(&t, "/i/_doc/1"), json!({"a": 10, "b": 5, "sum": 15, "seen": 3}));
    t.ok("POST", "/i/_update/2", json!({"doc": {"a": 1}, "upsert": {"a": 7, "b": 7}}));
    assert_eq!(source(&t, "/i/_doc/2"), json!({"a": 7, "b": 7, "sum": 14, "seen": 1}));
    // The document stays as it was if the pipeline drops the new one.
    assert_eq!(t.ok("POST", "/i/_update/1", json!({"doc": {"a": 99}}))["result"], "noop");
    assert_eq!(source(&t, "/i/_doc/1")["a"], 10);
    // Many at once do not lose anything.
    t.ok("PUT", "/i/_doc/n", json!({"a": 0, "b": 0}));
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..10 {
                    let up = json!({"script": "ctx._source.a += 1"});
                    t.ok("POST", "/i/_update/n?retry_on_conflict=1000", up);
                }
            });
        }
    });
    assert_eq!(source(&t, "/i/_doc/n"), json!({"a": 80, "b": 0, "sum": 80, "seen": 81}));
}

#[test]
fn only_through_aliases() {
    let t = T::new();
    t.ok("PUT", "/real", json!({"aliases": {"known": {"is_write_index": true}}}));
    let doc = || json!({"a": 1});
    for (m, p) in [("PUT", "_doc/1"), ("POST", "_doc"), ("PUT", "_create/2")] {
        let (st, e) = t.req(m, &format!("/real/{p}?require_alias=true"), doc());
        assert_eq!((st, &e["error"]["type"]), (404, &json!("index_not_found_exception")), "{m} {p}");
        assert_eq!(t.req(m, &format!("/new/{p}?require_alias=true"), doc()).0, 404);
        assert_eq!(t.req(m, &format!("/known/{p}?require_alias=true"), doc()).0, 201);
    }
    assert_eq!(t.req("GET", "/new", Value::Null).0, 404);
    let b = "{\"index\":{\"_index\":\"real\",\"require_alias\":true}}\n{}\n{\"index\":{\"_index\":\"known\"}}\n{}\n";
    let r = t.ok("POST", "/_bulk", json!(b));
    let status = |i: usize| r["items"][i]["index"]["status"].clone();
    assert_eq!((status(0), status(1)), (json!(404), json!(201)), "{r}");
    // An empty name is a mistake, not no pipeline.
    assert_eq!(t.req("PUT", "/real/_doc/1?pipeline=", doc()).0, 400);
}

#[test]
fn many_processors() {
    let t = T::new();
    let cases = [
        (
            json!([{"csv": {"field": "a", "target_fields": ["x", "y", "z"], "separator": ";"}}]),
            json!({"a": "1;\"two \"\"2\"\"\";3"}),
            json!({"a": "1;\"two \"\"2\"\"\";3", "x": "1", "y": "two \"2\"", "z": "3"}),
        ),
        (
            json!([{"uri_parts": {"field": "a", "keep_original": false, "remove_if_successful": true}}]),
            json!({"a": "https://u:p@example.org:8080/x/y.txt?q=1#f"}),
            json!({"url": {"scheme": "https", "username": "u", "password": "p", "user_info": "u:p",
                           "domain": "example.org", "port": 8080, "path": "/x/y.txt", "extension": "txt",
                           "query": "q=1", "fragment": "f"}}),
        ),
        (
            json!([{"registered_domain": {"field": "a", "target_field": "d"}}]),
            json!({"a": "www.shop.example.co.uk"}),
            json!({"a": "www.shop.example.co.uk", "d": {"domain": "www.shop.example.co.uk",
                   "registered_domain": "example.co.uk", "top_level_domain": "co.uk", "subdomain": "www.shop"}}),
        ),
        (
            json!([{"network_direction": {"source_ip": "s", "destination_ip": "d", "internal_networks": ["private"]}}]),
            json!({"s": "10.0.0.1", "d": "8.8.8.8"}),
            json!({"s": "10.0.0.1", "d": "8.8.8.8", "network": {"direction": "outbound"}}),
        ),
        (
            json!([{"date": {"field": "a", "formats": ["d. MMMM yyyy"], "locale": "de", "timezone": "Europe/Berlin"}}]),
            json!({"a": "3. März 2026"}),
            json!({"a": "3. März 2026", "@timestamp": "2026-03-03T00:00:00.000+01:00"}),
        ),
        (
            json!([{"date_index_name": {"field": "a", "index_name_prefix": "l-", "date_rounding": "M"}},
                   {"set": {"field": "to", "value": "{{_index}}"}}]),
            json!({"a": "2026-12-27T10:00:00.000Z"}),
            json!({"a": "2026-12-27T10:00:00.000Z", "to": "<l-{2026-12-27||/M{yyyy-MM-dd|UTC}}>"}),
        ),
        (
            json!([{"html_strip": {"field": "a"}}, {"gsub": {"field": "a", "pattern": "\\bworld\\b", "replacement": "all"}}]),
            json!({"a": "<p>hello <b>world</b>, worlds</p>"}),
            json!({"a": "\nhello all, worlds\n"}),
        ),
        (
            json!([{"grok": {"field": "a", "patterns": ["^%{IP:ip} %{WORD:verb} %{NUMBER:n:int}$"], "trace_match": true}}]),
            json!({"a": "10.0.0.7 GET 42"}),
            json!({"a": "10.0.0.7 GET 42", "ip": "10.0.0.7", "verb": "GET", "n": 42}),
        ),
        (
            json!([{"dissect": {"field": "a", "pattern": "%{+x/2} %{+x/1} %{*k}=%{&k}", "append_separator": ","}}]),
            json!({"a": "one two key=val"}),
            json!({"a": "one two key=val", "x": "two,one", "key": "val"}),
        ),
        (
            json!([{"foreach": {"field": "o", "processor": {"uppercase": {"field": "_ingest._value"}}}}]),
            json!({"o": {"a": "x", "b": "y"}}),
            json!({"o": {"a": "X", "b": "Y"}}),
        ),
        (
            json!([{"json": {"field": "a", "add_to_root": true, "add_to_root_conflict_strategy": "merge"}},
                   {"remove": {"field": "a"}}]),
            json!({"a": "{\"o\":{\"y\":2}}", "o": {"x": 1}}),
            json!({"o": {"x": 1, "y": 2}}),
        ),
    ];
    for (steps, doc, want) in cases {
        assert_eq!(one(&t, steps.clone(), doc), want, "{steps}");
    }
    let id = |m: &str| {
        let doc = json!({"source": {"ip": "1.2.3.4", "port": 5}, "destination": {"ip": "5.6.7.8", "port": 80}, "network": {"transport": "tcp"}, "m": m});
        let l = json!([{"community_id": {}}, {"fingerprint": {"fields": ["m"], "method": "SHA-256"}}]);
        one(&t, l, doc)
    };
    let (a, b, c) = (id("x"), id("x"), id("y"));
    assert!(a["network"]["community_id"].as_str().unwrap().starts_with("1:"), "{a}");
    assert!(a["fingerprint"] == b["fingerprint"] && a["fingerprint"] != c["fingerprint"]);
}

#[test]
fn what_is_no_pipeline() {
    let t = T::new();
    let cases = [
        (json!({"processors": [{"set": {"field": "a"}}]}), "[value] required property is missing"),
        (json!({"processors": [{"nope": {}}]}), "No processor type exists with name [nope]"),
        (json!({"processors": [{"trim": {"field": "a", "x": 1}}]}), "configuration parameters [x]"),
        (json!({"processors": [], "on_failure": []}), "cannot have an empty on_failure option defined"),
        (json!({"processors": [{"set": {"field": "a", "value": "{{x"}}]}), "Improperly closed variable"),
        (json!({"processors": [{"grok": {"field": "a", "patterns": ["%{NOPE}"]}}]}), "NOPE"),
        (json!({"processors": [{"gsub": {"field": "a", "pattern": "(", "replacement": ""}}]}), "pattern"),
        (json!({"processors": [{"set": {"field": "a", "value": 1, "if": "ctx."}}]}), "compile error"),
        (json!({}), "[processors] required property is missing"),
    ];
    for (p, why) in cases {
        let (st, e) = t.req("PUT", "/_ingest/pipeline/p", p.clone());
        assert!(st == 400 && e["error"].to_string().contains(why), "{p}: {st} {e}");
    }
    assert_eq!(t.req("GET", "/_ingest/pipeline/p", Value::Null).0, 404);
    let r = t.ok("GET", "/_ingest/processor/grok?ecs_compatibility=v1", Value::Null);
    assert!(r["patterns"]["COMBINEDAPACHELOG"].is_string());
}
