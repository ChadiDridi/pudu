//! What there is and where: the state of a cluster, its numbers, and how its data got there.

mod common;

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use common::nodes::Nodes;
use common::who::{add, can, keys, of, server};
use common::{config, dir, wait, T};
use serde_json::{json, Value};

const NO: Value = Value::Null;

fn get(t: &T, p: &str) -> Value {
    t.ok("GET", p, NO)
}

/// Asks for something that does not work, for which reason.
fn fails(t: &T, m: &str, p: &str, status: u16, why: &str) {
    let (st, r) = t.req(m, p, NO);
    assert!(st == status && r["error"].to_string().contains(why), "{m} {p}: {st} {r}");
}

/// The names of indices in a part of the state.
fn names(t: &T, p: &str) -> Vec<String> {
    let r = get(t, &format!("/_cluster/state/metadata/{p}"));
    keys(&r["metadata"]["indices"]).into_iter().map(str::to_string).collect()
}

fn version(t: &T) -> u64 {
    get(t, "/_cluster/state/version")["version"].as_u64().unwrap()
}

/// Open, closed, hidden and blocked ones.
fn several(t: &T) {
    let props = json!({"n": {"type": "long"}, "t": {"type": "text", "analyzer": "my", "fields": {"k": {"type": "keyword"}}}});
    let words =
        json!({"analysis.analyzer.my": {"type": "custom", "tokenizer": "standard", "filter": ["lowercase"]}});
    t.ok("PUT", "/a", json!({"settings": words, "mappings": {"properties": props}, "aliases": {"all": {}}}));
    t.ok("PUT", "/b", json!({"aliases": {"all": {}}}));
    t.ok("PUT", "/shut", NO);
    t.ok("PUT", "/h", json!({"settings": {"hidden": true}}));
    for n in 0..3 {
        t.ok("PUT", &format!("/a/_doc/{n}?refresh=true"), json!({"n": n, "t": "x"}));
    }
    t.ok("POST", "/shut/_close", NO);
    t.ok("PUT", "/b/_block/write", NO);
}

#[test]
fn state() {
    let t = T::new();
    several(&t);
    let all = get(&t, "/_cluster/state");
    let parts =
        ["blocks", "cluster_name", "cluster_uuid", "master_node", "metadata", "nodes", "routing_nodes"];
    assert_eq!(keys(&all)[..7], parts);
    assert_eq!(keys(&all)[7..], ["routing_table", "state_uuid", "version"]);
    let me = all["master_node"].as_str().unwrap();
    assert_eq!(keys(&all["nodes"]), [me]);
    assert_eq!(
        all["blocks"],
        json!({"indices": {
            "b": {"8": {"description": "index write (api)", "retryable": false, "levels": ["write"]}},
            "shut": {"4": {"description": "index closed", "retryable": false, "levels": ["read", "write"]}},
        }})
    );
    let i = &all["metadata"]["indices"];
    assert_eq!(keys(i), ["a", "b", "h", "shut"]);
    assert_eq!((&i["a"]["state"], &i["shut"]["state"]), (&json!("open"), &json!("close")));
    assert_eq!(i["a"]["aliases"], json!(["all"]));
    assert_eq!(i["a"]["mappings"]["_doc"]["properties"]["n"]["type"], "long");
    assert_eq!(i["a"]["settings"]["index"]["analysis"]["analyzer"]["my"]["tokenizer"], "standard");
    let c = &all["routing_table"]["indices"]["a"]["shards"]["0"][0];
    assert_eq!((&c["state"], &c["primary"], &c["node"]), (&json!("STARTED"), &json!(true), &json!(me)));
    assert_eq!(all["routing_nodes"]["nodes"][me].as_array().unwrap().len(), 4);

    for (p, l) in [
        ("a", vec!["a"]),
        ("all", vec!["a", "b"]),
        ("*", vec!["a", "b"]),
        ("*,-a", vec!["b"]),
        ("shut,nope", vec!["shut"]),
        ("nope", vec![]),
        ("_all", vec!["a", "b", "h", "shut"]),
        ("*?expand_wildcards=all", vec!["a", "b", "h", "shut"]),
        ("*?expand_wildcards=closed", vec!["shut"]),
    ] {
        assert_eq!(names(&t, p), l, "{p}");
    }
    fails(&t, "GET", "/_cluster/state/metadata/nope?ignore_unavailable=false", 404, "no such index [nope]");
    fails(&t, "GET", "/_cluster/state/metadata/x*?allow_no_indices=false", 404, "no such index [x*]");
    fails(
        &t,
        "GET",
        "/_cluster/state/metadata/*?expand_wildcards=some",
        400,
        "No valid expand wildcard value",
    );
    let few = get(&t, "/_cluster/state/nodes,nope,master_node");
    assert_eq!(keys(&few), ["cluster_name", "cluster_uuid", "master_node", "nodes"]);
    let flat = get(&t, "/_cluster/state/metadata/h?flat_settings=true");
    assert_eq!(flat["metadata"]["indices"]["h"]["settings"]["index.hidden"], "true");
}

/// What is stored besides indices is there as well.
#[test]
fn state_of_everything_else() {
    let t = T::new();
    for (p, b) in [
        ("/_index_template/it", json!({"index_patterns": ["s-*"], "data_stream": {}})),
        ("/_component_template/ct", json!({"template": {"settings": {"number_of_replicas": 0}}})),
        ("/_template/old", json!({"index_patterns": ["old-*"], "order": 3})),
        (
            "/_ilm/policy/po",
            json!({"policy": {"phases": {"delete": {"min_age": "9d", "actions": {"delete": {}}}}}}),
        ),
        ("/_ingest/pipeline/pi", json!({"processors": [{"set": {"field": "x", "value": 1}}]})),
        ("/_scripts/sc", json!({"script": {"lang": "painless", "source": "1"}})),
        ("/_data_stream/s-1", NO),
    ] {
        t.ok("PUT", p, b);
    }
    t.ok("POST", "/s-1/_rollover", NO);
    let m = get(&t, "/_cluster/state/metadata")["metadata"].clone();
    assert!(m["index_template"]["index_template"]["it"].is_object(), "{m}");
    assert!(m["component_template"]["component_template"]["ct"].is_object());
    assert_eq!(m["templates"]["old"]["order"], 3);
    assert!(m["index_lifecycle"]["policies"]["po"]["policy"].is_object(), "{}", m["index_lifecycle"]);
    assert_eq!(m["ingest"]["pipeline"][0]["id"], "pi");
    assert_eq!(m["stored_scripts"]["sc"], json!({"lang": "painless", "source": "1"}));
    let s = &m["data_stream"]["data_stream"]["s-1"];
    assert_eq!((&s["generation"], s["indices"].as_array().unwrap().len()), (&json!(2), 2));
    // Who asks for some indices hears nothing of that, but of their streams.
    let few = |p: &str| get(&t, &format!("/_cluster/state/metadata/{p}"))["metadata"].clone();
    let m = few("s-1");
    assert_eq!((keys(&m["indices"]).len(), keys(&m["data_stream"]["data_stream"])), (2, vec!["s-1"]));
    assert!(m.get("ingest").is_none() && m["templates"] == json!({}));
    assert!(few("nope").get("data_stream").is_none());
}

/// Programs ask for the state again when its version is another one.
#[test]
fn versions() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    let mut last = version(&t);
    for (m, p, b) in [
        ("PUT", "/a", json!({})),
        ("PUT", "/a/_mapping", json!({"properties": {"x": {"type": "long"}}})),
        ("PUT", "/a/_settings", json!({"refresh_interval": "7s"})),
        ("PUT", "/a/_alias/x", NO),
        ("POST", "/a/_close", NO),
        ("PUT", "/_component_template/c", json!({"template": {}})),
        ("PUT", "/a/_doc/1", json!({"n": 1})),
        ("DELETE", "/a", NO),
    ] {
        let (st, r) = t.req(m, p, b);
        // Nothing can be written to a closed one.
        assert!(st == 200 || p == "/a/_doc/1", "{m} {p} {r}");
        let now = version(&t);
        assert!(st != 200 || now > last, "{m} {p}: {last} {now}");
        last = now;
    }
    t.ok("PUT", "/b/_doc/1?refresh=true", json!({"n": 1}));
    let of = |t: &T| {
        let i = get(t, "/_cluster/state/metadata/b")["metadata"]["indices"]["b"].clone();
        (i["version"].as_u64().unwrap(), i["mapping_version"].as_u64().unwrap())
    };
    let old = of(&t);
    // The servers of other tests in this process count as well.
    wait("nothing else to change", || {
        let all = version(&t);
        t.ok("PUT", "/b/_doc/2?refresh=true", json!({"n": 2}));
        version(&t) == all
    });
    assert_eq!(of(&t).1, old.1, "only a document");
    t.ok("PUT", "/b/_doc/3?refresh=true", json!({"m": 2}));
    assert!(of(&t).0 > old.0 && of(&t).1 > old.1, "a new field");

    // Somebody can wait for the next one.
    let p = |n: u64| format!("/_cluster/state/version?wait_for_metadata_version={n}");
    let begin = Instant::now();
    let r = get(&t, &format!("{}&wait_for_timeout=200ms", p(version(&t) + 1_000_000)));
    assert_eq!(r, json!({"wait_for_timed_out": true, "cluster_name": "pudu"}));
    assert!(begin.elapsed() >= Duration::from_millis(200));
    let next = version(&t) + 1;
    std::thread::scope(|s| {
        let wait = s.spawn(|| get(&t, &p(next)));
        std::thread::sleep(Duration::from_millis(100));
        t.ok("PUT", "/c", NO);
        let r = wait.join().unwrap();
        assert!(r["wait_for_timed_out"] == false && r["version"].as_u64() >= Some(next), "{r}");
    });
    for (n, why) in [("0", "should be >= 1, but instead is [0]"), ("x", "Failed to parse")] {
        fails(&t, "GET", &format!("/_cluster/state?wait_for_metadata_version={n}"), 400, why);
    }
    let last = version(&t);
    t.stop();
    let t = T::with(config(&d), d);
    assert!(version(&t) >= last);
    // Another process would count from the beginning, so it has to begin with the time.
    assert!(version(&t) > 1_700_000_000);
}

#[test]
fn segments_and_recoveries() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.snapshots.paths = vec![d.join("backup")];
    let mut t = T::with(cfg.clone(), d.clone());
    several(&t);
    let r = get(&t, "/a,b/_segments");
    assert_eq!(r["_shards"], json!({"total": 2, "successful": 2, "failed": 0}));
    let docs = |c: &Value| -> u64 {
        c["segments"].as_object().unwrap().values().map(|s| s["num_docs"].as_u64().unwrap()).sum()
    };
    let c = &r["indices"]["a"]["shards"]["0"][0];
    assert_eq!((docs(c), &c["routing"]["primary"]), (3, &json!(true)));
    assert_eq!(c["num_search_segments"].as_u64().unwrap() as usize, keys(&c["segments"]).len());
    // One without documents is there too.
    assert_eq!(docs(&r["indices"]["b"]["shards"]["0"][0]), 0);
    assert_eq!(keys(&get(&t, "/_segments")["indices"]), ["a", "b", "h"]);
    fails(&t, "GET", "/shut/_segments", 400, "index_closed_exception");
    fails(&t, "GET", "/nope/_segments", 404, "no such index [nope]");

    let kinds = |t: &T, p: &str| -> Vec<(String, String)> {
        let r = get(t, p);
        let one =
            |(n, i): (&String, &Value)| (n.clone(), i["shards"][0]["type"].as_str().unwrap().to_string());
        let mut l: Vec<_> = r.as_object().unwrap().iter().map(one).collect();
        l.sort();
        l
    };
    let like = |l: &[(&str, &str)]| -> Vec<(String, String)> {
        l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    };
    let (new, old, back) = ("EMPTY_STORE", "EXISTING_STORE", "SNAPSHOT");
    assert_eq!(kinds(&t, "/_recovery"), like(&[("a", new), ("b", new), ("h", new), ("shut", new)]));
    let r = get(&t, "/a/_recovery?detailed=true&human=true")["a"]["shards"][0].clone();
    assert_eq!((&r["stage"], &r["primary"], &r["source"]), (&json!("DONE"), &json!(true), &json!({})));
    assert_eq!((&r["index"]["files"]["details"], &r["index"]["size"]["total"]), (&json!([]), &json!("0b")));
    assert!(r["start_time"].as_str().unwrap().ends_with('Z'), "{r}");
    assert_eq!(get(&t, "/_recovery?active_only=true"), json!({}));

    t.ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": "r"}}));
    t.ok("PUT", "/_snapshot/r/s?wait_for_completion=true", json!({"indices": "a"}));
    t.ok("DELETE", "/a", NO);
    t.ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", NO);
    assert_eq!(kinds(&t, "/a/_recovery"), like(&[("a", back)]));
    // These only come from a log.
    t.ok("PUT", "/b/_settings", json!({"blocks.write": null}));
    (0..5).for_each(|n| drop(t.ok("PUT", &format!("/b/_doc/{n}"), json!({"n": n}))));
    // As if the machine had lost its power.
    let lost = dir();
    let done = std::process::Command::new("cp").arg("-r").arg(d.join("data")).arg(&lost).status();
    assert!(done.unwrap().success());
    let log = get(&T::with(config(&lost), lost), "/b/_recovery")["b"]["shards"][0]["translog"].clone();
    assert_eq!((&log["recovered"], &log["total"], &log["percent"]), (&json!(5), &json!(5), &json!("100.0%")));
    t.stop();
    let t = T::with(cfg, d);
    assert_eq!(kinds(&t, "/_recovery"), like(&[("a", old), ("b", old), ("h", old), ("shut", old)]));
    let r = get(&t, "/a/_recovery")["a"]["shards"][0].clone();
    assert!(r["index"]["size"]["total_in_bytes"].as_u64() > Some(0), "{r}");
    assert_eq!(r["index"]["files"]["percent"], "100.0%");

    let l = get(&t, "/_cat/recovery?format=json");
    assert_eq!(l.as_array().unwrap().len(), 4);
    assert_eq!(
        (&l[0]["index"], &l[0]["type"], &l[0]["stage"]),
        (&json!("a"), &json!("existing_store"), &json!("done"))
    );
    assert_eq!(get(&t, "/_cat/recovery/a,b?format=json&active_only=true"), json!([]));
}

#[test]
fn numbers() {
    let t = T::new();
    several(&t);
    t.ok("DELETE", "/a/_doc/0?refresh=true", NO);
    let r = get(&t, "/_cluster/stats");
    let i = &r["indices"];
    assert_eq!((&r["status"], &i["count"], &i["docs"]["count"]), (&json!("green"), &json!(4), &json!(2)));
    assert_eq!((&i["shards"]["total"], &i["shards"]["primaries"]), (&json!(4), &json!(4)));
    assert_eq!(i["shards"]["index"]["shards"], json!({"min": 1, "max": 1, "avg": 1.0}));
    let kinds = json!([
        {"name": "keyword", "count": 1, "index_count": 1, "script_count": 0},
        {"name": "long", "count": 1, "index_count": 1, "script_count": 0},
        {"name": "text", "count": 1, "index_count": 1, "script_count": 0},
    ]);
    assert_eq!((&i["mappings"]["field_types"], &i["mappings"]["total_field_count"]), (&kinds, &json!(3)));
    assert_eq!(
        i["analysis"]["built_in_filters"],
        json!([{"name": "lowercase", "count": 1, "index_count": 1}])
    );
    let n = &r["nodes"];
    assert_eq!(
        (&n["count"]["total"], &n["count"]["data"], &n["count"]["ml"]),
        (&json!(1), &json!(1), &json!(0))
    );
    assert!(n["os"]["available_processors"].as_u64() > Some(0), "{n}");
    assert!(n["jvm"]["threads"].as_u64() > Some(0) && n["fs"]["total_in_bytes"].as_u64() > Some(0), "{n}");

    // The same mapping is only kept once.
    let of = |k: &str| get(&t, "/_cluster/stats")["indices"]["mappings"][k].as_u64().unwrap();
    for i in ["e", "f"] {
        t.ok("PUT", &format!("/{i}"), json!({"mappings": {"properties": {"n": {"type": "long"}}}}));
    }
    let size = of("total_deduplicated_mapping_size_in_bytes");
    assert_eq!((of("total_field_count"), of("total_deduplicated_field_count")), (5, 4));
    t.ok("DELETE", "/f", NO);
    assert_eq!((of("total_field_count"), of("total_deduplicated_mapping_size_in_bytes")), (4, size));
    t.ok("DELETE", "/e", NO);

    for (l, there) in [
        ("_all", 1),
        ("_local", 1),
        ("_master", 1),
        ("pudu", 1),
        ("pu*,nope", 1),
        ("127.0.0.1", 1),
        ("data:true", 1),
        ("nope", 0),
        ("data:false", 0),
        ("_all,data:false", 0),
        ("data:false,_all", 1),
        ("voting_only:true", 0),
    ] {
        let r = get(&t, &format!("/_cluster/stats/nodes/{l}"));
        assert_eq!(r["_nodes"], json!({"total": there, "successful": there, "failed": 0}), "{l}");
        assert_eq!(
            (r["indices"]["docs"]["count"].as_i64(), r.get("status").is_some()),
            (Some(2 * there), there > 0)
        );
    }
    let r = get(&t, "/_cluster/stats?human=true");
    assert!(r["nodes"]["jvm"]["max_uptime"].is_string() && r["indices"]["store"]["size"].is_string(), "{r}");
    assert!(get(&t, "/_stats?human")["_all"]["total"]["store"]["size"].is_string());
    // Only what is about the server is like that, and not a document.
    t.ok("PUT", "/d/_doc/1?refresh=true", json!({"size_in_bytes": 5}));
    assert_eq!(get(&t, "/d/_doc/1?human")["_source"], json!({"size_in_bytes": 5}));
}

/// Nobody hears of indices that they may not use, nor of fields that are hidden from them.
#[test]
fn for_those_who_may() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for i in ["mine", "theirs", "half"] {
        root.ok(
            "PUT",
            &format!("/{i}/_doc/1?refresh=true"),
            if i == "mine" { json!({"n": 1}) } else { json!({"n": 1, "secret": 2}) },
        );
        root.ok("PUT", &format!("/{i}/_alias/al-{i}"), NO);
        root.ok("PUT", &format!("/{i}/_block/write"), NO);
    }
    root.ok("PUT", "/_index_template/it", json!({"index_patterns": ["s-*"], "data_stream": {}}));
    root.ok("PUT", "/_data_stream/s-1", NO);
    root.ok("PUT", "/_ingest/pipeline/pi", json!({"processors": []}));
    let few = json!({"cluster": ["monitor"], "indices": [
        {"names": ["mine", "al-mine"], "privileges": ["monitor", "view_index_metadata"]},
        {"names": ["half"], "privileges": ["all"], "field_security": {"grant": ["n"]}},
        // These are only about numbers.
        {"names": ["half", "few"], "privileges": ["monitor"]},
    ]});
    root.ok("PUT", "/few", json!({"mappings": {"properties": {"secret": {"type": "long"}}}}));
    add(&t, "ann", few);
    add(&t, "bob", can(&["mine"], &["monitor"]));
    add(&t, "eve", can(&["mine"], &["read"]));
    let (ann, bob, eve) = (of(&t, "ann"), of(&t, "bob"), of(&t, "eve"));

    for p in
        ["", "/metadata", "/_all/theirs", "/routing_table,routing_nodes/*", "/metadata,blocks/theirs,mine"]
    {
        let (_, text) = ann.raw("GET", &format!("/_cluster/state{p}"), NO);
        assert!(!text.contains("theirs") && !text.contains("secret") && !text.contains("s-1"), "{p}: {text}");
    }
    let r = ann.ok("GET", "/_cluster/state", NO);
    let m = &r["metadata"];
    assert_eq!(keys(&m["indices"]), ["few", "half", "mine"]);
    assert_eq!(keys(&r["blocks"]["indices"]), ["half", "mine"]);
    let fields = |i: &str| m["indices"][i]["mappings"].clone();
    assert_eq!((fields("few"), keys(&fields("half")["_doc"]["properties"])), (json!({}), vec!["n"]));
    assert_eq!(
        (&m["indices"]["mine"]["aliases"], &m["indices"]["half"]["aliases"]),
        (&json!(["al-mine"]), &json!([]))
    );
    // Each of these needs another privilege.
    let more = ["index_lifecycle", "ingest", "enrich", "repositories"];
    for k in more {
        assert!(m.get(k).is_none(), "{k}: {m}");
    }
    assert!(m["index_template"]["index_template"]["it"].is_object());
    let all = root.ok("GET", "/_cluster/state", NO);
    assert_eq!(keys(&all["metadata"]["indices"]).len(), 5);
    assert!(more.iter().all(|k| all["metadata"][k].is_object()), "{all}");
    add(&t, "pat", json!({"cluster": ["monitor", "read_ilm"]}));
    let m = of(&t, "pat").ok("GET", "/_cluster/state", NO)["metadata"].clone();
    assert!(m["index_lifecycle"]["policies"].is_object() && m.get("ingest").is_none(), "{m}");
    let text = all.to_string();
    assert!(!text.contains("argon") && !text.contains("$") && !text.contains("\"ann\""), "{text}");
    ann.ok("GET", "/_cluster/stats", NO);
    for p in
        ["/_cluster/state", "/_cluster/state/metadata/mine", "/_cluster/stats", "/_cluster/stats/nodes/_all"]
    {
        bob.no("GET", p, NO);
    }

    for api in ["_segments", "_recovery"] {
        let names = |v: Value| -> Vec<String> {
            let v = if api == "_segments" { v["indices"].clone() } else { v };
            keys(&v).into_iter().map(str::to_string).collect()
        };
        assert_eq!(names(bob.ok("GET", &format!("/{api}"), NO)), ["mine"]);
        assert_eq!(names(bob.ok("GET", &format!("/*/{api}"), NO)), ["mine"]);
        bob.no("GET", &format!("/theirs/{api}"), NO);
        eve.no("GET", &format!("/mine/{api}"), NO);
        // Only nodes ask each other like this.
        bob.no("GET", "/_pudu/node/begun/mine", NO);
    }
}

#[test]
fn on_several_nodes() {
    let mut l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    l[0].ok("PUT", "/a", json!({"settings": {"number_of_shards": 3}}));
    l[1].ok("PUT", "/b", json!({"settings": {"number_of_shards": 1}, "aliases": {"x": {}}}));
    let docs: Vec<Value> = (0..40).map(|n| json!({"n": n})).collect();
    l[1].bulk("a", &docs);
    l[1].ok("POST", "/_refresh", NO);
    l.whole();
    let name = |i: usize| ["a", "b", "c"][i];
    let copies = |v: &Value| -> Vec<Value> {
        let l = v["shards"].as_object().unwrap().values();
        l.flat_map(|c| c.as_array().unwrap().clone()).collect()
    };
    wait("all nodes to know the same", || {
        let all: BTreeSet<String> = l
            .up()
            .map(|t| {
                let mut v = get(t, "/_cluster/state/version,metadata,routing_table,blocks");
                v["metadata"]["cluster_coordination"]["term"] = NO;
                v.to_string()
            })
            .collect();
        all.len() == 1
    });
    for t in l.up() {
        let r = get(t, "/_cluster/state");
        assert_eq!(keys(&r["nodes"]), ["a", "b", "c"]);
        let c = copies(&r["routing_table"]["indices"]["a"]);
        assert_eq!((c.len(), c.iter().filter(|c| c["primary"] == true).count()), (6, 3), "{c:?}");
        let on =
            r["routing_nodes"]["nodes"].as_object().unwrap().values().map(|l| l.as_array().unwrap().len());
        assert_eq!((on.sum::<usize>(), &r["routing_nodes"]["unassigned"]), (8, &json!([])));
        assert_eq!(r["metadata"]["indices"]["a"]["settings"]["index"]["number_of_shards"], "3");

        let r = get(t, "/a/_segments");
        assert_eq!(r["_shards"], json!({"total": 6, "successful": 6, "failed": 0}));
        let docs = |first: bool| -> u64 {
            let c = copies(&r["indices"]["a"]).into_iter().filter(|c| c["routing"]["primary"] == first);
            let of = |c: Value| -> u64 {
                c["segments"].as_object().unwrap().values().map(|s| s["num_docs"].as_u64().unwrap()).sum()
            };
            c.map(of).sum()
        };
        wait("the copies to show all documents", || (docs(true), docs(false)) == (40, 40));

        let r = get(t, "/_recovery")["a"]["shards"].as_array().unwrap().clone();
        assert_eq!(r.len(), 6);
        for c in &r {
            let from = r.iter().find(|o| o["primary"] == true && o["id"] == c["id"]).unwrap();
            let (kind, first) = (c["type"].as_str().unwrap(), c["primary"] == true);
            assert_eq!(kind, if first { "EMPTY_STORE" } else { "PEER" }, "{c}");
            assert!(
                first || c["source"]["name"] == from["target"]["name"] && c["source"] != c["target"],
                "{c}"
            );
        }
        let r = get(t, "/_cluster/stats");
        let i = &r["indices"];
        assert_eq!(r["_nodes"], json!({"total": 3, "successful": 3, "failed": 0}));
        assert_eq!((&i["docs"]["count"], &i["shards"]["total"]), (&json!(40), &json!(8)), "{i}");
        assert_eq!((&i["shards"]["primaries"], &i["shards"]["replication"]), (&json!(4), &json!(1.0)));
        assert_eq!(r["nodes"]["count"]["total"], 3);
        let sum: u64 = (0..3)
            .map(|i| {
                let r = get(t, &format!("/_cluster/stats/nodes/{}", name(i)));
                assert_eq!((&r["_nodes"]["total"], &r["nodes"]["count"]["total"]), (&json!(1), &json!(1)));
                r["indices"]["shards"]["total"].as_u64().unwrap()
            })
            .sum();
        assert_eq!(sum, 8);
        let count = |l: &str| get(t, &format!("/_cluster/stats/nodes/{l}"))["_nodes"]["total"].clone();
        assert_eq!(
            (count("_master"), count("_local"), count("_all,data:false,b,c")),
            (json!(1), json!(1), json!(2))
        );
    }

    // What was done on one node is in the state of each other one that was asked to wait for it.
    for n in 0..9 {
        l[n % 3].ok("PUT", &format!("/w{n}"), json!({"settings": {"number_of_shards": 1}}));
        let v = version(&l[n % 3]);
        let p = format!("/_cluster/state/metadata/w{n}?wait_for_metadata_version={v}");
        assert!(get(&l[(n + 1) % 3], &p)["metadata"]["indices"][format!("w{n}")].is_object());
    }

    let gone = (l.leader() + 1) % 3;
    l.stop(gone);
    let t = l.up().next().unwrap();
    wait("the others to notice", || {
        let r = get(t, "/_cluster/state/routing_nodes,nodes/a");
        let none = r["routing_nodes"]["unassigned"].as_array().unwrap().len();
        keys(&r["nodes"]).len() == 2 && none > 0
    });
    let r = get(t, "/_cluster/stats");
    assert_eq!(r["_nodes"], json!({"total": 3, "successful": 2, "failed": 1}));
    l.start(gone);
    l.whole();
    wait("its copies", || get(&l[gone], "/a/_segments")["_shards"]["successful"] == 6);
    let back = get(&l[gone], "/a/_recovery")["a"]["shards"].as_array().unwrap().clone();
    assert_eq!(back.len(), 6);
}

/// Every node has all of it.
#[test]
fn on_nodes_with_everything() {
    let l = Nodes::new(3);
    l[0].bulk("a", &[json!({"n": 1}), json!({"n": 2})]);
    l[0].ok("POST", "/_refresh", NO);
    l.whole();
    for t in l.up() {
        wait("all nodes", || get(t, "/_cluster/state/nodes")["nodes"].as_object().unwrap().len() == 3);
        let r = get(t, "/_cluster/state");
        let c = &r["routing_table"]["indices"]["a"]["shards"]["0"];
        assert_eq!(c.as_array().unwrap().len(), 3, "{c}");
        let first = c.as_array().unwrap().iter().find(|c| c["primary"] == true).unwrap();
        assert_eq!(first["node"], r["master_node"]);
        wait("all copies", || {
            let r = get(t, "/_recovery")["a"]["shards"].as_array().unwrap().clone();
            r.iter().filter(|c| c["type"] == "PEER").count() == 2 && r.len() == 3
        });
        let r = get(t, "/_cluster/stats");
        assert_eq!(
            (&r["indices"]["docs"]["count"], &r["indices"]["shards"]["total"]),
            (&json!(2), &json!(3))
        );
    }
}

/// In a list of names, something can only be left out of what a pattern stands for. Otherwise there is an error, and
/// not fewer indices than somebody wanted.
#[test]
fn lists_of_names() {
    let check = |t: &T| {
        for i in ["a", "b"] {
            t.ok("PUT", &format!("/{i}/_doc/1?refresh=true"), json!({"n": 1}));
            t.ok("PUT", &format!("/{i}/_alias/al-{i}"), NO);
        }
        let hint = "if you intended to exclude this index";
        for p in
            ["/a,-b/_search", "/-a,*/_count", "/a,-b/_settings", "/_resolve/index/a,-b", "/_cat/indices/a,-a"]
        {
            fails(t, "GET", p, 404, hint);
        }
        let n = |p: &str| get(t, &format!("/{p}/_count?ignore_unavailable=true"))["count"].as_i64().unwrap();
        for (p, count) in
            [("*,-a", 1), ("a,-a", 1), ("-a,*", 2), ("*,-a,a", 2), ("a,-x*", 1), ("a,*,-al-a", 2)]
        {
            assert_eq!(n(p), count, "{p}");
        }
        for p in
            ["/_x/_search", "/a,_x/_search?ignore_unavailable=true", "/_x/_mapping", "/_resolve/index/_x"]
        {
            fails(t, "GET", p, 400, "must not start with '_'");
        }
        fails(t, "GET", "/_resolve/index/a,nope", 404, "no such index [nope]");
        let r = get(t, "/_resolve/index/a,nope?ignore_unavailable=true");
        assert_eq!(r["indices"].as_array().unwrap().len(), 1);
        assert_eq!(get(t, "/a/_alias/al*,-al-a"), json!({}));
        fails(t, "GET", "/a/_alias/-al-a", 404, "alias [-al-a] missing");

        // All of them go, or none.
        for (p, status, why) in [
            ("/a,nope", 404, "no such index [nope]"),
            ("/a,al-b", 400, "matches an alias"),
            ("/a,-b", 404, hint),
            ("/a,_x", 400, "must not start with '_'"),
            ("/a,b*", 400, "Wildcard expressions"),
            ("/_all", 400, "Wildcard expressions"),
        ] {
            fails(t, "DELETE", p, status, why);
            assert_eq!(n("a"), 1, "{p}");
        }
        t.ok("PUT", "/b/_block/read_only", NO);
        fails(t, "DELETE", "/a,b", 403, "index read-only (api)");
        assert_eq!(n("a"), 1);
        t.ok("PUT", "/b/_settings", json!({"blocks.read_only": null}));
        for p in ["/a,-b/_settings", "/a,_x/_settings"] {
            let (st, r) = t.req("PUT", p, json!({"refresh_interval": "9s"}));
            assert!(st >= 400, "{p} {r}");
        }
        for (m, api, b) in [
            ("PUT", "_mapping", json!({"properties": {"new": {"type": "long"}}})),
            ("PUT", "_alias/new", NO),
            ("DELETE", "_alias/al-a", NO),
            ("POST", "_delete_by_query?refresh=true", json!({"query": {"match_all": {}}})),
        ] {
            for (l, why) in [("a,-b", hint), ("a,_x", "must not start with '_'")] {
                let (st, r) = t.req(m, &format!("/{l}/{api}"), b.clone());
                assert!(st >= 400 && r["error"].to_string().contains(why), "{m} {l} {api}: {st} {r}");
            }
        }
        let now = get(t, "/a");
        assert!(now["a"]["mappings"]["properties"].get("new").is_none(), "{now}");
        assert_eq!(now["a"]["aliases"], json!({"al-a": {}}));
        fails(t, "POST", "/a,-b/_close", 404, hint);
        assert_eq!(n("a"), 1);
        assert!(get(t, "/a/_settings")["a"]["settings"]["index"].get("refresh_interval").is_none());
        // Whoever does not mind what is missing does not mind this either.
        t.ok("PUT", "/a,-b/_settings?ignore_unavailable=true", json!({"refresh_interval": "9s"}));
        assert_eq!(get(t, "/a/_settings")["a"]["settings"]["index"]["refresh_interval"], "9s");
        assert!(get(t, "/b/_settings")["b"]["settings"]["index"].get("refresh_interval").is_none());
        t.ok("DELETE", "/a,nope?ignore_unavailable=true", NO);
        t.ok("DELETE", "/b", NO);

        // Names with dates are made and deleted like others, and templates are for the names of today.
        let like = json!({"index_patterns": ["d-2*"], "template": {"settings": {"refresh_interval": "8s"}}});
        t.ok("PUT", "/_index_template/d", like);
        t.ok("PUT", "/a", NO);
        let name = |from: &str| format!("%3C{from}-%7B2020-02-03%7C%7C%2FM%7Byyyy.MM%7D%7D%3E");
        for d in [name("d"), format!("a,{}", name("d"))] {
            let r = t.ok("PUT", &format!("/{}", name("d")), NO);
            assert_eq!((&r["index"], n("d-2020.02")), (&json!("d-2020.02"), 0));
            let s = get(t, "/d-2020.02/_settings")["d-2020.02"]["settings"]["index"].clone();
            assert_eq!(s["refresh_interval"], "8s");
            fails(t, "PUT", &format!("/{}", name("d")), 400, "[d-2020.02/");
            fails(t, "DELETE", &format!("/{},nope", name("d")), 404, "no such index [nope]");
            t.ok("DELETE", &format!("/{d}"), NO);
            fails(t, "DELETE", &format!("/{}", name("d")), 404, "no such index [d-2020.02]");
        }
        fails(t, "GET", "/a/_count", 404, "no such index [a]");
        t.ok("DELETE", "/_index_template/d", NO);
        for (m, why) in [("PUT", "'_', '-', or '+'"), ("DELETE", "'_'.")] {
            let why = format!("Invalid index name [_alias-2020.02], must not start with {why}");
            fails(t, m, &format!("/{}", name("_alias")), 400, &why);
        }
        fails(t, "DELETE", &format!("/{}", name("*")), 400, "Wildcard expressions");

        t.ok("PUT", "/_index_template/s", json!({"index_patterns": ["s-*"], "data_stream": {}}));
        (1..4).for_each(|n| drop(t.ok("PUT", &format!("/_data_stream/s-{n}"), NO)));
        let streams = |p: &str| -> Vec<String> {
            let r = get(t, &format!("/_data_stream/{p}"));
            r["data_streams"].as_array().unwrap().iter().map(|d| d["name"].as_str().unwrap().into()).collect()
        };
        assert_eq!(
            (streams("s-*,-s-2"), streams("s-1,s-*")),
            (vec!["s-1".into(), "s-3".into()], streams("*"))
        );
        fails(t, "DELETE", "/_data_stream/s-1,nope", 404, "no such index [nope]");
        fails(t, "DELETE", "/s-1", 400, "The provided expression [s-1] matches a data stream");
        assert_eq!(streams("*").len(), 3);
        t.ok("DELETE", "/_data_stream/*", NO);
        t.ok("DELETE", "/_index_template/s", NO);
    };
    check(&T::new());
    let l = Nodes::new(3);
    l.up().for_each(check);
}
