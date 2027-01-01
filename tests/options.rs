//! What a search can do besides finding things: scrolling, slices, second looks, groups, names and reasons. A server
//! alone and the nodes of a divided cluster have to give the same answers.

mod common;

use std::collections::BTreeSet;

use common::nodes::*;
use common::*;
use serde_json::{json, Value};

fn two(c: &mut pudu::config::Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

/// Asks a server alone, and the last of three nodes that share the work.
fn both(f: impl Fn(&T)) {
    f(&T::new());
    let l = Nodes::with(3, two);
    f(&l[2]);
}

fn send(t: &T, index: &str, l: impl Iterator<Item = (String, Value)>) {
    let b: String = l.map(|(id, d)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{d}\n")).collect();
    let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
    assert_eq!(r["errors"], false, "{r}");
}

fn hits(v: &Value) -> &Vec<Value> {
    v["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{v}"))
}

fn ids(v: &Value) -> Vec<&str> {
    hits(v).iter().map(|h| h["_id"].as_str().unwrap()).collect()
}

fn scores(v: &Value) -> Vec<(&str, f64)> {
    let round = |x: f64| (x * 1e4).round() / 1e4;
    hits(v).iter().map(|h| (h["_id"].as_str().unwrap(), round(h["_score"].as_f64().unwrap()))).collect()
}

/// All pages of a scroll. Every one says the same about the whole.
fn scroll(t: &T, index: &str, b: Value) -> (Vec<Value>, Value) {
    let first = t.ok("POST", &format!("/{index}/_search?scroll=1m"), b);
    let mut id = first["_scroll_id"].clone();
    let mut all = hits(&first).clone();
    let mut page = all.len();
    while page > 0 {
        let r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": id}));
        assert_eq!(r["hits"]["total"], first["hits"]["total"]);
        assert_eq!(r["hits"]["max_score"], first["hits"]["max_score"]);
        assert!(r.get("aggregations").is_none(), "{r}");
        page = hits(&r).len();
        all.extend(hits(&r).iter().cloned());
        id = r["_scroll_id"].clone();
    }
    assert_eq!(t.ok("DELETE", "/_search/scroll", json!({ "scroll_id": id }))["num_freed"], 1);
    assert_eq!(t.req("POST", "/_search/scroll", json!({ "scroll_id": id })).0, 404);
    (all, first)
}

fn names(l: &[Value]) -> Vec<String> {
    l.iter().map(|h| h["_id"].as_str().unwrap().to_string()).collect()
}

#[test]
fn a_scroll_is_a_long_search() {
    both(|t| {
        t.ok(
            "PUT",
            "/s",
            json!({"mappings": {"properties": {
            "n": {"type": "long"}, "g": {"type": "keyword"}, "t": {"type": "text"}, "ip": {"type": "ip"},
            "x": {"type": "double"}, "l": {"type": "nested", "properties": {"a": {"type": "keyword"}}}}}}),
        );
        let word = |n: i64| if n % 10 == 0 { "red red fox" } else { "a red dog" };
        let doc = |n: i64| {
            let mut d =
                json!({"n": n, "g": format!("g{}", n % 3), "t": word(n), "l": [{"a": "x"}, {"a": "y"}]});
            if n % 4 != 0 {
                d["ip"] = json!(format!("10.0.0.{}", n % 7));
                d["x"] = json!(n % 5);
            }
            (n.to_string(), d)
        };
        // More than there can be in one answer.
        const N: i64 = 10_400;
        for from in (0..N).step_by(2600) {
            send(t, "s", (from..from + 2600).map(doc));
        }
        for n in (0..N).step_by(100) {
            t.ok("DELETE", &format!("/s/_doc/{n}"), Value::Null);
        }
        t.ok("POST", "/s/_refresh", Value::Null);
        let there = |n: &i64| n % 100 != 0;
        let all: Vec<String> = (0..N).filter(there).map(|n| n.to_string()).collect();
        let sorted = |l: &[Value]| {
            let mut l: Vec<i64> = names(l).iter().map(|n| n.parse().unwrap()).collect();
            l.sort();
            l.iter().map(i64::to_string).collect::<Vec<_>>()
        };
        for sort in
            [json!([]), json!(["_doc"]), json!([{"g": "desc"}]), json!([{"ip": "asc"}, {"x": "desc"}])]
        {
            // Also pages as long as they can be, and those that end with the last hit.
            for size in [3000, all.len() / 2, 10_000] {
                let b = json!({"size": size, "sort": sort, "_source": false});
                let (l, first) = scroll(t, "s", b);
                assert_eq!(l.len(), all.len(), "{sort} {size}");
                assert_eq!(sorted(&l), all, "{sort} {size}");
                assert_eq!(first["hits"]["total"]["value"], all.len());
            }
        }
        let (l, _) = scroll(t, "s", json!({"size": 4000, "sort": [{"g": "desc"}, "n"], "_source": ["n"]}));
        let of = |h: &Value| (h["sort"][0].as_str().unwrap().to_string(), -h["sort"][1].as_i64().unwrap());
        assert!(l.windows(2).all(|w| of(&w[0]) > of(&w[1])));
        assert_eq!(l[0]["_source"], json!({"n": l[0]["sort"][1]}));

        // The pages are those of one search, with everything that it asks for.
        let b = json!({
            "query": {"match": {"t": "fox red"}}, "post_filter": {"term": {"g": "g1"}}, "min_score": 0.5,
            "aggs": {"g": {"terms": {"field": "g"}}}, "highlight": {"fields": {"t": {}}}, "version": true,
            "fields": ["g"], "_source": false, "size": 1000});
        let whole = t.ok("POST", "/s/_search", b.clone());
        let mut few = b;
        few["size"] = json!(100);
        let (l, first) = scroll(t, "s", few);
        assert_eq!(whole["hits"]["total"], json!({"value": l.len(), "relation": "eq"}));
        assert_eq!(&l, hits(&whole));
        assert_eq!(first["aggregations"], whole["aggregations"]);
        assert_eq!(l.len(), 936 / 3, "every tenth is a fox, and a third of them is shown");

        // What happens later changes nothing.
        let first = t.ok("POST", "/s/_search?scroll=1m&size=10", json!({"sort": ["n"]}));
        t.ok("DELETE", "/s/_doc/11?refresh=true", Value::Null);
        let next = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": first["_scroll_id"]}));
        assert_eq!(ids(&next)[0], "11");
        send(t, "s", [doc(11)].into_iter());
        for (b, says) in [
            (json!({"from": 5}), "[from] is not allowed in a scroll context"),
            (json!({"size": 0}), "[size] cannot be [0] in a scroll context"),
            (json!({"search_after": [1], "sort": ["n"]}), "scroll"),
            (json!({"size": 20000}), "Batch size is too large"),
        ] {
            let (st, r) = t.req("POST", "/s/_search?scroll=1m", b.clone());
            assert!(st == 400 && r.to_string().contains(says), "{b}: {r}");
        }
        assert_eq!(t.req("POST", "/_search/scroll", json!({"scroll_id": "nope"})).0, 404);
    });
}

#[test]
fn slices_are_all_there_is() {
    both(|t| {
        send(t, "p", (0..900).map(|n| (n.to_string(), json!({"n": n, "g": n % 7}))));
        send(t, "q", (900..1000).map(|n| (n.to_string(), json!({"n": n, "g": n % 7}))));
        let pit = t.ok("POST", "/p,q/_pit?keep_alive=1m", Value::Null)["id"].clone();
        for max in [2, 3, 5, 16] {
            for how in ["scroll", "pit", "field"] {
                let mut found = BTreeSet::new();
                let mut n = 0;
                for id in 0..max {
                    let mut b = json!({"slice": {"id": id, "max": max}, "size": 1000, "_source": false});
                    let r = match how {
                        "scroll" => t.ok("POST", "/p,q/_search?scroll=1m", b),
                        "pit" => {
                            b["pit"] = json!({ "id": pit });
                            t.ok("POST", "/_search", b)
                        }
                        _ => {
                            b["slice"]["field"] = json!("g");
                            b["pit"] = json!({ "id": pit });
                            t.ok("POST", "/_search", b)
                        }
                    };
                    assert_eq!(r["hits"]["total"]["value"], hits(&r).len());
                    n += hits(&r).len();
                    found.extend(ids(&r).iter().map(|i| i.to_string()));
                    // As equal as chance has it.
                    assert!(how == "field" || hits(&r).len() > 1000 / max / 3, "{how} {id}/{max}");
                }
                assert_eq!((n, found.len()), (1000, 1000), "{how} {max}");
            }
        }
        for b in [
            json!({"slice": {"id": 2, "max": 2}}),
            json!({"slice": {"id": 0, "max": 1}}),
            json!({"slice": {"id": -1, "max": 2}}),
            json!({"slice": {"id": 0}}),
            json!({"slice": {"id": 0, "max": 5000}}),
            json!({"slice": 5}),
        ] {
            assert_eq!(t.req("POST", "/p/_search?scroll=1m", b.clone()).0, 400, "{b}");
        }
    });
}

#[test]
fn some_are_deleted() {
    both(|t| {
        let fill = || send(t, "d", (0..60).map(|n| (n.to_string(), json!({"n": n, "g": n % 2}))));
        let left = || t.ok("GET", "/d/_count", Value::Null)["count"].as_i64().unwrap();
        let g = json!({"term": {"g": 1}});
        fill();
        let r = t.ok("POST", "/d/_delete_by_query?refresh=true", json!({"query": g, "max_docs": 7}));
        assert_eq!((&r["deleted"], left()), (&json!(7), 53));
        let r = t.ok("POST", "/d/_delete_by_query?refresh=true&max_docs=3", json!({ "query": g }));
        assert_eq!((&r["deleted"], left()), (&json!(3), 50));
        fill();
        // Each part deletes its own.
        let mut n = 0;
        for id in 0..3 {
            let b = json!({"query": g, "slice": {"id": id, "max": 3}});
            let r = t.ok("POST", "/d/_delete_by_query?refresh=true", b);
            let own = r["deleted"].as_i64().unwrap();
            assert!(own < 30, "{r}");
            n += own;
            assert_eq!(left(), 60 - n);
        }
        assert_eq!(n, 30);
        // What is not understood deletes nothing.
        fill();
        for (path, b) in [
            ("", json!({"query": {"match_all": {}}, "size": 5})),
            ("", json!({"query": {"match_all": {}}, "max_docs": 0})),
            ("", json!({"query": {"match_all": {}}, "max_docs": "x"})),
            ("", json!({"query": {"match_all": {}}, "slice": {"id": 5, "max": 3}})),
            ("?max_docs=-1", json!({"query": {"match_all": {}}})),
            ("?slices=x", json!({"query": {"match_all": {}}})),
            ("", json!({})),
        ] {
            let (st, r) = t.req("POST", &format!("/d/_delete_by_query{path}"), b.clone());
            assert_eq!(st, 400, "{path} {b}: {r}");
        }
        t.ok("POST", "/d/_refresh", Value::Null);
        assert_eq!(left(), 60);
        let b = json!({"query": g, "max_docs": 4, "script": {"source": "ctx._source.g = 5"}});
        assert_eq!(t.ok("POST", "/d/_update_by_query?refresh=true", b)["updated"], 4);
        assert_eq!(t.find("d", json!({"term": {"g": 5}})).len(), 4);
        let r = t.ok("POST", "/d/_delete_by_query?refresh=true&slices=auto", json!({ "query": g }));
        assert_eq!((&r["deleted"], left()), (&json!(26), 34));
        let to = json!({"source": {"index": "d", "slice": {"id": 0, "max": 2}, "_source": ["n"]}, "dest": {"index": "e"}});
        let a = t.ok("POST", "/_reindex?refresh=true", to)["created"].as_i64().unwrap();
        let to = json!({"source": {"index": "d", "slice": {"id": 1, "max": 2}, "_source": ["n"]}, "dest": {"index": "e"}});
        let b = t.ok("POST", "/_reindex?refresh=true", to)["created"].as_i64().unwrap();
        assert!(a > 0 && b > 0 && a + b == 34, "{a} {b}");
        assert_eq!(
            hits(&t.ok("GET", "/e/_search?size=1", Value::Null))[0]["_source"].as_object().unwrap().len(),
            1
        );
    });
}

/// The same documents that were given to Elasticsearch 8.17.4.
fn animals(t: &T) {
    let body = json!({"settings": {"number_of_shards": 1}, "mappings": {"properties": {
        "t": {"type": "text"}, "k": {"type": "keyword"}, "n": {"type": "long"}, "d": {"type": "date"}}}});
    t.ok("PUT", "/a", body);
    let l = ["red fox", "red dog", "brown fox jumps", "blue bird", "red red bird", "fox and hound and fox"];
    let doc = |(n, s): (usize, &&str)| {
        let k: Vec<&str> = s.split(' ').collect();
        (n.to_string(), json!({"t": s, "k": k, "n": n, "d": format!("2026-01-0{}", n + 1)}))
    };
    send(t, "a", l.iter().enumerate().map(doc));
}

#[test]
fn a_second_look() {
    both(|t| {
        animals(t);
        let red = json!({"match": {"t": "red"}});
        let plain = t.ok("POST", "/a/_search", json!({ "query": red }));
        let [(a, x), (b, y), (c, z)] = scores(&plain)[..] else { panic!("{plain}") };
        assert_eq!(a, "4");
        let one = |n: i64| json!({"constant_score": {"filter": {"term": {"n": n}}}});
        let look = |o: Value| {
            let mut again = json!({"window_size": 10, "query": {"rescore_query": one(1)}});
            o.as_object().unwrap().iter().for_each(|(k, v)| again["query"][k] = v.clone());
            t.ok("POST", "/a/_search", json!({"query": red, "rescore": again}))
        };
        let near = |a: &[(&str, f64)], b: &[(&str, f64)]| {
            assert!(
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.0 == b.0 && (a.1 - b.1).abs() < 2e-4),
                "{a:?} {b:?}"
            );
        };
        let other = if b == "1" { (c, z) } else { (b, y) };
        near(&scores(&look(json!({}))), &[("1", y + 1.0), (a, x), other]);
        let r = look(json!({"query_weight": 0.5, "rescore_query_weight": 3}));
        near(&scores(&r), &[("1", y / 2.0 + 3.0), (a, x / 2.0), (other.0, other.1 / 2.0)]);
        let mut best = vec![(a, x), other, ("1", y.max(1.0))];
        best.sort_by(|a, b| b.1.total_cmp(&a.1));
        near(&scores(&look(json!({"score_mode": "max"}))), &best);
        // Those behind the window stay where they are.
        let b = json!({"query": red, "rescore": {"window_size": 1, "query": {"rescore_query": one(1)}}});
        near(&scores(&t.ok("POST", "/a/_search", b)), &scores(&plain));
        // The reasons know who was looked at how often.
        let again = |n: usize, by: f64| json!({"window_size": n, "query": {"rescore_query": {"match_all": {}}, "rescore_query_weight": by}});
        let r = t.ok(
            "POST",
            "/a/_search",
            json!({"query": red, "rescore": [again(2, 5.0), again(1, 7.0)], "explain": true}),
        );
        let why: Vec<(&str, f64)> = hits(&r)
            .iter()
            .map(|h| (h["_id"].as_str().unwrap(), h["_explanation"]["value"].as_f64().unwrap()))
            .collect();
        near(&why, &scores(&r));
        assert!(why[0].1 > 12.0 && why[1].1 > 5.0 && why[1].1 < 7.0 && why[2].1 < 2.0, "{why:?}");
        for b in [
            json!({"query": red, "sort": ["n"], "rescore": {"query": {"rescore_query": red}}}),
            json!({"query": red, "rescore": {"window_size": 10001, "query": {"rescore_query": red}}}),
            json!({"query": red, "rescore": {"window_size": 10}}),
            json!({"query": red, "rescore": {"query": {"rescore_query": {"nope": {}}}}}),
        ] {
            assert_eq!(t.req("POST", "/a/_search", b.clone()).0, 400, "{b}");
        }
    });
}

#[test]
fn groups_names_and_places() {
    both(|t| {
        animals(t);
        send(
            t,
            "b",
            (0..9).map(|n| (format!("b{n}"), json!({"g": (["x", "y", "z"][n % 3]), "n": n, "t": "red"}))),
        );
        let of = |b: Value| t.ok("POST", "/b/_search", b);
        let r = of(json!({"sort": [{"n": "desc"}], "collapse": {"field": "g.keyword", "inner_hits": [
            {"name": "low", "size": 2, "sort": ["n"], "_source": false}, {"name": "all", "size": 0}]}}));
        assert_eq!(ids(&r), ["b8", "b7", "b6"]);
        assert_eq!(r["hits"]["total"]["value"], 9);
        let inner = &hits(&r)[0]["inner_hits"];
        assert_eq!(ids(&inner["low"]), ["b2", "b5"]);
        assert_eq!(inner["all"]["hits"]["total"]["value"], 3);
        let after = json!([hits(&r)[1]["sort"][0]]);
        let b = json!({"sort": [{"g.keyword": "desc"}], "collapse": {"field": "g.keyword"}, "search_after": ["z"]});
        assert_eq!(of(b)["hits"]["hits"].as_array().unwrap().len(), 2);
        let b = json!({"sort": [{"n": "desc"}], "collapse": {"field": "g.keyword"}, "search_after": after});
        assert_eq!(t.req("POST", "/b/_search", b).0, 400);
        assert_eq!(t.req("POST", "/b/_search", json!({"collapse": {"field": "nope"}})).0, 400);

        let q = json!({"bool": {"should": [
            {"match": {"t": {"query": "red", "_name": "r"}}}, {"match": {"t": {"query": "fox", "_name": "f"}}},
            {"range": {"n": {"gte": 4, "_name": "late"}}}]}});
        let r = t.ok("POST", "/a/_search", json!({"query": q, "sort": ["n"]}));
        let named: Vec<&Value> = hits(&r).iter().map(|h| &h["matched_queries"]).collect();
        assert_eq!(json!(named), json!([["r", "f"], ["r"], ["f"], ["r", "late"], ["late", "f"]]));
        let r = t.ok("POST", "/a/_search?include_named_queries_score=true", json!({"query": q, "size": 1}));
        let h = &hits(&r)[0];
        let sum: f64 = h["matched_queries"].as_object().unwrap().values().map(|v| v.as_f64().unwrap()).sum();
        assert!((sum - h["_score"].as_f64().unwrap()).abs() < 1e-5, "{r}");

        // The last one with a name has it, in this order: must, must_not, should, filter.
        let one = |n: i64| json!({"term": {"n": {"value": n, "_name": "same"}}});
        let b = json!({"sort": ["n"], "query": {"bool": {"should": [one(1), {"match_all": {}}], "must_not": [one(0)]}}});
        let r = t.ok("POST", "/a/_search", b);
        let named: Vec<&Value> = hits(&r).iter().map(|h| &h["matched_queries"]).collect();
        assert_eq!(json!(named), json!([["same"], null, null, null, null]));

        let red = json!({"match": {"t": "red"}});
        let of = |boosts: Value| {
            t.ok("POST", "/a,b/_search", json!({"query": red, "indices_boost": boosts, "size": 20}))
        };
        let first = |v: &Value| hits(v)[0]["_index"].as_str().unwrap().to_string();
        assert_eq!(first(&of(json!([{"a": 9.0}, {"*": 1.0}]))), "a");
        assert_eq!(first(&of(json!([{"b": 100.0}]))), "b");
        let (st, r) = t.req("POST", "/a,b/_search", json!({"query": red, "indices_boost": [{"nope": 2}]}));
        assert_eq!((st, &r["error"]["type"]), (404, &json!("index_not_found_exception")));

        let b = json!({"query": {"pinned": {"ids": ["5", "3", "nope"], "organic": red}}});
        assert_eq!(ids(&t.ok("POST", "/a/_search", b))[..3], ["5", "3", "4"]);
        let b = json!({"query": {"function_score": {"query": {"pinned": {"ids": ["5"], "organic": red}}, "weight": 2}}});
        let r = t.ok(
            "POST",
            "/a/_search",
            json!({"query": {"match_all": {}}, "rescore": {"query": {"rescore_query": b["query"]}}}),
        );
        assert_eq!((&hits(&r)[0]["_score"], &r["hits"]["max_score"]), (&json!("Infinity"), &Value::Null));
        let least = |n: Value| {
            let q = json!({"terms_set": {"k": {"terms": ["red", "fox", "and"], "minimum_should_match_script": n}}});
            t.find("a", q)
        };
        assert_eq!(least(json!({"source": "2"})), [0, 5]);
        assert_eq!(least(json!({"source": "Math.min(params.num_terms, doc['n'].value)"})), [0, 1]);
    });
}

/// The value and text of all parts, one below the other.
fn lines(e: &Value, depth: usize, out: &mut Vec<String>) {
    out.push(format!("{}{} {}", " ".repeat(depth), e["value"], e["description"].as_str().unwrap()));
    e["details"].as_array().unwrap().iter().for_each(|d| lines(d, depth + 1, out));
}

#[test]
fn reasons() {
    both(|t| {
        animals(t);
        let why = |id: &str, q: Value| t.ok("POST", &format!("/a/_explain/{id}"), json!({ "query": q }));
        let r = why("0", json!({"match": {"t": "red fox"}}));
        assert_eq!((&r["_index"], &r["_id"], &r["matched"]), (&json!("a"), &json!("0"), &json!(true)));
        let mut l = vec![];
        lines(&r["explanation"], 0, &mut l);
        assert!(l[0].ends_with(" sum of:"), "{l:?}");
        assert!(
            l[1].contains(" weight(t:red in ") && l[1].ends_with(") [PerFieldSimilarity], result of:"),
            "{l:?}"
        );
        assert!(l[2].ends_with(" score(freq=1.0), computed as boost * idf * tf from:"), "{l:?}");
        assert_eq!(l[3], "   2.2 boost");
        assert!(l.contains(&"    6 N, total number of documents with field".to_string()), "{l:?}");
        let score = |q: &Value, id: &str| {
            let r = t.ok("POST", "/a/_search", json!({"query": q, "explain": true}));
            hits(&r).iter().find(|h| h["_id"] == id).cloned()
        };
        // It is what the search counts, and says the same.
        for q in [
            json!({"match": {"t": "red fox"}}),
            json!({"match_phrase": {"t": "red fox"}}),
            json!({"bool": {"must": [{"term": {"k": "red"}}], "should": [{"match": {"t": "fox"}}], "filter": [{"range": {"n": {"lt": 9}}}]}}),
            json!({"dis_max": {"queries": [{"match": {"t": "red"}}, {"match": {"t": "fox"}}], "tie_breaker": 0.4}}),
            json!({"function_score": {"query": {"match": {"t": "fox"}}, "functions": [{"weight": 3}, {"filter": {"term": {"n": 0}}, "field_value_factor": {"field": "n", "modifier": "ln2p"}}], "score_mode": "sum"}}),
            json!({"boosting": {"positive": {"match": {"t": "red"}}, "negative": {"term": {"k": "fox"}}, "negative_boost": 0.3}}),
            json!({"script_score": {"query": {"match": {"t": "fox"}}, "script": "_score * 3 + 1"}}),
            json!({"multi_match": {"query": "red fox", "fields": ["t^3", "k"], "type": "most_fields"}}),
            json!({"span_near": {"clauses": [{"span_term": {"t": "red"}}, {"span_term": {"t": "fox"}}], "slop": 1}}),
            json!({"intervals": {"t": {"match": {"query": "red fox"}}}}),
            json!({"more_like_this": {"fields": ["t"], "like": "red fox", "min_term_freq": 1, "min_doc_freq": 1}}),
            json!({"pinned": {"ids": ["0"], "organic": {"match": {"t": "red"}}}}),
            json!({"constant_score": {"filter": {"prefix": {"k": "re"}}, "boost": 4}}),
        ] {
            let r = why("0", q.clone());
            let h = score(&q, "0").unwrap_or_else(|| panic!("{q}"));
            assert_eq!(r["matched"], true, "{q}: {r}");
            assert_eq!(r["explanation"]["value"], h["_score"], "{q}: {r}");
            assert_eq!(r["explanation"], h["_explanation"], "{q}");
            assert!(h["_shard"].as_str().unwrap().starts_with("[a][") && h["_node"].is_string(), "{h}");
            assert!(score(&q, "3").is_none(), "{q}");
            assert_eq!(why("3", q.clone())["matched"], false, "{q}");
        }
        let r =
            why("3", json!({"bool": {"must": [{"match": {"t": "red"}}], "must_not": [{"term": {"n": 3}}]}}));
        let mut l = vec![];
        lines(&r["explanation"], 0, &mut l);
        assert!(l.iter().any(|l| l.contains("no match on required clause (t:red)")), "{l:?}");
        assert!(l.iter().any(|l| l.contains("match on prohibited clause (n:[3 TO 3])")), "{l:?}");
        let r = why("0", json!({"terms": {"k": {"index": "a", "id": "1", "path": "k"}}}));
        assert_eq!(r["matched"], true, "what a query looks up is looked up here too: {r}");

        let r = t.ok("GET", "/a/_explain/0?q=t:fox&_source_includes=n", Value::Null);
        assert_eq!((&r["matched"], &r["get"]["_source"]), (&json!(true), &json!({"n": 0})));
        let q = json!({"query": {"match_all": {}}});
        let (st, r) = t.req("GET", "/a/_explain/99", q.clone());
        assert_eq!((st, r), (404, json!({"_index": "a", "_id": "99", "matched": false})));
        assert_eq!(t.req("GET", "/nope/_explain/0", q.clone()).0, 404);
        assert_eq!(t.req("GET", "/a/_explain/0", Value::Null).0, 400);
        assert_eq!(t.req("GET", "/a/_explain/0", json!({"query": {"match_all": {}}, "size": 3})).0, 400);
        assert_eq!(t.req("GET", "/a/_explain/0", json!({"query": {"nope": {}}})).0, 400);
        assert_eq!(t.req("POST", "/a/_search", json!({"explain": "x"})).0, 400);
        let r = t.ok("GET", "/a/_search?explain=true&q=t:fox&size=1&version", Value::Null);
        assert!(hits(&r)[0]["_explanation"].is_object() && hits(&r)[0]["_version"] == 1, "{r}");
    });
}

#[test]
fn whether_queries_are_right() {
    both(|t| {
        animals(t);
        let ask = |b: Value| t.ok("POST", "/a/_validate/query?explain=true", b);
        let text = |q: Value| ask(json!({ "query": q }))["explanations"][0]["explanation"].clone();
        assert_eq!(text(json!({"match": {"t": "red fox"}})), "t:red t:fox");
        let q = json!({"bool": {"must": [{"match": {"t": "red"}}], "must_not": [{"term": {"k": "x"}}], "filter": [{"term": {"n": 1}}]}});
        assert_eq!(text(q), "+t:red -k:x #n:[1 TO 1]");
        assert_eq!(text(json!({"match": {"nope": "x"}})), "MatchNoDocsQuery(\"unmapped fields [nope]\")");
        let r = ask(json!({"query": {"range": {"n": {"gte": "x"}}}}));
        assert_eq!((&r["valid"], &r["explanations"][0]["valid"]), (&json!(false), &json!(false)), "{r}");
        assert!(r["explanations"][0]["error"].as_str().unwrap().contains("For input string: \"x\""), "{r}");
        let r = ask(json!({"query": {"nope": {}}}));
        assert_eq!(r, json!({"valid": false, "error": "parsing_exception: unknown query [nope]"}));
        let ask = |b: Value| t.ok("GET", "/_validate/query", b);
        assert_eq!(ask(json!({"query": {"nope": {}}})), json!({"valid": false}));
        assert_eq!(ask(json!({"query": {"match_all": {}}}))["valid"], true);
        assert_eq!(ask(Value::Null)["valid"], true);
        assert_eq!(t.req("GET", "/a/_validate/query", json!({})).0, 400);
        assert_eq!(t.req("GET", "/nope/_validate/query", Value::Null).0, 404);
        assert_eq!(t.ok("GET", "/a/_validate/query?q=t:(red", Value::Null)["valid"], false);
    });
}

#[test]
fn how_values_begin() {
    both(|t| {
        t.ok("PUT", "/w", json!({"mappings": {"properties": {
            "k": {"type": "keyword"}, "t": {"type": "text"}, "ip": {"type": "ip"}, "f": {"type": "flattened"},
            "c": {"type": "constant_keyword", "value": "Foo"}, "n": {"type": "long"}, "d": {"type": "date"}}}}));
        let l = ["apple", "apricot", "Apple pie", "banana", "ap*le", "ärger"];
        let doc = |(n, s): (usize, &&str)| {
            (
                n.to_string(),
                json!({"k": s, "t": s, "n": n, "ip": format!("10.0.0.{}", 9 + n), "f": {"a": s}, "d": "2026-01-01", "dyn": s}),
            )
        };
        send(t, "w", l.iter().enumerate().map(doc));
        send(t, "w2", [("z".to_string(), json!({"k": "apex"}))].into_iter());
        let of = |i: &str, b: Value| {
            let r = t.ok("POST", &format!("/{i}/_terms_enum"), b);
            assert_eq!(r["complete"], true, "{r}");
            r["terms"].clone()
        };
        assert_eq!(of("w", json!({"field": "k", "string": "ap"})), json!(["ap*le", "apple", "apricot"]));
        let b = json!({"field": "k", "string": "ap", "case_insensitive": true});
        assert_eq!(of("w", b), json!(["Apple pie", "ap*le", "apple", "apricot"]));
        assert_eq!(
            of("w", json!({"field": "k", "string": "ap", "search_after": "apple"})),
            json!(["apricot"])
        );
        assert_eq!(of("w", json!({"field": "k", "size": 2})), json!(["Apple pie", "ap*le"]));
        assert_eq!(of("w", json!({"field": "k", "string": "ä"})), json!(["ärger"]));
        assert_eq!(
            of("w", json!({"field": "ip", "string": "10.0.0.1", "size": 2})),
            json!(["10.0.0.10", "10.0.0.11"])
        );
        assert_eq!(of("w", json!({"field": "ip", "size": 2})), json!(["10.0.0.9", "10.0.0.10"]));
        let b = json!({"field": "ip", "size": 1, "search_after": "10.0.0.9"});
        assert_eq!(of("w", b), json!(["10.0.0.10"]));
        assert_eq!(of("w", json!({"field": "f.a", "string": "b"})), json!(["banana"]));
        assert_eq!(of("w", json!({"field": "dyn.keyword", "string": "b"})), json!(["banana"]));
        assert_eq!(of("w", json!({"field": "c", "string": "f", "case_insensitive": true})), json!(["Foo"]));
        for f in ["t", "n", "d", "f", "_id", "_index", "nope", "k*", ""] {
            assert_eq!(of("w", json!({ "field": f })), json!([]), "{f}");
        }
        assert_eq!(of("w,w2", json!({"field": "k", "string": "ap", "size": 2})), json!(["ap*le", "apple"]));
        let old = json!({"field": "k", "index_filter": {"range": {"d": {"gte": "2030"}}}});
        assert_eq!(t.ok("POST", "/w/_terms_enum", old)["_shards"]["total"], 0);
        for b in [
            json!({}),
            json!({"field": 5}),
            json!({"field": "k", "nope": 1}),
            json!({"field": "k", "timeout": "5m"}),
            json!({"field": "k", "size": "x"}),
            Value::Null,
        ] {
            assert_eq!(t.req("POST", "/w/_terms_enum", b.clone()).0, 400, "{b}");
        }
    });
}

/// A function is not asked about the objects inside of documents, also if it is one of several queries.
#[test]
fn functions_next_to_others() {
    both(|t| {
        t.ok("PUT", "/a", json!({"mappings": {"properties": {"l": {"type": "nested"}}}}));
        let doc = |n: i64| (n.to_string(), json!({"n": n + 1, "l": [{"m": n}, {"m": n + 1}]}));
        send(t, "a", (0..20).map(doc));
        let all = json!({"match_all": {}});
        let by = |field: &str| json!({"function_score": {"query": all, "field_value_factor": {"field": field}, "boost_mode": "replace"}});
        for q in [
            json!({"dis_max": {"queries": [by("n"), {"ids": {"values": ["3", "19"]}}]}}),
            json!({"bool": {"should": [{"term": {"n": 700}}, by("n")]}}),
            json!({"dis_max": {"queries": [by("n"), {"nested": {"path": "l", "query": by("l.m"), "score_mode": "min"}}]}}),
        ] {
            let r = t.ok("POST", "/a/_search", json!({"query": q, "size": 2}));
            assert_eq!(scores(&r), [("19", 20.0), ("18", 19.0)], "{q}");
            assert_eq!(r["hits"]["total"]["value"], 20);
        }
        // One without a value is a mistake.
        t.ok("PUT", "/a/_doc/x?refresh=true", json!({"m": 1}));
        assert_eq!(t.req("POST", "/a/_search", json!({"query": by("n")})).0, 400);
    });
}

/// With a seed and a field, chance is always the same, also when segments were merged.
#[test]
fn the_same_chance() {
    both(|t| {
        t.ok(
            "PUT",
            "/a",
            json!({"mappings": {"properties": {"x": {"type": "text"}, "k": {"type": "keyword"}}}}),
        );
        t.ok("PUT", "/empty", Value::Null);
        for part in [0..7, 7..15] {
            send(t, "a", part.map(|n| (n.to_string(), json!({"n": n, "k": format!("k{n}"), "x": "a"}))));
        }
        let ask = |b: &Value| {
            let q = json!({"query": {"function_score": {"random_score": b}}, "size": 20});
            t.req("POST", "/a/_search", q)
        };
        let l = [json!({"seed": 5, "field": "n"}), json!({"seed": "x", "field": "k"})];
        let before = l.each_ref().map(|b| ask(b).1["hits"]["hits"].clone());
        assert_ne!(ids_of(&before[0]), ids_of(&before[1]));
        t.ok("POST", "/a/_forcemerge?max_num_segments=1", Value::Null);
        assert_eq!(before, l.each_ref().map(|b| ask(b).1["hits"]["hits"].clone()));
        for (b, wrong) in [
            (json!({"seed": 5, "field": "none"}), "Field [none] is not mapped"),
            (json!({"seed": 5, "field": "x"}), "Fielddata is disabled on [x]"),
            (json!({"seed": 5, "field": {"a": 1}}), "[random_score]"),
            (json!({"seed": 1.5, "field": "n"}), "not 'VALUE_NUMBER'"),
            (json!({"seed": true, "field": "n"}), "not 'VALUE_BOOLEAN'"),
        ] {
            let (st, r) = ask(&b);
            assert!(st == 400 && r.to_string().contains(wrong), "{b}: {st} {r}");
        }
        for b in
            [json!({}), json!({"seed": 5}), json!({"field": "none"}), json!({"seed": null, "field": null})]
        {
            assert_eq!(ask(&b).0, 200, "{b}");
        }
        // Nothing is mapped where nothing is.
        let q = json!({"query": {"function_score": {"random_score": {"seed": 5, "field": "none"}}}});
        t.ok("POST", "/empty/_search", q);
    });
}

fn ids_of(l: &Value) -> Vec<&str> {
    l.as_array().unwrap().iter().map(|h| h["_id"].as_str().unwrap()).collect()
}

/// Answers that need too much memory are refused, and nothing of that stays.
#[test]
fn answers_have_a_limit() {
    fn few(c: &mut pudu::config::Config) {
        c.storage.search_memory_mb = 1;
    }
    let d = dir();
    let mut c = config(&d);
    few(&mut c);
    let alone = T::with(c, d);
    let nodes = Nodes::with(3, |c| {
        two(c);
        few(c);
    });
    for t in [&alone, &nodes[2]] {
        let long = "word ".repeat(2000);
        send(t, "l", (0..200).map(|n| (n.to_string(), json!({"n": n, "t": long, "k": n % 2}))));
        let ids: Vec<String> = (0..200).map(|n| n.to_string()).collect();
        let top = |n: usize| json!({"size": 0, "aggs": {"a": {"terms": {"field": "k"}, "aggs": {"h": {"top_hits": {"size": n}}}}}});
        let deep = json!({"size": 200, "_source": false, "explain": true, "query": {"bool": {"should":
            (0..100).map(|n| json!({"range": {"n": {"gte": n, "boost": 2}}})).collect::<Vec<_>>()}}});
        for _ in 0..3 {
            let refused = |path: &str, b: Value| {
                let (st, r) = t.req("POST", path, b);
                assert_eq!(
                    (st, &r["error"]["type"]),
                    (429, &json!("circuit_breaking_exception")),
                    "{path}: {r}"
                );
            };
            refused("/l/_search", json!({"size": 200}));
            refused("/l/_search?scroll=1m", json!({"size": 200}));
            refused("/l/_search", top(100));
            refused("/l/_search", deep.clone());
            refused("/l/_mget", json!({"ids": ids}));
            refused("/l/_mtermvectors", json!({"ids": ids[..20], "parameters": {"fields": ["t"]}}));
            // The answer is short, but all places of the words are in memory.
            let many = json!({"doc": {"t": "word ".repeat(100_000)}, "fields": ["t"], "offsets": false, "positions": false});
            refused("/l/_termvectors", many);
            refused(
                "/l/_search",
                json!({"size": 2, "collapse": {"field": "k", "inner_hits": {"name": "i", "size": 80}}}),
            );
            assert_eq!(hits(&t.ok("POST", "/l/_search", json!({"size": 60}))).len(), 60);
            assert_eq!(hits(&t.ok("POST", "/l/_search", json!({"size": 200, "_source": "n"}))).len(), 200);
            let r = t.ok("POST", "/l/_search", top(20));
            assert_eq!(hits(&r["aggregations"]["a"]["buckets"][0]["h"]).len(), 20);
            assert_eq!(
                t.ok("POST", "/l/_mget", json!({"ids": ids[..50]}))["docs"].as_array().unwrap().len(),
                50
            );
            let r = t.ok("GET", "/l/_termvectors/1?fields=t", Value::Null);
            assert_eq!(r["term_vectors"]["t"]["terms"]["word"]["term_freq"], 2000);
            let one = "{}\n{\"size\": 60}\n";
            let r = t.ok("POST", "/l/_msearch", json!(one.repeat(3)));
            let l: Vec<&Value> = r["responses"].as_array().unwrap().iter().map(|r| &r["status"]).collect();
            assert_eq!(json!(l), json!([200, 429, 429]));
        }
        let (l, _) = scroll(t, "l", json!({"size": 50, "sort": ["_doc"]}));
        assert_eq!(l.len(), 200);
    }
}
