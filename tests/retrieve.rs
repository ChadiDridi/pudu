//! Searches with a `retriever`.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::nodes::Nodes;
use common::who::*;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

/// The index of the example in the documentation of Elasticsearch for `rrf`.
fn example(t: &T) {
    t.ok(
        "PUT",
        "/ex",
        json!({"mappings": {"properties": {
            "text": {"type": "text"},
            "vector": {"type": "dense_vector", "dims": 1, "similarity": "l2_norm"},
            "integer": {"type": "integer"},
            "k": {"type": "keyword"},
            "deep": {"type": "nested", "properties": {"w": {"type": "keyword"}}},
        }}}),
    );
    for (id, d) in [
        (1, json!({"text": "rrf", "vector": [5], "integer": 1, "k": "a", "deep": [{"w": "x"}, {"w": "y"}]})),
        (2, json!({"text": "rrf rrf", "vector": [4], "integer": 2, "k": "a"})),
        (3, json!({"text": "rrf rrf rrf", "vector": [3], "integer": 1, "k": "b", "deep": [{"w": "x"}]})),
        (4, json!({"text": "rrf rrf rrf rrf", "integer": 2, "k": "b"})),
        (5, json!({"vector": [0], "integer": 1, "k": "c"})),
    ] {
        t.ok("PUT", &format!("/ex/_doc/{id}"), d);
    }
    t.ok("POST", "/ex/_refresh", Value::Null);
}

fn words() -> Value {
    json!({"standard": {"query": {"term": {"text": "rrf"}}}})
}

fn close(k: usize) -> Value {
    json!({"knn": {"field": "vector", "query_vector": [3], "k": k, "num_candidates": 5.max(k)}})
}

fn rrf(parts: Value, window: usize, constant: usize) -> Value {
    json!({"rrf": {"retrievers": parts, "rank_window_size": window, "rank_constant": constant}})
}

/// Ids and scores.
fn hits(v: &Value) -> Vec<(String, f32)> {
    let l = v["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{v}"));
    l.iter()
        .map(|h| (h["_id"].as_str().unwrap().into(), h["_score"].as_f64().unwrap_or(-1.0) as f32))
        .collect()
}

fn ids(v: &Value) -> Vec<String> {
    hits(v).into_iter().map(|h| h.0).collect()
}

fn with(mut b: Value, r: Value) -> Value {
    b["retriever"] = r;
    b
}

fn why(t: &T, path: &str, b: Value) -> String {
    let (st, v) = t.req("POST", path, b.clone());
    assert_eq!(st, 400, "{b}: {v}");
    v["error"]["reason"].as_str().unwrap().into()
}

#[test]
fn as_documented() {
    let t = T::new();
    example(&t);
    let find = |b: Value| t.ok("POST", "/ex/_search", b);
    let both = || rrf(json!([words(), close(5)]), 5, 1);
    let list = |l: &[(&str, f32)]| l.iter().map(|(i, s)| (i.to_string(), *s)).collect::<Vec<_>>();

    let aggs = json!({"ints": {"terms": {"field": "integer"}}});
    let r = find(with(json!({"size": 3, "aggs": aggs}), both()));
    assert_eq!(hits(&r), list(&[("3", 0.8333334), ("2", 0.5833334), ("4", 0.5)]));
    assert_eq!((&r["hits"]["total"]["value"], &r["hits"]["max_score"]), (&json!(5), &json!(0.8333334)));
    let b = &r["aggregations"]["ints"]["buckets"];
    assert_eq!(b, &json!([{"key": 1, "doc_count": 3}, {"key": 2, "doc_count": 2}]));
    // What came before retrievers.
    let old = json!({"size": 3, "aggs": aggs, "query": words()["standard"]["query"], "knn": close(5)["knn"],
        "rank": {"rrf": {"window_size": 5, "rank_constant": 1}}});
    assert_eq!(find(old)["hits"], r["hits"]);

    // The same list, page by page.
    let id = |n: i64| json!({"constant_score": {"filter": {"ids": {"values": [n.to_string()]}}, "boost": 1}});
    let in_order = |l: &[i64]| {
        let n = l.len() as i64;
        let one =
            |(i, d): (usize, &i64)| json!({"function_score": {"query": id(*d), "weight": n - i as i64}});
        json!({"standard": {"query": {"dis_max": {"queries": l.iter().enumerate().map(one).collect::<Vec<_>>()}}}})
    };
    let page = |window, from: usize, size: usize| {
        let r = rrf(json!([in_order(&[1, 2, 3, 4]), in_order(&[5, 4, 3, 1, 2])]), window, 1);
        ids(&find(with(json!({"from": from, "size": size}), r)))
    };
    assert_eq!(page(5, 0, 5), ["1", "4", "2", "3", "5"]);
    assert_eq!(page(5, 0, 2), ["1", "4"]);
    assert_eq!(page(5, 2, 2), ["2", "3"]);
    assert_eq!(page(5, 4, 2), ["5"]);
    assert_eq!(page(2, 0, 2), ["1", "5"]);
    assert!(page(2, 2, 2).is_empty());

    // All that was matched is counted, also what has no place.
    let r = find(with(json!({"size": 1, "aggs": aggs}), rrf(json!([words(), close(1)]), 1, 1)));
    assert_eq!((ids(&r), &r["hits"]["total"]["value"]), (vec!["3".to_string()], &json!(4)));
    let r = find(with(json!({"size": 0, "aggs": aggs}), both()));
    assert_eq!((hits(&r).len(), &r["aggregations"]["ints"]["buckets"]), (0, b));

    // Of each value, the best, with all others.
    let inner =
        json!([{"name": "all"}, {"name": "last", "size": 1, "sort": [{"integer": "asc"}], "from": 1}]);
    let r = find(with(json!({"size": 5, "collapse": {"field": "k", "inner_hits": inner}}), both()));
    assert_eq!(hits(&r), list(&[("3", 0.8333334), ("2", 0.5833334), ("5", 0.2)]));
    let of = |n: usize, name: &str| r["hits"]["hits"][n]["inner_hits"][name].clone();
    assert_eq!(hits(&of(0, "all")), list(&[("3", 0.8333334), ("4", 0.5)]));
    assert_eq!(hits(&of(1, "all")), list(&[("2", 0.5833334), ("1", 0.45)]));
    assert_eq!(hits(&of(2, "all")), list(&[("5", 0.2)]));
    assert_eq!(
        (ids(&of(1, "last")), &of(1, "last")["hits"]["total"]["value"]),
        (vec!["2".into()], &json!(2))
    );

    // Without a list, others in a group are not among the closest vectors, and so have no score.
    let r = find(with(json!({"collapse": {"field": "k", "inner_hits": {"name": "all"}}}), close(1)));
    let inner = &r["hits"]["hits"][0]["inner_hits"]["all"];
    assert_eq!((ids(&r), hits(inner)), (vec!["3".into()], list(&[("3", 0.0), ("4", 0.0)])));

    // What belongs to a hit comes from the queries.
    let deep = json!({"nested": {"path": "deep", "query": {"term": {"deep.w": "x"}}, "inner_hits": {}}});
    let parts = json!([words(), {"standard": {"query": deep}}, close(5)]);
    let more =
        json!({"size": 5, "highlight": {"fields": {"text": {}}}, "fields": ["integer"], "_source": ["k"]});
    let r = find(with(more, rrf(parts, 5, 1)));
    assert_eq!(ids(&r), ["3", "1", "2", "4", "5"]);
    let h = &r["hits"]["hits"][0];
    assert_eq!(h["highlight"]["text"], json!(["<em>rrf</em> <em>rrf</em> <em>rrf</em>"]));
    assert_eq!((&h["_source"], &h["fields"]), (&json!({"k": "b"}), &json!({"integer": [1]})));
    assert_eq!(h["inner_hits"]["deep"]["hits"]["total"]["value"], 1);
    assert_eq!(r["hits"]["hits"][4]["inner_hits"]["deep"]["hits"]["total"]["value"], 0);
}

#[test]
fn says_why() {
    let t = T::new();
    example(&t);
    let find = |b: Value| t.ok("POST", "/ex/_search", b);
    let mut named = words();
    named["standard"]["_name"] = json!("words");
    let r = find(with(json!({"size": 5, "explain": true}), rrf(json!([named, close(2)]), 5, 1)));
    let of = |n: usize| &r["hits"]["hits"][n]["_explanation"];
    let (two, four) = (of(0), of(2));
    assert_eq!(ids(&r), ["3", "2", "4", "1"]);
    assert_eq!(two["value"], 0.8333334);
    assert_eq!(two["description"], "rrf score: [0.8333334] computed for initial ranks [2, 1] with rankConstant: [1] as sum of [1 / (rank + rankConstant)] for each query");
    let d = &two["details"];
    assert_eq!((&d[0]["value"], &d[1]["value"]), (&json!(2), &json!(1)));
    assert_eq!(
        d[0]["description"],
        "rrf score: [0.33333334], for rank [2] in query [words] computed as [1 / (2 + 1)]"
    );
    assert_eq!(
        d[1]["description"],
        "rrf score: [0.5], for rank [1] in query at index [1] computed as [1 / (1 + 1)]"
    );
    let found = d[0]["details"][0]["description"].as_str().unwrap();
    assert!(found.starts_with("weight(text:rrf in"), "{found}");
    assert_eq!(d[1]["details"][0]["description"], "within top k documents");
    assert_eq!(four["details"][1]["description"], "rrf score: [0], not found in query at index [1]");
    assert_eq!(four["details"][1]["details"], json!([]));

    // A tree in a tree.
    let inner = rrf(json!([words(), close(5)]), 5, 1);
    let r = find(with(json!({"size": 1, "explain": true}), rrf(json!([inner, close(5)]), 5, 1)));
    let e = &r["hits"]["hits"][0]["_explanation"];
    assert_eq!((&e["value"], &e["details"][0]["details"][0]["value"]), (&json!(1.0), &json!(0.8333334)));
}

#[test]
fn what_does_not_go_together() {
    let t = T::new();
    example(&t);
    let both = || with(json!({}), rrf(json!([words(), close(5)]), 10, 1));
    let plus = |k: &str, v: Value| {
        let mut b = both();
        b[k] = v;
        b
    };
    let all = "Validation Failed: 1: ";
    assert_eq!(why(&t, "/ex/_search?scroll=1m", both()), format!("{all}cannot specify [rrf] and [scroll];"));
    let slice = json!({"id": 0, "max": 2});
    let id = t.ok("POST", "/ex/_pit?keep_alive=1m", Value::Null)["id"].clone();
    let mut b = plus("slice", slice);
    b["pit"] = json!({ "id": id });
    assert_eq!(why(&t, "/_search", b), format!("{all}cannot specify [rrf] and [slice];"));
    for (k, v) in [("sort", json!(["k"])), ("search_after", json!([1])), ("knn", close(1)["knn"].clone())] {
        let m = format!("{all}cannot specify [retriever] and [{k}];");
        assert_eq!(why(&t, "/ex/_search", plus(k, v)), m);
    }
    let m = format!("{all}cannot specify [retriever] and [query];");
    assert_eq!(why(&t, "/ex/_search?q=rrf", both()), m);
    assert_eq!(why(&t, "/ex/_count", both()), "request does not support [retriever]");
    // It is not a part of other things.
    let aggs = json!({"aggs": {"a": {"top_hits": {"retriever": words()}}}});
    assert!(why(&t, "/ex/_search", aggs).contains("[retriever]"));

    // Ordinary searches for vectors are checked in the same way.
    let knn = |more: Value| {
        let mut b = close(2);
        more.as_object().unwrap().iter().for_each(|(k, v)| b["knn"][k] = v.clone());
        b
    };
    for (more, m) in [
        (json!({"k": 0}), "[k] must be greater than 0"),
        (json!({"k": 6}), "[num_candidates] cannot be less than [k]"),
        (json!({"num_candidates": 10001}), "[num_candidates] cannot exceed [10000]"),
        (json!({"foo": 1}), "[knn] unknown field [foo]"),
        (json!({"field": 1}), "[knn] field doesn't support values of type: VALUE_NUMBER"),
        (json!({"query_vector": [1, 2]}), "failed to create query: The query vector has a different number of dimensions [2] than the document vectors [1]."),
    ] {
        assert_eq!(why(&t, "/ex/_search", knn(more.clone())), m);
        let r = json!({ "retriever": knn(more.clone()) });
        assert_eq!(why(&t, "/ex/_search", r), m, "{more}");
    }
    assert_eq!(ids(&t.ok("POST", "/ex/_search", knn(json!({"query_vector": 3, "k": "1"})))), ["3"]);
}

#[test]
fn wherever_a_search_can_be() {
    let t = T::new();
    example(&t);
    let all = |r: Value| with(json!({"size": 2}), r);
    let both = || rrf(json!([words(), close(5)]), 5, 1);
    let found = ["3", "2"];
    let lines = format!("{{}}\n{}\n{{}}\n{}\n", all(both()), all(words()));
    let r = t.ok("POST", "/ex/_msearch", json!(lines));
    assert_eq!(
        (ids(&r["responses"][0]), ids(&r["responses"][1])),
        (found.map(Into::into).to_vec(), vec!["4".into(), "3".into()])
    );
    let r = t.ok("POST", "/ex/_search/template", json!({"source": all(both()), "params": {}}));
    assert_eq!(ids(&r), found);
    let r = t.ok("POST", "/_render/template", json!({"source": all(both())}));
    assert_eq!(r["template_output"], all(both()));
    let r = t.ok("POST", "/ex/_async_search", all(both()));
    assert_eq!(ids(&r["response"]), found);
    let id = t.ok("POST", "/ex/_pit?keep_alive=1m", Value::Null)["id"].clone();
    t.ok("PUT", "/ex/_doc/9?refresh=true", json!({"text": "rrf rrf rrf rrf rrf", "vector": [3]}));
    let mut b = all(both());
    b["pit"] = json!({ "id": id });
    assert_eq!(ids(&t.ok("POST", "/_search", b)), found);
    assert_eq!(ids(&t.ok("POST", "/ex/_search", all(both()))), ["9", "3"]);

    // One that is an ordinary search can also do what those can.
    let mut sorted = words();
    sorted["standard"]["sort"] = json!([{"integer": "desc"}, {"k": "asc"}]);
    for (r, want) in [(sorted, vec!["2", "4", "1", "3", "9"]), (close(4), vec!["3", "9", "2", "1"])] {
        let mut r = t.ok("POST", "/ex/_search?scroll=1m", all(r));
        let mut seen = vec![];
        while !hits(&r).is_empty() {
            seen.extend(ids(&r));
            r = t.ok("POST", "/_search/scroll", json!({"scroll": "1m", "scroll_id": r["_scroll_id"]}));
        }
        assert_eq!(seen, want);
    }
    // What is looked up is looked up in all parts.
    let stored = json!({"terms": {"text": {"index": "ex", "id": "3", "path": "text"}}});
    t.ok("PUT", "/_scripts/one", json!({"script": {"lang": "painless", "source": "doc['integer'].value"}}));
    let script =
        json!({"script_score": {"query": {"exists": {"field": "integer"}}, "script": {"id": "one"}}});
    let parts = json!([{"standard": {"query": stored}}, {"standard": {"query": script}}]);
    let r = t.ok("POST", "/ex/_search", all(rrf(parts, 5, 1)));
    assert_eq!((ids(&r), &r["hits"]["total"]["value"]), (vec!["2".into(), "4".into()], &json!(5)));
}

#[test]
fn what_is_said_for_all_parts() {
    let t = T::new();
    example(&t);
    t.ok("PUT", "/ex-2/_doc/7?refresh=true", json!({"text": "rrf and some more words", "integer": 40}));
    let twice = json!({"twice": {"type": "long", "script": "emit(doc['integer'].value * 2)"}});
    let by = |q: Value, sort: Value| json!({"standard": {"query": q, "sort": sort}});
    let parts = json!([
        by(json!({"range": {"twice": {"gte": 4}}}), json!([{"twice": "desc"}])),
        by(json!({"term": {"twice": 2}}), json!(["k"])),
    ]);
    let b = with(json!({"size": 3, "runtime_mappings": twice, "fields": ["twice"]}), rrf(parts, 9, 1));
    let r = t.ok("POST", "/ex*/_search", b);
    assert_eq!((&r["hits"]["total"]["value"], &r["_shards"]["failed"]), (&json!(6), &json!(0)), "{r}");
    // The first of both lists. Of equals, those in the first index come first.
    assert_eq!(ids(&r), ["1", "7", "2"]);
    assert_eq!(r["hits"]["hits"][1]["fields"]["twice"], json!([80]));

    // Indices count more in the lists, and not again in what is made of them.
    let find = |boost: Value| {
        let b = json!({"size": 2, "indices_boost": boost, "min_score": 0.4});
        hits(&t.ok("POST", "/ex*/_search", with(b, rrf(json!([words(), words()]), 9, 3))))
    };
    assert_eq!(find(json!([{"ex": 90}])), [("4".to_string(), 0.5), ("3".to_string(), 0.4)]);
    assert_eq!(find(json!([{"ex-2": 90}])), [("7".to_string(), 0.5), ("4".to_string(), 0.4)]);
}

/// Numbers that are the same each time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % n
    }

    fn of<'v>(&mut self, l: &[&'v str]) -> &'v str {
        l[self.below(l.len())]
    }

    fn query(&mut self) -> Value {
        match self.below(5) {
            0 => json!({"match": {"text": format!("{} {}", self.of(&WORDS), self.of(&WORDS))}}),
            1 => json!({"term": {"k": self.of(&["a", "b", "c"])}}),
            2 => json!({"range": {"n": {"gte": self.below(60)}}}),
            3 => {
                json!({"function_score": {"query": {"match": {"text": self.of(&WORDS)}}, "field_value_factor": {"field": "n"}}})
            }
            _ => {
                json!({"bool": {"must": [{"match": {"text": self.of(&WORDS)}}], "must_not": [{"term": {"k": self.of(&["a", "b"])}}]}})
            }
        }
    }

    fn leaf(&mut self) -> Value {
        let mut o = json!({});
        if self.below(3) == 0 {
            o["filter"] = self.query();
        }
        if self.below(2) == 0 {
            let k = 1 + self.below(25);
            o["field"] = json!("vector");
            o["query_vector"] = json!([self.below(9), self.below(9)]);
            o["k"] = json!(k);
            o["num_candidates"] = json!(k + self.below(30));
            if self.below(4) == 0 {
                o["min_score"] = json!(0.05);
            }
            return json!({ "knn": o });
        }
        o["query"] = self.query();
        match self.below(6) {
            0 => o["sort"] = json!([{"k": "desc"}, {"n": "asc"}]),
            1 => o["min_score"] = json!(1),
            2 => o["collapse"] = json!({"field": "k"}),
            _ => {}
        }
        json!({ "standard": o })
    }

    /// A tree of which `size` hits can be asked for. The lists in the parts can be shorter than its own, but those in
    /// there are not, so that each part can be asked for alone.
    fn tree(&mut self, size: usize, depth: usize) -> Value {
        let window = size + self.below(20);
        let least = if depth == 2 { size } else { window };
        let parts: Vec<Value> = (0..1 + self.below(3))
            .map(|_| if depth > 0 && self.below(3) == 0 { self.tree(least, depth - 1) } else { self.leaf() })
            .collect();
        let mut r = rrf(json!(parts), window, 1 + self.below(60));
        if self.below(4) == 0 {
            r["rrf"]["filter"] = self.query();
        }
        r
    }
}

/// The shortest list in a tree.
fn least(tree: &Value) -> usize {
    let Some(o) = tree.get("rrf") else { return usize::MAX };
    let own = o["rank_window_size"].as_u64().unwrap() as usize;
    o["retrievers"].as_array().unwrap().iter().map(least).fold(own, usize::min)
}

const WORDS: [&str; 5] = ["red", "blue", "green", "fox", "dog"];

fn docs(from: usize, n: usize) -> Vec<Value> {
    let mut d = Dice(77 + from as u64);
    (from..from + n)
        .map(|n| {
            let text: Vec<&str> = (0..1 + d.below(6)).map(|_| d.of(&WORDS)).collect();
            let mut o = json!({"n": n, "text": text.join(" "), "k": d.of(&["a", "b", "c"])});
            if d.below(4) > 0 {
                o["vector"] = json!([d.below(9), d.below(9)]);
            }
            o
        })
        .collect()
}

fn fill(ask: &dyn Fn(&str, &str, Value) -> Value, index: &str, docs: &[Value]) {
    ask(
        "PUT",
        &format!("/{index}"),
        json!({"mappings": {"properties": {
            "text": {"type": "text"}, "k": {"type": "keyword"}, "n": {"type": "long"},
            "vector": {"type": "dense_vector", "dims": 2, "similarity": "l2_norm"},
        }}}),
    );
    let one = |d: &Value| format!("{{\"index\":{{\"_id\":\"{}\"}}}}\n{d}\n", d["n"]);
    let b: String = docs.iter().map(one).collect();
    assert_eq!(ask("POST", &format!("/{index}/_bulk?refresh=true"), json!(b))["errors"], false);
}

/// Adds the filters of what is around something to it.
fn push(mut r: Value, filter: &Value) -> Value {
    for o in r.as_object_mut().unwrap().values_mut() {
        let mut l = match o["filter"].take() {
            Value::Null => vec![],
            Value::Array(l) => l,
            v => vec![v],
        };
        match filter {
            Value::Array(f) => l.extend_from_slice(f),
            f => l.push(f.clone()),
        }
        o["filter"] = json!(l);
    }
    r
}

/// Checks a tree against its parts, each of which is a search of its own. Returns all that it matched.
fn check(ask: &dyn Fn(Value) -> Value, tree: &Value, size: usize) -> BTreeSet<String> {
    let id = |h: &Value| format!("{}/{}", h["_index"].as_str().unwrap(), h["_id"].as_str().unwrap());
    let list = |v: &Value| -> Vec<String> { v["hits"]["hits"].as_array().unwrap().iter().map(id).collect() };
    let Some(o) = tree.get("rrf") else {
        let mut all = tree.clone();
        // These change what is shown, and not what is matched.
        for k in ["collapse", "sort"] {
            all.get_mut("standard").and_then(|s| s.as_object_mut()?.shift_remove(k));
        }
        return list(&ask(with(json!({"size": 500, "_source": false}), all))).into_iter().collect();
    };
    let (window, constant) =
        (o["rank_window_size"].as_u64().unwrap() as usize, o["rank_constant"].as_u64().unwrap() as usize);
    let (mut scores, mut all) = (BTreeMap::<String, f32>::new(), BTreeSet::new());
    for p in o["retrievers"].as_array().unwrap() {
        let p = if o["filter"].is_null() { p.clone() } else { push(p.clone(), &o["filter"]) };
        all.extend(check(ask, &p, size));
        let most = window.min(least(&p));
        let r = ask(with(json!({"size": most, "_source": false}), p));
        for (n, i) in list(&r).into_iter().enumerate() {
            *scores.entry(i).or_default() += 1.0 / (constant + n + 1) as f32;
        }
    }
    let aggs = json!({"n": {"terms": {"field": "n", "size": 500}}, "some": {"filter": {"term": {"k": "a"}}}});
    let window = least(tree);
    let r = ask(with(json!({"size": window, "aggs": aggs}), tree.clone()));
    let mut want: Vec<f32> = scores.values().copied().collect();
    want.sort_by(|a, b| b.total_cmp(a));
    want.truncate(window);
    let got: Vec<f32> = hits(&r).into_iter().map(|h| h.1).collect();
    assert_eq!(got, want, "{tree}");
    for (i, s) in list(&r).iter().zip(&got) {
        assert_eq!(scores.get(i), Some(s), "{i} {tree}");
    }
    assert_eq!(r["hits"]["total"]["value"], all.len(), "{tree}");
    let n: BTreeMap<String, usize> = all.iter().fold(BTreeMap::new(), |mut m, i| {
        *m.entry(i.rsplit('/').next().unwrap().to_string()).or_default() += 1;
        m
    });
    let b = r["aggregations"]["n"]["buckets"].as_array().unwrap();
    let got: BTreeMap<String, usize> =
        b.iter().map(|b| (b["key"].to_string(), b["doc_count"].as_u64().unwrap() as usize)).collect();
    assert_eq!(got, n, "{tree}");

    // Aggregations do not care about what is left out of the hits.
    let top = json!({"top": {"top_hits": {"size": 1}}});
    let some = json!({"size": size, "aggs": top, "post_filter": {"term": {"k": "a"}}});
    let p = ask(with(some, tree.clone()));
    assert!(p["hits"]["total"]["value"].as_u64().unwrap() <= all.len() as u64, "{tree}");
    let top = &p["aggregations"]["top"]["hits"];
    assert_eq!(
        (&top["total"]["value"], &top["max_score"]),
        (&json!(all.len()), &r["hits"]["max_score"]),
        "{tree}"
    );

    // A page of it is a part of it, and its hits have the same places when they are explained.
    let (from, size) = (size / 2, size - size / 2);
    let p = ask(with(json!({"from": from, "size": size, "explain": true}), tree.clone()));
    let part: Vec<String> = list(&r).into_iter().skip(from).take(size).collect();
    assert_eq!(list(&p), part, "{tree}");
    for h in p["hits"]["hits"].as_array().unwrap() {
        assert_eq!(h["_explanation"]["value"], h["_score"], "{tree}");
    }
    all
}

fn trees(ask: &dyn Fn(Value) -> Value, seed: u64, n: usize) {
    let mut d = Dice(seed);
    for _ in 0..n {
        let size = 1 + d.below(12);
        check(ask, &d.tree(size, 2), size);
    }
}

fn divided(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

#[test]
fn places_are_put_together() {
    let t = T::new();
    let ok = |m: &str, p: &str, b: Value| t.ok(m, p, b);
    fill(&ok, "r1", &docs(0, 60));
    fill(&ok, "r2", &docs(60, 40));
    // Several segments, and some that are gone.
    fill(&ok, "r3", &docs(100, 30));
    (100..110).for_each(|n| drop(t.ok("DELETE", &format!("/r3/_doc/{n}?refresh=true"), Value::Null)));
    trees(&|b| t.ok("POST", "/r*/_search", b), 1, 60);
    trees(&|b| t.ok("POST", "/r1/_search", b), 2, 30);
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, divided);
    let ok = |m: &str, p: &str, b: Value| l[0].ok(m, p, b);
    fill(&ok, "r1", &docs(0, 80));
    fill(&ok, "r2", &docs(80, 30));
    for i in 0..3 {
        trees(&|b| l[i].ok("POST", "/r*/_search", b), 10 + i as u64, 12);
    }
    // Nobody misses a vector that another node has.
    let one = T::new();
    fill(&|m, p, b| one.ok(m, p, b), "r1", &docs(0, 80));
    fill(&|m, p, b| one.ok(m, p, b), "r2", &docs(80, 30));
    let near = json!({"knn": {"field": "vector", "query_vector": [4, 4], "k": 15, "num_candidates": 15}});
    for r in [near.clone(), rrf(json!([near]), 15, 1)] {
        let scores = |t: &T| -> Vec<f32> {
            let r = t.ok("POST", "/r*/_search", with(json!({"size": 15, "explain": true}), r.clone()));
            let own = |h: &Value| h["_explanation"]["details"][0]["details"][0]["value"].as_f64();
            let l = r["hits"]["hits"].as_array().unwrap().iter();
            l.map(|h| own(h).or(h["_score"].as_f64()).unwrap() as f32).collect()
        };
        assert_eq!(scores(&l[1]), scores(&one));
    }
    // All nodes say the same.
    let mut d = Dice(99);
    for _ in 0..10 {
        let b = with(
            json!({"size": 7, "explain": true, "collapse": {"field": "k", "inner_hits": {"name": "x"}}}),
            d.tree(7, 1),
        );
        let one = |i: usize| l[i].ok("POST", "/r*/_search", b.clone())["hits"].clone();
        let first = one(0);
        for h in first["hits"].as_array().unwrap() {
            let inner = &h["inner_hits"]["x"]["hits"]["hits"];
            assert_eq!((&inner[0]["_id"], &inner[0]["_score"]), (&h["_id"], &h["_score"]), "{b}");
        }
        assert_eq!(
            (hits(&json!({ "hits": one(1) })), hits(&json!({ "hits": one(2) }))),
            (hits(&json!({ "hits": first })), hits(&json!({ "hits": first }))),
            "{b}"
        );
    }
}

#[test]
fn with_other_clusters() {
    let far = T::new();
    fill(&|m, p, b| far.ok(m, p, b), "r1", &docs(0, 50));
    let d = dir();
    let toml = format!("[remote.far]\nurl = \"http://{}\"\n", far.addr);
    let cfg = Config { remote: toml::from_str::<Config>(&toml).unwrap().remote, ..config(&d) };
    let t = T::with(cfg, d);
    fill(&|m, p, b| t.ok(m, p, b), "r1", &docs(30, 50));
    trees(&|b| t.ok("POST", "/r1,far:r1/_search", b), 5, 25);
    trees(&|b| t.ok("POST", "/far:r1/_search", b), 6, 10);
}

#[test]
fn for_those_who_do_not_see_everything() {
    let t = server(|_| {});
    let root = of(&t, "root");
    fill(&|m, p, b| root.ok(m, p, b), "r1", &docs(0, 80));
    fill(&|m, p, b| root.ok(m, p, b), "r2", &docs(80, 30));
    add(
        &t,
        "ann",
        json!({"indices": [
            {"names": ["r1"], "privileges": ["read"], "query": {"term": {"k": "b"}}},
            {"names": ["r2"], "privileges": ["read"], "field_security": {"grant": ["*"], "except": ["vector", "text"]}},
        ]}),
    );
    let ann = of(&t, "ann");
    let mut d = Dice(3);
    for _ in 0..40 {
        let size = 1 + d.below(12);
        let tree = d.tree(size, 2);
        let all = check(&|b| ann.ok("POST", "/r*/_search", b), &tree, size);
        for i in all.iter().filter_map(|i| i.strip_prefix("r1/")) {
            let d = root.ok("GET", &format!("/r1/_doc/{i}"), Value::Null);
            assert_eq!(d["_source"]["k"], "b", "{tree}");
        }
    }
    // What is hidden is not found.
    let r = ann.ok(
        "POST",
        "/r2/_search",
        with(json!({}), rrf(json!([close(5), {"standard": {"query": {"match": {"text": "fox"}}}}]), 10, 1)),
    );
    assert_eq!(r["hits"]["total"]["value"], 0);
}

#[test]
fn an_index_that_cannot_do_it() {
    let t = T::new();
    let ok = |m: &str, p: &str, b: Value| t.ok(m, p, b);
    fill(&ok, "r1", &docs(0, 20));
    t.ok(
        "PUT",
        "/r2",
        json!({"mappings": {"properties": {"vector": {"type": "keyword"}, "n": {"type": "long"}}}}),
    );
    t.ok("PUT", "/r2/_doc/50?refresh=true", json!({"n": 50, "vector": "x"}));
    let near = json!({"knn": {"field": "vector", "query_vector": [1, 1], "k": 5, "num_candidates": 5}});
    let all = json!({"standard": {"query": {"match_all": {}}, "sort": ["n"]}});
    let b = with(
        json!({"size": 3, "collapse": {"field": "n", "inner_hits": {"name": "x"}}}),
        rrf(json!([near, all]), 30, 1),
    );
    let r = t.ok("POST", "/r*/_search", b.clone());
    assert_eq!((&r["_shards"]["failed"], &r["hits"]["total"]["value"]), (&json!(1), &json!(20)), "{r}");
    assert_eq!(hits(&r).len(), 3);
    assert_eq!(hits(&r)[0], hits(&t.ok("POST", "/r1/_search", b.clone()))[0]);
    // If only the others in a group cannot be shown, the index is there, but not with these.
    let bad = json!({"properties": {"n": {"type": "long"}, "k": {"type": "text"}}});
    t.ok("PUT", "/r3", json!({ "mappings": bad }));
    t.ok("PUT", "/r3/_doc/60?refresh=true", json!({"n": 3, "k": "a"}));
    let all = json!({"standard": {"query": {"match_all": {}}, "sort": [{"n": "desc"}]}});
    let inner = json!({"name": "x", "sort": ["k"], "track_scores": true});
    let c = json!({"size": 30, "collapse": {"field": "n", "inner_hits": inner}});
    let r = t.ok("POST", "/r1,r3/_search", with(c, rrf(json!([all]), 30, 1)));
    assert_eq!((&r["_shards"]["failed"], hits(&r).len()), (&json!(1), 20), "{r}");
    for h in r["hits"]["hits"].as_array().unwrap().iter().filter(|h| h["_index"] == "r1") {
        let inner = &h["inner_hits"]["x"]["hits"]["hits"];
        assert_eq!((&inner[0]["_id"], &inner[0]["_score"]), (&h["_id"], &h["_score"]), "{r}");
    }
    assert_eq!(t.req("POST", "/r*/_search?allow_partial_search_results=false", b.clone()).0, 400);
    assert_eq!(t.req("POST", "/r2/_search", b).0, 400);
}
