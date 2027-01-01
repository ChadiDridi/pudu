//! The words of documents: `_termvectors` and `_mtermvectors`.

mod common;

use std::collections::BTreeMap;

use common::nodes::Nodes;
use common::who::*;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

fn get(t: &T, p: &str) -> Value {
    t.ok("GET", p, Value::Null)
}

/// The words of a document, without what is different each time.
fn vectors(v: &Value) -> Value {
    assert_eq!(v["found"], true, "{v}");
    v["term_vectors"].clone()
}

fn names(v: &Value) -> Vec<&str> {
    keys(&v["term_vectors"])
}

fn why(t: &T, path: &str, b: Value) -> (u16, String) {
    let (st, v) = t.req("POST", path, b.clone());
    let m = v["error"]["reason"].as_str().unwrap_or_else(|| panic!("{path} {b}: {v}"));
    (st, m.into())
}

/// The example in the documentation of Elasticsearch.
#[test]
fn as_documented() {
    let t = T::new();
    let text =
        json!({"type": "text", "term_vector": "with_positions_offsets_payloads", "analyzer": "fulltext"});
    t.ok(
        "PUT",
        "/my-index",
        json!({
            "mappings": {"properties": {"text": text, "fullname": text}},
            "settings": {"analysis": {"analyzer": {"fulltext": {
                "type": "custom", "tokenizer": "whitespace", "filter": ["lowercase"],
            }}}},
        }),
    );
    t.ok("PUT", "/my-index/_doc/1", json!({"fullname": "John Doe", "text": "test test test "}));
    t.ok("PUT", "/my-index/_doc/2?refresh=true", json!({"fullname": "Jane Doe", "text": "Another test ..."}));

    let b = json!({"fields": ["text"], "offsets": true, "payloads": true, "positions": true,
        "term_statistics": true, "field_statistics": true});
    let mut r = t.ok("GET", "/my-index/_termvectors/1", b);
    assert!(r["took"].is_u64(), "{r}");
    r["took"] = json!(6);
    let tokens = json!([
        {"position": 0, "start_offset": 0, "end_offset": 4},
        {"position": 1, "start_offset": 5, "end_offset": 9},
        {"position": 2, "start_offset": 10, "end_offset": 14},
    ]);
    let expected = json!({"_index": "my-index", "_id": "1", "_version": 1, "found": true, "took": 6, "term_vectors": {
        "text": {
            "field_statistics": {"sum_doc_freq": 4, "doc_count": 2, "sum_ttf": 6},
            "terms": {"test": {"doc_freq": 2, "ttf": 4, "term_freq": 3, "tokens": tokens}},
        },
    }});
    assert_eq!(r, expected);
    // In the same order as well.
    assert_eq!(r.to_string(), expected.to_string());

    // One that is in no index, with another analyzer for a field.
    let b = json!({
        "doc": {"fullname": "John Doe", "text": "test test test"},
        "fields": ["fullname"], "per_field_analyzer": {"fullname": "keyword"},
    });
    let r = t.ok("GET", "/my-index/_termvectors", b);
    assert!(r.get("_id").is_none() && r["_version"] == 0, "{r}");
    assert_eq!(
        vectors(&r),
        json!({"fullname": {
            "field_statistics": {"sum_doc_freq": 4, "doc_count": 2, "sum_ttf": 4},
            "terms": {"John Doe": {"term_freq": 1, "tokens": [
                {"position": 0, "start_offset": 0, "end_offset": 8},
            ]}},
        }})
    );

    // Several, with the same for all of them.
    let p = json!({"fields": ["text"], "term_statistics": true});
    let one = |id: &str| vectors(&t.ok("POST", &format!("/my-index/_termvectors/{id}"), p.clone()));
    let all = t.ok("POST", "/my-index/_mtermvectors", json!({"ids": ["1", "2"], "parameters": p}));
    let l = all["docs"].as_array().unwrap();
    assert_eq!(l.iter().map(vectors).collect::<Vec<_>>(), [one("1"), one("2")]);
}

/// What Elasticsearch 8.17 says about these.
#[test]
fn kinds_of_fields() {
    let t = T::new();
    t.ok(
        "PUT",
        "/a",
        json!({"mappings": {"dynamic": false, "properties": {
            "a": {"type": "text", "copy_to": ["all", "allk"]},
            "b": {"type": "text", "copy_to": "all"},
            "all": {"type": "text"}, "allk": {"type": "keyword"},
            "short": {"type": "keyword", "ignore_above": 3},
            "lower": {"type": "keyword", "normalizer": "lowercase"},
            "mot": {"type": "match_only_text"},
            "say": {"type": "search_as_you_type", "max_shingle_size": 3},
            "pre": {"type": "text", "index_prefixes": {}},
            "gap": {"type": "text", "position_increment_gap": 5},
            "docs": {"type": "text", "index_options": "docs"},
            "stop": {"type": "text", "analyzer": "stop"},
            "no": {"type": "text", "term_vector": "no", "fields": {"keyword": {"type": "keyword"}, "raw": {"type": "keyword"}}},
            "yes": {"type": "text", "term_vector": "yes"},
            "places": {"type": "text", "term_vector": "with_positions"},
            "ranges": {"type": "text", "term_vector": "with_offsets"},
            "both": {"type": "text", "term_vector": "with_positions_offsets"},
            "off": {"type": "text", "index": false}, "offk": {"type": "keyword", "index": false},
            "obj": {"properties": {"p": {"type": "text"}, "q": {"type": "keyword"}}},
            "deep": {"type": "nested", "properties": {
                "x": {"type": "text"}, "more": {"type": "nested", "properties": {"x": {"type": "text"}}},
            }},
            "up": {"type": "nested", "include_in_parent": true, "properties": {"x": {"type": "text"}}},
            "n": {"type": "integer"}, "d": {"type": "date"}, "bool": {"type": "boolean"}, "ip": {"type": "ip"},
            "ver": {"type": "version"}, "wild": {"type": "wildcard"}, "comp": {"type": "completion"},
            "ck": {"type": "constant_keyword", "value": "c"}, "flat": {"type": "flattened"},
            "tc": {"type": "token_count", "analyzer": "standard"}, "v": {"type": "dense_vector", "dims": 2},
            "al": {"type": "alias", "path": "a"},
        }}}),
    );
    let d = json!({
        "a": ["one two", "three"], "b": "four one", "short": ["ab", "abcd"], "lower": "ABC", "mot": "some words some",
        "say": "quick brown fox", "pre": "prefix words", "gap": ["a b", "c"], "docs": "x y x",
        "stop": "the quick and the dead", "no": "€uro 😀 naïve end", "yes": "a b a", "places": ["a b", "a"],
        "ranges": ["a b", "a"], "both": "x", "off": "never", "offk": "never",
        "obj": [{"p": "one", "q": "1"}, {"p": "two one", "q": ["2", "1"]}],
        "deep": [{"x": "one", "more": [{"x": "in one"}]}, {"x": "two one", "more": {"x": "in"}}],
        "up": [{"x": "a"}, {"x": "b"}],
        "n": 5, "d": "2024-01-01", "bool": true, "ip": "1.2.3.4", "ver": "1.2.3", "wild": "w", "comp": "auto",
        "flat": {"a": "b"}, "tc": "a b", "v": [1, 2], "unknown": "field",
    });
    t.ok("PUT", "/a/_doc/1?routing=rr&refresh=true", d);
    let of =
        |f: &str, more: &str| vectors(&get(&t, &format!("/a/_termvectors/1?routing=rr&fields={f}{more}")));
    // Each word with its places and where it is.
    let words = |f: &str| -> BTreeMap<String, Vec<[i64; 3]>> {
        let v = of(f, "");
        let one = |t: &Value| ["position", "start_offset", "end_offset"].map(|k| t[k].as_i64().unwrap_or(-1));
        let l = v[f]["terms"].as_object().unwrap_or_else(|| panic!("{f}: {v}"));
        l.iter()
            .map(|(w, x)| (w.clone(), x["tokens"].as_array().into_iter().flatten().map(one).collect()))
            .collect()
    };
    let list = |l: &[(&str, &[[i64; 3]])]| -> BTreeMap<String, Vec<[i64; 3]>> {
        l.iter().map(|(w, s)| (w.to_string(), s.to_vec())).collect()
    };
    let one: &[[i64; 3]] = &[[0, 0, 3]];
    assert_eq!(words("a"), list(&[("one", one), ("three", &[[102, 8, 13]]), ("two", &[[1, 4, 7]])]));
    let all: &[_] = &[("one", &[[0, 0, 3], [204, 19, 22]][..]), ("two", &[[1, 4, 7]])];
    assert_eq!(
        words("all"),
        list(&[all, &[("three", &[[102, 8, 13]]), ("four", &[[203, 14, 18]])]].concat())
    );
    assert_eq!(words("allk"), list(&[("one two", &[[0, 0, 7]]), ("three", &[[1, 8, 13]])]));
    assert_eq!(words("short"), list(&[("ab", &[[0, 0, 2]])]));
    assert_eq!(words("lower"), list(&[("abc", one)]));
    assert_eq!(words("mot"), list(&[("some", &[[0, 0, 4], [2, 11, 15]]), ("words", &[[1, 5, 10]])]));
    assert_eq!(words("say._2gram"), list(&[("quick brown", &[[0, 0, 11]]), ("brown fox", &[[1, 6, 15]])]));
    assert_eq!(words("say._3gram"), list(&[("quick brown fox", &[[0, 0, 15]])]));
    assert!(words("say._index_prefix").contains_key("quick b"));
    assert_eq!(words("gap"), list(&[("a", &[[0, 0, 1]]), ("b", &[[1, 2, 3]]), ("c", &[[7, 4, 5]])]));
    assert_eq!(words("stop"), list(&[("quick", &[[1, 4, 9]]), ("dead", &[[4, 18, 22]])]));
    let no =
        [("uro", &[[0, 1, 4]][..]), ("😀", &[[1, 5, 7]]), ("naïve", &[[2, 8, 13]]), ("end", &[[3, 14, 17]])];
    assert_eq!(words("no"), list(&no));
    assert_eq!(words("no.raw"), list(&[("€uro 😀 naïve end", &[[0, 0, 17]])]));
    assert_eq!(words("no.keyword"), words("no.raw"));
    assert_eq!(words("yes"), list(&[("a", &[]), ("b", &[])]));
    assert_eq!(words("places"), list(&[("a", &[[0, -1, -1], [102, -1, -1]]), ("b", &[[1, -1, -1]])]));
    assert_eq!(words("ranges"), list(&[("a", &[[-1, 0, 1], [-1, 4, 5]]), ("b", &[[-1, 2, 3]])]));
    assert_eq!(words("obj.p"), list(&[("one", &[[0, 0, 3], [102, 8, 11]]), ("two", &[[101, 4, 7]])]));
    assert_eq!(words("obj.q"), list(&[("1", &[[0, 0, 1], [2, 4, 5]]), ("2", &[[1, 2, 3]])]));
    assert_eq!(words("deep.x"), words("obj.p"));
    assert_eq!(words("deep.more.x"), list(&[("in", &[[0, 0, 2], [102, 7, 9]]), ("one", &[[1, 3, 6]])]));
    assert_eq!(words("up.x"), list(&[("a", &[[0, 0, 1]]), ("b", &[[101, 2, 3]])]));
    assert_eq!(words("_routing"), list(&[("rr", &[[0, 0, 2]])]));
    assert_eq!(words("_ignored"), list(&[("short", &[[0, 0, 5]])]));

    // How often a word is there is not known of these in the index, but it is in the document.
    let docs = of("docs", "&term_statistics=true&positions=false&offsets=false");
    assert_eq!(docs["docs"]["terms"]["x"], json!({"doc_freq": 1, "ttf": 1, "term_freq": 2}));
    assert_eq!(docs["docs"]["field_statistics"], json!({"sum_doc_freq": 2, "doc_count": 1, "sum_ttf": 2}));

    let none =
        ["n", "d", "bool", "ip", "ver", "wild", "comp", "ck", "tc", "v", "al", "flat", "off", "offk", "obj"];
    for f in
        [&none[..], &["deep", "unknown", "nope", "_id", "_source", "_index", "pre._index_prefix"]].concat()
    {
        assert_eq!(of(f, ""), json!({}), "{f}");
    }
    // Only those whose mapping says so, if nothing is asked for.
    assert_eq!(keys(&of("", "")), ["both", "places", "ranges", "yes"]);
    assert_eq!(keys(&of("obj.*", "")), ["obj.p", "obj.q"]);
    assert_eq!(
        keys(&of("*o*,a", "")),
        [
            "_ignored",
            "_routing",
            "a",
            "both",
            "deep.more.x",
            "docs",
            "lower",
            "mot",
            "no",
            "no.keyword",
            "no.raw",
            "obj.p",
            "obj.q",
            "say",
            "short",
            "stop",
        ]
        .into_iter()
        .filter(|f| f.contains('o') || *f == "a")
        .collect::<Vec<_>>()
    );
    assert!(keys(&of("*", "")).len() > 20);

    // Another analyzer shows everything, whatever was kept.
    let b = json!({"fields": ["yes", "allk"], "per_field_analyzer": {"yes": "whitespace", "allk": "standard", "b": "nope"}});
    let r = t.ok("POST", "/a/_termvectors/1?routing=rr", b);
    assert_eq!(keys(&r["term_vectors"]["allk"]["terms"]), ["one", "three", "two"]);
    assert_eq!(r["term_vectors"]["yes"]["terms"]["b"]["tokens"][0]["start_offset"], 2);

    // One that is in no index has all that it has, but nothing that the index does not know.
    let b = json!({"doc": {"a": "x", "say": "q w", "yes": "a", "n": 1, "unknown": "u", "obj.p": "q"}});
    let r = t.ok("POST", "/a/_termvectors", b);
    let l = ["a", "all", "allk", "obj.p", "say", "say._2gram", "say._index_prefix", "yes"];
    assert_eq!(names(&r), l);
    assert_eq!(r["term_vectors"]["yes"]["terms"]["a"]["tokens"][0]["position"], 0);
    assert_eq!(get(&t, "/a/_mapping")["a"]["mappings"]["properties"].get("unknown"), None);
}

type Words = BTreeMap<String, Vec<Value>>;

/// The words of some texts and where each of them is. In `whole` ones there is only one word.
fn model(l: &[String], whole: bool) -> Words {
    let (mut out, mut place, mut start) = (Words::new(), 0, 0);
    for v in l {
        let words: Vec<&str> = if whole { vec![v] } else { v.split(' ').collect() };
        for w in &words {
            let end = start + w.len();
            let spot = json!({"position": place, "start_offset": start, "end_offset": end});
            out.entry(w.to_string()).or_default().push(spot);
            (place, start) = (place + 1, end + 1);
        }
        place += if whole { 0 } else { 100 };
    }
    out
}

/// What is said about the words of each document is what counting them all by hand gives.
fn compare(ask: &[&T], index: &str, docs: &BTreeMap<String, Value>) {
    let fields = ["t", "k", "deep.w"];
    let values = |d: &Value, f: &str| -> Vec<String> {
        let l = match f.split_once('.') {
            None => d[f].as_array().unwrap().clone(),
            Some((a, b)) => d[a].as_array().unwrap().iter().map(|o| o[b].clone()).collect(),
        };
        l.iter().map(|v| v.as_str().unwrap().to_string()).collect()
    };
    let words = |f: &str, l: &[String]| model(l, f == "k");
    let all: BTreeMap<&String, Vec<Words>> =
        docs.iter().map(|(i, d)| (i, fields.map(|f| words(f, &values(d, f))).to_vec())).collect();
    // How often each word is in each document. For an index the objects of a `nested` field are documents as well.
    let counted = fields.map(|f| -> Vec<BTreeMap<String, u64>> {
        let l = docs.values().flat_map(|d| match f.contains('.') {
            true => values(d, f).into_iter().map(|v| vec![v]).collect(),
            false => vec![values(d, f)],
        });
        let times = |l: Vec<Value>| if f == "k" { 1 } else { l.len() as u64 };
        l.map(|l| words(f, &l).into_iter().map(|(w, l)| (w, times(l))).collect()).collect()
    });
    let with = |n: usize| counted[n].iter().filter(|d| !d.is_empty()).count() as u64;
    let common = |n: usize, w: &str| -> (u64, u64) {
        let l: Vec<u64> = counted[n].iter().filter_map(|d| d.get(w).copied()).collect();
        (l.len() as u64, l.iter().sum())
    };
    let mut expected = BTreeMap::new();
    for (id, d) in &all {
        let mut v = json!({});
        for (n, f) in fields.iter().enumerate().filter(|(n, _)| !d[*n].is_empty()) {
            let pairs: usize = counted[n].iter().map(BTreeMap::len).sum();
            let times: u64 = counted[n].iter().flat_map(BTreeMap::values).sum();
            let mut terms = json!({});
            for (w, l) in &d[n] {
                let (docs, ttf) = common(n, w);
                terms[w] = json!({"doc_freq": docs, "ttf": ttf, "term_freq": l.len(), "tokens": l});
            }
            let sums = json!({"sum_doc_freq": pairs, "doc_count": with(n), "sum_ttf": times});
            v[f] = json!({"terms": terms, "field_statistics": sums});
        }
        expected.insert(*id, v);
    }
    let what = json!({"fields": ["t", "k", "deep.w"], "term_statistics": true});
    for (n, t) in ask.iter().enumerate() {
        let b = json!({"ids": docs.keys().collect::<Vec<_>>(), "parameters": what});
        let r = t.ok("POST", &format!("/{index}/_mtermvectors"), b);
        let l = r["docs"].as_array().unwrap();
        assert_eq!(l.len(), docs.len());
        for (d, (id, v)) in l.iter().zip(&expected) {
            assert_eq!(d["_id"], json!(id));
            assert_eq!(&vectors(d), v, "{id} on {n}");
        }
        for id in docs.keys().step_by(7) {
            let r = t.ok("POST", &format!("/{index}/_termvectors/{id}"), what.clone());
            assert_eq!(vectors(&r), expected[id], "{id} on {n}");
        }
    }
    // The best words are those that count most.
    for (id, d) in all.iter().step_by(5) {
        let b = json!({"fields": ["t"], "filter": {"max_num_terms": 2, "min_doc_freq": 2}});
        let r = ask[0].ok("POST", &format!("/{index}/_termvectors/{id}"), b);
        let score = |w: &str, l: &[Value]| {
            let rare = ((with(0) + 1) as f64 / (common(0, w).0 + 1) as f64).ln() + 1.0;
            l.len() as f32 * rare as f32
        };
        let l = d[0].iter().filter(|(w, _)| common(0, w).0 >= 2);
        let scores: BTreeMap<&str, f32> = l.map(|(w, l)| (w.as_str(), score(w, l))).collect();
        let mut best: Vec<f32> = scores.values().copied().collect();
        best.sort_by(|a, b| b.total_cmp(a));
        let found = r["term_vectors"]["t"]["terms"].as_object().cloned().unwrap_or_default();
        let mut shown = vec![];
        for (w, x) in &found {
            shown.push(x["score"].as_f64().unwrap() as f32);
            assert_eq!(scores.get(w.as_str()), shown.last(), "{id} {w}: {r}");
        }
        shown.sort_by(|a, b| b.total_cmp(a));
        assert_eq!(shown, best[..best.len().min(2)], "{id}: {r}");
    }
}

fn letters(seed: &mut u64, most: u64) -> Vec<Value> {
    let mut next = |n: u64| {
        *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (*seed >> 33) % n
    };
    let n = next(most);
    let text = |next: &mut dyn FnMut(u64) -> u64| {
        let n = 1 + next(6);
        // Some letters are more common than others.
        let one = |next: &mut dyn FnMut(u64) -> u64| ((b'a' + (next(5) * next(5)) as u8) as char).to_string();
        (0..n).map(|_| one(next)).collect::<Vec<_>>().join(" ")
    };
    (0..n).map(|_| json!(text(&mut next))).collect()
}

fn random(seed: u64, n: usize) -> BTreeMap<String, Value> {
    let mut s = seed;
    let mut one = |n: usize| {
        let deep: Vec<_> = letters(&mut s, 4).into_iter().map(|w| json!({ "w": w })).collect();
        (n.to_string(), json!({"t": letters(&mut s, 4), "k": letters(&mut s, 3), "deep": deep}))
    };
    (0..n).map(&mut one).collect()
}

fn fill(t: &T, index: &str, docs: &BTreeMap<String, Value>) {
    let b: String = docs.iter().map(|(i, d)| format!("{{\"index\":{{\"_id\":\"{i}\"}}}}\n{d}\n")).collect();
    let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
    assert_eq!(r["errors"], false, "{r}");
}

fn letters_index() -> Value {
    json!({"mappings": {"properties": {
        "t": {"type": "text", "analyzer": "whitespace"}, "k": {"type": "keyword"},
        "deep": {"type": "nested", "properties": {"w": {"type": "text", "analyzer": "whitespace"}}},
    }}})
}

#[test]
fn all_words_are_counted() {
    let t = T::new();
    t.ok("PUT", "/w", letters_index());
    let mut docs = random(7, 60);
    fill(&t, "w", &docs);
    compare(&[&t], "w", &docs);
    // In several segments, some of them with documents that are gone. Those count until they are merged.
    let more = random(8, 90);
    fill(&t, "w", &more.iter().skip(30).map(|(i, d)| (i.clone(), d.clone())).collect());
    docs.extend(more.into_iter().skip(30));
    for id in docs.keys().take(9).cloned().collect::<Vec<_>>() {
        t.ok("DELETE", &format!("/w/_doc/{id}"), Value::Null);
        docs.remove(&id);
    }
    t.ok("POST", "/w/_refresh", Value::Null);
    t.ok("POST", "/w/_forcemerge?max_num_segments=1", Value::Null);
    compare(&[&t], "w", &docs);
}

#[test]
fn on_several_nodes() {
    fn divided(c: &mut Config) {
        let c = c.cluster.as_mut().unwrap();
        // More parts than nodes, so each has several.
        (c.copies, c.shards) = (Some(2), Some(7));
    }
    let l = Nodes::with(3, divided);
    l[0].ok("PUT", "/w", letters_index());
    assert_eq!(get(&l[0], "/w/_settings")["w"]["settings"]["index"]["number_of_shards"], "7");
    let docs = random(9, 80);
    fill(&l[1], "w", &docs);
    l[2].ok("POST", "/w/_refresh", Value::Null);
    compare(&l.up().collect::<Vec<_>>(), "w", &docs);
    // What was just written is counted as well, whoever is asked.
    l[0].ok("PUT", "/w/_settings", json!({"index": {"refresh_interval": "-1"}}));
    l[1].ok("PUT", "/w/_doc/new", json!({"t": ["unheard of"]}));
    for t in l.up() {
        let r = t.ok("GET", "/w/_termvectors/new?fields=t&term_statistics=true", Value::Null);
        assert_eq!(r["term_vectors"]["t"]["terms"]["unheard"]["doc_freq"], 1, "{r}");
    }
    // The routing says on which node a document is.
    for n in 0..8 {
        l[1].ok("PUT", &format!("/w/_doc/r{n}?routing=way{n}"), json!({"t": ["routed"]}));
    }
    for t in l.up() {
        for n in 0..8 {
            let way = format!("way{n}");
            let r = t.ok("GET", &format!("/w/_termvectors/r{n}?fields=_routing&routing={way}"), Value::Null);
            assert_eq!(keys(&r["term_vectors"]["_routing"]["terms"]), [way.as_str()], "{r}");
        }
        let docs: Vec<Value> =
            (0..8).map(|n| json!({"_id": format!("r{n}"), "routing": format!("way{n}")})).collect();
        let r = t.ok("POST", "/w/_mtermvectors", json!({ "docs": docs }));
        assert!(r["docs"].as_array().unwrap().iter().all(|d| d["found"] == true), "{r}");
    }
}

#[test]
fn documents() {
    let t = T::new();
    t.ok(
        "PUT",
        "/a",
        json!({"settings": {"refresh_interval": "-1"}, "aliases": {"other": {}, "way": {"routing": "r"}}}),
    );
    t.ok("PUT", "/a/_doc/1", json!({"t": "one two"}));
    t.ok("PUT", "/a/_doc/r?routing=r", json!({"t": "routed"}));
    t.ok("PUT", "/b/_doc/1", json!({"t": "b"}));
    // It was not searched yet, but it is there.
    let r = get(&t, "/other/_termvectors/1?fields=t&term_statistics=true");
    assert_eq!((&r["_index"], &r["_version"]), (&json!("a"), &json!(1)));
    let x = &r["term_vectors"]["t"];
    assert_eq!(x["terms"]["two"]["doc_freq"], 1, "{r}");
    assert_eq!(x["field_statistics"]["doc_count"], 2);
    let (st, r) = t.req("GET", "/a/_termvectors/9?fields=t", Value::Null);
    let took = &r["took"];
    assert_eq!(
        (st, &r),
        (200, &json!({"_index": "a", "_id": "9", "_version": 0, "found": false, "took": took}))
    );
    assert_eq!(t.req("GET", "/nope/_termvectors/9", Value::Null).0, 404);
    assert_eq!(get(&t, "/a/_termvectors/r?fields=t&routing=r")["found"], true);
    assert_eq!(
        get(&t, "/way/_termvectors/r?fields=t,_routing")["term_vectors"]["_routing"]["terms"],
        json!(
        {"r": {"term_freq": 1, "tokens": [{"position": 0, "start_offset": 0, "end_offset": 1}]}})
    );

    // What the body says counts more than the path, and the URL more than the body. Fields of both are shown.
    let post = |p: &str, b: Value| t.ok("POST", p, b);
    assert_eq!(post("/a/_termvectors/9", json!({"_index": "b", "_id": 1, "fields": ["t"]}))["_index"], "b");
    let r =
        post("/a/_termvectors/1?offsets=true&fields=t", json!({"offsets": false, "fields": ["t.keyword"]}));
    assert_eq!(names(&r), ["t", "t.keyword"]);
    assert_eq!(r["term_vectors"]["t"]["terms"]["one"]["tokens"][0]["end_offset"], 3);
    let bare = json!({"fields": ["t"], "offsets": "false", "positions": false, "field_statistics": false, "payloads": false});
    let r = post("/a/_termvectors/1", bare);
    assert_eq!(
        r["term_vectors"],
        json!({"t": {"terms": {"one": {"term_freq": 1}, "two": {"term_freq": 1}}}})
    );
    let r = post("/a/_termvectors/1?positions=false", json!({"fields": ["t"]}));
    assert_eq!(
        r["term_vectors"]["t"]["terms"]["two"]["tokens"],
        json!([{"start_offset": 4, "end_offset": 7}])
    );
    assert_eq!(post("/a/_termvectors/1", json!({"version": "1", "version_type": "external"}))["found"], true);

    let conflict = why(&t, "/a/_termvectors/1", json!({"version": 7}));
    assert_eq!(conflict.0, 409, "{}", conflict.1);
    for (b, m) in [
        (json!({"foo": 1}), "failed to parse term vectors request. unknown field [foo]"),
        (json!({"fields": "t"}), "failed to parse term vectors request. field [fields] must be an array"),
        (json!({"fields": [null]}), "Expected text but found VALUE_NULL"),
        (json!({"doc": {}}), "failed to parse term vectors request. either [id] or [doc] can be specified, but not both!"),
        (json!({"doc": "x"}), "[doc] has to be an object, not VALUE_STRING"),
        (json!({"offsets": "x"}), "Failed to parse value [x] as only [true] or [false] are allowed."),
        (json!({"offsets": 1}), "Current token (VALUE_NUMBER) not of boolean type"),
        (json!({"version": "x"}), "For input string: \"x\""),
        (json!({"version_type": "force"}), "No version type match [force]"),
        (json!({"dfs": true}), "distributed frequencies is not supported anymore for term vectors"),
        (json!({"filter": null}), "[filter] has to be an object, not VALUE_NULL"),
        (json!({"filter": {"foo": 1}}), "failed to parse term vectors request. the field [foo] is not valid for filter parameter for term vector request"),
        (json!({"filter": {"max_num_terms": 0}}), "[max_num_terms] must be greater than 0"),
        (json!({"filter": {"max_num_terms": "x"}}), "For input string: \"x\""),
        (json!({"filter": {"max_num_terms": []}}), "Current token (START_ARRAY) not numeric in [max_num_terms]"),
        (json!({"fields": ["t"], "per_field_analyzer": {"t": "nope"}}), "failed to find analyzer [nope] for field [t]"),
        (json!({"per_field_analyzer": {"t": 3}}), "expecting the analyzer at [t] to be a String, but found VALUE_NUMBER"),
        (json!({"per_field_analyzer": [1]}), "[per_field_analyzer] has to be an object with the names of analyzers, not START_ARRAY"),
        (json!([1]), "failed to parse term vectors request. expected an object but found START_ARRAY"),
    ] {
        assert_eq!(why(&t, "/a/_termvectors/1", b.clone()), (400, m.into()), "{b}");
    }
    // A document that the index would not take.
    t.ok("PUT", "/fit", json!({"mappings": {"properties": {"v": {"type": "dense_vector", "dims": 2}}}}));
    for d in [json!({"v": [1]}), json!({"_id": "1"})] {
        let (st, r) = t.req("POST", "/fit/_termvectors", json!({ "doc": d }));
        assert_eq!((st, &r["error"]["type"]), (400, &json!("document_parsing_exception")), "{r}");
    }
    let missing = why(&t, "/a/_termvectors", json!({"fields": ["t"]}));
    assert_eq!(missing, (400, "Validation Failed: 1: id or doc is missing;".into()));
    let bad = why(&t, "/a/_termvectors/1?positions=x", Value::Null);
    assert_eq!(bad, (400, "Failed to parse value [x] as only [true] or [false] are allowed.".into()));
}

#[test]
fn many_documents() {
    let t = T::new();
    for (i, id, d) in [("a", "1", "one two"), ("a", "2", "two"), ("b", "1", "b")] {
        t.ok("PUT", &format!("/{i}/_doc/{id}?refresh=true"), json!({ "t": d, "u": "x" }));
    }
    t.ok("PUT", "/a/_doc/r?routing=q", json!({"t": "routed"}));
    let post = |p: &str, b: Value| t.ok("POST", p, b)["docs"].as_array().unwrap().clone();
    let shown = |d: &Value| -> String {
        let l: Vec<String> = match d["term_vectors"].as_object() {
            Some(o) => o.iter().map(|(f, v)| format!("{f}:{}", keys(&v["terms"]).join("+"))).collect(),
            None => vec![d["error"]["type"].as_str().unwrap_or("none").into()],
        };
        format!("{}/{} {}", d["_index"].as_str().unwrap(), d["_id"].as_str().unwrap_or("-"), l.join(" "))
    };
    let all = |l: Vec<Value>| l.iter().map(shown).collect::<Vec<_>>();
    // Each can be about another index, and what is wrong with one does not harm the others.
    let b = json!({"docs": [
        {"_index": "a", "_id": "1", "fields": ["t"]},
        {"_index": "b", "_id": "1", "fields": ["t"]},
        {"_index": "nope", "_id": "1"},
        {"_index": "a", "_id": "9"},
        {"_index": "a", "doc": {"t": "new two"}, "fields": ["t"]},
        {"_index": "a", "_id": "1", "version": 9},
        {"_index": "a", "_id": "2", "fields": ["t"], "per_field_analyzer": {"t": "nope"}},
        {"_index": "a", "_id": "2", "fields": ["u"]},
        {"_index": "a", "_id": "r", "fields": ["t"], "routing": "q"},
    ]});
    let expected = [
        "a/1 t:one+two",
        "b/1 t:b",
        "nope/1 index_not_found_exception",
        "a/9 none",
        "a/- t:new+two",
        "a/1 version_conflict_engine_exception",
        "a/2 illegal_argument_exception",
        "a/2 u:x",
        "a/r t:routed",
    ];
    assert_eq!(all(post("/_mtermvectors", b)), expected);
    // The URL says what is usual, and parameters what is usual for ids. Ids come after documents.
    let b = json!({"ids": ["2"], "docs": [{"_id": "1", "fields": ["t"]}, {"_id": "1"}], "parameters": {"fields": ["u"]}});
    assert_eq!(
        all(post("/a/_mtermvectors?fields=t.keyword", b)),
        ["a/1 t:one+two", "a/1 t.keyword:one two", "a/2 u:x"]
    );
    assert_eq!(
        all(get(&t, "/a/_mtermvectors?ids=1,2&fields=t")["docs"].as_array().unwrap().clone()),
        ["a/1 t:one+two", "a/2 t:two"]
    );
    // Parameters before the documents count for them too, and an id is answered once.
    let b = r#"{"parameters": {"fields": ["u"]}, "docs": [{"_id": "1", "fields": ["t"]}, {"_id": "2"}], "ids": ["2", "2"]}"#;
    let (st, _, l) = t.raw("POST", "/a/_mtermvectors?ids=1,2", b, "");
    let l: Value = serde_json::from_str(&l).unwrap();
    assert_eq!(st, 200, "{l}");
    assert_eq!(
        all(l["docs"].as_array().unwrap().clone()),
        ["a/1 t:one+two", "a/2 u:x", "a/2 u:x", "a/1 u:x"]
    );
    // More than are looked at together, with different questions.
    let index = |n: usize| ["a", "b"][n % 2];
    let docs: Vec<Value> = (0..200)
        .map(|n| json!({"_index": index(n), "_id": "1", "fields": ["t"], "term_statistics": n % 3 == 0, "field_statistics": n % 5 > 0}))
        .collect();
    let l = post("/_mtermvectors", json!({ "docs": docs }));
    assert_eq!(l.len(), 200);
    for (n, d) in l.iter().enumerate() {
        let t = &d["term_vectors"]["t"];
        let sums = if n % 5 > 0 { json!([4, 1][n % 2]) } else { Value::Null };
        assert_eq!(t["field_statistics"]["sum_ttf"], sums, "{n}: {d}");
        let word = &t["terms"][["two", "b"][n % 2]];
        let expected = if n % 3 == 0 { json!(2 - n % 2) } else { Value::Null };
        assert_eq!((&word["doc_freq"], &word["ttf"]), (&expected, &expected), "{n}: {d}");
    }

    for (p, b, m) in [
        ("/a", json!({}), "Validation Failed: 1: multi term vectors: no documents requested;"),
        ("/a", json!({"ids": []}), "Validation Failed: 1: multi term vectors: no documents requested;"),
        (
            "",
            json!({"docs": [{"_index": "a", "_id": "1"}, {"_id": "1"}]}),
            "Validation Failed: 1: index is missing;2: at multi term vectors for doc 1;",
        ),
        (
            "/a",
            json!({"docs": [{}]}),
            "Validation Failed: 1: id or doc is missing;2: at multi term vectors for doc 0;",
        ),
        ("/a", json!({"docs": [1]}), "docs array element should include an object"),
        ("/a", json!({"docs": {}}), "no parameter named [docs] and type OBJECT"),
        ("/a", json!({"ids": [null]}), "ids array element should only contain ids"),
        ("/a", json!({"foo": 1}), "_mtermvectors: Parameter [foo] not supported"),
        (
            "/a",
            json!({"ids": ["1"], "parameters": {"foo": 1}}),
            "failed to parse term vectors request. unknown field [foo]",
        ),
        (
            "/a",
            json!({"docs": [{"_id": "1", "doc": {}}]}),
            "failed to parse term vectors request. either [id] or [doc] can be specified, but not both!",
        ),
        ("/a", json!([]), "failed to parse term vectors request. expected an object but found START_ARRAY"),
    ] {
        assert_eq!(why(&t, &format!("{p}/_mtermvectors"), b.clone()), (400, m.into()), "{b}");
    }
}

#[test]
fn the_best_words() {
    let t = T::new();
    t.ok("PUT", "/a", json!({"settings": {"number_of_shards": 1}}));
    for (id, d) in [(1, "aa aa aa bbb cccc"), (2, "aa bbb"), (3, "aa dd"), (4, "aa")] {
        t.ok("PUT", &format!("/a/_doc/{id}?refresh=true"), json!({ "t": d }));
    }
    let words = |f: Value| {
        let b = json!({"doc": {"t": "aa aa aa bbb cccc 😀😀 zz"}, "fields": ["t"], "filter": f});
        let r = t.ok("POST", "/a/_termvectors", b);
        keys(&r["term_vectors"]["t"]["terms"]).join(" ")
    };
    // Words in no document are only among them if that is asked for. They are the rarest.
    assert_eq!(words(json!({"min_doc_freq": 0, "max_num_terms": 3})), "aa zz 😀");
    assert_eq!(words(json!({})), "aa bbb cccc");
    assert_eq!(words(json!({"max_num_terms": 1})), "aa");
    assert_eq!(words(json!({"max_num_terms": "2"})), "aa cccc");
    assert_eq!(words(json!({"min_term_freq": 2})), "aa");
    assert_eq!(words(json!({"max_term_freq": 2})), "bbb cccc");
    assert_eq!(words(json!({"min_doc_freq": 2})), "aa bbb");
    assert_eq!(words(json!({"max_doc_freq": 2})), "bbb cccc");
    assert_eq!(words(json!({"min_word_length": 3})), "bbb cccc");
    assert_eq!(words(json!({"max_word_length": 3})), "aa bbb");
    assert_eq!(words(json!({"min_word_length": 3, "max_word_length": 3.9})), "bbb");
    let r = t.ok(
        "POST",
        "/a/_termvectors/1",
        json!({"fields": ["t"], "filter": {}, "offsets": false, "positions": false}),
    );
    // 1 + ln(5 / 3)
    assert_eq!(r["term_vectors"]["t"]["terms"]["bbb"], json!({"term_freq": 1, "score": 1.5108256}));
    assert!(r.to_string().contains("\"score\":3.0}"), "{r}");
    // Nothing is said about how common a word is that no document has.
    let b = json!({"doc": {"t": "zz"}, "fields": ["t"], "filter": {"min_doc_freq": 0}, "term_statistics": true,
        "offsets": false, "positions": false});
    let r = t.ok("POST", "/a/_termvectors", b);
    // 1 + ln(5 / 1)
    assert_eq!(r["term_vectors"]["t"]["terms"]["zz"], json!({"term_freq": 1, "score": 2.609438}));
}

#[test]
fn who_sees_what() {
    let t = server(|_| {});
    let root = of(&t, "root");
    for (n, d) in [
        (1, json!({"t": "open words", "h": "canary", "team": "a"})),
        (2, json!({"t": "open canary", "team": "b"})),
    ] {
        root.ok("PUT", &format!("/x/_doc/{n}?refresh=true"), d);
    }
    root.ok("PUT", "/secret/_doc/1?refresh=true", json!({"t": "canary"}));
    add(
        &t,
        "some",
        json!({"indices": [{"names": ["x"], "privileges": ["read"], "query": {"term": {"team": "a"}}}]}),
    );
    let veil = json!({"grant": ["*"], "except": ["h*"]});
    add(&t, "veil", json!({"indices": [{"names": ["x"], "privileges": ["read"], "field_security": veil}]}));
    add(&t, "writer", can(&["x"], &["index"]));

    // Who sees only some documents learns nothing about the others.
    let some = of(&t, "some");
    let r = some.ok("GET", "/x/_termvectors/1?fields=*", Value::Null);
    assert_eq!(names(&r), ["h", "h.keyword", "t", "t.keyword", "team", "team.keyword"]);
    assert!(!r.to_string().contains("statistics"), "{r}");
    assert_eq!(some.ok("GET", "/x/_termvectors/2?fields=*", Value::Null)["found"], false);
    for b in [json!({"term_statistics": true}), json!({"filter": {}})] {
        let (st, v) = some.req("POST", "/x/_termvectors/1", b.clone());
        assert_eq!(st, 403, "{v}");
        let (st, v) =
            some.req("POST", "/x/_termvectors", json!({"doc": {"t": "canary"}, "term_statistics": true}));
        assert!(st == 403 && !v.to_string().contains("doc_freq"), "{v}");
        let v = some.ok("POST", "/x/_mtermvectors", json!({"ids": ["1", "2"], "parameters": b}));
        assert!(
            v["docs"].as_array().unwrap().iter().all(|d| d["error"]["type"] == "security_exception"),
            "{v}"
        );
    }

    // Who does not see a field does not see its words, however they are asked for.
    let veil = of(&t, "veil");
    for f in ["*", "h*", "h", "h.keyword,t", ""] {
        let r = veil.ok("GET", &format!("/x/_termvectors/1?fields={f}&term_statistics=true"), Value::Null);
        assert!(!r.to_string().contains("canary") && !r.to_string().contains("\"h"), "{f}: {r}");
    }
    let b = json!({"doc": {"h": "canary", "t": "open"}, "term_statistics": true});
    let r = veil.ok("POST", "/x/_termvectors", b);
    assert_eq!(names(&r), ["t", "t.keyword"]);
    assert_eq!(r["term_vectors"]["t"]["terms"]["open"]["doc_freq"], 2);

    for who in ["some", "veil", "writer"] {
        let who = of(&t, who);
        who.no("GET", "/secret/_termvectors/1?fields=*", Value::Null);
        who.no("POST", "/secret/_termvectors", json!({"doc": {"t": "canary"}, "term_statistics": true}));
        // What is in the body is checked as well.
        let (_, v) = who.req("POST", "/x/_termvectors/1", json!({"_index": "secret", "fields": ["*"]}));
        assert!(v.get("term_vectors").is_none(), "{v}");
        let (_, v) = who.req(
            "POST",
            "/x/_mtermvectors",
            json!({"docs": [{"_index": "secret", "_id": "1", "fields": ["*"]}]}),
        );
        assert!(!v.to_string().contains("canary"), "{v}");
    }
    of(&t, "writer").no("GET", "/x/_termvectors/1", Value::Null);
}
