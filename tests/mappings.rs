//! What a mapping says about fields, and what becomes of it.

mod common;

use common::nodes::*;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

const STRICT: &str = "index.mapping.ignore_malformed";

/// An index with these fields, and `n` for the number of a document.
fn make(t: &T, name: &str, strict: bool, fields: Value) {
    let mut p = fields;
    p["n"] = json!({"type": "long"});
    let mut b = json!({"mappings": {"properties": p}});
    if strict {
        b["settings"] = json!({STRICT: false});
    }
    t.ok("PUT", &format!("/{name}"), b);
}

fn put(t: &T, index: &str, n: i64, mut doc: Value) -> (u16, Value) {
    doc["n"] = json!(n);
    t.req("PUT", &format!("/{index}/_doc/{n}?refresh=true"), doc)
}

fn search(t: &T, index: &str, b: Value) -> Value {
    t.ok("POST", &format!("/{index}/_search"), b)
}

fn why(r: &(u16, Value)) -> String {
    r.1["error"]["root_cause"][0]["reason"].as_str().unwrap_or_default().to_string()
}

/// One thing of every hit, in the order of `n`.
fn each(t: &T, index: &str, mut b: Value, of: &str) -> Vec<Value> {
    b["sort"] = json!(["n"]);
    let r = search(t, index, b);
    r["hits"]["hits"].as_array().unwrap().iter().map(|h| h.pointer(of).cloned().unwrap_or_default()).collect()
}

fn restart(mut t: T, change: impl Fn(&std::path::Path)) -> T {
    let d = t.dir.clone();
    t.stop();
    // Dropping it would remove the data.
    std::mem::forget(t);
    change(&d);
    T::with(config(&d), d)
}

fn sql(t: &T, q: &str) -> Value {
    t.ok("POST", "/_sql", json!({ "query": q }))["rows"].clone()
}

#[test]
fn dates_in_their_format() {
    let t = T::new();
    let day = json!({"type": "date", "format": "dd/MM/yyyy"});
    make(&t, "d", false, json!({"day": day, "at": {"type": "date", "format": "epoch_second"}}));
    for (n, d) in [
        json!({"day": "05/03/2024", "at": 1_700_000_000}),
        json!({"day": "03/05/2024", "at": "1700000060"}),
        json!({"day": "not a day", "at": 5}),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(put(&t, "d", n as i64, d).0, 201);
    }
    // Read by the format, not as the third of May.
    let march = json!({"range": {"day": {"gte": "01/03/2024", "lt": "01/04/2024"}}});
    assert_eq!(t.find("d", march), [0]);
    assert_eq!(t.find("d", json!({"term": {"day": "03/05/2024"}})), [1]);
    let other = json!({"range": {"day": {"gte": "2024-05-01", "format": "yyyy-MM-dd"}}});
    assert_eq!(t.find("d", other), [1]);
    assert_eq!(t.find("d", json!({"range": {"at": {"gte": "1700000000", "lt": "1700000060"}}})), [0]);
    // In a query a number is milliseconds, whatever the format, as in Elasticsearch.
    assert_eq!(t.find("d", json!({"range": {"at": {"gte": 1_700_000_060_000i64}}})), [1]);
    // Written by it as well.
    let b = json!({"fields": ["day", "at"], "docvalue_fields": [{"field": "at", "format": "yyyy"}]});
    let l = each(&t, "d", b, "/fields");
    assert_eq!(l[0], json!({"day": ["05/03/2024"], "at": ["1700000000"]}));
    let b = json!({"size": 0, "aggs": {"m": {"date_histogram": {"field": "day", "calendar_interval": "month", "min_doc_count": 1}}, "x": {"max": {"field": "day"}}}});
    let a = search(&t, "d", b)["aggregations"].clone();
    assert_eq!(a["m"]["buckets"][0]["key_as_string"], "01/03/2024");
    assert_eq!(a["x"]["value_as_string"], "03/05/2024");
    // SQL has its own way to write them.
    assert_eq!(sql(&t, "SELECT day FROM d WHERE n = 1"), json!([["2024-05-03T00:00:00.000Z"]]));
    // What is no date is kept, and can be found as that.
    assert_eq!(t.find("d", json!({"term": {"_ignored": "day"}})), [2]);
    let r = put(&t, "d", 9, json!({"day": "05/03/2024"}));
    assert_eq!(r.0, 201);
    let bad = json!({"mappings": {"properties": {"x": {"type": "date", "format": "no such"}}}});
    assert_eq!(t.req("PUT", "/bad", bad).0, 400);
}

#[test]
fn scores_by_the_distance_from_a_date() {
    let t = T::new();
    let field = |f: &str| json!({"day": {"type": "date", "format": f}});
    make(&t, "slash", false, field("yyyy/MM/dd"));
    make(&t, "seconds", false, field("epoch_second"));
    for (n, day) in [(1, "2024/05/01"), (2, "2024/05/11"), (3, "2024/06/01")] {
        assert_eq!(put(&t, "slash", n, json!({ "day": day })).0, 201);
    }
    for (n, day) in [(1, 1_714_521_600), (2, 1_715_385_600), (3, 1_717_200_000)] {
        assert_eq!(put(&t, "seconds", n, json!({ "day": day })).0, 201);
    }
    let decay = |origin: Value| {
        let f = json!({"linear": {"day": {"origin": origin, "scale": "10d"}}});
        json!({"query": {"function_score": {"boost_mode": "replace", "functions": [f]}}, "track_scores": true})
    };
    for (index, origin) in [("slash", json!("2024/05/01")), ("seconds", json!(1_714_521_600))] {
        let near = json!({"distance_feature": {"field": "day", "origin": origin, "pivot": "10d"}});
        let r = search(&t, index, json!({ "query": near }));
        assert_eq!(r["hits"]["hits"][0]["_id"], "1", "{r}");
        assert_eq!(
            each(&t, index, decay(origin), "/_score"),
            [json!(1.0), json!(0.5), json!(0.0)],
            "{index}"
        );
    }
    let r = t.req("POST", "/slash/_search", decay(json!("2024-05-01")));
    assert_eq!((r.0, why(&r).contains("with format [yyyy/MM/dd]")), (400, true), "{r:?}");

    // What is shown of a score is enough to find the next page.
    let mut b = json!({"size": 1, "sort": [{"_score": "desc"}, {"n": "asc"}],
        "query": {"distance_feature": {"field": "day", "origin": "2024/04/20", "pivot": "7d"}}});
    let mut ids = vec![];
    for _ in 0..3 {
        let hit = search(&t, "slash", b.clone())["hits"]["hits"][0].take();
        assert_eq!(hit["sort"][0], hit["_score"], "{hit}");
        ids.push(hit["_id"].clone());
        b["search_after"] = hit["sort"].clone();
    }
    assert_eq!(json!(ids), json!(["1", "2", "3"]));
}

#[test]
fn values_that_do_not_fit() {
    let t = T::new();
    let fields = json!({
        "b": {"type": "byte"}, "i": {"type": "integer", "coerce": false}, "s": {"type": "scaled_float", "scaling_factor": 10},
        "u": {"type": "unsigned_long"}, "k": {"type": "keyword", "ignore_above": 3, "null_value": "-"},
        "l": {"type": "keyword", "normalizer": "lowercase"}, "f": {"type": "ip", "ignore_malformed": true}});
    make(&t, "strict", true, fields.clone());
    make(&t, "kind", false, fields);
    for (doc, what) in [
        (json!({"b": 200}), "out of range"),
        (json!({"i": "7"}), "text"),
        (json!({"i": 7.5}), "decimal"),
        (json!({"u": -1}), "out of range"),
        (json!({"b": "many"}), "For input string"),
    ] {
        let field = doc.as_object().unwrap().keys().next().unwrap().clone();
        let r = put(&t, "strict", 1, doc.clone());
        assert_eq!(r.0, 400, "{doc}: {}", r.1);
        assert!(why(&r).contains(what), "{doc}: {}", r.1);
        let r = put(&t, "kind", 1, doc.clone());
        assert!(r.0 < 300, "{doc}: {}", r.1);
        assert_eq!(t.find("kind", json!({"term": {"_ignored": field}})), [1], "{doc}");
        if field == "i" {
            // Shown all the same, if it is a number.
            continue;
        }
        let r = search(&t, "kind", json!({"fields": [field.clone()]}));
        assert_eq!(r["hits"]["hits"][0]["ignored_field_values"][&field], json!([doc[&field]]), "{r}");
    }
    let doc = json!({"b": "12", "i": 7, "s": 1.26, "u": 18_446_744_073_709_551_615u64, "k": null, "l": "ABC", "f": "no address"});
    for i in ["strict", "kind"] {
        assert!(put(&t, i, 1, doc.clone()).0 < 300);
        let q = |f: &str, v: Value| t.find(i, json!({"term": {f: v}})).len();
        assert_eq!((q("b", json!(12)), q("i", json!(7)), q("u", doc["u"].clone())), (1, 1, 1));
        assert_eq!((q("k", json!("-")), q("l", json!("aBc")), q("s", json!(1.3))), (1, 1, 1));
        assert_eq!((q("s", json!(1.26)), q("_ignored", json!("f"))), (1, 1));
        let r = search(&t, i, json!({"fields": ["*"], "docvalue_fields": ["l"]}));
        let h = &r["hits"]["hits"][0];
        assert_eq!((&h["fields"]["s"], &h["fields"]["l"]), (&json!([1.3]), &json!(["abc"])), "{h}");
        // The document stays as it came.
        assert_eq!((&h["_source"]["s"], &h["_source"]["l"]), (&json!(1.26), &json!("ABC")));
    }
    // Too long for a keyword.
    assert!(put(&t, "strict", 2, json!({"k": "four"})).0 < 300);
    assert_eq!(t.find("strict", json!({"term": {"k": "four"}})), [0; 0]);
    assert_eq!(t.find("strict", json!({"term": {"_ignored": "k"}})), [2]);
}

#[test]
fn copies_and_sub_fields() {
    let t = T::new();
    make(
        &t,
        "c",
        true,
        json!({
            "first": {"type": "keyword", "copy_to": "all"}, "last": {"type": "keyword", "copy_to": ["all", "deep.er"]},
            "all": {"type": "text"},
            "title": {"type": "text", "fields": {"raw": {"type": "keyword"}, "size": {"type": "token_count", "analyzer": "standard"}}}
        }),
    );
    assert_eq!(
        put(&t, "c", 1, json!({"first": "Ada", "last": "Lovelace", "title": "notes on the engine"})).0,
        201
    );
    assert_eq!(t.find("c", json!({"match": {"all": {"query": "ada lovelace", "operator": "and"}}})), [1]);
    assert_eq!(t.find("c", json!({"match": {"deep.er": "lovelace"}})), [1]);
    assert_eq!(t.find("c", json!({"term": {"title.raw": "notes on the engine"}})), [1]);
    assert_eq!(t.find("c", json!({"term": {"title.size": 4}})), [1]);
    let h = search(&t, "c", json!({"fields": ["all", "title.size"]}))["hits"]["hits"][0].clone();
    assert_eq!(h["fields"], json!({"all": ["Ada", "Lovelace"], "title.size": [4]}));
    assert!(h["_source"].get("all").is_none());
    assert_eq!(put(&t, "c", 2, json!({"first": {"a": 1}})).0, 400);
}

/// What is not in an index is in the documents still.
#[test]
fn copies_are_not_copied_on() {
    let t = T::new();
    let to = |f: &str| json!({"type": "keyword", "copy_to": f});
    make(
        &t,
        "c",
        true,
        json!({"a": to("b"), "b": to("a"), "own": to("own"), "x": to("y"), "y": to("z"), "z": {"type": "keyword"},
            "in": to("t"), "t": {"type": "text", "copy_to": "z", "fields": {"raw": {"type": "keyword"}}}}),
    );
    // A circle that ended the whole server once.
    let r = put(&t, "c", 1, json!({"a": "one", "own": "me", "x": "far", "in": "through"}));
    assert_eq!(r.0, 201, "{r:?}");
    let has =
        |f: &str, v: &str| search(&t, "c", json!({"query": {"term": {f: v}}}))["hits"]["total"]["value"] == 1;
    assert!(has("a", "one") && has("b", "one") && has("own", "me"));
    assert!(has("y", "far") && !has("z", "far"), "a copy was copied on");
    assert!(has("t", "through") && has("t.raw", "through") && !has("z", "through"));

    // Everything into everything, which would be more copies than can be made.
    let names: Vec<String> = (0..100).map(|i| format!("f{i}")).collect();
    let all: serde_json::Map<String, Value> =
        names.iter().map(|n| (n.clone(), json!({"type": "keyword", "copy_to": names}))).collect();
    make(&t, "all", true, Value::Object(all));
    let doc = names.iter().map(|n| (n.clone(), json!("v"))).collect();
    assert_eq!(put(&t, "all", 1, Value::Object(doc)).0, 201);
}

#[test]
fn too_many_fields() {
    let t = T::new();
    let many = |n: usize| {
        let p: serde_json::Map<String, Value> =
            (0..n).map(|i| (format!("f{i}"), json!({"type": "long"}))).collect();
        json!({ "properties": p })
    };
    let r = t.req("PUT", "/m", json!({"mappings": many(1001)}));
    assert_eq!((r.0, why(&r).as_str()), (400, "Limit of total fields [1000] has been exceeded"));
    let more = json!({"index.mapping.total_fields.limit": 30_000});
    let start = std::time::Instant::now();
    t.ok("PUT", "/m", json!({"mappings": many(30_000), "settings": more}));
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
}

#[test]
fn fields_without_an_index() {
    let t = T::new();
    make(
        &t,
        "w",
        true,
        json!({
            "slow": {"type": "keyword", "index": false}, "no": {"type": "keyword", "index": false, "doc_values": false},
            "day": {"type": "date", "format": "dd/MM/yyyy", "index": false, "doc_values": false}, "txt": {"type": "text", "index": false},
            "plain": {"type": "long", "doc_values": false}, "place": {"type": "geo_point", "index": false, "doc_values": false}
        }),
    );
    let doc = json!({"slow": "a", "no": "b", "day": "05/03/2024", "txt": "some words", "plain": 5, "place": [2, 1]});
    assert_eq!(put(&t, "w", 1, doc).0, 201);
    assert_eq!(put(&t, "w", 2, json!({})).0, 201);
    assert_eq!(t.find("w", json!({"term": {"slow": "a"}})), [1]);
    for f in ["no", "day", "txt"] {
        let q = json!({"query": {"match": {f: "05/03/2024"}}});
        let r = t.req("POST", "/w/_search", q);
        assert_eq!(r.0, 400, "{f}: {}", r.1);
        assert!(why(&r).contains("since it is not indexed"), "{}", r.1);
    }
    for f in ["no", "txt", "plain"] {
        let r = t.req("POST", "/w/_search", json!({"aggs": {"x": {"value_count": {"field": f}}}}));
        assert_eq!(r.0, 400, "{f}: {}", r.1);
    }
    let caps = t.ok("GET", "/w/_field_caps?fields=*", Value::Null)["fields"].clone();
    let can = |f: &str| {
        let c = caps[f].as_object().unwrap().values().next().unwrap();
        (c["searchable"] == true, c["aggregatable"] == true)
    };
    assert_eq!((can("slow"), can("no"), can("txt")), ((true, true), (false, false), (false, false)));
    assert_eq!((can("plain"), can("n")), ((true, false), (true, true)));
    // SQL and ES|QL read them from there.
    assert_eq!(
        sql(&t, "SELECT no, day, txt, plain, place FROM w ORDER BY n"),
        json!([
            ["b", "2024-03-05T00:00:00.000Z", "some words", 5, "POINT (2.0 1.0)"],
            [null, null, null, null, null]
        ])
    );
    assert_eq!(sql(&t, "SELECT n FROM w WHERE no = 'b' AND txt IS NOT NULL"), json!([[1]]));
    assert_eq!(sql(&t, "SELECT COUNT(no), COUNT(txt), COUNT(*) FROM w"), json!([[1, 1, 2]]));
    let q = "FROM w | WHERE day >= \"2024-01-01\" AND no LIKE \"b*\" | KEEP n, no";
    assert_eq!(t.ok("POST", "/_query", json!({ "query": q }))["values"], json!([[1, "b"]]));
}

#[test]
fn counts_in_sql_are_about_rows() {
    let t = T::new();
    t.ok("PUT", "/m", json!({"mappings": {"properties": {"tag": {"type": "keyword"}, "f": {"type": "float"}, "l": {"type": "keyword", "normalizer": "lowercase"}}}}));
    t.bulk(
        "m",
        &[json!({"tag": ["a", "b", "c"], "f": 1.1, "l": "ABC"}), json!({"tag": "a", "l": "abd"}), json!({})],
    );
    assert_eq!(sql(&t, "SELECT COUNT(tag), COUNT(DISTINCT tag) FROM m"), json!([[2, 3]]));
    let q = json!({"query": "FROM m | STATS c = COUNT(tag)"});
    assert_eq!(t.ok("POST", "/_query", q)["values"], json!([[4]]));
    // With the digits that a `float` has.
    assert_eq!(sql(&t, "SELECT f FROM m WHERE f IS NOT NULL"), json!([[1.1]]));
    let r = t.ok("POST", "/_sql", json!({"query": "SELECT CAST(f AS DOUBLE) d, f FROM m WHERE f > 1"}));
    assert_eq!((&r["columns"][0]["type"], &r["columns"][1]["type"]), (&json!("double"), &json!("float")));
    // A constant is made lowercase like the values, whatever the comparison.
    for (cond, n) in [("== \"ABC\"", 1), ("!= \"ABC\"", 1), ("IN (\"ABC\", \"ABD\")", 2), ("LIKE \"AB*\"", 2)]
    {
        let q = json!({"query": format!("FROM m | WHERE l {cond} | STATS c = COUNT(*)")});
        assert_eq!(t.ok("POST", "/_query", q)["values"], json!([[n]]), "{cond}");
    }
}

#[test]
fn documents_that_are_not_kept() {
    let t = T::new();
    let make = |name: &str, source: Value| {
        let p = json!({"a": {"type": "keyword"}, "b": {"type": "keyword", "store": true}, "n": {"type": "long"}, "w": {"type": "text"}});
        t.ok("PUT", &format!("/{name}"), json!({"mappings": {"_source": source, "properties": p}}));
        for n in 0..2 {
            assert_eq!(put(&t, name, n, json!({"a": "x", "b": "y", "w": "words here"})).0, 201);
        }
    };
    make("off", json!({"enabled": false}));
    make("less", json!({"excludes": ["b", "w"]}));
    let off = search(&t, "off", json!({"query": {"match": {"w": "words"}}, "stored_fields": ["b"]}));
    let h = &off["hits"]["hits"][0];
    assert_eq!((h.get("_source"), &h["fields"]), (None, &json!({"b": ["y"]})), "{h}");
    let g = t.ok("GET", "/off/_doc/1", Value::Null);
    assert_eq!((&g["found"], g.get("_source")), (&json!(true), None));
    assert_eq!(t.req("GET", "/off/_source/1", Value::Null).0, 404);
    let g = t.ok("POST", "/off/_mget", json!({"ids": ["1", "7"]}));
    assert_eq!((&g["docs"][0]["found"], &g["docs"][1]["found"]), (&json!(true), &json!(false)));
    assert_eq!(sql(&t, "SELECT a, w FROM off ORDER BY n LIMIT 1"), json!([["x", null]]));
    let g = t.ok("GET", "/less/_doc/1", Value::Null);
    assert_eq!(g["_source"], json!({"a": "x", "n": 1}));
    // Nothing can be made of what is not there.
    let r = t.req("POST", "/off/_update/1", json!({"doc": {"n": 5}}));
    assert_eq!((r.0, &r.1["error"]["type"]), (400, &json!("document_source_missing_exception")), "{}", r.1);
    for (p, b) in [
        ("/off/_update_by_query", Value::Null),
        ("/_reindex", json!({"source": {"index": "off"}, "dest": {"index": "new"}})),
    ] {
        let r = t.req("POST", p, b);
        assert_eq!(r.0, 400, "{p}: {}", r.1);
        assert!(r.1.to_string().contains("didn't store _source"), "{p}: {}", r.1);
    }
    assert_eq!(t.find("less", json!({"match": {"w": "words"}})), [0, 1]);
    let t = restart(t, |_| {});
    assert_eq!(t.ok("GET", "/off/_count", Value::Null)["count"], 2);
    assert_eq!(
        t.ok("POST", "/off/_delete_by_query?refresh=true", json!({"query": {"term": {"b": "y"}}}))["deleted"],
        2
    );
}

#[test]
fn scripts_as_fields() {
    let t = T::new();
    make(
        &t,
        "s",
        true,
        json!({"twice": {"type": "long", "script": "emit(doc['n'].value * 2)"},
            "bad": {"type": "long", "script": "emit(10 / (doc['n'].value - 1))"}}),
    );
    for n in 0..4 {
        assert_eq!(put(&t, "s", n, json!({})).0, 201);
    }
    assert_eq!(t.find("s", json!({"range": {"twice": {"gte": 4}}})), [2, 3]);
    assert_eq!(
        each(&t, "s", json!({"fields": ["twice"]}), "/fields/twice/0"),
        [0, 2, 4, 6].map(|n| json!(n))
    );
    // Where it fails there is no value.
    assert_eq!(t.find("s", json!({"exists": {"field": "bad"}})), [0, 2, 3]);
    let r = put(&t, "s", 5, json!({"twice": 7}));
    assert_eq!(r.0, 400, "{}", r.1);
    let t = restart(t, |_| {});
    assert_eq!(t.find("s", json!({"term": {"twice": 6}})), [3]);
    // A path whose parent is a number in some documents.
    t.ok("PUT", "/p", json!({"mappings": {"runtime": {"x.y": {"type": "keyword"}}}}));
    t.bulk(
        "p",
        &[
            json!({"n": 1, "x": 5}),
            json!({"n": 2, "x": {"y": "deep"}}),
            json!({"n": 3, "x": ["a", {"y": "listed"}]}),
        ],
    );
    assert_eq!(t.find("p", json!({"exists": {"field": "x.y"}})), [2, 3]);
}

#[test]
fn routing_can_be_required() {
    let t = T::new();
    t.ok("PUT", "/r", json!({"mappings": {"_routing": {"required": true}}}));
    let r = t.req("PUT", "/r/_doc/1", json!({"n": 1}));
    assert_eq!((r.0, &r.1["error"]["type"]), (400, &json!("routing_missing_exception")), "{}", r.1);
    assert_eq!(t.req("PUT", "/r/_doc/1?routing=a&refresh=true", json!({"n": 1})).0, 201);
    let b =
        "{\"index\":{\"_id\":\"2\"}}\n{\"n\":2}\n{\"index\":{\"_id\":\"3\",\"routing\":\"a\"}}\n{\"n\":3}\n";
    let r = t.ok("POST", "/r/_bulk?refresh=true", json!(b));
    let l: Vec<&Value> = r["items"].as_array().unwrap().iter().map(|i| &i["index"]["status"]).collect();
    assert_eq!(l, [&json!(400), &json!(201)], "{r}");
    assert_eq!(t.req("GET", "/r/_doc/1", Value::Null).0, 400);
    assert_eq!(t.req("GET", "/r/_doc/1?routing=a", Value::Null).0, 200);
    assert_eq!(t.req("DELETE", "/r/_doc/1", Value::Null).0, 400);
}

#[test]
fn settings_of_an_index() {
    let t = T::new();
    let make = |s: Value| {
        t.req("PUT", "/x", json!({"settings": s, "mappings": {"properties": {"n": {"type": "long"}, "t": {"type": "text"}}}}))
    };
    assert_eq!(make(json!({"index.sort.field": "nope"})).0, 400);
    assert_eq!(make(json!({"index.sort.field": "t"})).0, 400);
    let r = make(json!({"index.sort.field": "n", "index.max_result_window": 5}));
    assert_eq!(r.0, 200, "{}", r.1);
    t.bulk("x", &(0..9).map(|n| json!({ "n": n })).collect::<Vec<_>>());
    assert_eq!(t.req("POST", "/x/_search", json!({"size": 6})).0, 400);
    assert_eq!(t.req("POST", "/x/_search", json!({"from": 3, "size": 2})).0, 200);
    // Nobody but the server says how its files are to be read.
    let s = json!({"pudu.reads": 1, "pudu": {"reads": 1}, "index.pudu.reads": 1});
    t.ok("PUT", "/own", json!({"settings": s, "mappings": {"properties": {"k": {"type": "keyword", "index": false, "doc_values": false}}}}));
    assert_eq!(t.req("POST", "/own/_search", json!({"query": {"term": {"k": "a"}}})).0, 400);
}

/// After a restart everything is as it was, also what documents have brought.
#[test]
fn mappings_survive_a_restart() {
    let t = T::new();
    make(
        &t,
        "a",
        false,
        json!({"o": {"type": "alias", "path": "n"}, "c": {"type": "constant_keyword"}, "v": {"type": "dense_vector"},
            "in": {"type": "nested"}, "w": {"type": "long", "copy_to": "all", "fields": {"raw": {"type": "keyword"}}}}),
    );
    for (n, d) in [
        json!({"o": {"below": 1}, "c": "same", "v": [1.0, 2.0]}),
        json!({"in": [{"x": 1}, {"x": 2}], "new": "text", "half": 1}),
        json!({"in": 5, "half": 1.5, "w": 7}),
    ]
    .into_iter()
    .enumerate()
    {
        let r = put(&t, "a", n as i64, d);
        assert_eq!(r.0, 201, "{}", r.1);
    }
    t.ok("PUT", "/r", json!({"mappings": {"dynamic": "runtime"}}));
    t.bulk("r", &[json!({"n": 1, "word": "a"})]);
    // A document that is refused leaves nothing behind.
    make(&t, "s", true, json!({"i": {"type": "ip"}}));
    let r = put(&t, "s", 1, json!({"fresh": 1, "i": "no address"}));
    assert_eq!(r.0, 400);
    let m = |t: &T, i: &str| t.ok("GET", &format!("/{i}/_mapping"), Value::Null)[i]["mappings"].clone();
    assert!(m(&t, "s")["properties"].get("fresh").is_none());
    assert_eq!(put(&t, "s", 2, json!({"fresh": "text"})).0, 201);
    assert_eq!(m(&t, "s")["properties"]["fresh"]["type"], "text");
    let asked = |t: &T| {
        let mut l: Vec<Value> = ["a", "r", "s"].iter().map(|i| m(t, i)).collect();
        for (i, q) in [
            ("a", json!({"match_all": {}})),
            ("a", json!({"term": {"c": "same"}})),
            ("a", json!({"term": {"o": 1}})),
            ("a", json!({"nested": {"path": "in", "query": {"term": {"in.x": 2}}}})),
            ("a", json!({"range": {"half": {"gt": 1}}})),
            ("a", json!({"match": {"all": "7"}})),
            ("r", json!({"term": {"word": "a"}})),
            ("s", json!({"match": {"fresh": "text"}})),
        ] {
            l.push(json!([i, q, t.find(i, q.clone())]));
        }
        l
    };
    let before = asked(&t);
    assert_eq!(before[3][2], json!([0, 1, 2]));
    assert_eq!(before[6][2], json!([1]));
    let t = restart(t, |_| {});
    assert_eq!(asked(&t), before);
    let t = restart(t, |_| {});
    assert_eq!(asked(&t), before);
}

/// A server with the files as they are now, which is what another one leaves that ends without warning.
fn after_a_crash(t: &T) -> T {
    fn copy(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let to = to.join(e.file_name());
            if e.file_type()?.is_dir() {
                copy(&e.path(), &to)?;
            } else {
                std::fs::copy(e.path(), to)?;
            }
        }
        Ok(())
    }
    // A file can be replaced while the others are copied. Then they do not belong together.
    for _ in 0..20 {
        let d = dir();
        match copy(&t.dir.join("data"), &d.join("data")) {
            Ok(()) => return T::with(config(&d), d),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::NotFound, "{e}"),
        }
    }
    panic!("the files never stay the same");
}

/// What documents added is known before one of them is read from the log.
#[test]
fn new_fields_survive_a_crash() {
    let t = T::new();
    t.ok("PUT", "/other", json!({"mappings": {"properties": {"d": {"type": "date"}}}}));
    t.ok("PUT", "/new/_doc/1", json!({"gone": 1, "o": {"deep": "a"}}));
    t.ok("PUT", "/new/_doc/1", json!({"n": 1.5}));
    t.ok("PUT", "/new/_doc/2", json!({"late": "2026-01-02"}));
    t.ok("DELETE", "/new/_doc/2", Value::Null);
    t.ok("PUT", "/other/_doc/1", json!({"d": "never", "x": true}));
    // Only this, since most other requests write everything to disk.
    let all = |t: &T| t.ok("GET", "/_mapping", Value::Null);
    let was = all(&t);
    for f in ["gone", "o", "n", "late"] {
        assert!(was["new"]["mappings"]["properties"].get(f).is_some(), "{f}");
    }
    let t = after_a_crash(&t);
    assert_eq!(all(&t), was);
    // Nobody may say now that it is something else.
    let other = json!({"properties": {"late": {"type": "long"}}});
    assert_eq!(t.req("PUT", "/new/_mapping", other).0, 400);
    let t = after_a_crash(&t);
    assert_eq!(sql(&t, "SELECT late, n FROM new"), json!([[null, 1.5]]));
    // Now it is on disk.
    t.ok("POST", "/_forcemerge", Value::Null);
    assert_eq!(all(&after_a_crash(&t)), was);
}

/// In indices of version 0.8 and older most of a mapping was only written down.
#[test]
fn older_indices_stay_as_they_were() {
    let t = T::new();
    make(
        &t,
        "old",
        true,
        json!({"k": {"type": "keyword", "index": false, "doc_values": false, "null_value": "none"},
            "t": {"type": "text", "fields": {"num": {"type": "long"}}}}),
    );
    let t = restart(t, |d| {
        let mut n = 0;
        for f in std::fs::read_dir(d.join("data/indices")).unwrap() {
            let f = f.unwrap().path().join("meta.json");
            let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
            assert!(m["settings"].as_object_mut().unwrap().shift_remove("pudu.reads").is_some());
            std::fs::write(&f, m.to_string()).unwrap();
            n += 1;
        }
        assert_eq!(n, 1);
    });
    // Documents that were taken then still are.
    for (n, d) in [json!({"k": "a", "t": "words"}), json!({"k": null})].into_iter().enumerate() {
        let r = put(&t, "old", n as i64, d);
        assert_eq!(r.0, 201, "{}", r.1);
    }
    assert_eq!(t.find("old", json!({"term": {"k": "a"}})), [0]);
    assert_eq!(t.find("old", json!({"term": {"k": "none"}})), [0; 0]);
    // A copy into a new index follows all of it.
    let m = t.ok("GET", "/old/_mapping", Value::Null)["old"]["mappings"].clone();
    t.ok("PUT", "/new", json!({ "mappings": m }));
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "old"}, "dest": {"index": "new"}}));
    assert_eq!(t.req("POST", "/new/_search", json!({"query": {"term": {"k": "a"}}})).0, 400);
}

/// Every node knows what the documents of the others have brought.
#[test]
fn nodes_tell_each_other() {
    let l = Nodes::with(3, |c: &mut Config| c.cluster.as_mut().unwrap().copies = Some(1));
    let p = json!({"c": {"type": "constant_keyword"}, "d": {"type": "date", "format": "dd/MM/yyyy"}});
    l[0].ok("PUT", "/x", json!({"mappings": {"dynamic": "runtime", "properties": p}}));
    for n in 0..30 {
        let d = json!({"n": n, "c": "one", "word": "w", "d": "05/03/2024", "at": "2024-05-01"});
        let r = l[n % 3].req("PUT", &format!("/x/_doc/{n}?refresh=true"), d);
        assert_eq!(r.0, 201, "{}", r.1);
    }
    let mapping = |t: &T| t.ok("GET", "/x/_mapping", Value::Null)["x"]["mappings"].clone();
    let first = mapping(&l[0]);
    assert_eq!(first["runtime"]["word"]["type"], "keyword", "{first}");
    assert_eq!(first["properties"]["c"]["value"], "one", "{first}");
    for t in l.up() {
        wait("the same mapping everywhere", || mapping(t) == first);
        for q in [
            json!({"term": {"word": "w"}}),
            json!({"term": {"c": "one"}}),
            json!({"range": {"d": {"lt": "06/03/2024"}}}),
            json!({"range": {"at": {"gte": "2024-05-01"}}}),
        ] {
            let r = t.ok("POST", "/x/_count", json!({ "query": q }));
            assert_eq!(r["count"], 30, "{q}");
        }
    }
}

/// Decimals make a `double` of a `long` that was only a guess. One that somebody chose stays what it is.
fn chosen_types(t: &T) {
    let long = json!({"type": "long"});
    t.ok("PUT", "/_index_template/t", json!({"index_patterns": ["c*"], "template": {"mappings": {
        "properties": {"early": long, "o": {"properties": {"in": long}}, "s": {"type": "keyword", "fields": {"n": long}}},
        "dynamic_templates": [{"d": {"match": "d_*", "mapping": long}}, {"g": {"match": "g_*", "mapping": {"type": "{dynamic_type}"}}}]
    }}}));
    t.ok(
        "PUT",
        "/c",
        json!({"mappings": {"properties": {"own": long, "note": {"type": "long", "meta": {"unit": "ms"}}}}}),
    );
    t.ok("PUT", "/c/_mapping", json!({"properties": {"late": long}}));
    let d = |n: Value| json!({"early": n, "o": {"in": n}, "own": n, "note": n, "late": n, "d_x": n, "g_x": n, "free": n});
    t.ok("PUT", "/c/_doc/1?refresh=true", d(json!(3)));
}

fn check_chosen_types(t: &T, many: i64) {
    let n = json!(5.7);
    let d = json!({"early": n, "o": {"in": n}, "own": n, "note": n, "late": n, "d_x": n, "g_x": n, "free": n, "s": "5.7"});
    t.ok("PUT", &format!("/c/_doc/{many}?refresh=true"), d);
    let m = t.ok("GET", "/c/_mapping", Value::Null)["c"]["mappings"].take();
    let p = &m["properties"];
    // Nobody is shown how Pudu remembers it.
    for f in ["early", "own", "late", "d_x"] {
        assert_eq!(p[f], json!({"type": "long"}), "{f}: {m}");
    }
    assert_eq!((&p["o"]["properties"]["in"], &p["s"]["fields"]["n"]), (&p["own"], &p["own"]), "{m}");
    assert_eq!(p["note"], json!({"type": "long", "meta": {"unit": "ms"}}));
    for f in ["g_x", "free"] {
        assert_eq!(p[f], json!({"type": "double"}), "{f}: {m}");
    }
    let max = |f: &str| {
        search(t, "c", json!({"aggs": {"m": {"max": {"field": f}}}}))["aggregations"]["m"]["value"].clone()
    };
    for f in ["early", "o.in", "own", "note", "late", "d_x", "s.n"] {
        assert_eq!(max(f), json!(5.0), "{f}");
    }
    assert_eq!((max("g_x"), max("free")), (json!(5.7), json!(5.7)));
    let v = t.ok("GET", "/c/_field_caps?fields=own,note", Value::Null);
    assert_eq!(v["fields"]["note"]["long"]["meta"], json!({"unit": ["ms"]}), "{v}");
    assert_eq!(v["fields"]["own"]["long"].get("meta"), None, "{v}");
}

#[test]
fn types_that_somebody_chose() {
    let t = T::new();
    chosen_types(&t);
    let t = restart(t, |_| {});
    check_chosen_types(&t, 2);
    let t = restart(t, |_| {});
    check_chosen_types(&t, 3);
    let l = Nodes::with(3, |c: &mut Config| c.cluster.as_mut().unwrap().copies = Some(2));
    chosen_types(&l[0]);
    for (i, t) in l.up().enumerate() {
        check_chosen_types(t, 2 + i as i64);
    }
}
