//! Synonyms that can change, and lists of words in files.

mod common;

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use common::nodes::{same, Nodes};
use common::who::{add, of, server};
use common::{config, dir, wait, T};
use pudu::config::Config;
use serde_json::{json, Value};

const NO: Value = Value::Null;

fn fails(t: &T, m: &str, path: &str, b: Value, status: u16, why: &str) {
    let (st, r) = t.req(m, path, b);
    assert_eq!(st, status, "{m} {path}: {r}");
    assert!(r["error"]["reason"].as_str().is_some_and(|s| s.contains(why)), "{m} {path}: {r}");
}

/// The words that an analyzer makes.
fn words(t: &T, index: &str, analyzer: &str, text: &str) -> Vec<String> {
    let r = t.ok("POST", &format!("/{index}/_analyze"), json!({"analyzer": analyzer, "text": text}));
    r["tokens"].as_array().unwrap().iter().map(|t| t["token"].as_str().unwrap().to_string()).collect()
}

fn ids(r: &Value) -> BTreeSet<&str> {
    r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_id"].as_str().unwrap()).collect()
}

/// Which documents a word finds.
fn found(t: &T, index: &str, text: &str) -> String {
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"query": {"match": {"t": text}}}));
    ids(&r).into_iter().collect()
}

/// An index whose searches know synonyms from a set.
fn with_set(set: &str) -> Value {
    json!({
        "settings": {"analysis": {
            "analyzer": {"s": {"tokenizer": "standard", "filter": ["lowercase", "f"]}},
            "filter": {"f": {"type": "synonym_graph", "synonyms_set": set, "updateable": true}},
        }},
        "mappings": {"properties": {"t": {"type": "text", "search_analyzer": "s"}}},
    })
}

fn fill(t: &T, index: &str) {
    for (id, text) in [("a", "hello there"), ("b", "hi"), ("c", "good morning"), ("d", "bye")] {
        t.ok("PUT", &format!("/{index}/_doc/{id}"), json!({ "t": text }));
    }
    t.ok("POST", &format!("/{index}/_refresh"), NO);
}

fn rules(l: &[(&str, &str)]) -> Value {
    let l: Vec<Value> = l.iter().map(|(id, s)| json!({"id": id, "synonyms": s})).collect();
    json!({ "synonyms_set": l })
}

#[test]
fn sets() {
    let t = T::new();
    assert_eq!(t.ok("GET", "/_synonyms", NO), json!({"count": 0, "results": []}));
    let (st, r) = t.req("PUT", "/_synonyms/s", rules(&[("b", "x, y"), ("a", "u => v"), ("b", "x, z")]));
    let none = json!({"_shards": {"total": 0, "successful": 0, "failed": 0}, "reload_details": []});
    assert_eq!((st, r), (201, json!({"result": "created", "reload_analyzers_details": none})));
    let all = json!({"count": 2, "synonyms_set": [
        {"id": "a", "synonyms": "u => v"}, {"id": "b", "synonyms": "x, z"}
    ]});
    assert_eq!(t.ok("GET", "/_synonyms/s", NO), all);
    let one = t.ok("GET", "/_synonyms/s?from=1&size=1", NO);
    assert_eq!(one, json!({"count": 2, "synonyms_set": [{"id": "b", "synonyms": "x, z"}]}));

    // One rule.
    let (st, r) = t.req("PUT", "/_synonyms/s/c", json!({"synonyms": "1, 2"}));
    assert_eq!((st, &r["result"]), (201, &json!("created")));
    let (st, r) = t.req("PUT", "/_synonyms/s/c", json!({"synonyms": "1, 3"}));
    assert_eq!((st, &r["result"]), (200, &json!("updated")));
    assert_eq!(t.ok("GET", "/_synonyms/s/c", NO), json!({"id": "c", "synonyms": "1, 3"}));
    assert_eq!(t.ok("DELETE", "/_synonyms/s/b", NO)["result"], "deleted");
    t.ok("PUT", "/_synonyms/r", json!({"synonyms_set": []}));
    let l = json!({"count": 2, "results": [{"synonyms_set": "r", "count": 0}, {"synonyms_set": "s", "count": 2}]});
    assert_eq!(t.ok("GET", "/_synonyms", NO), l);
    // Everything in the place of what there was.
    let (st, r) = t.req("PUT", "/_synonyms/s", json!({"synonyms_set": {"synonyms": "only, this"}}));
    assert_eq!((st, &r["result"]), (200, &json!("updated")));
    let r = t.ok("GET", "/_synonyms/s", NO);
    assert_eq!((&r["count"], &r["synonyms_set"][0]["synonyms"]), (&json!(1), &json!("only, this")));
    assert!(r["synonyms_set"][0]["id"].as_str().unwrap().len() > 5);

    for (m, p, b, st, why) in [
        ("GET", "/_synonyms/x", NO, 404, "synonyms set [x] not found"),
        ("DELETE", "/_synonyms/x", NO, 404, "synonyms set [x] not found"),
        ("GET", "/_synonyms/x/y", NO, 404, "synonyms set [x] not found"),
        ("PUT", "/_synonyms/x/y", json!({"synonyms": "a"}), 404, "synonyms set [x] not found"),
        ("GET", "/_synonyms/s/y", NO, 404, "synonym rule [y] not found"),
        ("DELETE", "/_synonyms/s/y", NO, 404, "synonym rule [y] not found on synonyms set [s]"),
        ("POST", "/_synonyms/s", rules(&[]), 405, "Incorrect HTTP method"),
        ("PUT", "/_synonyms", rules(&[]), 405, "Incorrect HTTP method"),
        ("PUT", "/_synonyms/s", json!({}), 400, "Required [synonyms_set]"),
        ("PUT", "/_synonyms/s", rules(&[("a", "x => y => z")]), 400, "More than one explicit mapping"),
        ("PUT", "/_synonyms/s/a", json!({"synonyms": ""}), 400, "1: [synonyms] field can't be empty;"),
        ("GET", "/_synonyms/s?from=-1", NO, 400, "1: [from] must be a positive integer;"),
        (
            "GET",
            "/_synonyms?size=10001",
            NO,
            400,
            "1: [size] must be less than or equal to 10000;2: Too many",
        ),
        ("GET", "/_synonyms?size=x", NO, 400, "Failed to parse int parameter [size] with value [x]"),
        ("PUT", &format!("/_synonyms/{}", "x".repeat(513)), rules(&[]), 400, "longer than 512 bytes"),
    ] {
        fails(&t, m, p, b, st, why);
    }
    assert_eq!(t.ok("DELETE", "/_synonyms/s", NO), json!({"acknowledged": true}));
    assert_eq!(t.ok("GET", "/_synonyms", NO)["count"], 1);
}

#[test]
fn large_ones_and_many_at_once() {
    let t = T::new();
    let long = |c: &str, n: usize| json!({"synonyms": c.repeat(n << 20)});
    t.ok("PUT", "/_synonyms/s", rules(&[("1", &"a".repeat(15 << 20))]));
    fails(&t, "PUT", "/_synonyms/s/2", long("b", 1), 400, "cannot be longer than 16777216 bytes");
    t.ok("PUT", "/_synonyms/s/1", long("b", 14));
    t.ok("PUT", "/_synonyms/s/2", long("b", 1));

    t.ok("PUT", "/_synonyms/many", rules(&[]));
    std::thread::scope(|s| {
        for n in 0..4 {
            let t = &t;
            s.spawn(move || {
                for i in 0..10 {
                    t.ok("PUT", &format!("/_synonyms/many/{n}-{i}"), json!({"synonyms": "a, b"}));
                }
            });
        }
    });
    assert_eq!(t.ok("GET", "/_synonyms/many", NO)["count"], 40);
}

#[test]
fn searches_know_the_latest_rules() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    t.ok("PUT", "/i", with_set("s"));
    t.ok("PUT", "/other", with_set("o"));
    fill(&t, "i");
    fill(&t, "other");
    assert_eq!(
        (found(&t, "i", "HI"), found(&t, "i", "bye"), found(&t, "other", "hi")),
        ("ab".into(), "d".into(), "b".into())
    );
    let r = t.ok("PUT", "/_synonyms/s/2", json!({"synonyms": "bye => good morning"}));
    let one = json!([{"index": "i", "reloaded_analyzers": ["s"], "reloaded_node_ids": ["pudu"]}]);
    assert_eq!(r["reload_analyzers_details"]["reload_details"], one);
    assert_eq!(r["reload_analyzers_details"]["_shards"], json!({"total": 1, "successful": 1, "failed": 0}));
    assert_eq!((found(&t, "i", "hi"), found(&t, "i", "bye")), ("ab".into(), "c".into()));
    assert_eq!(words(&t, "i", "s", "Bye"), ["good", "morning"]);
    // What is in the index stays as it is.
    assert_eq!(words(&t, "i", "default", "bye"), ["bye"]);
    t.ok("PUT", "/_synonyms/s", rules(&[("2", "bye, hello")]));
    assert_eq!((found(&t, "i", "hi"), found(&t, "i", "bye")), ("b".into(), "ad".into()));

    // A set that comes later.
    let r = t.ok("PUT", "/_synonyms/o", rules(&[("x", "hi, bye")]));
    assert_eq!(r["reload_analyzers_details"]["reload_details"][0]["index"], "other");
    assert_eq!(found(&t, "other", "hi"), "bd");
    // Nobody is told how it is kept, and nobody can change it that way.
    let own = json!({"index": {"pudu.words": {"sets": {"s": ["a, b"]}}}});
    t.ok("PUT", "/i/_settings", own.clone());
    t.ok("PUT", "/new", json!({"settings": own}));
    for path in ["/i/_settings?flat_settings=true", "/new/_settings", "/i"] {
        assert!(!t.ok("GET", path, NO).to_string().contains("pudu.words"), "{path}");
    }
    assert_eq!(found(&t, "i", "bye"), "ad");
    let s = t.ok("GET", "/i/_settings?flat_settings=true", NO)["i"]["settings"].clone();
    assert_eq!(s["index.analysis.filter.f.synonyms_set"], "s");

    fails(
        &t,
        "DELETE",
        "/_synonyms/s",
        NO,
        400,
        "cannot be deleted as it is used in the following indices: i",
    );
    t.stop();
    let t = T::with(config(&d), d);
    assert_eq!(
        (found(&t, "i", "hi"), found(&t, "i", "bye"), found(&t, "other", "hi")),
        ("b".into(), "ad".into(), "bd".into())
    );
    t.ok("PUT", "/_synonyms/s/3", json!({"synonyms": "hi, good"}));
    assert_eq!(found(&t, "i", "hi"), "bc");
    t.ok("DELETE", "/i", NO);
    t.ok("DELETE", "/_synonyms/s", NO);
}

#[test]
fn a_crash_between_the_set_and_its_indices() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    t.ok("PUT", "/i", with_set("s"));
    fill(&t, "i");
    t.stop();
    let p = d.join("data/state.json");
    let s = std::fs::read_to_string(&p).unwrap();
    assert!(s.contains("hello, hi"));
    std::fs::write(&p, s.replace("hello, hi", "bye, hi")).unwrap();
    let t = T::with(config(&d), d);
    assert_eq!(found(&t, "i", "hi"), "bd");
}

#[test]
fn only_for_searches() {
    let t = T::new();
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    let with = |f: Value, field: Value| {
        let mut b = with_set("s");
        b["settings"]["analysis"]["filter"]["f"] = f;
        b["settings"]["analysis"]["filter"]["m"] =
            json!({"type": "multiplexer", "filters": ["f, lowercase"]});
        b["settings"]["analysis"]["analyzer"]["x"] = json!({"tokenizer": "standard", "filter": ["m"]});
        b["mappings"]["properties"]["t"] = field;
        b
    };
    let set = json!({"type": "synonym", "synonyms_set": "s", "updateable": "true"});
    let own = json!({"type": "synonym", "synonyms": ["a, b"], "updateable": true});
    let why = "Failed to parse mapping: analyzer [s] contains filters [f] that are not allowed to run in index time mode.";
    for f in [&set, &own] {
        for field in [
            json!({"type": "text", "analyzer": "s"}),
            json!({"type": "text", "analyzer": "s", "search_analyzer": "standard"}),
            json!({"type": "search_as_you_type", "analyzer": "s"}),
            json!({"type": "keyword", "fields": {"x": {"type": "text", "analyzer": "s"}}}),
        ] {
            fails(&t, "PUT", "/i", with(f.clone(), field), 400, why);
        }
        fails(&t, "PUT", "/i", with(f.clone(), json!({"type": "text", "analyzer": "x"})), 400, "filters [m]");
        for field in ["search_analyzer", "search_quote_analyzer"] {
            let field =
                json!({"type": "text", "analyzer": "standard", "search_analyzer": "standard", field: "s"});
            t.ok("PUT", "/i", with(f.clone(), field));
            fails(
                &t,
                "PUT",
                "/i/_mapping",
                json!({"properties": {"u": {"type": "text", "analyzer": "s"}}}),
                400,
                "index time mode",
            );
            t.ok("DELETE", "/i", NO);
        }
    }
    let mut b = with(set.clone(), json!({"type": "text"}));
    b["settings"]["analysis"]["analyzer"]["default"] = json!({"tokenizer": "standard", "filter": ["f"]});
    fails(
        &t,
        "PUT",
        "/i",
        b.clone(),
        400,
        "analyzer [default] contains filters [f] that are not allowed to run in all",
    );
    let a = b["settings"]["analysis"]["analyzer"].as_object_mut().unwrap();
    let d = a.shift_remove("default").unwrap();
    a.insert("default_search".into(), d);
    t.ok("PUT", "/i", b);
    fill(&t, "i");
    assert_eq!(found(&t, "i", "hi"), "ab");

    let bad = json!({"type": "synonym", "synonyms_set": "s"});
    let why =
        "Can't apply [synonyms_set]! Loading synonyms from index is supported only for search time synonyms!";
    fails(&t, "PUT", "/j", with(bad.clone(), json!({"type": "text"})), 400, why);
    let ask = |f: Value| json!({"tokenizer": "standard", "filter": [f], "text": "hi"});
    fails(&t, "POST", "/_analyze", ask(bad), 400, why);
    assert_eq!(t.ok("POST", "/_analyze", ask(set))["tokens"].as_array().unwrap().len(), 2);
    let none = json!({"type": "synonym", "synonyms_set": "none", "updateable": true});
    fails(&t, "POST", "/_analyze", ask(none), 404, "synonyms set [none] not found");
    // Templates are checked in the same way.
    let b = with(own, json!({"type": "text", "analyzer": "s"}));
    let b = json!({"index_patterns": ["k*"], "template": b});
    fails(&t, "PUT", "/_index_template/k", b, 400, "index time mode");
}

/// A rule that the other filters leave nothing of.
#[test]
fn rules_that_make_no_sense() {
    let t = T::new();
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "the, hi"), ("2", "hello, hi")]));
    let with = |more: Value| {
        let mut b = with_set("s");
        let f = b["settings"]["analysis"]["filter"]["f"].as_object_mut().unwrap();
        f.extend(more.as_object().unwrap().clone());
        b["settings"]["analysis"]["analyzer"]["s"]["filter"] = json!(["stop", "f"]);
        b
    };
    t.ok("PUT", "/i", with(json!({})));
    fill(&t, "i");
    assert_eq!(found(&t, "i", "hi"), "ab");
    fails(&t, "PUT", "/j", with(json!({"lenient": false})), 400, "failed to build synonyms");
    t.ok("PUT", "/_synonyms/s", rules(&[("2", "hello, hi")]));
    t.ok("PUT", "/j", with(json!({"lenient": false})));
    fill(&t, "j");
    // The one that does not want it goes on with what it had.
    let r = t.ok("PUT", "/_synonyms/s", rules(&[("1", "the, hi"), ("2", "bye, hi")]));
    let r = &r["reload_analyzers_details"];
    assert_eq!(r["_shards"], json!({"total": 2, "successful": 1, "failed": 1}));
    assert_eq!(r["reload_details"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!((found(&t, "i", "hi"), found(&t, "j", "hi")), ("bd".into(), "ab".into()));
    t.ok("PUT", "/_synonyms/s/1", json!({"synonyms": "good, hi"}));
    assert_eq!((found(&t, "i", "hi"), found(&t, "j", "hi")), ("bcd".into(), "bcd".into()));
}

fn with_files(d: &Path) -> Config {
    let mut c = config(d);
    let f = d.join("words");
    std::fs::create_dir_all(f.join("sub")).unwrap();
    c.analysis.files = Some(f);
    c
}

/// An index that has the same words in both analyzers, one of them from now and one for good.
fn two_ways(path: &str) -> Value {
    json!({
        "settings": {"analysis": {
            "analyzer": {
                "s": {"tokenizer": "standard", "filter": ["f"]},
                "i": {"tokenizer": "standard", "filter": ["g", "no"]},
            },
            "filter": {
                "f": {"type": "synonym_graph", "synonyms_path": path, "updateable": true},
                "g": {"type": "synonym", "synonyms_path": path},
                "no": {"type": "stop", "stopwords_path": "sub/stop.txt"},
            },
        }},
        "mappings": {"properties": {
            "t": {"type": "text", "search_analyzer": "s"}, "u": {"type": "text", "analyzer": "i"},
        }},
    })
}

#[test]
fn words_in_files() {
    let d = dir();
    let mut t = T::with(with_files(&d), d.clone());
    let f = d.join("words");
    let put = |name: &str, text: &str| std::fs::write(f.join(name), text).unwrap();
    put("sub/stop.txt", "\u{feff}# not these\nthere\n\n  bye  \r\n");
    put("syn.txt", "# same\nhello, hi\n");
    t.ok("PUT", "/i", two_ways("syn.txt"));
    fill(&t, "i");
    assert_eq!(
        (words(&t, "i", "s", "hi"), words(&t, "i", "i", "hi there bye")),
        (vec!["hello".into(), "hi".into()], vec!["hi".into(), "hello".into()])
    );
    assert_eq!(found(&t, "i", "hi"), "ab");

    put("syn.txt", "hi, bye\n");
    assert_eq!(found(&t, "i", "hi"), "ab");
    let r = t.ok("POST", "/i/_reload_search_analyzers", NO);
    assert_eq!(
        r,
        json!({
            "_shards": {"total": 1, "successful": 1, "failed": 0},
            "reload_details": [{"index": "i", "reloaded_analyzers": ["s"], "reloaded_node_ids": ["pudu"]}],
        })
    );
    assert_eq!(found(&t, "i", "hi"), "bd");
    assert_eq!(words(&t, "i", "i", "hi"), ["hi", "hello"]);
    // A new index takes them as they are now, also one that a write makes.
    t.ok("PUT", "/j", two_ways("syn.txt"));
    assert_eq!(words(&t, "j", "i", "hi"), ["hi"]);
    let tpl = json!({"index_patterns": ["k*"], "template": two_ways("syn.txt")});
    t.ok("PUT", "/_index_template/k", tpl);
    put("syn.txt", "hi, k1\n");
    t.ok("PUT", "/k1/_doc/1?refresh=true", json!({"t": "x"}));
    assert_eq!(words(&t, "k1", "s", "hi"), ["k1", "hi"]);
    put("syn.txt", "hi, k2\n");
    t.ok("PUT", "/k-000001", json!({"aliases": {"roll": {}}}));
    put("syn.txt", "hi, k3\n");
    t.ok("POST", "/roll/_rollover", NO);
    assert_eq!(words(&t, "k-000001", "s", "hi"), ["k2", "hi"]);
    assert_eq!(words(&t, "k-000002", "s", "hi"), ["k3", "hi"]);

    let tpl = json!({"index_patterns": ["ds*"], "data_stream": {}, "template": two_ways("syn.txt")});
    t.ok("PUT", "/_index_template/ds", tpl);
    put("syn.txt", "hi, ds\n");
    t.ok("PUT", "/_data_stream/ds1", NO);
    assert_eq!(words(&t, "ds1", "s", "hi"), ["ds", "hi"]);

    // Nothing but the folder is read.
    std::fs::write(d.join("secret.txt"), "secret, hi\n").unwrap();
    std::os::unix::fs::symlink(d.join("secret.txt"), f.join("link.txt")).unwrap();
    std::os::unix::fs::symlink(f.join("syn.txt"), f.join("good.txt")).unwrap();
    put("latin.txt", "x");
    std::fs::write(f.join("latin.txt"), [b'a', 0xff]).unwrap();
    // Opening this one would take forever.
    let made = std::process::Command::new("mkfifo").arg(f.join("pipe.txt")).status().unwrap();
    assert!(made.success());
    // Nobody has to fill the disk for a long one.
    std::fs::File::create(f.join("long.txt")).unwrap().set_len((16 << 20) + 1).unwrap();
    let full = d.join("secret.txt");
    for (path, why) in [
        ("../secret.txt", "Access denied trying to read file synonyms_path: ../secret.txt"),
        ("../none.txt", "Access denied"),
        ("sub/../../none.txt", "Access denied"),
        ("link.txt", "Access denied"),
        ("/etc/hostname", "Access denied"),
        ("/etc/none", "Access denied"),
        (full.to_str().unwrap(), "Access denied"),
        ("none.txt", "IOException while reading synonyms_path: none.txt"),
        ("sub", "IOException"),
        ("", "IOException"),
        ("latin.txt", "files must be UTF-8 encoded"),
        ("pipe.txt", "IOException"),
        ("long.txt", "the file [long.txt] is longer than [16777216] bytes"),
    ] {
        fails(&t, "PUT", "/x", two_ways(path), 400, why);
        let f = json!({"type": "synonym", "synonyms_path": path});
        fails(
            &t,
            "POST",
            "/_analyze",
            json!({"tokenizer": "standard", "filter": [f], "text": "hi"}),
            400,
            why,
        );
        let b = json!({"index_patterns": ["x*"], "template": two_ways(path)});
        fails(&t, "PUT", "/_index_template/x", b, 400, why);
    }
    for path in ["good.txt", "sub/../syn.txt", f.join("syn.txt").to_str().unwrap()] {
        t.ok("PUT", "/x", two_ways(path));
        t.ok("DELETE", "/x", NO);
    }

    // What is gone was read before.
    std::fs::remove_dir_all(&f).unwrap();
    std::fs::create_dir(&f).unwrap();
    fails(&t, "POST", "/i/_reload_search_analyzers", NO, 400, "IOException");
    t.ok("PUT", "/k4/_doc/1?refresh=true", json!({"t": "x"}));
    assert_eq!(words(&t, "k4", "s", "hi"), ["ds", "hi"]);
    t.stop();
    let t = T::with(config(&d), d);
    assert_eq!(
        (found(&t, "i", "hi"), words(&t, "i", "i", "hi")),
        ("bd".into(), vec!["hi".into(), "hello".into()])
    );
    fails(&t, "PUT", "/x", two_ways("syn.txt"), 400, "this server reads no files, see analysis.files");
}

#[test]
fn a_folder_for_nothing_else() {
    let d = dir();
    let check = |files: &Path| {
        Config { analysis: pudu::config::Words { files: Some(files.into()) }, ..config(&d) }.check()
    };
    assert!(check(&d.join("none")).unwrap_err().to_string().contains("is not a folder"));
    assert!(check(&d).unwrap_err().to_string().contains("the data is in"));
    std::fs::create_dir(d.join("words")).unwrap();
    check(&d.join("words")).unwrap();
    let toml = d.join("words/pudu.toml");
    let text = format!("data = {:?}\n[analysis]\nfiles = {:?}\n", d.join("data"), d.join("words"));
    std::fs::write(&toml, &text).unwrap();
    assert!(Config::load(&toml).unwrap_err().to_string().contains("the configuration is in"));
    std::fs::write(d.join("pudu.toml"), text).unwrap();
    Config::load(&d.join("pudu.toml")).unwrap();
    std::fs::remove_dir_all(&d).unwrap();
}

#[test]
fn in_snapshots() {
    let d = dir();
    let with = |d: &Path, files: bool| {
        let mut c = if files { with_files(d) } else { config(d) };
        c.snapshots.paths = vec![std::env::temp_dir()];
        c
    };
    let t = T::with(with(&d, true), d.clone());
    std::fs::write(d.join("words/syn.txt"), "hi, good\n").unwrap();
    std::fs::write(d.join("words/sub/stop.txt"), "bye\n").unwrap();
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    t.ok("PUT", "/i", with_set("s"));
    t.ok("PUT", "/f", two_ways("syn.txt"));
    fill(&t, "i");
    fill(&t, "f");
    let repo = json!({"type": "fs", "settings": {"location": d.join("repo")}});
    t.ok("PUT", "/_snapshot/r", repo.clone());
    t.ok("PUT", "/_snapshot/r/one?wait_for_completion=true", NO);

    let back = |t: &T, b: Value| {
        t.ok("PUT", "/_snapshot/r", repo.clone());
        t.ok("POST", "/_snapshot/r/one/_restore?wait_for_completion=true", b);
    };
    // Without the set and without the files.
    let d2 = dir();
    let u = T::with(with(&d2, false), d2);
    back(&u, json!({"indices": "*"}));
    assert_eq!((found(&u, "i", "hi"), found(&u, "f", "hi")), ("ab".into(), "bc".into()));
    assert_eq!(words(&u, "f", "i", "hi bye"), ["hi", "good"]);
    assert_eq!(u.ok("GET", "/_synonyms", NO)["count"], 0);
    // It is the one with this name from now on.
    u.ok("PUT", "/_synonyms/s", rules(&[("1", "bye, hi")]));
    assert_eq!(found(&u, "i", "hi"), "bd");
    u.ok("DELETE", "/i,f", NO);
    back(&u, json!({"indices": "i"}));
    assert_eq!(found(&u, "i", "hi"), "bd");
    // With the state, also for an index that is not from the snapshot.
    u.ok("PUT", "/own", with_set("s"));
    fill(&u, "own");
    back(&u, json!({"indices": "f", "include_global_state": true}));
    assert_eq!((found(&u, "i", "hi"), found(&u, "own", "hi")), ("ab".into(), "ab".into()));
    assert_eq!(u.ok("GET", "/_synonyms/s/1", NO)["synonyms"], "hello, hi");
}

#[test]
fn of_other_clusters() {
    let d = dir();
    let far = T::with(with_files(&d), d.clone());
    std::fs::write(d.join("words/syn.txt"), "hi, good\n").unwrap();
    std::fs::write(d.join("words/sub/stop.txt"), "bye\n").unwrap();
    far.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    far.ok("PUT", "/i", with_set("s"));
    far.ok("PUT", "/f", two_ways("syn.txt"));
    fill(&far, "i");
    fill(&far, "f");
    let d = dir();
    let toml = format!("[remote.far]\nurl = \"http://{}\"\n", far.addr);
    let cfg = Config { remote: toml::from_str::<Config>(&toml).unwrap().remote, ..config(&d) };
    let t = T::with(cfg, d);
    // This one has another set with the same name.
    t.ok("PUT", "/_synonyms/s", rules(&[("1", "bye, hi")]));
    t.ok("PUT", "/i", with_set("s"));
    fill(&t, "i");
    assert_eq!(
        (found(&t, "far:i", "hi"), found(&t, "i", "hi"), found(&t, "far:f", "hi")),
        ("ab".into(), "bd".into(), "bc".into())
    );
    let r = t.ok("POST", "/i,far:i/_search", json!({"query": {"match": {"t": "hi"}}}));
    assert_eq!(r["hits"]["total"]["value"], 4);
    far.ok("PUT", "/_synonyms/s/2", json!({"synonyms": "good, hi"}));
    assert_eq!((found(&t, "far:i", "hi"), found(&t, "i", "hi")), ("abc".into(), "bd".into()));
    let (st, r) = t.req("POST", "/far:i/_reload_search_analyzers", NO);
    assert!(st >= 400, "{r}");
}

#[test]
fn who_may() {
    let t = server(|_| {});
    let root = of(&t, "root");
    root.ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    root.ok("PUT", "/a", with_set("s"));
    root.ok("PUT", "/b", with_set("s"));
    add(&t, "reads", json!({"cluster": ["monitor"], "indices": [{"names": ["*"], "privileges": ["read"]}]}));
    add(
        &t,
        "ann",
        json!({"cluster": ["manage_search_synonyms"], "indices": [{"names": ["a"], "privileges": ["manage"]}]}),
    );
    let (reads, ann) = (of(&t, "reads"), of(&t, "ann"));
    for (m, p) in [
        ("GET", "/_synonyms"),
        ("GET", "/_synonyms/s"),
        ("DELETE", "/_synonyms/s"),
        ("DELETE", "/_synonyms/s/1"),
    ] {
        assert_eq!(reads.req(m, p, NO).0, 403, "{m} {p}");
    }
    assert_eq!(reads.req("PUT", "/_synonyms/s", rules(&[])).0, 403);
    assert_eq!(reads.req("POST", "/a/_reload_search_analyzers", NO).0, 403);
    ann.ok("PUT", "/_synonyms/s/1", json!({"synonyms": "hello, bye"}));
    assert_eq!(ann.ok("GET", "/_synonyms/s/1", NO)["synonyms"], "hello, bye");
    let r = ann.ok("POST", "/a/_reload_search_analyzers", NO);
    assert_eq!(r["reload_details"][0]["index"], "a");
    assert_eq!(ann.req("POST", "/b/_reload_search_analyzers", NO).0, 403);
    let r = ann.ok("POST", "/*/_reload_search_analyzers", NO);
    assert_eq!(r["reload_details"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(root.req("PUT", "/_pudu/cluster/words", json!({"x": "y"})).0, 400);
}

/// The folder of the first node. Others have another one, where nothing is.
fn shared() -> &'static PathBuf {
    static D: OnceLock<PathBuf> = OnceLock::new();
    D.get_or_init(|| {
        let d = dir();
        ["one/sub", "none"].iter().for_each(|n| std::fs::create_dir_all(d.join(n)).unwrap());
        d
    })
}

fn divided(c: &mut Config) {
    let k = c.cluster.as_mut().unwrap();
    k.copies = Some(2);
    c.analysis.files = Some(shared().join(if k.name == "a" { "one" } else { "none" }));
}

#[test]
fn on_several_nodes() {
    let mut l = Nodes::with(3, divided);
    let put = |name: &str, text: &str| std::fs::write(shared().join("one").join(name), text).unwrap();
    put("syn.txt", "hi, good\n");
    put("sub/stop.txt", "bye\n");
    l[1].ok("PUT", "/_synonyms/s", rules(&[("1", "hello, hi")]));
    l[2].ok("PUT", "/i", with_set("s"));
    l[0].ok("PUT", "/f", two_ways("syn.txt"));
    fails(&l[1], "PUT", "/g", two_ways("sub/none.txt"), 400, "IOException");
    fill(&l[1], "i");
    fill(&l[2], "f");
    let all = |l: &Nodes, i: &str, text: &str, want: &str| {
        for t in l.up() {
            wait("the rules", || found(t, i, text) == want);
        }
    };
    all(&l, "i", "hi", "ab");
    all(&l, "f", "hi", "bc");
    let r = l[0].ok("PUT", "/_synonyms/s/2", json!({"synonyms": "bye, hi"}));
    let r = &r["reload_analyzers_details"];
    assert_eq!(r["reload_details"][0]["reloaded_node_ids"], json!(["a", "b", "c"]));
    assert!(r["_shards"]["total"].as_u64() > Some(1), "{r}");
    all(&l, "i", "hi", "abd");
    // Only the one that has the files can read them, but all get to know them.
    put("syn.txt", "hi, bye\n");
    fails(&l[2], "POST", "/f/_reload_search_analyzers", NO, 400, "IOException");
    l[0].ok("GET", "/f/_reload_search_analyzers", NO);
    all(&l, "f", "hi", "bd");
    for t in l.up() {
        assert_eq!(words(t, "f", "i", "hi bye"), ["hi", "good"]);
    }

    // One that was away learns about it, and parts that are written to afterwards are like the others.
    l.stop(2);
    l[1].ok("DELETE", "/_synonyms/s/2", NO);
    l[1].ok("PUT", "/_synonyms/s/3", json!({"synonyms": "good, hi"}));
    l.start(2);
    l.whole();
    all(&l, "i", "hi", "abc");
    l[2].ok("PUT", "/i/_doc/e?refresh=true", json!({"t": "hello again"}));
    all(&l, "i", "hi", "abce");
    l[0].ok("PUT", "/late", with_set("s"));
    fill(&l[0], "late");
    all(&l, "late", "hi", "abc");
    let (st, _) = l[1].req("PUT", "/_pudu/cluster/words", json!({"syn.txt": "x, y"}));
    assert!(st >= 400);
    same(&l);
    for i in 0..3 {
        l.stop(i);
    }
    (0..3).for_each(|i| l.start(i));
    l.whole();
    all(&l, "i", "hi", "abce");
    all(&l, "f", "hi", "bd");
}

/// All nodes write each document, and each has other files with the same names.
#[test]
fn nodes_with_other_files() {
    fn own(c: &mut Config) {
        let d = c.data.parent().unwrap().join(format!("words-{}", c.cluster.as_ref().unwrap().name));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        for f in ["syn.txt", "sub/stop.txt"] {
            std::fs::write(d.join(f), format!("hi, {}\n", c.cluster.as_ref().unwrap().name)).unwrap();
        }
        c.analysis.files = Some(d);
    }
    let l = Nodes::with(3, own);
    l[0].ok("PUT", "/_index_template/k", json!({"index_patterns": ["k*"], "template": two_ways("syn.txt")}));
    for (i, name) in ["a", "b", "c"].into_iter().enumerate() {
        let index = format!("k{i}");
        l[i].ok("PUT", &format!("/{index}/_doc/1?refresh=true"), json!({"t": "x"}));
        same(&l);
        for t in l.up() {
            assert_eq!(words(t, &index, "s", "hi"), [name, "hi"], "{index}");
        }
    }
    l[1].ok("POST", "/k0/_reload_search_analyzers", NO);
    same(&l);
    for t in l.up() {
        assert_eq!(words(t, "k0", "s", "hi"), ["b", "hi"]);
    }
}
