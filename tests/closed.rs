//! Indices that are closed or blocked, and what can be done with them then.

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use common::nodes::{same, Nodes};
use common::who::{add, can, keys, of, server};
use common::{config, dir, wait, T};
use serde_json::{json, Value};

const NO: Value = Value::Null;

/// Asks for something that does not work. Returns the whole answer.
fn fails(t: &T, m: &str, path: &str, b: Value, status: u16, why: &str) -> Value {
    let (st, r) = t.req(m, path, b);
    assert_eq!(st, status, "{m} {path}: {r}");
    let e = &r["error"];
    let text =
        format!("{}: {}", e["type"].as_str().unwrap_or_default(), e["reason"].as_str().unwrap_or_default());
    assert!(text.contains(why), "{m} {path}: {r}");
    r
}

/// Two indices with three documents each, and an alias for both.
fn two(t: &T) {
    for i in ["a", "b"] {
        t.ok("PUT", &format!("/{i}"), json!({"aliases": {"all": {}}, "settings": {"number_of_replicas": 0}}));
        for n in 1..4 {
            t.ok("PUT", &format!("/{i}/_doc/{n}"), json!({"n": n, "t": "Hello there"}));
        }
    }
    t.ok("POST", "/_refresh", NO);
}

fn count(t: &T, i: &str) -> i64 {
    let (i, more) = i.split_once('?').unwrap_or((i, ""));
    t.ok("GET", &format!("/{i}/_count?{more}"), NO)["count"].as_i64().unwrap()
}

fn state(t: &T, i: &str) -> Value {
    t.ok("GET", &format!("/_cat/indices/{i}?format=json&expand_wildcards=all"), NO)[0].clone()
}

#[test]
fn closed_and_open_again() {
    let t = T::new();
    two(&t);
    // This one was not seen by any search yet.
    t.ok("PUT", "/a/_doc/4", json!({"n": 4}));
    let r = t.ok("POST", "/a/_close", NO);
    assert_eq!(
        r,
        json!({"acknowledged": true, "shards_acknowledged": true, "indices": {"a": {"closed": true}}})
    );
    let r = t.ok("POST", "/a/_close", NO);
    assert_eq!(r, json!({"acknowledged": true, "shards_acknowledged": false, "indices": {}}));
    let (i, closed) = (state(&t, "a"), "index_closed_exception: closed");
    assert_eq!((&i["status"], &i["docs.count"], &i["store.size"]), (&json!("close"), &NO, &NO));
    assert_eq!(state(&t, "b")["docs.count"], "3");

    let r = fails(&t, "GET", "/a/_search", NO, 400, closed);
    assert_eq!((&r["error"]["index"], &r["error"]["index_uuid"]), (&json!("a"), &i["uuid"]));
    for (m, p, b) in [
        ("GET", "/a,b/_search", NO),
        ("GET", "/all/_count", NO),
        ("GET", "/a/_doc/1", NO),
        ("POST", "/a/_analyze", json!({"text": "x"})),
        ("PUT", "/a/_doc/9", json!({"n": 9})),
        ("DELETE", "/a/_doc/1", NO),
        ("POST", "/a/_update/1", json!({"doc": {"n": 9}})),
        ("POST", "/a/_delete_by_query", json!({"query": {"match_all": {}}})),
        ("POST", "/a/_refresh", NO),
        ("POST", "/a/_forcemerge", NO),
        ("GET", "/a/_stats", NO),
        ("POST", "/_reindex", json!({"source": {"index": "a"}, "dest": {"index": "c"}})),
        ("POST", "/_reindex", json!({"source": {"index": "b"}, "dest": {"index": "a"}})),
    ] {
        let (st, r) = t.req(m, p, b);
        let told = r.to_string();
        assert!(st == 400 && told.contains("index_closed_exception"), "{m} {p}: {st} {told}");
    }
    let sql = "cluster_block_exception: index [a] blocked by: [FORBIDDEN/4/index closed];";
    fails(&t, "POST", "/_sql", json!({"query": "SELECT n FROM a"}), 403, sql);
    fails(&t, "POST", "/_query", json!({"query": "FROM a,b | LIMIT 1"}), 403, sql);

    // Patterns leave it out, unless they are said to be about closed ones too.
    assert_eq!((count(&t, "*"), count(&t, "_all"), count(&t, "al*")), (3, 3, 3));
    assert_eq!(count(&t, "a,b?ignore_unavailable=true"), 3);
    fails(&t, "GET", "/*/_count?expand_wildcards=open,closed", NO, 400, closed);
    fails(&t, "GET", "/*/_count?expand_wildcards=none", NO, 404, "no such index [*]");
    for p in ["*", "*,-c", "a", "_all"] {
        assert_eq!(count(&t, &format!("{p}?expand_wildcards=closed&ignore_unavailable=true")), 0, "{p}");
    }
    assert_eq!(keys(&t.ok("GET", "/*/_settings", NO)), ["b"]);
    assert_eq!(keys(&t.ok("GET", "/*/_settings?expand_wildcards=all", NO)), ["a", "b"]);
    assert_eq!(t.ok("GET", "/a/_settings", NO)["a"]["settings"]["index"]["verified_before_close"], "true");
    assert_eq!(keys(&t.ok("GET", "/_alias/all", NO)), ["a", "b"]);
    assert_eq!(t.ok("GET", "/_resolve/index/a", NO)["indices"][0]["attributes"], json!(["closed"]));

    // One of several writes.
    let b = "{\"index\":{\"_index\":\"a\"}}\n{\"n\":1}\n{\"index\":{\"_index\":\"b\",\"_id\":\"4\"}}\n{\"n\":4}\n";
    let (st, _, r) = t.raw("POST", "/_bulk?refresh=true", b, "");
    let r: Value = serde_json::from_str(&r).unwrap();
    assert_eq!((st, &r["items"][0]["index"]["status"]), (200, &json!(400)));
    assert_eq!(r["items"][0]["index"]["error"]["index"], "a");
    assert_eq!(r["items"][1]["index"]["status"], 201);

    // It stays like that after a restart, and nothing is lost.
    let cfg = config(&t.dir);
    let (d, mut t) = (t.dir.clone(), t);
    t.stop();
    let t = T::with(cfg, d);
    fails(&t, "GET", "/a/_search", NO, 400, closed);
    assert_eq!(t.ok("POST", "/all/_open", NO), json!({"acknowledged": true, "shards_acknowledged": true}));
    assert_eq!((count(&t, "a"), count(&t, "all")), (4, 8));
    assert_eq!(t.ok("GET", "/a/_settings", NO)["a"]["settings"]["index"]["verified_before_close"], NO);
    t.ok("PUT", "/a/_doc/5?refresh=true", json!({"n": 5}));
    assert_eq!(t.find("a", json!({"match_all": {}})), [1, 2, 3, 4, 5]);
    t.ok("POST", "/a/_close", NO);
    t.ok("DELETE", "/a", NO);
    assert_eq!(t.req("POST", "/a/_open", NO).0, 404);
}

#[test]
fn names_that_can_be_closed() {
    let t = T::new();
    two(&t);
    let wild = "Wildcard expressions or all indices are not allowed";
    for p in ["/_all/_close", "/*/_close", "/b,a*/_open", "/_all/_open", "/*/_block/write"] {
        fails(&t, if p.contains("_block") { "PUT" } else { "POST" }, p, NO, 400, wild);
    }
    fails(&t, "POST", "/_close", NO, 400, "index is missing");
    fails(&t, "POST", "/a,nope/_close", NO, 404, "no such index [nope]");
    assert_eq!(state(&t, "a")["status"], "open");
    let r = t.ok("POST", "/a,nope/_close?ignore_unavailable=true", NO);
    assert_eq!(keys(&r["indices"]), ["a"]);
    // What is closed can be found by its alias.
    assert_eq!(keys(&t.ok("POST", "/all/_close", NO)["indices"]), ["b"]);

    t.ok("PUT", "/_index_template/s", json!({"index_patterns": ["s-*"], "data_stream": {}}));
    t.ok("POST", "/s-1/_doc", json!({"@timestamp": 1, "n": 1}));
    t.ok("POST", "/s-1/_rollover", NO);
    t.ok("POST", "/s-1/_doc?refresh=true", json!({"@timestamp": 1, "n": 2}));
    fails(&t, "POST", "/s-1/_close", NO, 404, "no such index [s-1]");
    let l = t.ok("GET", "/_data_stream/s-1", NO)["data_streams"][0]["indices"].clone();
    let name = |n: usize| l[n]["index_name"].as_str().unwrap().to_string();
    let write = format!("cannot add a block to the following data stream write indices [{}]", name(1));
    fails(&t, "PUT", &format!("/{}/_block/write", name(1)), NO, 400, &write);
    t.ok("PUT", &format!("/{}/_block/write", name(0)), NO);
    t.ok("POST", &format!("/{}/_close", name(0)), NO);
    fails(&t, "GET", "/s-1/_count", NO, 400, "closed");
    assert_eq!((count(&t, "s-*"), count(&t, "s-1?ignore_unavailable=true")), (1, 1));
    // Nobody can write to the stream any more, until it goes on with another index.
    t.ok("POST", &format!("/{}/_close", name(1)), NO);
    fails(&t, "POST", "/s-1/_doc", json!({"@timestamp": 1, "n": 3}), 400, "closed");
    t.ok("POST", "/s-1/_rollover", NO);
    t.ok("POST", "/s-1/_doc", json!({"@timestamp": 1, "n": 3}));
    t.ok("POST", "/s-1/_open", NO);
    t.ok("POST", "/_refresh", NO);
    assert_eq!(count(&t, "s-1"), 3);
}

/// What still works for each block: reading, writing, seeing what an index is like, and changing that.
#[test]
fn blocks() {
    let t = T::new();
    two(&t);
    let works = || {
        let one = |m: &str, p: &str, b: Value| match t.req(m, p, b) {
            (200 | 201, _) => '+',
            (403 | 429, r) => {
                assert_eq!(r["error"]["type"], "cluster_block_exception", "{r}");
                '-'
            }
            (st, r) => panic!("{m} {p}: {st} {r}"),
        };
        let read = [
            one("GET", "/a/_search", NO),
            one("GET", "/a/_doc/1", NO),
            one("POST", "/_sql", json!({"query": "SELECT n FROM a"})),
        ];
        let write =
            [one("PUT", "/a/_doc/1", json!({"n": 1})), one("POST", "/a/_update/1", json!({"doc": {"n": 1}}))];
        let see = [
            one("GET", "/a/_mapping", NO),
            one("GET", "/a", NO),
            one("GET", "/a/_stats", NO),
            one("GET", "/_cat/indices/a", NO),
        ];
        let change = [
            one("PUT", "/a/_mapping", json!({"properties": {"x": {"type": "long"}}})),
            one("PUT", "/a/_settings", json!({"refresh_interval": "5s"})),
            one("PUT", "/a/_alias/y", NO),
            one("POST", "/a/_forcemerge", NO),
        ];
        let all = |l: &[char]| {
            assert!(l.iter().all(|c| *c == l[0]), "{l:?}");
            l[0]
        };
        [all(&read), all(&write), all(&see), all(&change)].iter().collect::<String>()
    };
    assert_eq!(works(), "++++");
    for (name, want) in [
        ("read", "-+++"),
        ("write", "+-++"),
        ("read_only", "+-+-"),
        ("metadata", "++--"),
        ("read_only_allow_delete", "+-++"),
    ] {
        let k = format!("index.blocks.{name}");
        t.ok("PUT", "/a/_settings", json!({ &k: true }));
        assert_eq!(works(), want, "{name}");
        assert_eq!(count(&t, "b"), 3);
        // Others are not stopped by it, unless they are about both.
        assert_eq!(t.req("GET", "/a,b/_search", NO).0 == 200, want.starts_with('+'));
        // Only the last of these would be fine with any other value.
        t.ok("PUT", "/a/_settings", json!({ &k: null }));
        assert_eq!(works(), "++++", "{name}");
        t.ok("PUT", "/a/_settings", json!({"index": {"blocks": {name: "true"}}}));
        assert_eq!(works(), want, "{name}");
        t.ok("PUT", "/a/_settings", json!({ &k: "false" }));
        assert_eq!(works(), "++++", "{name}");
        if name.ends_with("delete") {
            fails(&t, "PUT", &format!("/a/_block/{name}"), NO, 400, "is for internal use only");
            continue;
        }
        let r = t.ok("PUT", &format!("/a/_block/{name}"), NO);
        let done = json!([{"name": "a", "blocked": true}]);
        assert_eq!(r, json!({"acknowledged": true, "shards_acknowledged": true, "indices": done}));
        assert_eq!(works(), want, "{name}");
        t.ok("PUT", "/a/_settings", json!({ k: false }));
    }
    fails(&t, "PUT", "/a/_block/nope", NO, 400, "No block found with name nope");
    fails(
        &t,
        "PUT",
        "/a/_settings",
        json!({"index.blocks.read": "maybe"}),
        400,
        "only [true] or [false] are allowed",
    );

    // Several at once.
    t.ok("PUT", "/a/_block/write", NO);
    t.ok("PUT", "/a,b/_block/read_only", NO);
    let both = "index [a] blocked by: [FORBIDDEN/5/index read-only (api), FORBIDDEN/8/index write (api)];";
    fails(&t, "PUT", "/a/_doc/1", json!({}), 403, both);
    for (m, p) in [("DELETE", "/a"), ("POST", "/a/_close"), ("PUT", "/a/_alias/x")] {
        fails(&t, m, p, NO, 403, "index [a] blocked by: [FORBIDDEN/5/index read-only (api)];");
    }
    let two = "index [a] blocked by: [FORBIDDEN/5/index read-only (api)];index [b] blocked by: [FORBIDDEN/5/";
    fails(&t, "PUT", "/a,b/_settings", json!({"refresh_interval": "5s"}), 403, two);
    fails(&t, "PUT", "/*/_settings", json!({"index.blocks.write": null}), 403, two);
    t.ok("PUT", "/*/_settings", json!({"index.blocks.read_only": null, "index.blocks.write": null}));
    t.ok("PUT", "/a/_settings", json!({"index.blocks.read": true, "index.blocks.metadata": true}));
    fails(
        &t,
        "PUT",
        "/a/_settings",
        json!({"index.blocks.metadata": null, "index.blocks.read": null}),
        403,
        "metadata",
    );
    t.ok("PUT", "/a/_settings", json!({"index.blocks.metadata": null}));
    t.ok("PUT", "/a/_settings", json!({"index.blocks.*": null}));
    assert_eq!(works(), "++++");
}

/// Whoever deletes documents by a query is stopped like anybody else who changes them.
#[test]
fn blocked_deletes_by_query() {
    let t = T::new();
    two(&t);
    let all = json!({"query": {"match_all": {}}});
    for name in ["write", "read_only", "read_only_allow_delete"] {
        t.ok("PUT", "/a/_settings", json!({format!("index.blocks.{name}"): true}));
        for p in ["/a/_delete_by_query", "/a/_delete_by_query?max_docs=2", "/all/_delete_by_query"] {
            let (st, r) = t.req("POST", p, all.clone());
            assert!(matches!(st, 403 | 429) && r.to_string().contains("blocked by"), "{name} {p}: {st} {r}");
        }
        // Nothing to delete, nothing to refuse.
        t.ok("PUT", "/a/_settings", json!({format!("index.blocks.{name}"): null}));
        t.ok("POST", "/_refresh", NO);
        assert_eq!(count(&t, "a"), 3, "{name}");
    }
    assert_eq!(t.ok("POST", "/a/_delete_by_query?refresh=true", all)["deleted"], 3);
}

fn cut(t: &T, i: &str, text: &str) -> Vec<String> {
    let r = t.ok("POST", &format!("/{i}/_analyze"), json!({"field": "t", "text": text}));
    r["tokens"].as_array().unwrap().iter().map(|t| t["token"].as_str().unwrap().to_string()).collect()
}

#[test]
fn settings_of_closed_indices() {
    let t = T::new();
    let words = |l: &str| json!({"analysis": {"analyzer": {"default": {"type": "stop", "stopwords": [l]}}}});
    for i in ["a", "b"] {
        t.ok("PUT", &format!("/{i}"), json!({"settings": words("hello")}));
        t.ok("PUT", &format!("/{i}/_doc/1"), json!({"t": "hello world"}));
    }
    assert_eq!(cut(&t, "a", "hello world"), ["world"]);
    let uuid = |i: &str| state(&t, i)["uuid"].as_str().unwrap().to_string();
    let why = format!(
        "Can't update non dynamic settings [[index.analysis.analyzer.default.stopwords]] for open indices \
         [[a/{}], [b/{}]] unless the `reopen` query parameter is set to true.",
        uuid("a"),
        uuid("b")
    );
    fails(&t, "PUT", "/*/_settings", words("world"), 400, &why);
    t.ok("POST", "/a/_close", NO);
    fails(&t, "PUT", "/a,b/_settings", words("world"), 400, "for open indices [[b/");
    t.ok("PUT", "/a/_settings", words("world"));
    t.ok("POST", "/a/_open", NO);
    assert_eq!(
        (cut(&t, "a", "hello world"), cut(&t, "b", "hello world")),
        (vec!["hello".to_string()], vec!["world".to_string()])
    );
    // What is there was cut before, what comes now is not.
    t.ok("PUT", "/a/_doc/2?refresh=true", json!({"t": "hello world"}));
    let found = |q: &str| {
        let r = t.ok("POST", "/a/_search", json!({"query": {"term": {"t": q}}}));
        r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_id"].as_str().unwrap()).collect::<String>()
    };
    assert_eq!((found("world"), found("hello")), ("1".into(), "2".into()));

    // In one step. What is open was open before, and what was closed still is.
    t.ok("POST", "/a/_close", NO);
    t.ok("PUT", "/_all/_settings?reopen=true&expand_wildcards=all", words("there"));
    assert_eq!((&state(&t, "a")["status"], &state(&t, "b")["status"]), (&json!("close"), &json!("open")));
    assert_eq!(cut(&t, "b", "hello there"), ["hello"]);
    t.ok("POST", "/a/_open", NO);
    assert_eq!(cut(&t, "a", "hello there"), ["hello"]);

    // One that makes no sense changes nothing, for none of them.
    let bad = json!({"analysis.analyzer.default": {"type": "custom", "tokenizer": "nope"}, "refresh_interval": "7s"});
    assert_eq!(t.req("PUT", "/a,b/_settings?reopen=true", bad).0, 400);
    fails(
        &t,
        "PUT",
        "/a/_settings?reopen=true",
        json!({"number_of_shards": 5}),
        400,
        "final a setting [index.number_of_shards]",
    );
    for i in ["a", "b"] {
        assert_eq!(cut(&t, i, "hello there"), ["hello"]);
        assert_eq!(
            t.ok("GET", &format!("/{i}/_settings"), NO)[i]["settings"]["index"]["refresh_interval"],
            NO
        );
    }
    // Also if only the last of them cannot be like that.
    let own = json!({"analysis.tokenizer.own": {"type": "keyword"}, "blocks.write": true});
    t.ok("PUT", "/a/_settings?reopen=true", own);
    fails(&t, "PUT", "/a/_doc/3", json!({}), 403, "FORBIDDEN/8/index write (api)");
    let other = json!({"analysis.analyzer.default": {"type": "custom", "tokenizer": "own"}});
    assert_eq!(t.req("PUT", "/a,b/_settings?reopen=true", other).0, 400);
    for i in ["a", "b"] {
        assert_eq!(cut(&t, i, "hello there"), ["hello"]);
    }
    t.ok(
        "PUT",
        "/a/_settings?reopen=true",
        json!({"analysis.tokenizer.own": {"type": "standard"}, "blocks.write": null}),
    );
    t.ok("PUT", "/a/_doc/3", json!({"t": "hello there"}));
    t.ok("PUT", "/a/_settings", json!({"refresh_interval": "5s"}));
    t.ok("PUT", "/a,b/_settings?preserve_existing=true", json!({"refresh_interval": "7s"}));
    let s = t.ok("GET", "/*/_settings?flat_settings=true", NO);
    let at = |i: &str| s[i]["settings"]["index.refresh_interval"].as_str().unwrap().to_string();
    assert_eq!((at("a"), at("b")), ("5s".into(), "7s".into()));
    fails(
        &t,
        "PUT",
        "/a/_settings",
        json!({"index.verified_before_close": true}),
        400,
        "can not update private setting",
    );
    fails(&t, "PUT", "/a/_settings", json!({}), 400, "no settings to update");
    fails(&t, "PUT", "/a/_settings", NO, 400, "request body is required");

    // All of it is there after a restart, also what was changed last.
    t.ok("PUT", "/b/_settings?reopen=true", words("hello"));
    let (cfg, d, mut t) = (config(&t.dir), t.dir.clone(), t);
    t.stop();
    let t = T::with(cfg, d);
    assert_eq!(
        (cut(&t, "a", "hello there"), cut(&t, "b", "hello there")),
        (vec!["hello".into()], vec!["there".into()])
    );
}

#[test]
fn files_are_read_again() {
    let d = dir();
    let words = d.join("words");
    std::fs::create_dir_all(&words).unwrap();
    let put = |t: &str| std::fs::write(words.join("stop.txt"), t).unwrap();
    put("hello\n");
    let mut cfg = config(&d);
    cfg.analysis.files = Some(words.clone());
    let t = T::with(cfg, d);
    let s = json!({"analysis": {
        "filter": {"f": {"type": "stop", "stopwords_path": "stop.txt"}},
        "analyzer": {"default": {"tokenizer": "standard", "filter": ["f"]}},
    }});
    t.ok("PUT", "/a", json!({ "settings": s }));
    t.ok("PUT", "/a/_doc/1", json!({"t": "hello there"}));
    put("there\n");
    assert_eq!(cut(&t, "a", "hello there"), ["there"]);
    t.ok("POST", "/a/_open", NO);
    assert_eq!(cut(&t, "a", "hello there"), ["there"]);
    t.ok("POST", "/a/_close", NO);
    t.ok("POST", "/a/_open", NO);
    assert_eq!(cut(&t, "a", "hello there"), ["hello"]);
    // Without the file it goes on with what it had.
    t.ok("POST", "/a/_close", NO);
    std::fs::remove_file(words.join("stop.txt")).unwrap();
    t.ok("POST", "/a/_open", NO);
    assert_eq!(cut(&t, "a", "hello there"), ["hello"]);
}

#[test]
fn aliases_of_what_is_there() {
    let t = T::new();
    two(&t);
    let why =
        "The provided expression [all] matches an alias, specify the corresponding concrete indices instead.";
    let act = |l: Value| json!({ "actions": l });
    fails(&t, "PUT", "/all/_alias/x", NO, 400, why);
    fails(&t, "DELETE", "/a,all/_alias/all", NO, 400, why);
    fails(&t, "POST", "/_aliases", act(json!([{"add": {"index": "all", "alias": "x"}}])), 400, why);
    for p in ["al*", "nope*"] {
        fails(&t, "PUT", &format!("/{p}/_alias/x"), NO, 404, "no such index");
        fails(
            &t,
            "POST",
            "/_aliases",
            act(json!([{"add": {"index": p, "alias": "x"}}])),
            404,
            "no such index",
        );
    }
    fails(&t, "POST", "/_aliases", act(json!([])), 400, "No action specified");

    let names = || {
        let v = t.ok("GET", "/*/_alias", NO);
        ["a", "b"].map(|i| keys(&v[i]["aliases"]).join(","))
    };
    t.ok("PUT", "/a/_alias/only", NO);
    t.ok("PUT", "/*/_alias/more", NO);
    assert_eq!(names(), ["all,more,only", "all,more"]);
    // Enough that one of them has it.
    t.ok("DELETE", "/*/_alias/only", NO);
    t.ok("DELETE", "/a/_alias/mor*,nope", NO);
    assert_eq!(names(), ["all", "all,more"]);
    let r = fails(
        &t,
        "DELETE",
        "/a/_alias/more,x*",
        NO,
        404,
        "aliases_not_found_exception: aliases [more, x*] missing",
    );
    assert_eq!(r["error"]["resource.id"], json!(["more", "x*"]));
    // What one action does not find is told, and the others are carried out.
    let l = json!([{"remove": {"index": "a", "alias": "nope"}}, {"add": {"index": "a", "alias": "x"}}]);
    let r = t.ok("POST", "/_aliases", act(l));
    assert_eq!((&r["errors"], r["action_results"].as_array().unwrap().len()), (&json!(true), 2));
    let gone = &r["action_results"][0];
    assert_eq!(gone["action"], json!({"type": "remove", "indices": ["a"], "aliases": ["nope"]}));
    assert_eq!(
        (&gone["status"], &gone["error"]["type"]),
        (&json!(404), &json!("aliases_not_found_exception"))
    );
    assert_eq!(r["action_results"][1]["status"], 200);
    assert_eq!(names(), ["all,x", "all,more"]);
    let l = json!([{"remove": {"index": "a", "alias": "nope", "must_exist": true}}, {"add": {"index": "a", "alias": "y"}}]);
    fails(&t, "POST", "/_aliases", act(l), 404, "aliases [nope] missing");
    let l = json!([{"remove": {"index": "a", "alias": "n1"}}, {"remove": {"index": "b", "alias": "n2"}}]);
    fails(&t, "POST", "/_aliases", act(l), 404, "aliases [n1, n2] missing");
    assert_eq!(names(), ["all,x", "all,more"]);
    assert_eq!(t.ok("DELETE", "/*/_alias/_all", NO), json!({"acknowledged": true, "errors": false}));
    assert_eq!(names(), ["", ""]);
}

/// Requests about one document are about one index, and its name is no pattern.
#[test]
fn one_index_only() {
    let t = T::new();
    two(&t);
    let many =
        "alias [all] has more than one index associated with it [a, b], can't execute a single index op";
    for p in ["_doc/1", "_source/1", "_explain/1", "_termvectors/1"] {
        let b = if p.starts_with("_ex") { json!({"query": {"match_all": {}}}) } else { NO };
        fails(&t, "GET", &format!("/all/{p}"), b.clone(), 400, many);
        fails(&t, "GET", &format!("/a*/{p}"), b.clone(), 404, "no such index [a*]");
        fails(&t, "GET", &format!("/a,b/{p}"), b, 404, "no such index [a,b]");
    }
    fails(&t, "PUT", "/all/_doc/1", json!({}), 400, "no write index is defined for alias [all]");
    fails(&t, "DELETE", "/a*/_doc/1", NO, 404, "no such index [a*]");
    // Nothing is made only to delete something from it.
    let (_, _, r) = t.raw("POST", "/_bulk", "{\"delete\":{\"_index\":\"new\",\"_id\":\"1\"}}\n", "");
    let r: Value = serde_json::from_str(&r).unwrap();
    assert_eq!((&r["errors"], &r["items"][0]["delete"]["status"]), (&json!(true), &json!(404)));
    assert_eq!(r["items"][0]["delete"]["error"]["type"], "index_not_found_exception");
    assert_eq!(t.req("GET", "/new", NO).0, 404);
    t.ok("PUT", "/new/_doc/1", json!({}));
    let r = fails(&t, "PUT", "/new", NO, 400, "resource_already_exists_exception");
    assert_eq!(r["error"]["index"], "new");
}

#[test]
fn for_those_who_may() {
    let t = server(|_| {});
    for i in ["a", "b", "c"] {
        of(&t, "root").ok("PUT", &format!("/{i}/_doc/1?refresh=true"), json!({"n": 1}));
    }
    add(&t, "ann", can(&["a", "b", "mi*"], &["manage", "read"]));
    add(&t, "bob", can(&["a"], &["read", "write"]));
    let (root, ann, bob) = (of(&t, "root"), of(&t, "ann"), of(&t, "bob"));
    for (m, p) in
        [("POST", "/a/_close"), ("POST", "/a/_open"), ("PUT", "/a/_block/write"), ("POST", "/a/_cache/clear")]
    {
        bob.no(m, p, NO);
        ann.ok(m, p, NO);
    }
    for (m, p) in [("POST", "/c/_close"), ("POST", "/a,c/_close"), ("PUT", "/c/_block/read")] {
        ann.no(m, p, NO);
    }
    let (st, r) = ann.req("POST", "/*/_close", NO);
    assert_eq!((st, r["error"]["type"].as_str()), (400, Some("illegal_argument_exception")), "{r}");
    assert_eq!(keys(&ann.ok("POST", "/a,b/_close", NO)["indices"]), ["a", "b"]);
    assert_eq!(bob.req("GET", "/a/_search", NO).0, 400);
    bob.no("GET", "/b/_search", NO);
    ann.ok("POST", "/a,b/_open", NO);

    // Several aliases are not one with a strange name.
    root.ok("PUT", "/a/_alias/secret", NO);
    root.ok("PUT", "/a/_alias/mine", NO);
    ann.no("DELETE", "/a/_alias/mine,secret", NO);
    ann.no("DELETE", "/a/_alias/_all", NO);
    ann.no("DELETE", "/a/_alias/s*", NO);
    // Nobody is told whether there is one with a name that is not for them.
    ann.no("DELETE", "/a/_alias/other", NO);
    ann.no("DELETE", "/a/_alias/mine,other", NO);
    assert_eq!(keys(&root.ok("GET", "/a/_alias", NO)["a"]["aliases"]), ["mine", "secret"]);
    ann.ok("DELETE", "/a/_alias/mi*,mine", NO);
    assert_eq!(keys(&root.ok("GET", "/a/_alias", NO)["a"]["aliases"]), ["secret"]);
}

#[test]
fn closed_indices_make_way_for_restored_ones() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.snapshots.paths = vec![d.join("backup")];
    let t = T::with(cfg.clone(), d.clone());
    t.ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": "r"}}));
    two(&t);
    t.ok("POST", "/b/_close", NO);
    t.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", json!({"indices": "a,b"}));
    let restore = |b: Value| t.req("POST", "/_snapshot/r/one/_restore?wait_for_completion=true", b);
    let (st, r) = restore(json!({"indices": "a"}));
    assert!(st == 500 && r.to_string().contains("there is an open index with that name already"), "{r}");
    // One of two is in the way, so the other one stays as well.
    assert_eq!(restore(json!({"indices": "a,b"})).0, 500);
    assert_eq!(state(&t, "b")["status"], "close");

    t.ok("PUT", "/a/_doc/9?refresh=true", json!({"n": 9}));
    t.ok("PUT", "/a/_alias/mine", NO);
    t.ok("POST", "/a/_close", NO);
    t.ok("PUT", "/a/_block/metadata", NO);
    let (st, r) = restore(json!({"indices": "a,b"}));
    assert_eq!(st, 200, "{r}");
    assert_eq!((count(&t, "a"), count(&t, "b")), (3, 3));
    assert_eq!(keys(&t.ok("GET", "/a/_alias", NO)["a"]["aliases"]), ["all"]);
    t.ok("PUT", "/a/_doc/9?refresh=true", json!({"n": 9}));

    // Its aliases can stay, and another index can take its place.
    t.ok("PUT", "/a/_alias/mine", json!({"is_write_index": true}));
    t.ok("DELETE", "/a/_alias/all", NO);
    t.ok("POST", "/a/_close", NO);
    let other =
        json!({"indices": "b", "rename_pattern": "b", "rename_replacement": "a", "include_aliases": false});
    let (st, r) = restore(other);
    assert_eq!(st, 200, "{r}");
    assert_eq!(t.ok("GET", "/a/_alias", NO)["a"]["aliases"], json!({"mine": {"is_write_index": true}}));
    assert_eq!(count(&t, "mine"), 3);

    let mut t = t;
    t.stop();
    let t = T::with(cfg, d);
    assert_eq!((count(&t, "a"), count(&t, "b")), (3, 3));
}

/// Policies leave alone what somebody has blocked, and wait for what they cannot do yet.
#[test]
fn lifecycle() {
    let t = T::new();
    let p = json!({"policy": {"phases": {
        "hot": {"actions": {"readonly": {}, "forcemerge": {"max_num_segments": 1}}},
        "delete": {"min_age": "1h", "actions": {"delete": {}}},
    }}});
    t.ok("PUT", "/_ilm/policy/p", p);
    let tpl = json!({"index_patterns": ["s-*"], "data_stream": {}, "template": {"settings": {"index.lifecycle.name": "p"}}});
    t.ok("PUT", "/_index_template/s", tpl);
    for i in ["a", "b", "c"] {
        t.ok("PUT", &format!("/{i}"), json!({"settings": {"index.lifecycle.name": "p"}}));
        t.ok("PUT", &format!("/{i}/_doc/1?refresh=true"), json!({"n": 1}));
        t.ok("PUT", &format!("/{i}/_doc/2?refresh=true"), json!({"n": 2}));
    }
    t.ok("POST", "/s-1/_doc", json!({"@timestamp": 1}));
    t.ok("POST", "/b/_close", NO);
    t.ok("PUT", "/c/_block/read_only", NO);
    let run = || t.ok("POST", "/_pudu/lifecycle", NO);
    run();
    let phase = |i: &str| t.ok("GET", &format!("/{i}/_ilm/explain"), NO)["indices"][i].clone();
    assert_eq!(phase("a")["step"], "complete");
    fails(&t, "PUT", "/a/_doc/2", json!({}), 403, "index write (api)");
    // It is merged when somebody can read it again.
    assert_eq!(t.ok("GET", "/b/_settings", NO)["b"]["settings"]["index"]["blocks"]["write"], "true");
    let pieces =
        |i: &str| t.ok("GET", &format!("/_cat/segments/{i}?format=json"), NO).as_array().unwrap().len();
    t.ok("POST", "/b/_open", NO);
    assert_eq!((pieces("a"), pieces("b")), (1, 2));
    run();
    assert_eq!(pieces("b"), 1);
    let c = phase("c");
    assert_eq!(c["step"], "ERROR");
    assert!(c["step_info"]["reason"].as_str().unwrap().contains("index read-only (api)"), "{c}");
    // A stream still needs its last index.
    t.ok("POST", "/s-1/_doc", json!({"@timestamp": 2}));
    let old = t.ok("POST", "/s-1/_rollover", NO)["old_index"].as_str().unwrap().to_string();
    run();
    fails(&t, "POST", &format!("/{old}/_update_by_query"), NO, 403, "index write (api)");
    t.ok("POST", "/s-1/_doc", json!({"@timestamp": 3}));

    for i in ["a", "b"] {
        t.ok("PUT", &format!("/{i}/_settings"), json!({"index.lifecycle.origination_date": 1000}));
    }
    t.ok("PUT", "/c/_settings", json!({"index.blocks.read_only": null}));
    t.ok("PUT", "/c/_settings", json!({"index.lifecycle.origination_date": 1000}));
    t.ok("POST", "/b/_close", NO);
    t.ok("PUT", "/c/_block/read_only", NO);
    run();
    let there = |i: &str| t.req("GET", &format!("/{i}"), NO).0 == 200;
    assert_eq!([there("a"), there("b"), there("c")], [false, false, true]);
}

/// How many parts of an index have a setting, in the files of all nodes.
fn parts_with(d: &Path, uuid: &str, what: &str) -> usize {
    let Ok(l) = std::fs::read_dir(d) else { return 0 };
    let all = l.flatten().map(|e| e.path()).filter(|p| p.is_dir());
    all.map(|p| match std::fs::read_to_string(p.join("meta.json")) {
        Ok(m) if p.ends_with(uuid) => usize::from(m.contains(what)),
        _ => parts_with(&p, uuid, what),
    })
    .sum()
}

#[test]
fn on_several_nodes() {
    let mut l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    let s = json!({"number_of_shards": 4, "analysis.analyzer.default.type": "standard"});
    l[0].ok("PUT", "/a", json!({"settings": s, "aliases": {"x": {}}}));
    l[0].ok("PUT", "/b", json!({"settings": {"number_of_shards": 1}}));
    let docs: Vec<Value> = (0..40).map(|n| json!({"n": n, "t": "Hello There"})).collect();
    l[1].bulk("a", &docs);
    let closed = |l: &Nodes| {
        for t in l.up() {
            let r = fails(t, "GET", "/a/_search", NO, 400, "index_closed_exception: closed");
            assert_eq!(r["error"]["index"], "a");
            let w = fails(t, "PUT", "/a/_doc/1", json!({}), 400, "index_closed_exception: closed");
            assert!(w["error"]["index_uuid"].is_string(), "{w}");
        }
    };
    // Nothing that is answered with yes after that can get in.
    let (stop, shut) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|s| {
        for t in l.up() {
            let (stop, shut) = (&stop, &shut);
            s.spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    let late = shut.load(Ordering::SeqCst);
                    let (st, r) = t.req("POST", "/a/_doc", json!({"late": late}));
                    assert!(st == 201 && !late || r["error"]["type"] == "index_closed_exception", "{st} {r}");
                }
            });
        }
        std::thread::sleep(Duration::from_millis(300));
        l[2].ok("POST", "/a/_close", NO);
        shut.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(300));
        stop.store(true, Ordering::SeqCst);
    });
    closed(&l);
    // Each part gets to know the new analyzer, also on a node that was away.
    l.stop(1);
    l[0].ok("PUT", "/a/_settings", json!({"analysis.analyzer.default.type": "whitespace"}));
    l[2].ok("POST", "/x/_open", NO);
    l.start(1);
    l.whole();
    let found = |t: &T, q: &str| {
        t.ok("POST", "/a/_search?size=0&track_total_hits=true", json!({"query": {"term": {"t": q}}}))["hits"]
            ["total"]["value"]
            .clone()
    };
    l[1].bulk("a", &docs);
    l[1].ok("POST", "/a/_refresh", NO);
    for t in l.up() {
        wait("the new words", || (found(t, "hello"), found(t, "Hello")) == (json!(40), json!(40)));
    }
    same(&l);

    for (name, m, p, b) in [
        ("write", "PUT", "/_doc/1", json!({})),
        ("write", "POST", "/_delete_by_query", json!({"query": {"match_all": {}}})),
        ("read", "GET", "/_search", NO),
        ("read_only", "PUT", "/_mapping", json!({"properties": {"z": {"type": "long"}}})),
        ("metadata", "GET", "", NO),
    ] {
        l[1].ok("PUT", &format!("/a,b/_block/{name}"), NO);
        for (t, i) in l.up().flat_map(|t| [(t, "a"), (t, "b")]) {
            let (st, r) = t.req(m, &format!("/{i}{p}"), b.clone());
            let why = format!("index [{i}] blocked by: [FORBIDDEN/");
            assert!(st == 403 && r.to_string().contains(&why), "{name} {i} {st} {r}");
        }
        l[2].ok("PUT", "/a,b/_settings", json!({format!("index.blocks.{name}"): null}));
    }
    l[0].ok("PUT", "/a/_doc/last?refresh=true", json!({}));
    for t in l.up() {
        // All that an error says comes from the node that found it.
        let r = fails(t, "PUT", "/a", NO, 400, "already exists");
        assert!(r["error"]["index"] == "a" && r["error"]["index_uuid"].is_string(), "{r}");
    }

    // All parts are told, those without documents too: who sends them some may not have heard of it yet.
    l[1].ok("PUT", "/e", json!({"settings": {"number_of_shards": 4}}));
    for (i, api) in [("a", "_close"), ("e", "_block/write")] {
        l[0].ok(if i == "a" { "POST" } else { "PUT" }, &format!("/{i}/{api}"), NO);
        let about = l[0].ok("GET", &format!("/{i}/_settings?expand_wildcards=all"), NO);
        let uuid = about[i]["settings"]["index"]["uuid"].as_str().unwrap().to_string();
        let what = if i == "a" { "pudu.closed" } else { "blocks.write" };
        let parts = l[0].ok("GET", &format!("/_cat/shards/{i}?format=json"), NO).as_array().unwrap().len();
        assert!(parts >= 4, "{parts}");
        wait("all parts", || parts_with(&l.dir, &uuid, what) == parts);
    }
    for i in 0..3 {
        l.stop(i);
    }
    (0..3).for_each(|i| l.start(i));
    l.whole();
    closed(&l);
    l[1].ok("POST", "/a/_open", NO);
    for t in l.up() {
        wait("the last one", || t.req("GET", "/a/_doc/last", NO).0 == 200);
    }
    same(&l);
}

/// Every node has all of it here. What was done on one of them counts on the others at once.
#[test]
fn right_after_another_node() {
    let l = Nodes::new(3);
    for n in 0..60 {
        let (a, b, c) = (&l[n % 3], &l[(n + 1) % 3], &l[(n + 2) % 3]);
        let p = |x: &str| format!("/i{n}{x}");
        a.ok("PUT", &p(""), json!({"aliases": {"all": {}}}));
        match n % 4 {
            0 => b.ok("POST", &p("/_close"), NO),
            1 => b.ok("PUT", &p("/_settings?reopen=true"), json!({"analysis.analyzer.a.type": "stop"})),
            2 => b.ok("PUT", &p("/_block/write"), NO),
            _ => b.ok("POST", &p("/_delete_by_query"), json!({"query": {"match_all": {}}})),
        };
        if n % 4 == 0 {
            let r = fails(c, "PUT", &p("/_doc/1"), json!({}), 400, "closed");
            assert!(r["error"]["index_uuid"].is_string() && r["error"]["index"] == format!("i{n}"), "{r}");
            c.ok("POST", &p("/_open"), NO);
        } else if n % 4 == 2 {
            fails(c, "PUT", &p("/_doc/1"), json!({}), 403, "index write (api)");
            c.ok("PUT", &p("/_settings"), json!({"blocks.write": null}));
        }
        a.ok("PUT", &p("/_doc/1"), json!({"n": 1}));
    }
}

/// Several clients change the names of indices at the same time, and streams get new ones.
#[test]
fn names_at_the_same_time() {
    let t = T::new();
    t.ok("PUT", "/_index_template/s", json!({"index_patterns": ["s-*"], "data_stream": {}}));
    (0..2).for_each(|k| drop(t.ok("PUT", &format!("/_data_stream/s-{k}"), NO)));
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let all: Vec<_> = (0..4)
            .map(|k| {
                let t = &t;
                s.spawn(move || {
                    for n in 0..40 {
                        let (i, a) = (format!("i{k}-{}", n % 3), format!("a{k}"));
                        t.ok("PUT", &format!("/{i}"), json!({"aliases": {"all": {}}}));
                        t.ok("PUT", &format!("/{i}/_alias/{a}"), NO);
                        assert_eq!(keys(&t.ok("GET", &format!("/_alias/{a}"), NO)), [i.as_str()]);
                        let gone = json!({"actions": [{"remove": {"index": i, "alias": a}}]});
                        t.ok("POST", "/_aliases", gone);
                        assert_eq!(t.req("GET", &format!("/_alias/{a}"), NO).0, 404);
                        t.ok("DELETE", &format!("/{i}"), NO);
                    }
                })
            })
            .collect();
        for k in 0..2 {
            let (t, done) = (&t, &done);
            s.spawn(move || {
                // It has to end if something else fails.
                let (end, p) =
                    (Instant::now() + Duration::from_secs(60), format!("/_data_stream/s-{k}/_lifecycle"));
                for n in (1..9).cycle() {
                    if done.load(Ordering::SeqCst) || Instant::now() > end {
                        break;
                    }
                    let keep = json!({"data_retention": format!("{n}d")});
                    t.ok("PUT", &p, keep.clone());
                    let l = t.ok("GET", &p, NO);
                    assert_eq!(l["data_streams"][0]["lifecycle"]["data_retention"], keep["data_retention"]);
                }
            });
        }
        for _ in 0..40 {
            t.ok("POST", "/s-0/_rollover", NO);
        }
        let all: Vec<_> = all.into_iter().map(|h| h.join()).collect();
        done.store(true, Ordering::SeqCst);
        all.into_iter().for_each(|r| r.unwrap());
    });
    // The changes of the other stream only make these wait for each other.
    let s = t.ok("GET", "/_data_stream/s-0", NO);
    assert_eq!(s["data_streams"][0]["indices"].as_array().unwrap().len(), 41);
    assert_eq!(t.req("GET", "/_alias/all", NO).0, 404);
}

/// Indices of other clusters are closed and blocked for those who ask from here as well.
#[test]
fn in_other_clusters() {
    let far = T::new();
    two(&far);
    let here = |skip: bool| {
        let d = dir();
        let toml = format!("[remote.far]\nurl = \"http://{}\"\nskip_unavailable = {skip}\n", far.addr);
        let remote = toml::from_str::<pudu::config::Config>(&toml).unwrap().remote;
        T::with(pudu::config::Config { remote, ..config(&d) }, d)
    };
    let (must, may) = (here(false), here(true));
    two(&must);
    far.ok("POST", "/a/_close", NO);
    let total = |t: &T, p: &str| {
        let r = t.ok("GET", &format!("/{p}/_search?ignore_unavailable=true"), NO);
        r["hits"]["total"]["value"].as_i64().unwrap()
    };
    let refused = |p: &str, status: u16, kind: &str, why: &str| {
        let r = fails(&must, "GET", &format!("/{p}/_search"), NO, status, why);
        assert_eq!(r["error"]["type"], kind, "{r}");
        // The same is no more than a hint if nobody needs that cluster.
        let r = may.ok("GET", &format!("/{p}/_search"), NO);
        let c = &r["_clusters"]["details"]["far"];
        assert_eq!(
            (&c["status"], &c["failures"][0]["reason"]["type"]),
            (&json!("skipped"), &json!(kind)),
            "{r}"
        );
        c["failures"][0]["reason"].clone()
    };
    for p in ["far:a", "far:a,far:b", "far:all"] {
        assert_eq!(refused(p, 400, "index_closed_exception", "closed")["index"], "a");
    }
    assert_eq!((total(&must, "far:*"), total(&must, "far:a,far:b"), total(&must, "far:*,a")), (3, 3, 6));
    far.ok("PUT", "/b/_block/read", NO);
    for p in ["far:*", "far:b"] {
        refused(p, 403, "cluster_block_exception", "index [b] blocked by: [FORBIDDEN/7/index read (api)];");
    }
    far.ok("POST", "/a/_open", NO);
    assert_eq!(total(&must, "far:a"), 3);
}

/// What a search has begun to read it may go on with.
#[test]
fn searches_that_go_on() {
    let t = T::new();
    two(&t);
    let first = t.ok("POST", "/a/_search?scroll=1m", json!({"size": 1, "sort": ["n"]}));
    let pit = t.ok("POST", "/a/_pit?keep_alive=1m", NO)["id"].clone();
    t.ok("POST", "/a/_close", NO);
    let r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": first["_scroll_id"]}));
    assert_eq!(r["hits"]["hits"][0]["_source"]["n"], 2);
    let r = t.ok("POST", "/_search", json!({"pit": {"id": pit}}));
    assert_eq!(r["hits"]["total"]["value"], 3);
    fails(&t, "POST", "/a/_pit?keep_alive=1m", NO, 400, "closed");
}
