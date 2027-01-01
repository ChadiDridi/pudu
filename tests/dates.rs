//! Dates: names of indices and aliases with dates in them, and what becomes of them in a rollover.

mod common;

use common::nodes::Nodes;
use common::who::{add, of, server};
use common::{config, dir, wait, T};
use serde_json::{json, Value};

const NO: Value = Value::Null;

fn get(t: &T, p: &str) -> Value {
    t.ok("GET", p, NO)
}

/// Asks for something that does not work, for which reason.
#[track_caller]
fn fails(t: &T, m: &str, p: &str, b: Value, status: u16, why: &str) {
    let (st, r) = t.req(m, p, b);
    assert!(st == status && r["error"].to_string().contains(why), "{m} {p}: {st} {r}");
}

/// A name as a part of a path.
fn esc(name: &str) -> String {
    name.bytes()
        .map(|b| match b {
            b if b.is_ascii_alphanumeric() || b"-_.,*".contains(&b) => char::from(b).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

fn is_there(t: &T, i: &str) -> bool {
    t.req("GET", &format!("/{i}"), NO).0 == 200
}

/// The name that an index was made with.
fn provided(t: &T, i: &str) -> String {
    let s = get(t, &format!("/{i}/_settings"));
    s[i]["settings"]["index"]["provided_name"].as_str().unwrap_or_else(|| panic!("{s}")).to_string()
}

fn aliases(t: &T, i: &str) -> Value {
    get(t, &format!("/{i}/_alias"))[i]["aliases"].clone()
}

/// The date of today in the format `yyyy.MM.dd`, as the server sees it.
fn today(t: &T) -> String {
    let r = t.ok("PUT", &format!("/{}", esc("<today-{now/d}>")), NO);
    let n = r["index"].as_str().unwrap().to_string();
    t.ok("DELETE", &format!("/{n}"), NO);
    n.trim_start_matches("today-").to_string()
}

#[test]
fn rolled_over() {
    let check = |t: &T, others: &[&T]| {
        let day = today(t);
        t.ok(
            "PUT",
            "/_index_template/l",
            json!({"index_patterns": ["l-20*"], "template": {"settings": {"refresh_interval": "9s"}}}),
        );
        let first = format!("l-{day}-000001");
        let b = json!({"aliases": {"w": {"is_write_index": true}}, "settings": {"provided_name": "other-1"}});
        let r = t.ok("PUT", &format!("/{}", esc("<l-{now/d}-000001>")), b);
        assert_eq!((&r["index"], provided(t, &first)), (&json!(first), "<l-{now/d}-000001>".into()));
        let s = get(t, &format!("/{first}/_settings"))[&first]["settings"]["index"].clone();
        assert_eq!(s["refresh_interval"], "9s");

        // What it was made with stays, whatever somebody sends.
        t.ok(
            "PUT",
            &format!("/{first}/_settings"),
            json!({"index.provided_name": "x-1", "refresh_interval": "8s"}),
        );
        t.ok("PUT", &format!("/{first}/_settings"), json!({"index.*": null}));
        assert_eq!(provided(t, &first), "<l-{now/d}-000001>");

        let second = format!("l-{day}-000002");
        let r = t.ok("POST", "/w/_rollover?dry_run=true", NO);
        assert_eq!((&r["new_index"], is_there(t, &second)), (&json!(second), false));
        let r = t.ok("POST", "/w/_rollover", NO);
        assert_eq!((&r["old_index"], &r["new_index"]), (&json!(first), &json!(second)));
        assert_eq!(provided(t, &second), "<l-{now/d}-000002>");
        assert_eq!(aliases(t, &second), json!({"w": {"is_write_index": true}}));
        assert_eq!(aliases(t, &first), json!({"w": {"is_write_index": false}}));
        // Somebody can choose another name.
        let r = t.ok("POST", &format!("/w/_rollover/{}", esc("<m-{now/d}-{now/y{yyyy|+14:00}}-7>")), NO);
        let third = r["new_index"].as_str().unwrap().to_string();
        assert!(third.starts_with(&format!("m-{day}-20")) && third.ends_with("-7"), "{third}");
        for t in others.iter().copied().chain([t]) {
            wait("the alias", || aliases(t, &third) == json!({"w": {"is_write_index": true}}));
            let r = t.ok("PUT", "/w/_doc/1", json!({"n": 1}));
            assert_eq!(r["_index"], json!(third));
        }
        assert_eq!(t.ok("POST", "/w/_rollover", NO)["new_index"], json!(third.replace("-7", "-000008")));
        t.ok("POST", &format!("/w/_rollover/{}", esc("<n-{now/d}>")), NO);
        fails(t, "POST", "/w/_rollover", NO, 400, "index name [<n-{now/d}>] does not match pattern");
        t.ok("POST", "/w/_rollover/n-01", NO);
        assert_eq!(provided(t, "n-01"), "n-01");
        assert_eq!(t.ok("POST", "/w/_rollover", NO)["new_index"], "n-000002");

        t.ok("PUT", "/plain", json!({"settings": {"index.provided_name": "<other-{now/d}-1>"}}));
        assert_eq!(provided(t, "plain"), "plain");
        // An index that is made for a document remembers it too.
        t.ok("PUT", &format!("/{}/_doc/1", esc("<o-{now/d}-1>")), json!({"n": 1}));
        assert_eq!(provided(t, &format!("o-{day}-1")), "<o-{now/d}-1>");
        let r = t.ok("DELETE", &format!("/{},n-01", esc("<o-{now/d}-1>")), NO);
        assert_eq!((r["acknowledged"].clone(), is_there(t, &format!("o-{day}-1"))), (json!(true), false));
    };
    check(&T::new(), &[]);
    let l = Nodes::new(3);
    check(&l[1], &[&l[0], &l[2]]);
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    check(&l[2], &[&l[0], &l[1]]);
}

#[test]
fn aliases_with_dates() {
    let t = T::new();
    let (day, year) = (today(&t), &today(&t)[..4]);
    t.ok("PUT", "/a", json!({"aliases": {"<x-{now/d}>": {}, "Upper": {"routing": "1"}}}));
    assert_eq!(
        aliases(&t, "a"),
        json!({format!("x-{day}"): {}, "Upper": {"index_routing": "1", "search_routing": "1"}})
    );
    t.ok("PUT", "/b", NO);
    t.ok("PUT", &format!("/b/_alias/{}", esc("<y-{now/y{yyyy}}>")), NO);
    t.ok("POST", "/_aliases", json!({"actions": [{"add": {"index": "<b>", "alias": "<z-{now/y{yyyy}}>"}}]}));
    let all = json!({format!("y-{year}"): {}, format!("z-{year}"): {}});
    assert_eq!(aliases(&t, "b"), all);
    for n in ["a", "b"] {
        t.ok("PUT", &format!("/{n}/_doc/1?refresh=true"), json!({"n": 1}));
    }
    let count = |p: &str| get(&t, &format!("/{}/_count", esc(p)))["count"].as_i64().unwrap();
    assert_eq!((count("<y-{now/y{yyyy}}>"), count("*,-<b>"), count("Upper")), (1, 1, 1));
    // As in Elasticsearch, aliases that are to go are called what they are.
    let b = json!({"actions": [{"remove": {"index": "b", "alias": "<y-{now/y{yyyy}}>"}}]});
    fails(&t, "POST", "/_aliases", b, 404, "aliases [<y-{now/y{yyyy}}>] missing");
    for (name, why) in [
        ("<-x>", "Invalid alias name [-x]: must not start with '_', '-', or '+'"),
        ("<y-{now/x}>", "unit [x] not supported for date math [/x]"),
        ("a", "Invalid alias name [a]: an index or data stream exists with the same name as the alias"),
        ("b", "alias name [b] self-conflicts with index name"),
    ] {
        fails(&t, "PUT", &format!("/b/_alias/{}", esc(name)), NO, 400, why);
    }
    assert_eq!(aliases(&t, "b"), all);
}

/// What could not be made is not in the way of the next try.
#[test]
fn nothing_is_left_behind() {
    let check = |t: &T| {
        t.ok("PUT", "/old", json!({"aliases": {"busy": {"is_write_index": true}}}));
        for (aliases, why) in [
            (json!({"fine": {}, "old": {}}), "Invalid alias name [old]: an index or data stream exists"),
            (json!({"fine": {}, "_x": {}}), "Invalid alias name [_x]: must not start with"),
            (json!({"fine": {}, "new": {}}), "self-conflicts"),
            (json!({"fine": {}, "x": {"filter": {"nope": {}}}}), "unknown query [nope]"),
            (json!({"fine": {}, "x": {"index_routing": "1,2"}}), "several index routing values"),
            (json!({"fine": {}, "busy": {"is_write_index": true}}), "more than one write index"),
        ] {
            fails(t, "PUT", "/new", json!({"aliases": aliases}), 400, why);
            assert!(!is_there(t, "new") && !is_there(t, "fine"), "{why}");
        }
        t.ok("PUT", "/new", json!({"aliases": {"fine": {}}}));

        t.ok("PUT", "/r-1", json!({"aliases": {"r": {"is_write_index": true}}}));
        for p in ["/r/_rollover", "/r/_rollover/r-000002"] {
            fails(t, "POST", p, json!({"aliases": {"old": {}}}), 400, "Invalid alias name [old]");
            assert!(!is_there(t, "r-000002"));
        }
        t.ok("PUT", "/r/_doc/1", json!({"n": 1}));
        assert_eq!(t.ok("POST", "/r/_rollover", NO)["new_index"], "r-000002");

        // Documents make no index that lacks what its template says, and none that only looks like it.
        let like = |a: &str| json!({"index_patterns": ["t-*"], "template": {"aliases": {a: {}}}});
        t.ok("PUT", "/_index_template/t", like("old"));
        for _ in 0..2 {
            fails(t, "PUT", "/t-1/_doc/1", json!({"n": 1}), 400, "Invalid alias name [old]");
            assert!(!is_there(t, "t-1"));
        }
        t.ok("PUT", "/_index_template/t", like("good"));
        t.ok("PUT", "/t-1/_doc/1", json!({"n": 1}));
        assert_eq!(aliases(t, "t-1"), json!({"good": {}}));
        let mut b = like("old");
        b["index_patterns"] = json!(["s-*"]);
        b["data_stream"] = json!({});
        t.ok("PUT", "/_index_template/s", b);
        fails(t, "PUT", "/_data_stream/s-1", NO, 400, "Invalid alias name [old]");
        assert!(!is_there(t, "s-1"));
        assert!(!get(t, "/_cat/indices?expand_wildcards=all&h=index").to_string().contains("s-1"));
    };
    check(&T::new());
    let l = Nodes::new(3);
    check(&l[1]);
    // All nodes have the same, and keep it.
    let names = |t: &T| {
        let l = get(t, "/_cat/indices?format=json&h=index&s=index&expand_wildcards=all");
        l.as_array().unwrap().iter().map(|i| i["index"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    for t in l.up() {
        wait("the same", || names(t) == names(&l[1]));
    }
    assert_eq!(names(&l[1]), ["new", "old", "r-000002", "r-1", "t-1"]);
}

/// Who may use some names only may not use others because there is a date in them.
#[test]
fn for_those_who_may() {
    let t = server(|_| {});
    let day = {
        let r = of(&t, "root").ok("PUT", &format!("/{}", esc("<today-{now/d}>")), NO);
        r["index"].as_str().unwrap().trim_start_matches("today-").to_string()
    };
    let root = of(&t, "root");
    root.ok("PUT", "/mine-1/_doc/1?refresh=true", json!({"n": 1, "who": "ann"}));
    root.ok("PUT", "/mine-1/_doc/2?refresh=true", json!({"n": 2, "who": "bob"}));
    let some = json!({"cluster": [], "indices": [
        {"names": ["mine-*"], "privileges": ["manage", "read", "write"], "query": {"term": {"who": "ann"}}},
        // All of it can be seen in these.
        {"names": ["all-*"], "privileges": ["manage", "read", "write"]},
    ]});
    add(&t, "ann", some);
    let ann = of(&t, "ann");
    let p = |n: &str| esc(&format!("<{n}-{{now/d}}>"));
    ann.ok("PUT", &format!("/{}", p("mine")), NO);
    for (m, path, b) in [
        ("PUT", format!("/{}", p("theirs")), NO),
        ("PUT", format!("/{}", p("mine-x")), json!({"aliases": {"<theirs-{now/d}>": {}}})),
        ("PUT", format!("/{}", p("mine-x")), json!({"aliases": {"<all-{now/d}>": {}}})),
        ("PUT", format!("/mine-1/_alias/{}", p("theirs")), NO),
        // This would show what the index itself does not.
        ("PUT", format!("/mine-1/_alias/{}", p("all")), NO),
        (
            "POST",
            "/_aliases".into(),
            json!({"actions": [{"add": {"index": "mine-1", "alias": "<all-{now/d}>"}}]}),
        ),
        ("DELETE", format!("/{}", p("today")), NO),
        ("DELETE", format!("/mine-1,{}", p("today")), NO),
    ] {
        ann.no(m, &path, b);
    }
    ann.ok("PUT", &format!("/mine-1/_alias/{}", p("mine-al")), json!({"is_write_index": true}));
    ann.no("POST", &format!("/mine-al-{day}/_rollover/{}", p("theirs")), NO);
    ann.ok("POST", &format!("/mine-al-{day}/_rollover/{}", p("mine-new")), NO);
    assert_eq!(ann.find(&p("mine-al"), json!({})), [1]);
    assert_eq!(root.find("mine-1", json!({})), [1, 2]);
    ann.ok("DELETE", &format!("/{}", p("mine-new")), NO);
}

/// A copy with another name does not go on with the names of the first one.
#[test]
fn restored() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.snapshots.paths = vec![d.join("backup")];
    let mut t = T::with(cfg.clone(), d.clone());
    let day = today(&t);
    let first = format!("l-{day}-000001");
    t.ok("PUT", &format!("/{}", esc("<l-{now/d}-000001>")), json!({"aliases": {"w": {}}}));
    t.ok("PUT", "/w/_doc/1", json!({"n": 1}));
    t.ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": "r"}}));
    t.ok("PUT", "/_snapshot/r/s?wait_for_completion=true", NO);
    let b = json!({"rename_pattern": "^l-", "rename_replacement": "c-", "include_aliases": false,
                   "index_settings": {"index.provided_name": "<q-{now/d}-1>"}});
    t.ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", b);
    assert_eq!(provided(&t, &format!("c-{day}-000001")), format!("c-{day}-000001"));
    t.ok("DELETE", &format!("/{first}"), NO);
    let b = json!({"indices": "l-*", "index_settings": {"index.provided_name": "q"}});
    t.ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", b);
    assert_eq!(provided(&t, &first), "<l-{now/d}-000001>");
    t.stop();
    let t = T::with(cfg, d);
    assert_eq!(provided(&t, &first), "<l-{now/d}-000001>");
    assert_eq!(t.ok("POST", "/w/_rollover", NO)["new_index"], json!(format!("l-{day}-000002")));
}
