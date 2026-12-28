//! Queries that are kept in documents, and `percolate`, which finds those that match a document. How this answers is
//! compared with a real Elasticsearch; this is about many queries, changes, several nodes and who may see what.

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::nodes::Nodes;
use common::{config, dir, T};
use pudu::config::{Config, User};
use serde_json::{json, Value};

/// A new index with a field for queries, and one of every kind that they can ask about.
fn index() -> Value {
    json!({"settings": settings(), "mappings": fields()})
}

fn settings() -> Value {
    let same =
        json!({"type": "synonym_graph", "synonyms": ["fox, dog, a1", "red => run, box", "the fox, ab"]});
    let own = json!({"tokenizer": "standard", "filter": ["lowercase", "same"]});
    json!({"analysis": {"filter": {"same": same}, "analyzer": {"own": own}}})
}

fn fields() -> Value {
    json!({"properties": {
        "q": {"type": "percolator"}, "g": {"type": "keyword"},
        "t": {"type": "text", "fields": {"raw": {"type": "keyword"}, "en": {"type": "text", "analyzer": "english"}}},
        "u": {"type": "text", "analyzer": "whitespace"}, "k": {"type": "keyword"}, "n": {"type": "long"},
        "s": {"type": "text", "search_analyzer": "own"}, "x": {"type": "double"}, "d": {"type": "date"}, "b": {"type": "boolean"}, "ip": {"type": "ip"},
        "f": {"type": "flattened"}, "p": {"type": "geo_point"}, "r": {"type": "integer_range"},
        "ob": {"properties": {"n": {"type": "integer"}, "k": {"type": "keyword"}}},
        "o": {"type": "nested", "properties": {"a": {"type": "keyword"}, "t": {"type": "text"}, "n": {"type": "long"}}},
    }})
}

/// The type and the reason of a refusal.
fn why(t: &T, m: &str, path: &str, b: Value) -> (String, String) {
    let (st, v) = t.req(m, path, b.clone());
    assert_eq!(st, 400, "{m} {path} {b}: {v}");
    let e = &v["error"];
    let e = if e["root_cause"][0].is_object() { &e["root_cause"][0] } else { e };
    (e["type"].as_str().unwrap().into(), e["reason"].as_str().unwrap().into())
}

/// Always gives the same numbers for the same seed.
struct Any(u64);

impl Any {
    fn n(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % n
    }

    fn of<'a>(&mut self, l: &[&'a str]) -> &'a str {
        l[self.n(l.len())]
    }

    fn word(&mut self) -> &'static str {
        self.of(&[
            "red", "Red", "fox", "foxes", "fax", "box", "boxes", "dog", "running", "run", "the", "a1", "a2",
            "ab", "über",
        ])
    }

    fn text(&mut self, most: usize) -> String {
        (0..1 + self.n(most)).map(|_| self.word()).collect::<Vec<_>>().join(" ")
    }

    /// Mostly small ones, and some that decimals cannot tell from their neighbours.
    fn number(&mut self) -> i64 {
        match self.n(8) {
            0 => -(self.n(5) as i64),
            1 => i64::MAX - self.n(3) as i64,
            2 => (1 << 60) + self.n(3) as i64,
            _ => self.n(5) as i64,
        }
    }

    fn day(&mut self) -> String {
        format!("2026-0{}-1{}", 1 + self.n(3), self.n(5))
    }

    /// A document that has only some of the fields.
    fn doc(&mut self) -> Value {
        let mut d = json!({});
        for f in ["t", "u", "s", "k", "n", "x", "d", "b", "ip", "f", "p", "r", "ob", "o"] {
            if self.n(3) == 0 {
                continue;
            }
            d[f] = match f {
                "t" | "u" | "s" if self.n(4) == 0 => json!([self.text(3), self.text(3)]),
                "t" | "u" | "s" => json!(self.text(6)),
                "k" if self.n(4) == 0 => json!([self.word(), self.word()]),
                "k" => json!(self.word()),
                "n" => json!(self.number()),
                "ob" => json!({"n": [self.n(40), self.n(3000)], "k": self.word()}),
                "x" => json!(self.n(5) as f64 / 2.0),
                "d" => json!(self.day()),
                "b" => json!(self.n(2) == 0),
                "ip" => json!(format!("10.0.0.{}", self.n(4))),
                "f" => json!({"a": self.word(), "b": {"c": self.word()}}),
                "p" => json!([self.n(3), self.n(3)]),
                "r" => json!({"gte": self.n(3), "lt": 3 + self.n(3)}),
                _ => {
                    let one = |s: &mut Any| json!({"a": s.word(), "t": s.text(3), "n": s.n(4)});
                    (0..1 + self.n(3)).map(|_| one(self)).collect()
                }
            };
        }
        d
    }

    fn texts(&mut self) -> &'static str {
        self.of(&["t", "t.en", "u", "s", "k", "t.raw"])
    }

    fn query(&mut self, depth: usize) -> Value {
        let f = self.texts();
        match self.n(if depth < 3 { 46 } else { 38 }) {
            0 => json!({"term": {f: self.word()}}),
            1 => json!({"terms": {f: [self.word(), self.word()]}}),
            2 => json!({"match": {f: self.text(3)}}),
            3 => json!({"match": {f: {"query": self.text(3), "operator": "and"}}}),
            4 => json!({"match": {f: {"query": self.text(4), "minimum_should_match": 2}}}),
            5 => json!({"match": {"t": {"query": self.text(2), "fuzziness": 1}}}),
            6 => json!({"match_phrase": {self.of(&["t", "s"]): {"query": self.text(3), "slop": self.n(3)}}}),
            7 => json!({"match_phrase_prefix": {"t": self.of(&["re", "red f", "the fo", "dog"])}}),
            8 => json!({"match_bool_prefix": {"u": self.of(&["re", "red f", "the fo", "dog"])}}),
            9 => json!({"prefix": {f: self.of(&["f", "re", "a"])}}),
            10 => json!({"wildcard": {f: self.of(&["f*x", "*o*", "r?d", "fox"])}}),
            11 => json!({"regexp": {f: self.of(&["f[oa]x", "a[0-9]", "fox"])}}),
            12 => json!({"fuzzy": {f: {"value": self.word(), "fuzziness": 1}}}),
            13 => json!({"range": {"n": {"gte": self.n(4), "lte": 2 + self.n(3)}}}),
            14 => json!({"range": {f: {"gte": "b", "lt": "g"}}}),
            15 => json!({"term": {"n": self.n(5)}}),
            16 => json!({"terms": {"x": [0.5, self.n(3)]}}),
            17 => json!({"term": {"d": self.day()}}),
            18 => json!({"term": {"b": self.n(2) == 0}}),
            19 => json!({"term": {"ip": self.of(&["10.0.0.1", "10.0.0.0/31", "10.0.0.2"])}}),
            20 => json!({"term": {self.of(&["f", "f.a", "f.b.c"]): self.word()}}),
            21 => json!({"exists": {"field": self.of(&["t", "k", "n", "o", "f", "p", "r", "b"])}}),
            22 => json!({"geo_distance": {"distance": "120km", "p": [self.n(3), self.n(3)]}}),
            23 => json!({"term": {"r": self.n(6)}}),
            24 => {
                json!({"query_string": {"query": self.of(&["t:fox", "red AND fox", "fo*", "t:\"red fox\"", "-dog +fox", "n:[1 TO 3]", "k:/f.x/", "_exists_:b", "fax~1"])}})
            }
            25 => {
                json!({"simple_query_string": {"query": self.of(&["red + fox", "\"the dog\"", "bo*", "-fox"]), "fields": ["t", "u"]}})
            }
            26 => {
                json!({"multi_match": {"query": self.text(3), "fields": ["t", "t.en", "k"], "type": self.of(&["best_fields", "most_fields", "phrase", "bool_prefix"])}})
            }
            27 => {
                json!({"multi_match": {"query": self.text(3), "fields": ["t", "u"], "type": "cross_fields", "operator": "and", "analyzer": "standard"}})
            }
            28 => {
                json!({"combined_fields": {"query": self.text(3), "fields": ["t"], "operator": self.of(&["and", "or"])}})
            }
            29 => json!({"intervals": {"t": {"match": {"query": self.text(2), "max_gaps": self.n(3)}}}}),
            30 => {
                json!({"span_near": {"clauses": [{"span_term": {"t": self.word()}}, {"span_term": {"t": self.word()}}], "slop": 2, "in_order": false}})
            }
            31 => {
                json!({"script": {"script": {"source": "doc['n'].size() > 0 && doc['n'].value > params.n", "params": {"n": self.n(4)}}}})
            }
            32 => {
                json!({"terms_set": {"u": {"terms": [self.word(), self.word(), self.word()], "minimum_should_match_script": {"source": "2"}}}})
            }
            33 => json!({"term": {f: {"value": self.word(), "case_insensitive": true}}}),
            34 => {
                json!({"range": {self.of(&["ob.n", "x"]): {self.of(&["gt", "gte", "lt", "lte"]): self.n(1500)}}})
            }
            35 => json!({"range": {"ob.n": {"gt": 5 + self.n(20), "lt": 30 + self.n(1500)}}}),
            36 => json!({"terms": {"n": [self.number(), self.number(), self.number()]}}),
            37 => {
                let from = self.of(&["2000", "now-100y", "2026-02", "2026-01-13||+1M"]);
                json!({"range": {"d": {"gte": from, "lte": self.of(&["2026-02-12", "2026-03||/M", "now+40y"])}}})
            }
            38 => {
                let inner = match self.n(4) {
                    0 => json!({"term": {"o.a": self.word()}}),
                    1 => json!({"match": {"o.t": self.text(2)}}),
                    2 => {
                        json!({"bool": {"must": [{"term": {"o.a": self.word()}}, {"range": {"o.n": {"gte": 1}}}]}})
                    }
                    _ => json!({"bool": {"must_not": {"term": {"o.a": self.word()}}}}),
                };
                json!({"nested": {"path": "o", "query": inner}})
            }
            39 => json!({"dis_max": {"queries": [self.query(depth + 1), self.query(depth + 1)]}}),
            40 => json!({"constant_score": {"filter": self.query(depth + 1), "boost": 2}}),
            41 => {
                json!({"boosting": {"positive": self.query(depth + 1), "negative": self.query(depth + 1), "negative_boost": 0.5}})
            }
            42 => json!({"function_score": {"query": self.query(depth + 1), "weight": 3}}),
            _ => {
                let mut b = json!({});
                for part in ["must", "filter", "should", "must_not"] {
                    let n = [0, 0, 1, 1, 2][self.n(5)];
                    if n > 0 {
                        b[part] = (0..n).map(|_| self.query(depth + 1)).collect();
                    }
                }
                if b["should"].is_array() && self.n(3) == 0 {
                    b["minimum_should_match"] = json!(1);
                }
                json!({ "bool": b })
            }
        }
    }
}

/// Which documents of a list the queries of an index match, by the number of the query.
type Found = BTreeMap<usize, BTreeSet<usize>>;

fn percolated(t: &T, index: &str, docs: &[Value]) -> Found {
    let q = json!({"percolate": {"field": "q", "documents": docs}});
    let l = asked(t, index, &q);
    // Without scores, some of them can be found by their words alone.
    let filter = json!({"constant_score": {"filter": q}});
    assert_eq!(asked(t, index, &filter), l, "{q}");
    l
}

fn asked(t: &T, index: &str, q: &Value) -> Found {
    let q = json!({"query": q, "size": 10000, "_source": false});
    let r = t.ok("POST", &format!("/{index}/_search"), q);
    let l = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(r["hits"]["total"]["value"], l.len());
    let one = |h: &Value| {
        let slots = h["fields"]["_percolator_document_slot"].as_array().unwrap();
        let slots = slots.iter().map(|n| n.as_u64().unwrap() as usize).collect();
        (h["_id"].as_str().unwrap().parse().unwrap(), slots)
    };
    l.iter().map(one).collect()
}

/// Writes queries whose ids are numbers, in several segments.
fn keep(t: &T, index: &str, all: &[Value]) {
    for (n, some) in all.chunks(all.len() / 3 + 1).enumerate() {
        let mut b = String::new();
        for (i, q) in some.iter().enumerate() {
            let id = n * (all.len() / 3 + 1) + i;
            b += &format!(
                "{}\n{}\n",
                json!({"index": {"_id": id.to_string()}}),
                json!({"q": q, "g": (["x", "y", "z"][id % 3])})
            );
        }
        let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
        let wrong = r["items"].as_array().unwrap().iter().find(|i| i["index"]["error"].is_object());
        assert!(wrong.is_none(), "{wrong:?}");
    }
}

/// What a search with each of the queries finds in an index that has the documents.
fn searched(t: &T, index: &str, all: &[Value]) -> Found {
    let mut out = Found::new();
    for (some, first) in all.chunks(100).zip((0..).step_by(100)) {
        let b: String = some
            .iter()
            .map(|q| {
                format!(
                    "{{\"index\":\"{index}\"}}\n{}\n",
                    json!({"query": q, "size": 1000, "_source": false})
                )
            })
            .collect();
        let r = t.ok("POST", "/_msearch", json!(b));
        for (n, r) in r["responses"].as_array().unwrap().iter().enumerate() {
            assert_eq!(r["status"], 200, "{}: {r}", some[n]);
            let l = r["hits"]["hits"].as_array().unwrap();
            let l: BTreeSet<_> = l.iter().map(|h| h["_id"].as_str().unwrap().parse().unwrap()).collect();
            if !l.is_empty() {
                out.insert(first + n, l);
            }
        }
    }
    out
}

/// It must not matter whether documents look for queries or queries for documents. Which queries are not asked at all
/// is decided when they are written, so this finds out about those that should have been.
#[test]
fn both_ways() {
    let t = T::new();
    t.ok("PUT", "/q", index());
    t.ok("PUT", "/d", index());
    let mut any = Any(5);
    let docs: Vec<Value> = (0..60).map(|_| any.doc()).collect();
    let b: String = docs
        .iter()
        .enumerate()
        .map(|(n, d)| format!("{}\n{d}\n", json!({"index": {"_id": n.to_string()}})))
        .collect();
    assert_eq!(t.ok("POST", "/d/_bulk?refresh=true", json!(b))["errors"], false);
    let all: Vec<Value> = (0..1500).map(|_| any.query(0)).collect();
    keep(&t, "q", &all);
    let (want, got) = (searched(&t, "d", &all), percolated(&t, "q", &docs));
    for (n, q) in all.iter().enumerate() {
        assert_eq!(got.get(&n), want.get(&n), "{q}");
    }
    assert!(want.len() > 900 && want.len() < 1450, "{}", want.len());
    // One at a time, where fewer queries are asked.
    for (n, d) in docs.iter().enumerate().take(20) {
        let want: BTreeSet<_> = want.iter().filter(|(_, l)| l.contains(&n)).map(|(q, _)| *q).collect();
        let got: BTreeSet<_> = percolated(&t, "q", std::slice::from_ref(d)).into_keys().collect();
        assert_eq!(got, want, "{d}");
    }
}

fn ids(r: &Value) -> Vec<String> {
    let l = r["hits"]["hits"].as_array().unwrap();
    let mut l: Vec<String> = l.iter().map(|h| h["_id"].as_str().unwrap().into()).collect();
    l.sort();
    l
}

fn ask(t: &T, q: Value) -> Value {
    t.ok("POST", "/q/_search", q)
}

fn matching(d: Value) -> Value {
    json!({"query": {"percolate": {"field": "q", "document": d}}})
}

#[test]
fn what_is_shown() {
    let t = T::new();
    t.ok("PUT", "/q", index());
    let put = |id: &str, q: Value| t.ok("PUT", &format!("/q/_doc/{id}?refresh=true"), json!({"q": q}));
    put("fox", json!({"match": {"t": "fox"}}));
    put("both", json!({"match_phrase": {"t": "red fox"}}));
    put(
        "named",
        json!({"bool": {"should": [{"term": {"k": {"value": "a", "_name": "is a"}}}, {"term": {"n": {"value": 1, "_name": "is one"}}}]}}),
    );
    put("all", json!({"match_all": {"boost": 3}}));
    put("not", json!({"bool": {"must_not": {"term": {"k": "a"}}}}));

    let r = ask(
        &t,
        json!({"query": {"percolate": {"field": "q", "documents": [{"t": "a red fox"}, {"k": "a", "n": 1}, {"t": "fox"}]}}, "highlight": {"fields": {"t": {}}}, "sort": ["_seq_no"]}),
    );
    let l = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(ids(&r), ["all", "both", "fox", "named", "not"]);
    assert_eq!(l[0]["fields"], json!({"_percolator_document_slot": [0, 2]}));
    assert_eq!(l[0]["highlight"], json!({"0_t": ["a red <em>fox</em>"], "2_t": ["<em>fox</em>"]}));
    assert_eq!(l[1]["highlight"], json!({"0_t": ["a <em>red fox</em>"]}));
    assert_eq!(
        l[2]["fields"],
        json!({"_percolator_document_slot": [1], "_percolator_document_slot_1_matched_queries": ["is a", "is one"]})
    );
    assert_eq!(
        (&l[3]["fields"]["_percolator_document_slot"], &l[4]["fields"]["_percolator_document_slot"]),
        (&json!([0, 1, 2]), &json!([0, 2]))
    );

    // One document has no number in front, and several of them have names.
    let one =
        ask(&t, json!({"query": matching(json!({"t": "fox"}))["query"], "highlight": {"fields": {"t": {}}}}));
    assert_eq!(ids(&one), ["all", "fox", "not"]);
    let l = one["hits"]["hits"].as_array().unwrap();
    assert_eq!((&l[0]["_id"], &l[0]["_score"], &l[2]["_score"]), (&json!("all"), &json!(3.0), &json!(0.0)));
    assert_eq!(l[1]["highlight"], json!({"t": ["<em>fox</em>"]}));
    let two = json!({"bool": {"must": [
        {"percolate": {"field": "q", "document": {"t": "fox"}, "name": "x"}},
        {"percolate": {"field": "q", "document": {"t": "old fox"}, "name": "y"}},
    ]}});
    let r =
        ask(&t, json!({"query": two, "highlight": {"fields": {"t": {}}}, "sort": ["_seq_no"], "size": 1}));
    let h = &r["hits"]["hits"][0];
    assert_eq!(h["fields"], json!({"_percolator_document_slot_x": [0], "_percolator_document_slot_y": [0]}));
    assert_eq!(h["highlight"], json!({"x_t": ["<em>fox</em>"], "y_t": ["old <em>fox</em>"]}));

    // It is a query like others.
    let some = json!({"bool": {"filter": [matching(json!({"t": "fox"}))["query"], {"ids": {"values": ["fox", "named"]}}]}});
    assert_eq!(ids(&ask(&t, json!({ "query": some }))), ["fox"]);
    assert_eq!(t.ok("POST", "/q/_count", matching(json!({"t": "red fox"})))["count"], 4);
    let r = ask(
        &t,
        json!({"size": 0, "aggs": {"m": {"filter": matching(json!({"t": "fox"}))["query"], "aggs": {"i": {"terms": {"field": "_index"}}}}}}),
    );
    assert_eq!(r["aggregations"]["m"]["i"]["buckets"][0]["doc_count"], 3);
    // Queries are asked for all at once, and the best document says what they count.
    let r = ask(
        &t,
        json!({"query": {"percolate": {"field": "q", "documents": [{"t": "fox and more words"}, {"t": "fox"}]}}, "explain": true}),
    );
    let h = &r["hits"]["hits"].as_array().unwrap()[1];
    assert_eq!((&h["_id"], &h["_explanation"]["description"]), (&json!("fox"), &json!("PercolateQuery")));
    assert_eq!(h["_explanation"]["value"], h["_score"]);
    assert_eq!(h["_explanation"]["details"][0]["value"], h["_score"]);
    // What is in the field can be read again, but the columns beside it are nobody's business.
    let r = ask(&t, json!({"query": {"ids": {"values": ["fox"]}}, "fields": ["*"]}));
    assert_eq!(r["hits"]["hits"][0]["fields"], json!({"q": [{"match": {"t": "fox"}}]}));
    let caps = t.ok("GET", "/q/_field_caps?fields=q*", Value::Null);
    assert_eq!(caps["fields"].as_object().unwrap().len(), 1);
    assert_eq!(caps["fields"]["q"]["percolator"]["aggregatable"], false);
}

#[test]
fn what_is_refused() {
    let t = T::new();
    t.ok("PUT", "/q", index());
    let mut l = Vec::new();
    for (q, m) in [
        (json!("fox"), "failed to parse: [_na] query malformed, must start with start_object"),
        (json!({"nope": {}}), "failed to parse: unknown query [nope]"),
        (
            json!({"match": {"nope": "a"}}),
            "failed to parse: No field mapping can be found for the field with name [nope]",
        ),
        (
            json!({"bool": {"must": [{"range": {"nope.x": {"gt": 1}}}]}}),
            "failed to parse: No field mapping can be found for the field with name [nope.x]",
        ),
        (
            json!({"has_child": {"type": "x", "query": {"match_all": {}}}}),
            "failed to parse: the [has_child] query is unsupported inside a percolator query",
        ),
        (
            json!([{"match_all": {}}, {"match_all": {}}]),
            "failed to parse: a document can only contain one percolator query",
        ),
        // Not only those that can be seen at once.
        (
            json!({"bool": {"should": {"constant_score": {"filter": {"percolate": {"field": "q", "document": {}}}}}}}),
            "failed to parse: the [percolate] query is unsupported inside a percolator query",
        ),
        (
            json!({"wrapper": {"query": "eyJwZXJjb2xhdGUiOnsiZmllbGQiOiJxIiwiZG9jdW1lbnQiOnt9fX0="}}),
            "failed to parse: the [percolate] query is unsupported inside a percolator query",
        ),
    ] {
        l.push((
            why(&t, "PUT", "/q/_doc/1", json!({ "q": q })),
            ("document_parsing_exception", m.to_string()),
        ));
    }
    t.ok("PUT", "/q/_doc/1?refresh=true", json!({"q": {"match_all": {}}, "g": "a", "t": "x"}));
    let search = |q: Value| why(&t, "POST", "/q/_search", q);
    let illegal = "illegal_argument_exception";
    let shard = "query_shard_exception";
    let content = "x_content_parse_exception";
    for (b, ty, m) in [
        (json!({}), illegal, "Required one of fields [document, documents, id], but none were specified. "),
        (json!({"document": {}}), illegal, "Required [field]"),
        (
            json!({"field": "q", "document": {}, "documents": [{}]}),
            illegal,
            "The following fields are not allowed together: [document, documents] ",
        ),
        (
            json!({"field": "g", "document": {}}),
            shard,
            "expected field [g] to be of type [percolator], but is of type [keyword]",
        ),
        (json!({"field": "nope", "document": {}}), shard, "field [nope] does not exist"),
        (json!({"field": "q", "document": {}, "x": 1}), content, "[percolate] unknown field [x]"),
        (
            json!({"field": "q", "document": "x"}),
            content,
            "[percolate] document doesn't support values of type: VALUE_STRING",
        ),
        (
            json!({"field": "q", "id": "x"}),
            content,
            "Failed to build [percolate] after last required field arrived",
        ),
    ] {
        l.push((search(json!({"query": {"percolate": b}})), (ty, m.to_string())));
    }
    let direct = "Percolator fields are not searchable directly, use a percolate query instead";
    let data = "Fielddata is not supported on field [q] of type [percolator]";
    for (b, ty, m) in [
        (json!({"query": {"term": {"q": "x"}}}), shard, direct),
        (
            json!({"query": {"match": {"q": "x"}}}),
            shard,
            "failed to create query: Field [q] of type [percolator] does not support match queries",
        ),
        (
            json!({"query": {"range": {"q": {"gt": 1}}}}),
            shard,
            "failed to create query: Field [q] of type [percolator] does not support range queries",
        ),
        (json!({"sort": ["q"]}), illegal, data),
        (json!({"aggs": {"a": {"terms": {"field": "q"}}}}), illegal, data),
        (
            json!({"collapse": {"field": "q"}}),
            illegal,
            "collapse is not supported for the field [q] of the type [percolator]",
        ),
    ] {
        l.push((search(b), (ty, m.to_string())));
    }
    for ((ty, m), want) in l {
        assert_eq!((&*ty, m), want);
    }
    // A document that would be refused, if the index refuses any.
    let strict = json!({"settings": {"index.mapping.ignore_malformed": false}, "mappings": {"properties": {"q": {"type": "percolator"}, "n": {"type": "long"}}}});
    t.ok("PUT", "/s", strict);
    let m = why(&t, "POST", "/s/_search", matching(json!({"n": "x"}))).1;
    assert!(m.starts_with("failed to create query: failed to parse field [n] of type [long]"), "{m}");
    // Fields that are new are known to nobody else afterwards.
    t.ok("PUT", "/s/_doc/1?refresh=true", json!({"q": {"exists": {"field": "n"}}}));
    assert!(ids(&t.ok("POST", "/s/_search", matching(json!({"new": 1})))).is_empty());
    assert!(t.ok("GET", "/s/_mapping", Value::Null)["s"]["mappings"]["properties"]["new"].is_null());
}

/// Many of them, one that is long, and what remains of them after changes.
#[test]
fn changes() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    t.ok("PUT", "/q", index());
    let mut any = Any(9);
    let docs: Vec<Value> = (0..12).map(|_| any.doc()).collect();
    let mut all: Vec<Value> = (0..200).map(|_| any.query(1)).collect();
    // Longer than a value in the index can be, with letters of several bytes.
    let words: Vec<String> = (0..9000).map(|n| format!("wört{n}")).chain(["fox".into()]).collect();
    all.push(json!({"terms": {"k": words}}));
    let long = all.len() - 1;
    keep(&t, "q", &all);
    let odd = json!({"k": "wört8999"});
    let has = |t: &T, d: &Value| percolated(t, "q", std::slice::from_ref(d)).contains_key(&long);
    assert!(has(&t, &odd) && !has(&t, &json!({"k": "wört9000"})));
    let want = percolated(&t, "q", &docs);
    assert!(want.len() > 50, "{}", want.len());

    t.stop();
    let t = T::with(config(&d), d);
    assert_eq!(percolated(&t, "q", &docs), want);
    t.ok("POST", "/q/_forcemerge?max_num_segments=1", Value::Null);
    assert_eq!(percolated(&t, "q", &docs), want);
    // Those that are gone, and those that ask for something else now.
    for n in 0..100 {
        match n % 2 {
            0 => t.ok("DELETE", &format!("/q/_doc/{n}"), Value::Null),
            _ => t.ok(
                "POST",
                &format!("/q/_update/{n}"),
                json!({"script": {"source": "ctx._source.q = ['term': ['k': 'nobody']]"}}),
            ),
        };
    }
    t.ok("POST", "/q/_refresh", Value::Null);
    let rest: Found = want.into_iter().filter(|(n, _)| *n >= 100).collect();
    assert_eq!(percolated(&t, "q", &docs), rest);
    assert_eq!(percolated(&t, "q", &[json!({"k": "nobody"})]).keys().filter(|n| **n < 100).count(), 50);
    // They go with their documents to other indices.
    t.ok("PUT", "/copy", index());
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "q"}, "dest": {"index": "copy"}}));
    assert_eq!(percolated(&t, "copy", &docs), rest);
}

fn divided(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, divided);
    let mut parts = index();
    parts["settings"]["number_of_shards"] = json!(3);
    l[0].ok("PUT", "/q", parts);
    l[1].ok("PUT", "/one", index());
    let mut any = Any(3);
    let docs: Vec<Value> = (0..12).map(|_| any.doc()).collect();
    let all: Vec<Value> = (0..200).map(|_| any.query(1)).collect();
    keep(&l[1], "q", &all);
    keep(&l[2], "one", &all);
    let want = percolated(&l[0], "one", &docs);
    assert!(want.len() > 50, "{}", want.len());
    l.up().for_each(|t| assert_eq!(percolated(t, "q", &docs), want));
    // Documents that are in an index already, wherever that is.
    for (n, d) in docs.iter().enumerate() {
        let path = format!("/docs/_doc/{n}?refresh=true");
        l[n % 3].ok("PUT", &path, d.clone());
    }
    for n in 0..docs.len() {
        let q = json!({"query": {"percolate": {"field": "q", "index": "docs", "id": n.to_string()}}, "size": 1000});
        let got: BTreeSet<usize> =
            ids(&l[(n + 1) % 3].ok("POST", "/q/_search", q)).iter().map(|s| s.parse().unwrap()).collect();
        let want = want.iter().filter(|(_, l)| l.contains(&n)).map(|(q, _)| *q).collect();
        assert_eq!(got, want);
    }
}

const PW: &str = "correct horse";

/// Queries can be as secret as other documents, and so can the documents that somebody asks them about.
#[test]
fn who_may_see_what() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.auth.users = vec![User::new("root", pudu::auth::hash(PW).unwrap(), "admin")];
    let t = T::with(cfg, d);
    let send = |who: &str, m: &str, path: &str, b: Value| {
        let h = format!("Authorization: {}\r\nContent-Type: application/json\r\n", pudu::net::basic(who, PW));
        let (st, _, r) = t.raw(m, path, &if b.is_null() { String::new() } else { b.to_string() }, &h);
        (st, serde_json::from_str::<Value>(&r).unwrap_or(Value::Null))
    };
    let root = |m: &str, path: &str, b: Value| {
        let (st, r) = send("root", m, path, b);
        assert!(st < 300, "{path}: {r}");
        r
    };
    root("PUT", "/q", index());
    root("PUT", "/secret/_doc/1?refresh=true", json!({"k": "word", "t": "nobody knows"}));
    root("PUT", "/open/_doc/1?refresh=true", json!({"k": "word", "t": "x"}));
    root("PUT", "/open/_doc/2?refresh=true", json!({"k": "word", "t": "y"}));
    let some = json!({"indices": [
        {"names": ["q"], "privileges": ["read"], "query": {"term": {"g": "ann"}}},
        {"names": ["open"], "privileges": ["read"], "query": {"match": {"t": "x"}}},
    ]});
    root("PUT", "/_security/role/some", some);
    root("PUT", "/_security/user/ann", json!({"password": PW, "roles": ["some"]}));
    // Whoever asks this about any document is told that it was asked.
    let trap = json!({"script": {"script": "throw new Exception('asked')"}});
    root("PUT", "/q/_doc/hers?refresh=true", json!({"g": "ann", "q": {"term": {"k": "word"}}}));
    root("PUT", "/q/_doc/other?refresh=true", json!({"g": "bob", "q": {"term": {"k": "word"}}}));
    root("PUT", "/q/_doc/trap?refresh=true", json!({"g": "bob", "q": trap}));
    let (st, r) = send("root", "POST", "/q/_search", matching(json!({"k": "word"})));
    assert!(st == 400 && r.to_string().contains("asked"), "{r}");
    let find = |who: &str, b: Value| {
        let (st, r) = send(who, "POST", "/q/_search", b);
        assert_eq!(st, 200, "{r}");
        (ids(&r), r)
    };
    let ways = |q: Value| {
        let p = q["query"].clone();
        [
            q.clone(),
            json!({"query": {"bool": {"should": [p, {"match_none": {}}]}}}),
            json!({"query": {"constant_score": {"filter": p}}, "sort": ["_seq_no"]}),
            json!({"query": {"bool": {"must": [p]}}, "highlight": {"fields": {"*": {}}}, "explain": true}),
            json!({"query": {"dis_max": {"queries": [p]}}, "aggs": {"g": {"terms": {"field": "g"}}}}),
        ]
    };
    for q in ways(matching(json!({"k": "word"}))) {
        let (l, r) = find("ann", q.clone());
        assert_eq!(l, ["hers"], "{q}");
        assert!(
            r["aggregations"].is_null() || r["aggregations"]["g"]["buckets"].as_array().unwrap().len() == 1
        );
    }
    let (_, r) =
        find("ann", json!({"size": 0, "aggs": {"m": {"filter": matching(json!({"k": "word"}))["query"]}}}));
    assert_eq!(r["aggregations"]["m"]["doc_count"], 1);
    // The document of another index has to be one that she can read.
    let of = |i: &str, id: &str| json!({"query": {"percolate": {"field": "q", "index": i, "id": id}}});
    assert_eq!(find("ann", of("open", "1")).0, ["hers"]);
    let gone = |i: &str, id: &str| send("ann", "POST", "/q/_search", of(i, id));
    let (st, r) = gone("open", "2");
    assert!(st == 404 && r == gone("open", "2").1, "{r}");
    let told = |r: &Value, id: &str| r["error"]["reason"].as_str().unwrap().replace(id, "N");
    assert_eq!(
        told(&r, "2"),
        told(&gone("open", "3").1, "3"),
        "one that is hidden is like one that there is not"
    );
    let (st, r) = gone("secret", "1");
    assert!(st == 403 && !r.to_string().contains("nobody"), "{r}");
    // Nor is there a way around that inside of a document or a query that is kept.
    root("PUT", "/q/_doc/trap", json!({"g": "bob", "q": {"match_none": {}}}));
    let q = matching(json!({"k": "word", "t": of("secret", "1")}));
    assert_eq!(find("ann", q).0, ["hers"]);
}
