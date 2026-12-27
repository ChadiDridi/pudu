//! What suggests words, sentences and whole inputs. A server alone and the nodes of a divided cluster have to give the
//! same answers. What is expected here is what Elasticsearch 8.17 says.

mod common;

use common::nodes::*;
use common::*;
use serde_json::{json, Value};

/// Asks a server alone, and the last of three nodes that share the work.
fn both(f: impl Fn(&T)) {
    f(&T::new());
    let l = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    f(&l[2]);
}

fn send(t: &T, index: &str, l: &[(&str, Value)]) {
    let b: String = l.iter().map(|(id, d)| format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{d}\n")).collect();
    let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
    assert_eq!(r["errors"], false, "{r}");
}

/// The entries of one suggestion.
fn ask(t: &T, index: &str, s: Value) -> Vec<Value> {
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"suggest": {"x": s}}));
    assert_eq!(r["hits"]["hits"], json!([]), "{r}");
    r["suggest"]["x"].as_array().unwrap_or_else(|| panic!("{r}")).clone()
}

fn texts(e: &Value) -> Vec<&str> {
    e["options"].as_array().unwrap().iter().map(|o| o["text"].as_str().unwrap()).collect()
}

/// The options for the start of an input: which one of which document.
fn begin(t: &T, index: &str, start: &str, mut o: Value) -> Vec<(String, String)> {
    if o.get("field").is_none() {
        o["field"] = json!("s");
    }
    options(&ask(t, index, json!({"prefix": start, "completion": o})))
}

fn options(l: &[Value]) -> Vec<(String, String)> {
    let one = |o: &Value| (o["_id"].as_str().unwrap().into(), o["text"].as_str().unwrap().into());
    assert_eq!(l.len(), 1);
    l[0]["options"].as_array().unwrap().iter().map(one).collect()
}

fn ids(l: &[(String, String)]) -> Vec<&str> {
    l.iter().map(|o| o.0.as_str()).collect()
}

fn why(r: (u16, Value)) -> String {
    assert_eq!(r.0, 400, "{}", r.1);
    r.1["error"]["root_cause"][0]["reason"].as_str().unwrap().into()
}

const TITLES: [&str; 8] = [
    "nobel prize for literature",
    "nobel prize for physics",
    "nobel prize for peace",
    "the noble knight",
    "price of literature",
    "a prize for physics",
    "nobel lecture",
    "the quick brown fox",
];

fn titles(t: &T) {
    let shingles = json!({"analysis": {
        "filter": {"three": {"type": "shingle", "min_shingle_size": 2, "max_shingle_size": 3}},
        "analyzer": {"tri": {"tokenizer": "standard", "filter": ["lowercase", "three"]}}}});
    let fields = json!({"tri": {"type": "text", "analyzer": "tri"}});
    let mapping = json!({"properties": {"t": {"type": "text", "fields": fields}, "k": {"type": "keyword"}}});
    t.ok("PUT", "/titles", json!({"settings": shingles, "mappings": mapping}));
    // Each part of a divided index gets each of them many times.
    let l: Vec<_> =
        (0..240).map(|n| (n.to_string(), json!({"t": TITLES[n % 8], "k": TITLES[n % 8]}))).collect();
    send(t, "titles", &l.iter().map(|(i, d)| (i.as_str(), d.clone())).collect::<Vec<_>>());
}

#[test]
fn words_that_may_be_meant() {
    both(|t| {
        titles(t);
        let l = ask(t, "titles", json!({"text": "Nobl  prixe quick", "term": {"field": "t"}}));
        let place = |e: &Value| (e["text"].clone(), e["offset"].clone(), e["length"].clone());
        let want = [("nobl", 0, 4), ("prixe", 6, 5), ("quick", 12, 5)];
        assert_eq!(
            l.iter().map(place).collect::<Vec<_>>(),
            want.map(|(t, o, n)| (json!(t), json!(o), json!(n)))
        );
        assert_eq!(texts(&l[0]), ["nobel", "noble"]);
        assert_eq!(l[0]["options"][0], json!({"text": "nobel", "score": 0.75, "freq": 120}));
        assert_eq!(texts(&l[1]), ["prize", "price"]);
        // This one is there.
        assert_eq!(l[2]["options"], json!([]));

        let one = |o: Value| {
            let mut o = o;
            o["field"] = json!("t");
            let l = ask(t, "titles", json!({"text": "noble", "term": o}));
            texts(&l[0]).iter().map(|s| s.to_string()).collect::<Vec<_>>()
        };
        // It is there, and in more than one of a hundred documents.
        assert!(one(json!({})).is_empty() && one(json!({"suggest_mode": "popular"})).is_empty());
        assert_eq!(one(json!({"suggest_mode": "popular", "max_term_freq": 1000})), ["nobel"]);
        assert_eq!(one(json!({"suggest_mode": "always", "max_edits": 1, "max_term_freq": 1000})), ["nobel"]);
        assert!(one(json!({"suggest_mode": "always", "prefix_length": 4, "max_term_freq": 1000})).is_empty());
        assert!(
            one(json!({"suggest_mode": "always", "min_word_length": 6, "max_term_freq": 1000})).is_empty()
        );
        let l = ask(
            t,
            "titles",
            json!({"text": "prixe", "term": {"field": "t", "sort": "frequency", "size": 1}}),
        );
        assert_eq!(l[0]["options"], json!([{"text": "prize", "score": 0.8, "freq": 120}]));

        // Beside a search, and several at once with one text.
        let r = t.ok(
            "POST",
            "/titles/_search?typed_keys=true",
            json!({"size": 1, "query": {"match": {"t": "fox"}},
            "suggest": {"text": "knigt", "a": {"term": {"field": "t"}}, "b": {"phrase": {"field": "t"}}}}),
        );
        assert_eq!(r["hits"]["total"]["value"], 30);
        assert_eq!(texts(&r["suggest"]["term#a"][0]), ["knight"]);
        assert_eq!(texts(&r["suggest"]["phrase#b"][0]), ["knight"]);
        let r = t.ok(
            "GET",
            "/titles/_search?size=0&suggest_field=t&suggest_text=knigt&suggest_mode=always",
            Value::Null,
        );
        assert_eq!(texts(&r["suggest"]["t"][0]), ["knight"]);

        let bad = |s: Value| why(t.req("POST", "/titles/_search", json!({"suggest": s})));
        assert_eq!(
            bad(json!({"x": {"text": "a", "term": {"field": "nope"}}})),
            "no mapping found for field [nope]"
        );
        assert_eq!(bad(json!({"x": {"term": {"field": "t"}}})), "The required text option is missing");
        assert_eq!(
            bad(json!({"x": {"text": "a", "term": {"field": "t", "max_edits": 3}}})),
            "maxEdits must be between 1 and 2"
        );
    });
}

#[test]
fn sentences_that_may_be_meant() {
    both(|t| {
        titles(t);
        let phrase = |text: &str, o: Value| {
            let mut o = o;
            if o.get("field").is_none() {
                o["field"] = json!("t.tri");
            }
            let l = ask(t, "titles", json!({"text": text, "phrase": o}));
            assert_eq!((l.len(), l[0]["text"].as_str()), (1, Some(text)));
            l[0].clone()
        };
        let e = phrase(
            "nobl prixe for litrature",
            json!({"max_errors": 3, "highlight": {"pre_tag": "<", "post_tag": ">"}}),
        );
        assert_eq!(e["options"][0]["text"], "nobel prize for literature");
        assert_eq!(e["options"][0]["highlighted"], "<nobel prize> for <literature>");
        // By itself, half of the words may be wrong.
        assert_eq!(texts(&phrase("nobl prize for litrature", json!({})))[0], "nobel prize for literature");
        assert!(texts(&phrase("nobel prize", json!({}))).is_empty());
        let e = phrase(
            "the quik brown fox",
            json!({"direct_generator": [{"field": "t", "suggest_mode": "always"}]}),
        );
        assert_eq!(texts(&e), ["the quick brown fox"]);
        // Only what finds something, or what does is marked.
        let find = json!({"source": {"match_phrase": {"t": "{{suggestion}}"}}});
        let o = |prune: bool| json!({"max_errors": 3, "confidence": 0, "collate": {"query": find, "prune": prune}});
        let e = phrase("nobl prixe for physics", o(false));
        assert!(!texts(&e).is_empty());
        for s in texts(&e) {
            assert!(TITLES.iter().any(|t| t.contains(s)), "{s}");
        }
        let e = phrase("nobl prixe for physics", o(true));
        let marks: Vec<_> =
            e["options"].as_array().unwrap().iter().map(|o| o["collate_match"].clone()).collect();
        assert!(marks.contains(&json!(true)) && marks.contains(&json!(false)), "{e}");
        let r = t.req(
            "POST",
            "/titles/_search",
            json!({"suggest": {"x": {"text": "a", "phrase": {"field": "t", "nope": 1}}}}),
        );
        assert_eq!(why(r), "suggester[phrase] doesn't support field [nope]");
    });
}

fn hotels(t: &T) {
    let places = json!([{"name": "kind", "type": "category"}, {"name": "at", "type": "geo", "precision": 5, "path": "at"}]);
    let rooms =
        json!({"type": "nested", "properties": {"s": {"type": "completion"}, "beds": {"type": "long"}}});
    t.ok(
        "PUT",
        "/hotels",
        json!({"mappings": {"properties": {
        "s": {"type": "completion"}, "at": {"type": "geo_point"}, "rooms": rooms,
        "c": {"type": "completion", "contexts": places},
        "stop": {"type": "completion", "analyzer": "stop"}}}}),
    );
    send(
        t,
        "hotels",
        &[
            (
                "1",
                json!({"s": {"input": ["Hotel Monaco", "Monaco"], "weight": 10}, "stop": "The Monaco",
            "at": "48.85,2.35", "c": {"input": "hotel monaco", "weight": 3, "contexts": {"kind": ["sea", "old"]}},
            "rooms": [{"s": "blue room", "beds": 1}, {"s": {"input": "big room", "weight": 9}, "beds": 4}]}),
            ),
            (
                "2",
                json!({"s": {"input": "Hotel Mercier", "weight": 5}, "at": "48.86,2.36",
            "c": {"input": "hotel mercier", "weight": 4, "contexts": {"kind": "city"}}}),
            ),
            (
                "3",
                json!({"s": ["hotel marriott", "Marriott"], "at": "40.7,-74.0",
            "c": {"input": "hotel marriott", "weight": 5, "contexts": {"kind": "city"}}}),
            ),
            ("4", json!({"s": {"input": "Hostel", "weight": 7}})),
            ("5", json!({"s": [{"input": "Hotel Monaco", "weight": 2}, {"input": "Zeta", "weight": 20}]})),
            ("6", json!({"n": 1})),
        ],
    );
}

#[test]
fn inputs_that_begin_like_this() {
    both(|t| {
        hotels(t);
        let s = |start: &str, o: Value| begin(t, "hotels", start, o);
        let pair = |l: &[(&str, &str)]| -> Vec<(String, String)> {
            l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
        };
        let all = [
            ("1", "Hotel Monaco"),
            ("4", "Hostel"),
            ("2", "Hotel Mercier"),
            ("5", "Hotel Monaco"),
            ("3", "hotel marriott"),
        ];
        assert_eq!(s("ho", json!({})), pair(&all));
        assert_eq!(s("HO", json!({"size": 2})), pair(&all[..2]));
        assert_eq!(ids(&s("hotel", json!({}))), ["1", "2", "5", "3"]);
        // A space at the end is nothing.
        assert_eq!(ids(&s("hotel ", json!({}))), ["1", "2", "5", "3"]);
        assert_eq!(ids(&s("hotel m", json!({"skip_duplicates": true}))), ["1", "2", "3"]);
        assert_eq!(s("mo", json!({})), pair(&[("1", "Monaco")]));
        assert!(s("x", json!({})).is_empty() && s("", json!({})).is_empty());
        // With mistakes, and as a pattern.
        assert_eq!(ids(&s("hotle mo", json!({"fuzzy": {"fuzziness": 1}}))), ["1", "5"]);
        assert!(s("hotle mo", json!({"fuzzy": {"fuzziness": 1, "transpositions": false}})).is_empty());
        assert!(s("ohtel", json!({"fuzzy": {"prefix_length": 1}})).is_empty());
        let r = |p: &str| options(&ask(t, "hotels", json!({"regex": p, "completion": {"field": "s"}})));
        assert_eq!(ids(&r("ho(s|x)")), ["4"]);
        assert_eq!(ids(&r("(mon|mar)")), ["1", "3"]);
        // Words that are left out keep their place.
        assert_eq!(ids(&s("the mon", json!({"field": "stop"}))), ["1"]);
        assert!(s("mon", json!({"field": "stop"})).is_empty());

        // An option is a hit: its document can be shown.
        let r = t.ok(
            "POST",
            "/hotels/_search?typed_keys=true",
            json!({"_source": ["n", "s.weight"], "suggest": {
            "x": {"prefix": "hotel mo", "completion": {"field": "s", "size": 1}}}}),
        );
        let o = &r["suggest"]["completion#x"][0]["options"][0];
        assert_eq!(
            *o,
            json!({"text": "Hotel Monaco", "_index": "hotels", "_id": "1", "_score": 10.0,
            "_source": {"s": {"weight": 10}}})
        );

        // Documents that change or go take their inputs with them.
        t.ok("PUT", "/hotels/_doc/2?refresh=true", json!({"s": "Pension Mercier"}));
        t.ok("DELETE", "/hotels/_doc/4?refresh=true", Value::Null);
        assert_eq!(ids(&s("ho", json!({}))), ["1", "5", "3"]);
        assert_eq!(ids(&s("pens", json!({}))), ["2"]);
    });
}

#[test]
fn inputs_with_contexts_and_in_objects() {
    both(|t| {
        hotels(t);
        let c = |start: &str, contexts: Value| {
            let l = ask(
                t,
                "hotels",
                json!({"prefix": start, "completion": {"field": "c", "contexts": contexts}}),
            );
            let one = |o: &Value| (o["_id"].as_str().unwrap().to_string(), o["_score"].as_f64().unwrap());
            l[0]["options"].as_array().unwrap().iter().map(one).collect::<Vec<_>>()
        };
        let is = |l: &[(&str, f64)]| l.iter().map(|(i, s)| (i.to_string(), *s)).collect::<Vec<_>>();
        assert_eq!(c("hot", json!({"kind": "city"})), is(&[("3", 5.0), ("2", 4.0)]));
        assert_eq!(
            c("hot", json!({"kind": [{"context": "sea", "boost": 5}, "city"]})),
            is(&[("1", 15.0), ("3", 5.0), ("2", 4.0)])
        );
        assert_eq!(c("hot", json!({"kind": {"context": "s", "prefix": true}})), is(&[("1", 3.0)]));
        // The place comes from another field.
        let paris = json!({"lat": 48.85, "lon": 2.35});
        assert_eq!(c("hot", json!({"at": paris})), is(&[("2", 4.0), ("1", 3.0)]));
        assert_eq!(c("hot", json!({"at": {"context": paris, "precision": 1, "neighbours": []}})).len(), 2);
        let l = ask(
            t,
            "hotels",
            json!({"prefix": "hot", "completion": {"field": "c", "contexts": {"kind": "sea"}}}),
        );
        assert_eq!(l[0]["options"][0]["contexts"], json!({"kind": ["sea"]}));
        let r = t.req(
            "POST",
            "/hotels/_search",
            json!({"suggest": {"x": {"prefix": "h", "completion": {"field": "c"}}}}),
        );
        assert_eq!(why(r), "Missing mandatory contexts in context query");

        // Objects have inputs of their own, and are shown alone.
        let l = ask(t, "hotels", json!({"prefix": "b", "completion": {"field": "rooms.s"}}));
        let o = l[0]["options"].as_array().unwrap();
        let of = |o: &Value| {
            (
                o["text"].clone(),
                o["_id"].clone(),
                o["_nested"]["offset"].clone(),
                o["_source"]["beds"].clone(),
            )
        };
        assert_eq!(
            o.iter().map(of).collect::<Vec<_>>(),
            [
                (json!("big room"), json!("1"), json!(1), json!(4)),
                (json!("blue room"), json!("1"), json!(0), json!(1))
            ]
        );
    });
}

#[test]
fn fields_with_inputs() {
    let t = &T::new();
    hotels(t);
    // How it is written down, and shown.
    let m = t.ok("GET", "/hotels/_mapping/field/s,rooms.*", Value::Null);
    assert_eq!(
        m["hotels"]["mappings"]["s"],
        json!({"full_name": "s", "mapping": {"s": {"type": "completion",
        "analyzer": "simple", "preserve_separators": true, "preserve_position_increments": true, "max_input_length": 50}}})
    );
    assert_eq!(m["hotels"]["mappings"]["rooms.beds"]["mapping"], json!({"beds": {"type": "long"}}));
    assert_eq!(t.ok("GET", "/hotels/_mapping/field/nope", Value::Null), json!({"hotels": {"mappings": {}}}));
    let r = t.ok(
        "POST",
        "/hotels/_search",
        json!({"query": {"exists": {"field": "s"}}, "fields": ["s"], "sort": "_doc"}),
    );
    assert_eq!(r["hits"]["total"]["value"], 5);
    assert_eq!(r["hits"]["hits"][2]["fields"]["s"], json!(["hotel marriott", "Marriott"]));

    // What is wrong is refused, always.
    let doc = |b: Value| why(t.req("PUT", "/hotels/_doc/9", b)).split_once("failed").unwrap().1.to_string();
    assert_eq!(doc(json!({"s": 5})), " to parse [s]: expected text or object, but got VALUE_NUMBER");
    assert_eq!(
        doc(json!({"s": {"input": "a", "weight": -1}})),
        " to parse: weight must be in the interval [0..2147483647], but was [-1]"
    );
    assert!(doc(json!({"s": {"input": "a", "nope": 1}})).starts_with(" to parse: unknown field name [nope]"));
    let make = |f: Value| t.req("PUT", "/other", json!({"mappings": {"properties": {"s": f}}}));
    assert!(why(make(json!({"type": "completion", "analyzer": "nope"})))
        .contains("analyzer [nope] has not been configured in mappings"));
    assert!(why(make(json!({"type": "completion", "contexts": [{"name": "a", "type": "nope"}]})))
        .contains("[nope]"));
    let change = json!({"properties": {"s": {"type": "completion", "analyzer": "standard"}}});
    assert!(why(t.req("PUT", "/hotels/_mapping", change))
        .contains("Cannot update parameter [analyzer] from [simple] to [standard]"));
    let sort = t.req("POST", "/hotels/_search", json!({"sort": "s"}));
    assert_eq!(why(sort), "Fielddata is not supported on field [s] of type [completion]");
    let bad = |c: Value| {
        why(t.req("POST", "/hotels/_search", json!({"suggest": {"x": {"prefix": "h", "completion": c}}})))
    };
    assert_eq!(bad(json!({"field": "at"})), "Field [at] is not a completion suggest field");
    assert_eq!(bad(json!({"field": "nope"})), "no mapping found for field [nope]");
}

#[test]
fn inputs_stay_after_a_start() {
    let d = dir();
    let mut t = T::with(config(&d), d.clone());
    hotels(&t);
    let want = begin(&t, "hotels", "ho", json!({}));
    assert_eq!(want.len(), 5);
    t.stop();
    let mut again = T::with(config(&d), d.clone());
    assert_eq!(begin(&again, "hotels", "ho", json!({})), want);
    again.ok("PUT", "/hotels/_doc/7?refresh=true", json!({"s": {"input": "Hovel", "weight": 99}}));
    again.ok("POST", "/hotels/_forcemerge?max_num_segments=1", Value::Null);
    assert_eq!(ids(&begin(&again, "hotels", "ho", json!({"size": 9}))), ["7", "1", "4", "2", "5", "3"]);
    again.stop();
}

#[test]
fn parts_of_a_document_and_strict_counts() {
    let t = &T::new();
    t.ok("PUT", "/a/_doc/1?refresh=true", json!({"b": {"c": 1, "d": 2}, "e": 3}));
    let get = |q: &str| t.ok("GET", &format!("/a/_source/1?{q}"), Value::Null);
    assert_eq!(get(""), json!({"b": {"c": 1, "d": 2}, "e": 3}));
    assert_eq!(get("_source=b.c"), json!({"b": {"c": 1}}));
    assert_eq!(get("_source_includes=b&_source_excludes=b.c"), json!({"b": {"d": 2}}));
    assert_eq!(
        why(t.req("GET", "/a/_source/1?_source=false", Value::Null)),
        "Validation Failed: 1: fetching source can not be disabled;"
    );
    // A count that does not know what it is asked would be a wrong one.
    assert_eq!(t.ok("POST", "/a/_count", json!({"query": {"term": {"e": 4}}}))["count"], 0);
    assert!(why(t.req("POST", "/a/_count", json!({"qurey": {"term": {"e": 4}}}))).contains("[qurey]"));
}
