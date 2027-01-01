//! Searches with `profile`.

mod common;

use std::collections::BTreeSet;

use common::nodes::Nodes;
use common::who::*;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

const WORDS: [&str; 5] = ["red", "blue", "green", "fox", "dog"];

/// Random numbers that are the same every time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn of<V: Clone>(&mut self, l: &[V]) -> V {
        l[self.below(l.len())].clone()
    }

    fn words(&mut self, n: usize) -> String {
        (0..n).map(|_| self.of(&WORDS)).collect::<Vec<_>>().join(" ")
    }

    /// A query without others inside of it.
    fn leaf(&mut self) -> Value {
        let (w, n) = (self.of(&WORDS), self.below(3) + 1);
        match self.below(20) {
            0 => json!({"term": {"k": {"value": self.of(&["a", "b"]), "boost": 2}}}),
            1 => json!({"match": {"t": self.words(n)}}),
            2 => json!({"match": {"t": {"query": self.words(3), "minimum_should_match": 2}}}),
            3 => json!({"range": {"n": {"gte": self.below(60), "lt": 90}}}),
            4 => json!({"exists": {"field": self.of(&["k", "t", "n", "l.a"])}}),
            5 => json!({"prefix": {"t": &w[..2]}}),
            6 => json!({"wildcard": {"t": "*e*"}}),
            7 => json!({"terms": {"k": ["a", "c"]}}),
            8 => json!({"terms": {"n": [1, 2, 3, 40]}}),
            9 => json!({"ids": {"values": ["1", "2", "50"]}}),
            10 => json!({"match_phrase": {"t": {"query": self.words(2), "slop": 1}}}),
            11 => json!({"match_all": {}}),
            12 => json!({"match_none": {}}),
            13 => json!({"fuzzy": {"t": "reb"}}),
            14 => json!({"intervals": {"t": {"match": {"query": self.words(2), "max_gaps": 2}}}}),
            15 => {
                json!({"span_near": {"clauses": [{"span_term": {"t": w}}, {"span_term": {"t": "fox"}}], "slop": 3}})
            }
            16 => {
                json!({"multi_match": {"query": self.words(2), "fields": ["t", "u^2"], "type": "most_fields"}})
            }
            17 => json!({"combined_fields": {"query": self.words(2), "fields": ["t", "u"]}}),
            18 => json!({"script": {"script": "doc['n'].value % 3 == 0"}}),
            _ => json!({"query_string": {"query": format!("t:{w} OR k:a")}}),
        }
    }

    fn query(&mut self, depth: usize) -> Value {
        if depth == 0 || self.below(3) == 0 {
            return self.leaf();
        }
        let q = self.query(depth - 1);
        match self.below(10) {
            0..=3 => {
                let mut b = json!({ self.of(&["must", "should"]): [q, self.query(depth - 1)] });
                for k in ["filter", "must_not", "should"] {
                    if self.below(3) == 0 {
                        b[k] = self.query(depth - 1);
                    }
                }
                json!({ "bool": b })
            }
            4 => json!({"constant_score": {"filter": q, "boost": 1.5}}),
            5 => json!({"dis_max": {"queries": [q, self.query(depth - 1)], "tie_breaker": 0.3}}),
            6 => json!({"boosting": {"positive": q, "negative": self.leaf(), "negative_boost": 0.5}}),
            7 => {
                let l = json!([{"filter": self.leaf(), "weight": 2}, {"field_value_factor": {"field": "n"}}]);
                json!({"function_score": {"query": q, "functions": l, "boost_mode": self.of(&["sum", "replace"])}})
            }
            8 => {
                json!({"script_score": {"query": q, "script": {"source": "_score + doc['n'].value", "params": {}}}})
            }
            _ => {
                let of = json!({"bool": {"should": [{"term": {"l.a": 1}}, {"match": {"l.w": "red fox"}}]}});
                let mut n = json!({"path": "l", "query": of, "ignore_unmapped": true});
                n["score_mode"] = json!(self.of(&["avg", "sum", "none"]));
                json!({"bool": {"_name": "x", "should": [{"nested": n}, q]}})
            }
        }
    }

    fn body(&mut self) -> Value {
        let mut b =
            json!({"query": self.query(3), "size": self.of(&[0, 1, 5, 12]), "track_total_hits": true});
        let aggs = [
            json!({"terms": {"field": "k"}, "aggs": {"m": {"avg": {"field": "n"}}, "h": {"top_hits": {"size": 1}}}}),
            json!({"histogram": {"field": "n", "interval": 20}, "aggs": {"c": {"cardinality": {"field": "k"}}}}),
            json!({"filter": {"match": {"t": "red"}}}),
            json!({"filters": {"filters": {"x": {"term": {"k": "a"}}, "y": {"range": {"n": {"gte": 30}}}}}}),
            json!({"global": {}, "aggs": {"c": {"value_count": {"field": "n"}}}}),
            json!({"nested": {"path": "l"}, "aggs": {"s": {"sum": {"field": "l.a"}}}}),
            json!({"composite": {"sources": [{"k": {"terms": {"field": "k"}}}]}}),
        ];
        let mut one = |k: &str, often: usize, v: Value| {
            if self.below(often) == 0 {
                b[k] = v;
            }
        };
        one("aggs", 3, json!({"one": aggs[0], "two": aggs[1]}));
        one("sort", 4, json!([{"n": "desc"}]));
        one("sort", 9, json!(["k", "_score"]));
        one("highlight", 4, json!({"fields": {"t": {}}}));
        one("fields", 6, json!(["n", "k"]));
        one("version", 6, json!(true));
        one("min_score", 9, json!(1));
        one("from", 9, json!(2));
        one("knn", 5, json!({"field": "v", "query_vector": [3, 4], "k": 6, "num_candidates": 30}));
        if self.below(6) == 0 {
            b["post_filter"] = self.query(1);
        }
        if self.below(4) == 0 {
            b["aggs"] = json!({"some": self.of(&aggs), "other": self.of(&aggs)});
        }
        if self.below(4) == 0 && b["size"] != 0 {
            if self.below(2) == 0 {
                b["collapse"] = json!({"field": "k", "inner_hits": {"name": "others", "size": 2}});
            } else if b.get("sort").is_none() {
                let again = json!({"rescore_query": self.query(1), "query_weight": 0.7});
                b["rescore"] = json!({"window_size": 9, "query": again});
            }
        }
        b
    }
}

fn docs(from: usize, n: usize, objects: bool) -> Vec<Value> {
    let mut d = Dice(7 + from as u64);
    let one = |n: usize| {
        let (words, k) = (1 + d.below(6), d.of(&["a", "b", "c"]));
        let mut o =
            json!({"n": n, "t": d.words(words), "u": d.words(2), "k": k, "v": [d.below(9), d.below(9)]});
        if objects {
            o["l"] = (0..d.below(3)).map(|_| json!({"a": d.below(3), "w": d.of(&WORDS)})).collect();
        }
        o
    };
    (from..from + n).map(one).collect()
}

/// Makes an index of several segments. With `objects`, it has a `nested` field.
fn fill(ask: &dyn Fn(&str, &str, Value) -> Value, index: &str, from: usize, objects: bool) {
    fill_with(ask, index, from, objects, &|_| {});
}

/// The same, with a change of its fields and of every document.
fn fill_with(
    ask: &dyn Fn(&str, &str, Value) -> Value,
    index: &str,
    from: usize,
    objects: bool,
    change: &dyn Fn(&mut Value),
) {
    let mut fields = json!({
        "t": {"type": "text"}, "u": {"type": "text"}, "k": {"type": "keyword"}, "n": {"type": "long"},
        "v": {"type": "dense_vector", "dims": 2, "similarity": "l2_norm"},
    });
    if objects {
        let inner = json!({"a": {"type": "long"}, "w": {"type": "text"}});
        fields["l"] = json!({"type": "nested", "properties": inner});
    }
    change(&mut fields);
    ask("PUT", &format!("/{index}"), json!({"mappings": {"properties": fields}}));
    let mut all = docs(from, 60, objects);
    all.iter_mut().for_each(change);
    for l in all.chunks(25) {
        let one = |d: &Value| format!("{{\"index\":{{\"_id\":\"{}\"}}}}\n{d}\n", d["n"]);
        let b: String = l.iter().map(one).collect();
        assert_eq!(ask("POST", &format!("/{index}/_bulk?refresh=true"), json!(b))["errors"], false);
    }
    ask("DELETE", &format!("/{index}/_doc/{}?refresh=true", from + 3), Value::Null);
}

/// What has to be the same, with a clock or without.
fn plain(mut v: Value) -> Value {
    let o = v.as_object_mut().unwrap();
    o.shift_remove("took");
    o.shift_remove("profile");
    if let Some(l) = v.pointer_mut("/_clusters/details").and_then(Value::as_object_mut) {
        l.values_mut().for_each(|c| c["took"] = json!(0));
    }
    v
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], |l| l)
}

fn text<'v>(v: &'v Value, k: &str) -> &'v str {
    v[k].as_str().unwrap_or_else(|| panic!("{k} {v}"))
}

/// Checks the numbers of a part and of those inside of it. Returns how many there are.
fn adds_up(p: &Value) -> usize {
    let b = p["breakdown"].as_object().unwrap_or_else(|| panic!("{p}"));
    let times = b.iter().filter(|(k, _)| !k.ends_with("_count") || *k == "count_weight");
    if p["type"] != "fetch" {
        assert_eq!(p["time_in_nanos"], times.map(|(_, v)| v.as_u64().unwrap()).sum::<u64>(), "{p}");
    }
    assert!(!text(p, "type").is_empty());
    1 + list(&p["children"]).iter().map(adds_up).sum::<usize>()
}

/// How many hits were shown in all places.
fn shown(r: &Value) -> u64 {
    let of = |s: &Value| s["fetch"]["breakdown"]["load_stored_fields_count"].as_u64();
    list(&r["profile"]["shards"]).iter().filter_map(of).sum()
}

/// A search that is made of several ones.
fn several() -> Value {
    let words = json!({"standard": {"query": {"match": {"t": "red"}}}});
    let near = json!({"knn": {"field": "v", "query_vector": [1, 2], "k": 30, "num_candidates": 30}});
    let rrf = json!({"rrf": {"retrievers": [words, near], "rank_window_size": 30}});
    json!({"profile": true, "retriever": rrf, "size": 25})
}

/// Checks that all of an answer fits together.
fn whole(b: &Value, r: &Value) {
    let shards = list(&r["profile"]["shards"]);
    let ids: BTreeSet<&str> = shards.iter().map(|s| text(s, "id")).collect();
    assert_eq!(ids.len(), shards.len(), "{r}");
    for s in shards {
        let (own, far) = (text(s, "index"), text(s, "cluster"));
        let index = if far == "(local)" { own.to_string() } else { format!("{far}:{own}") };
        assert_eq!(text(s, "id"), format!("[{}][{index}][{}]", text(s, "node_id"), s["shard_id"]));
        let [search] = list(&s["searches"]) else { panic!("{b} {s}") };
        assert!(!list(&search["query"]).is_empty(), "{b} {s}");
        list(&search["query"]).iter().for_each(|q| _ = adds_up(q));
        list(&s["aggregations"]).iter().for_each(|q| _ = adds_up(q));
        let names: BTreeSet<&str> = list(&s["aggregations"]).iter().map(|a| text(a, "description")).collect();
        let want = b["aggs"].as_object().into_iter().flatten().map(|a| a.0.as_str()).collect();
        assert_eq!(names, want, "{b} {s}");
        let collector = search["collector"][0]["children"].as_array().unwrap().last().unwrap();
        let of =
            text(collector, "name").strip_prefix("AggregatorCollector: [").and_then(|n| n.strip_suffix(']'));
        assert_eq!(of.into_iter().flat_map(|l| l.split(", ")).collect::<BTreeSet<_>>(), names, "{b} {s}");
        assert_eq!(s.get("dfs").is_some(), b.get("knn").is_some(), "{b}");
        for k in list(&s["dfs"]["knn"]) {
            list(&k["query"]).iter().for_each(|q| _ = adds_up(q));
        }
        if let Some(f) = s.get("fetch") {
            adds_up(f);
        }
    }
    // Those of whom it may not be told are missing.
    if shards.len() as u64 == r["_shards"]["total"] {
        let shown = shown(r);
        let hits = list(&r["hits"]["hits"]).len() as u64;
        // Places that are not asked together show their own best hits, and not all of these are the best of all.
        assert!(shown == hits || shown > hits && shards.len() > 1, "{shown} {b} {r}");
    }
}

/// Asks random questions with and without a clock. `places` is how many have to be there.
fn nothing_else(ask: &dyn Fn(Value) -> Value, seed: u64, n: usize, places: usize) {
    let mut d = Dice(seed);
    for _ in 0..n {
        let b = d.body();
        let with = |k: &str| {
            let mut b = b.clone();
            b[k] = json!(true);
            ask(b)
        };
        let (r, p) = (ask(b.clone()), with("profile"));
        assert!(r.get("profile").is_none());
        whole(&b, &p);
        assert_eq!(list(&p["profile"]["shards"]).len(), places, "{b}");
        assert_eq!(plain(p), plain(r.clone()), "{b}");
        // Those who ask for the reasons also find the same.
        let mut e = with("explain");
        for h in e["hits"]["hits"].as_array_mut().unwrap() {
            let h = h.as_object_mut().unwrap();
            h.retain(|k, _| !["_explanation", "_shard", "_node"].contains(&k.as_str()));
        }
        if b.get("collapse").is_none() && b.get("aggs").is_none() {
            assert_eq!(plain(e), plain(r), "{b}");
        }
    }
}

#[test]
fn what_it_looks_like() {
    let t = T::new();
    fill(&|m, p, b| t.ok(m, p, b), "i", 0, true);
    let find = |b: Value| t.ok("POST", "/i/_search", b);
    let must = json!({"match": {"t": {"query": "red fox", "boost": 2}}});
    let q = json!({"bool": {"must": must, "filter": {"range": {"n": {"gte": 3, "lt": 40}}}, "must_not": {"term": {"k": "a"}}}});
    let aggs = json!({"ks": {"terms": {"field": "k"}, "aggs": {"m": {"max": {"field": "n"}}}}, "h": {"histogram": {"field": "n", "interval": 10}}});
    let b = json!({"profile": true, "size": 3, "query": q, "aggs": aggs, "highlight": {"fields": {"t": {}}}, "version": true});
    let r = find(b.clone());
    whole(&b, &r);
    let keys: Vec<&str> = r.as_object().unwrap().keys().map(String::as_str).collect();
    assert_eq!(keys, ["took", "timed_out", "_shards", "hits", "aggregations", "profile"]);
    let [s] = list(&r["profile"]["shards"]) else { panic!("{r}") };
    let keys: Vec<&str> = s.as_object().unwrap().keys().map(String::as_str).collect();
    let all = ["id", "node_id", "shard_id", "index", "cluster", "searches", "aggregations", "fetch"];
    assert_eq!(keys, all);
    assert!(t.ok("GET", "/_nodes", Value::Null)["nodes"].get(text(s, "node_id")).is_some());
    assert_eq!((&s["shard_id"], &s["index"], &s["cluster"]), (&json!(0), &json!("i"), &json!("(local)")));

    // The queries, and how often each of them did something.
    fn tree(l: &Value) -> Vec<Value> {
        let one = |q: &Value| json!([q["type"], q["description"], tree(&q["children"])]);
        list(l).iter().map(one).collect()
    }
    let search = &s["searches"][0];
    let words = json!([["TermQuery", "t:red", []], ["TermQuery", "t:fox", []]]);
    let must = json!(["BoostQuery", "(t:red t:fox)^2.0", words]);
    let parts = json!([must, ["PointRangeQuery", "n:[3 TO 39]", []], ["TermQuery", "k:a", []]]);
    let own = "+(t:red t:fox)^2.0 -k:a #n:[3 TO 39]";
    let want = json!([[
        "BooleanQuery",
        format!("+({own}) -_nested_path:*"),
        [["BooleanQuery", own, parts], ["TermQuery", "_nested_path:*", []]]
    ]]);
    assert_eq!(json!(tree(&search["query"])), want);
    let times = |k: &str| search["query"][0]["breakdown"][k].as_u64().unwrap();
    let (found, segments) = (r["hits"]["total"]["value"].as_u64().unwrap(), times("build_scorer_count"));
    assert!(found > 3 && segments >= 1, "{r}");
    // The one that was deleted gets a score as well.
    assert_eq!((times("score_count"), times("create_weight_count")), (found + 1, 1));
    assert!(times("next_doc_count") + times("advance_count") >= found);
    let mut steps: Vec<&str> =
        search["query"][0]["breakdown"].as_object().unwrap().keys().map(String::as_str).collect();
    steps.retain(|k| !k.ends_with("_count"));
    steps.sort_unstable();
    let all = "advance build_scorer compute_max_score count_weight create_weight match next_doc score \
               set_min_competitive_score shallow_advance";
    assert_eq!(steps.join(" "), all);

    // Also what is asked about the documents that others find.
    let trees = |q: Value| {
        let b = json!({"profile": true, "query": {"function_score": q}});
        json!(tree(&find(b)["profile"]["shards"][0]["searches"][0]["query"][0]["children"][0]["children"]))
    };
    let (red, dog) = (json!({"term": {"t": "red"}}), json!({"match_phrase": {"t": "dog fox"}}));
    let near = json!({"boosting": {"positive": red, "negative": dog, "negative_boost": 0.5}});
    let inner = json!([["TermQuery", "t:red", []], ["PhraseQuery", "t:\"dog fox\"", []]]);
    let own = "FunctionScoreQuery(t:red, scored by boost((t:\"dog fox\")^0.5))";
    let mine = json!([["FunctionScoreQuery", own, inner], ["TermQuery", "k:a", []]]);
    let f = json!([{"filter": {"term": {"k": "a"}}, "weight": 2}, {"weight": 3}]);
    assert_eq!(trees(json!({"query": near, "functions": f})), mine);

    // A second look at the best hits is a query of its own.
    let again = json!({"window_size": 3, "query": {"rescore_query": {"match_phrase": {"t": "dog fox"}}}});
    let twice = find(json!({"profile": true, "query": {"term": {"t": "red"}}, "rescore": again}));
    let l = tree(&twice["profile"]["shards"][0]["searches"][0]["query"]);
    assert_eq!((l.len(), &l[1][1]), (2, &json!("+t:\"dog fox\" -_nested_path:*")), "{twice}");

    // What collects.
    let named = |c: &Value| format!("{} {}", text(c, "name"), text(c, "reason"));
    let collectors = |r: &Value| {
        let c = &r["profile"]["shards"][0]["searches"][0]["collector"][0];
        assert_eq!(named(c), "QueryPhaseCollector search_query_phase");
        list(&c["children"]).iter().map(named).collect::<Vec<_>>()
    };
    let aggs = "AggregatorCollector: [ks, h] aggregation";
    assert_eq!(collectors(&r), ["SimpleTopScoreDocCollector search_top_hits", aggs]);
    for (b, name) in [
        (json!({"size": 0}), "PartialHitCountCollector search_count"),
        (json!({"sort": ["n"]}), "SimpleFieldCollector search_top_hits"),
        (json!({"collapse": {"field": "k"}}), "MultiCollector search_top_hits"),
    ] {
        let mut b = b;
        b["profile"] = json!("true");
        assert_eq!(collectors(&find(b)), [name]);
    }

    // The aggregations.
    let a = &s["aggregations"];
    let want = json!([
        ["GlobalOrdinalsStringTermsAggregator", "ks", [["MaxAggregator", "m", []]]],
        ["NumericHistogramAggregator", "h", []]
    ]);
    assert_eq!(json!(tree(a)), want);
    // Every segment has its own.
    let buckets = a[0]["debug"]["total_buckets"].as_u64().unwrap();
    assert!((2..=2 * segments).contains(&buckets), "{a}");
    for a in [&a[0], &a[0]["children"][0], &a[1]] {
        let times = |k: &str| a["breakdown"][k].as_u64().unwrap();
        assert_eq!((times("collect_count"), times("build_leaf_collector_count")), (found, segments));
        assert_eq!((times("build_aggregation_count"), times("post_collection_count")), (segments, segments));
    }

    // The hits that are shown.
    let f = &s["fetch"];
    assert_eq!((&f["type"], &f["breakdown"]["load_stored_fields_count"]), (&json!("fetch"), &json!(3)));
    let phases =
        |f: &Value| list(&f["children"]).iter().map(|c| text(c, "type").into()).collect::<Vec<String>>();
    let own =
        ["FetchFieldsPhase", "FetchSourcePhase", "FetchVersionPhase", "HighlightPhase", "StoredFieldsPhase"];
    assert_eq!(phases(f), own);
    assert!(list(&f["children"]).iter().all(|c| c["breakdown"]["process_count"] == 3));
    let deep = json!({"nested": {"path": "l", "query": {"match_all": {}}, "inner_hits": {}, "_name": "x"}});
    let r = find(
        json!({"profile": true, "query": deep, "_source": false, "explain": true, "seq_no_primary_term": true}),
    );
    let own = [
        "ExplainPhase",
        "FetchFieldsPhase",
        "InnerHitsPhase",
        "MatchedQueriesPhase",
        "SeqNoPrimaryTermPhase",
        "StoredFieldsPhase",
    ];
    assert_eq!(phases(&r["profile"]["shards"][0]["fetch"]), own);
    // What comes from the columns is a phase of its own, and that is also where the groups have their values from.
    for columns in [json!({"docvalue_fields": ["n"]}), json!({"collapse": {"field": "k"}})] {
        let mut b = json!({"profile": true, "size": 2, "_source": false});
        b.as_object_mut().unwrap().extend(columns.as_object().unwrap().clone());
        let own = ["FetchDocValuesPhase", "FetchFieldsPhase", "StoredFieldsPhase"];
        assert_eq!(phases(&find(b)["profile"]["shards"][0]["fetch"]), own);
    }
    assert!(find(json!({"size": 0, "profile": true}))["profile"]["shards"][0].get("fetch").is_none());

    // The closest vectors.
    let near = json!({"field": "v", "query_vector": [1, 2], "k": 4, "num_candidates": 20, "filter": {"term": {"k": "a"}}});
    let b = json!({"profile": true, "knn": near});
    let r = find(b.clone());
    whole(&b, &r);
    let [k] = list(&r["profile"]["shards"][0]["dfs"]["knn"]) else { panic!("{r}") };
    let part = json!([["KnnFloatVectorQuery", "KnnFloatVectorQuery:v[4]", [["TermQuery", "k:a", []]]]]);
    assert_eq!(json!(tree(&k["query"])), part);
    let compared = k["vector_operations_count"].as_u64().unwrap();
    let all = t.ok("POST", "/i/_count", json!({"query": {"term": {"k": "a"}}}))["count"].as_u64().unwrap();
    assert_eq!(compared, all, "{k}");
    assert_eq!(k["query"][0]["breakdown"]["score_count"], compared);
    assert_eq!(k["collector"][0]["name"], "SimpleTopScoreDocCollector");
}

#[test]
fn nothing_else_changes() {
    let t = T::new();
    let ok = |m: &str, p: &str, b: Value| t.ok(m, p, b);
    fill(&ok, "i1", 0, true);
    fill(&ok, "i2", 60, false);
    nothing_else(&|b| t.ok("POST", "/i1/_search", b), 1, 120, 1);
    nothing_else(&|b| t.ok("POST", "/i2/_search", b), 2, 80, 1);
    nothing_else(&|b| t.ok("POST", "/i*/_search", b), 3, 80, 2);

    // A script is only asked about documents that all others want. Here it fails for the rest.
    let lines = (0..30).map(|n| match n {
        20 => json!({"k": "b", "q": 5}),
        _ => json!({"k": "a"}),
    });
    let b: String = lines.map(|d| format!("{{\"index\":{{}}}}\n{d}\n")).collect();
    ok("PUT", "/few", json!({"mappings": {"properties": {"k": {"type": "keyword"}, "q": {"type": "long"}}}}));
    assert_eq!(ok("POST", "/few/_bulk?refresh=true", json!(b))["errors"], false);
    let script = json!({"script": {"script": "doc['q'].value > 3"}});
    assert_ne!(t.req("POST", "/few/_search", json!({ "query": script })).0, 200);
    for how in ["filter", "must"] {
        let q = json!({"bool": {"must": [{"term": {"k": "b"}}], how: [{"term": {"k": "b"}}, script]}});
        for profile in [false, true] {
            let r = ok("POST", "/few/_search", json!({"query": q, "profile": profile}));
            assert_eq!(r["hits"]["total"]["value"], 1, "{r}");
        }
    }
}

fn divided(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, divided);
    let ok = |m: &str, p: &str, b: Value| l[0].ok(m, p, b);
    fill(&ok, "i1", 0, true);
    fill(&ok, "i2", 60, false);
    let r = l[0].ok("POST", "/i*/_search", json!({"profile": true, "size": 100}));
    let places = list(&r["profile"]["shards"]).len();
    assert!(places > 2 && places as u64 == r["_shards"]["total"], "{r}");
    let nodes = list(&r["profile"]["shards"]).iter().map(|s| text(s, "node_id"));
    assert!(nodes.collect::<BTreeSet<_>>().len() > 1, "{r}");
    for i in 0..3 {
        let r = l[i].ok("POST", "/i*/_search", several());
        assert_eq!((shown(&r), list(&r["hits"]["hits"]).len()), (25, 25), "{r}");
        let all = list(&r["profile"]["shards"]);
        assert!(all.len() == places && all.iter().all(|s| list(&s["searches"]).len() >= 2), "{r}");
        nothing_else(&|b| l[i].ok("POST", "/i*/_search", b), 10 + i as u64, 25, places);
    }

    // Other nodes do not say either how long something takes where not everything may be seen.
    let part = json!({"add": {"index": "i1", "alias": "part", "filter": {"term": {"k": "b"}}}});
    l[0].ok("POST", "/_aliases", json!({"actions": [part]}));
    wait("the alias", || (0..3).all(|i| l[i].req("GET", "/_alias/part", Value::Null).0 == 200));
    for i in 0..3 {
        let r = l[i].ok("POST", "/part,i2/_search", several());
        let all = list(&r["profile"]["shards"]);
        assert!(!all.is_empty() && all.len() < places && all.iter().all(|s| s["index"] == "i2"), "{r}");
        assert!(list(&r["hits"]["hits"]).iter().any(|h| h["_index"] == "i1"), "{r}");
        nothing_else(&|b| l[i].ok("POST", "/part,i2/_search", b), 30 + i as u64, 8, all.len());
        nothing_else(&|b| l[i].ok("POST", "/part/_search", b), 40 + i as u64, 5, 0);
    }
}

#[test]
fn with_other_clusters() {
    let l = Nodes::with(2, divided);
    let far = &l[0];
    fill(&|m, p, b| far.ok(m, p, b), "i1", 0, true);
    let places = list(&far.ok("POST", "/i1/_search", json!({"profile": true}))["profile"]["shards"]).len();
    assert!(places > 1);
    let d = dir();
    // One that is a single node, where nothing is divided.
    let lone = T::new();
    fill(&|m, p, b| lone.ok(m, p, b), "i3", 0, true);
    let toml = format!(
        "[remote.far]\nurl = \"http://{}\"\n[remote.lone]\nurl = \"http://{}\"\n",
        far.addr, lone.addr
    );
    let cfg = Config { remote: toml::from_str::<Config>(&toml).unwrap().remote, ..config(&d) };
    let t = T::with(cfg, d);
    fill(&|m, p, b| t.ok(m, p, b), "i1", 60, true);
    nothing_else(&|b| t.ok("POST", "/i1,far:i1/_search", b), 5, 30, places + 1);
    nothing_else(&|b| t.ok("POST", "/far:i1/_search", b), 6, 15, places);
    let r = t.ok("POST", "/*:i1,i1/_search", json!({"profile": true}));
    let of = |k: &str| list(&r["profile"]["shards"]).iter().map(|s| text(s, k)).collect::<BTreeSet<_>>();
    assert_eq!(of("cluster"), BTreeSet::from(["(local)", "far"]));
    assert_eq!(of("index"), BTreeSet::from(["i1"]));
    assert!(of("node_id").len() > 1);
    let r = t.ok("POST", "/i1,far:i1/_search", several());
    assert_eq!((shown(&r), list(&r["profile"]["shards"]).len()), (25, places + 1), "{r}");
    // Each part shows its own hits, wherever it is, and says how long that took. Of a few hits all are shown right
    // away, of many only those that are wanted.
    let few = json!({"range": {"n": {"gte": 20, "lt": 40}}});
    for path in ["/i1,far:i1,lone:i3/_search", "/far:i1,lone:i3/_search"] {
        for (query, size) in [(&few, 20), (&json!({"match_all": {}}), 200)] {
            let r = t.ok("POST", path, json!({"profile": true, "query": query, "size": size}));
            let far = list(&r["profile"]["shards"]).iter().filter(|s| s["cluster"] != "(local)");
            let l: Vec<_> = far.map(|s| s["fetch"]["time_in_nanos"].as_u64() > Some(0)).collect();
            assert_eq!(l, vec![true; places + 1], "{path} {size}: {r}");
        }
    }

    let part = json!({"add": {"index": "i1", "alias": "part", "filter": {"term": {"k": "b"}}}});
    far.ok("POST", "/_aliases", json!({"actions": [part]}));
    nothing_else(&|b| t.ok("POST", "/i1,far:part/_search", b), 7, 10, 1);
    let r = t.ok("POST", "/i1,far:part/_search", several());
    assert_eq!(list(&r["profile"]["shards"]).len(), 1, "{r}");
}

/// Leaves out how long something took.
fn timeless(mut v: Value) -> Value {
    fn clean(v: &mut Value) {
        match v {
            Value::Object(o) => {
                for k in ["time_in_nanos", "rewrite_time", "took"] {
                    o.remove(k);
                }
                if let Some(Value::Object(b)) = o.get_mut("breakdown") {
                    b.retain(|k, _| k.ends_with("_count"));
                }
                o.values_mut().for_each(clean);
            }
            Value::Array(l) => l.iter_mut().for_each(clean),
            _ => {}
        }
    }
    clean(&mut v);
    v
}

#[test]
fn for_those_who_do_not_see_everything() {
    let t = server(|_| {});
    let root = of(&t, "root");
    let ok = |m: &str, p: &str, b: Value| root.ok(m, p, b);
    fill(&ok, "i1", 0, true);
    fill(&ok, "i2", 60, false);
    fill(&ok, "i3", 0, true);
    // The same documents as in `i2`, but these never had what is hidden there.
    fill_with(&ok, "i4", 60, false, &|d| _ = d.as_object_mut().unwrap().remove("u"));
    add(
        &t,
        "ann",
        json!({"indices": [
            {"names": ["i1"], "privileges": ["read"], "query": {"term": {"k": "b"}}},
            {"names": ["i2"], "privileges": ["read"], "field_security": {"grant": ["*"], "except": ["u"]}},
            {"names": ["i3"], "privileges": ["read"], "field_security": {"grant": ["*"], "except": ["l"]}},
            {"names": ["i4"], "privileges": ["read"]},
        ]}),
    );
    let ann = of(&t, "ann");
    // How long it takes, and how often something is done, would say what there is that may not be seen. Hidden objects
    // are documents as well.
    nothing_else(&|b| ann.ok("POST", "/i1/_search", b), 20, 20, 0);
    nothing_else(&|b| ann.ok("POST", "/i3/_search", b), 21, 20, 0);
    nothing_else(&|b| ann.ok("POST", "/i1,i2,i3/_search", b), 22, 20, 1);
    let prefix = json!({"prefix": {"u": "re"}});
    let r = ann.ok("POST", "/i1,i2/_search", json!({"profile": true, "query": prefix}));
    let [s] = list(&r["profile"]["shards"]) else { panic!("{r}") };
    assert_eq!((&s["index"], &r["hits"]["total"]["value"]), (&json!("i2"), &json!(8)), "{r}");
    assert!(list(&r["hits"]["hits"]).iter().all(|h| h["_index"] == "i1"), "{r}");

    // What is measured knows nothing about hidden fields.
    let (mut d, mut more) = (Dice(23), 0);
    for _ in 0..60 {
        let mut b = d.body();
        b["profile"] = json!(true);
        let ask = |who: &As, i: &str| {
            let r = who.ok("POST", &format!("/{i}/_search"), b.clone()).to_string().replace("i4", "i2");
            timeless(serde_json::from_str(&r).unwrap())["profile"].take()
        };
        let want = ask(&ann, "i4");
        assert_eq!(ask(&ann, "i2"), want, "{b}");
        more += usize::from(ask(&root, "i2") != want);
    }
    assert!(more > 5, "{more}");
}

#[test]
fn where_it_can_be_asked_for() {
    let t = T::new();
    fill(&|m, p, b| t.ok(m, p, b), "i", 0, false);
    let of = |r: &Value| r.get("profile").map(|p| list(&p["shards"]).len());
    for (v, want) in [
        (json!(false), None),
        (json!("false"), None),
        (json!(""), None),
        (json!("true"), Some(1)),
        (json!(true), Some(1)),
    ] {
        assert_eq!(of(&t.ok("POST", "/i/_search", json!({ "profile": v }))), want, "{v}");
    }
    for (v, kind, why) in [
        (
            json!("x"),
            "illegal_argument_exception",
            "Failed to parse value [x] as only [true] or [false] are allowed.",
        ),
        (
            json!(1),
            "x_content_parse_exception",
            "Failed to parse: Current token (VALUE_NUMBER_INT) not of boolean type",
        ),
        (json!(null), "parsing_exception", "Unknown key for a VALUE_NULL in [profile]."),
        (json!([]), "parsing_exception", "Unknown key for a START_ARRAY in [profile]."),
    ] {
        let (st, r) = t.req("POST", "/i/_search", json!({ "profile": v }));
        assert_eq!((st, text(&r["error"], "type")), (400, kind), "{r}");
        assert!(text(&r["error"], "reason").contains(why), "{r}");
    }

    // Nothing was searched.
    let suggest = json!({"s": {"text": "rex", "term": {"field": "t"}}});
    assert_eq!(of(&t.ok("POST", "/i/_search", json!({"profile": true, "suggest": suggest}))), None);
    assert_eq!(of(&t.ok("POST", "/none*/_search", json!({"profile": true}))), None);

    // Of a list that goes on, only the first page.
    let r = t.ok("POST", "/i/_search?scroll=1m", json!({"profile": true, "size": 5}));
    assert_eq!(of(&r), Some(1));
    let r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": r["_scroll_id"]}));
    assert_eq!((of(&r), list(&r["hits"]["hits"]).len()), (None, 5));
    let id = t.ok("POST", "/i/_pit?keep_alive=1m", Value::Null)["id"].clone();
    assert_eq!(of(&t.ok("POST", "/_search", json!({"profile": true, "pit": {"id": id}}))), Some(1));
    let all = "{\"index\":\"i\"}\n{\"profile\":true}\n{\"index\":\"i\"}\n{}\n";
    let r = t.ok("POST", "/_msearch", json!(all));
    assert_eq!(list(&r["responses"]).iter().map(of).collect::<Vec<_>>(), [Some(1), None]);
    let b = json!({"source": {"query": {"match_all": {}}}, "profile": true});
    assert_eq!(of(&t.ok("POST", "/i/_search/template", b)), Some(1));
    assert_eq!(
        of(&t.ok("POST", "/i/_async_search?wait_for_completion_timeout=9s", json!({"profile": true}))
            ["response"]),
        Some(1)
    );

    // Slow queries are only asked about what others found, or the division by zero would be an error.
    let slow = json!({"script": {"script": "60 / (doc['n'].value - 5) != 2"}});
    for q in [
        json!({"bool": {"filter": [slow, {"ids": {"values": ["50"]}}]}}),
        json!({"bool": {"must_not": slow, "filter": [{"range": {"n": {"gte": 34, "lt": 36}}}]}}),
        json!({"bool": {"should": [slow], "minimum_should_match": 1, "must": {"terms": {"n": [7, 35, 50]}}}}),
    ] {
        let b = json!({"query": q, "track_total_hits": true});
        let r = t.ok("POST", "/i/_search", b.clone());
        let p = t.ok("POST", "/i/_search", json!({"profile": true, "query": q, "track_total_hits": true}));
        assert_eq!(plain(p), plain(r), "{q}");
    }

    // All searches that a list is made of.
    let r = t.ok("POST", "/i/_search", several());
    let s = &r["profile"]["shards"][0];
    assert!(list(&s["searches"]).len() >= 2 && list(&s["dfs"]["knn"]).len() == 1, "{r}");
    assert_eq!((shown(&r), list(&r["hits"]["hits"]).len()), (25, 25), "{r}");

    // Stored queries are not taken apart.
    let fields = json!({
        "q": {"type": "percolator"}, "t": {"type": "text"},
        "v": {"type": "dense_vector", "dims": 2, "similarity": "l2_norm"},
    });
    t.ok("PUT", "/p", json!({"mappings": {"properties": fields}}));
    let stored = json!({"bool": {"must": [{"match": {"t": "red"}}]}});
    t.ok("PUT", "/p/_doc/1?refresh=true", json!({"q": stored, "v": [1, 2]}));
    let q = json!({"percolate": {"field": "q", "document": {"t": "red fox"}}});
    let r = t.ok("POST", "/p/_search", json!({"profile": true, "query": q}));
    assert_eq!(r["hits"]["total"]["value"], 1);
    let [p] = list(&r["profile"]["shards"][0]["searches"][0]["query"]) else { panic!("{r}") };
    assert_eq!((&p["type"], adds_up(p)), (&json!("PercolateQuery"), 1), "{p}");
    let near = json!({"field": "v", "query_vector": [1, 2], "k": 1, "num_candidates": 1, "filter": q});
    let r = t.ok("POST", "/p/_search", json!({"profile": true, "knn": near}));
    assert_eq!(r["hits"]["total"]["value"], 1);
    let [p] = list(&r["profile"]["shards"][0]["dfs"]["knn"][0]["query"]) else { panic!("{r}") };
    assert_eq!((&p["children"][0]["type"], adds_up(p)), (&json!("PercolateQuery"), 2), "{p}");
}

#[test]
fn an_index_that_cannot_do_it() {
    let l = Nodes::with(2, divided);
    without_it(&l[0]);
    without_it(&T::new());
}

fn without_it(t: &T) {
    fill(&|m, p, b| t.ok(m, p, b), "i1", 0, true);
    t.ok(
        "PUT",
        "/i2",
        json!({"mappings": {"properties": {"v": {"type": "text"}, "n": {"type": "keyword"}}}}),
    );
    t.ok("PUT", "/i2/_doc/1?refresh=true", json!({"n": "x"}));
    let mut partly = 0;
    for b in [
        json!({"query": {"term": {"k": "a"}}, "sort": [{"v": "asc"}]}),
        json!({"query": {"match": {"t": "fox"}}, "aggs": {"a": {"avg": {"field": "n"}}}}),
        json!({"knn": {"field": "v", "query_vector": [1, 2], "k": 4, "num_candidates": 20}}),
    ] {
        let mut asked = b.clone();
        asked["profile"] = json!(true);
        let (st, r) = t.req("POST", "/i*/_search", b.clone());
        let (again, p) = t.req("POST", "/i*/_search", asked);
        assert_eq!((again, plain(p.clone())), (st, plain(r.clone())), "{b}");
        if st == 200 {
            partly += 1;
            // It was asked again without the index that failed, and nothing is there twice.
            assert!(r["_shards"]["failed"].as_u64() > Some(0), "{b} {r}");
            whole(&b, &p);
            let shards = list(&p["profile"]["shards"]);
            assert!(!shards.is_empty() && shards.iter().all(|s| s["index"] == "i1"), "{b} {p}");
        }
    }
    assert!(partly > 1);
}
