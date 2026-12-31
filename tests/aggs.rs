//! Aggregations that Elasticsearch only has in versions that cost something, or that go their own way here.
//! All others are compared with it by `bench/diff_aggs.py` and `bench/diff_types.py`.

mod common;

use common::nodes::Nodes;
use common::*;
use serde_json::{json, Value};

fn agg(t: &T, index: &str, a: Value) -> Value {
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"size": 0, "aggs": {"a": a}}));
    r["aggregations"]["a"].clone()
}

fn refused(t: &T, index: &str, a: Value) -> String {
    let (st, r) = t.req("POST", &format!("/{index}/_search"), json!({"size": 0, "aggs": {"a": a}}));
    assert_eq!(st, 400, "{a}: {r}");
    r["error"]["reason"].as_str().unwrap().to_owned()
}

fn buckets(v: &Value) -> &Vec<Value> {
    v["buckets"].as_array().unwrap_or_else(|| panic!("no buckets: {v}"))
}

/// Keys and how many documents each has.
fn counts(v: &Value) -> Vec<(String, i64)> {
    let text = |k: &Value| k.as_str().map_or_else(|| k.to_string(), str::to_owned);
    buckets(v).iter().map(|b| (text(&b["key"]), b["doc_count"].as_i64().unwrap())).collect()
}

fn pairs(l: &[(&str, i64)]) -> Vec<(String, i64)> {
    l.iter().map(|(k, n)| (k.to_string(), *n)).collect()
}

/// One node, and three with an index in three parts: what they answer has to be the same.
fn both(name: &str, settings: Value, docs: &[Value], check: impl Fn(&T)) {
    let mut maps = json!({"mappings": settings});
    let one = T::new();
    one.ok("PUT", &format!("/{name}"), maps.clone());
    one.bulk(name, docs);
    check(&one);
    let three = Nodes::with(3, |c| c.cluster.as_mut().unwrap().copies = Some(2));
    maps["settings"] = json!({"number_of_shards": 3, "number_of_replicas": 1});
    three[0].ok("PUT", &format!("/{name}"), maps);
    three[0].bulk(name, docs);
    for i in 0..3 {
        check(&three[i]);
    }
}

/// The places of the example in the documentation of Elasticsearch, and what it says about them.
#[test]
fn places() {
    let at = [
        ("ams", 52.374081, 4.912350),
        ("ams", 52.369219, 4.901618),
        ("ams", 52.371667, 4.914722),
        ("ant", 51.222900, 4.405200),
        ("par", 48.861111, 2.336389),
        ("par", 48.860000, 2.327000),
    ];
    let doc = |(i, (c, lat, lon)): (usize, &(&str, f64, f64))| json!({"n": i, "at": {"lat": lat, "lon": lon}, "city": c});
    let mut docs: Vec<Value> = at.iter().enumerate().map(doc).collect();
    docs.push(json!({"n": 6, "city": "nowhere"}));
    let maps = json!({"properties": {"at": {"type": "geo_point"}, "city": {"type": "keyword"}}});
    both("places", maps, &docs, |t| {
        let a = |b: Value| agg(t, "places", b);
        let r = a(json!({"geohex_grid": {"field": "at", "precision": 4}}));
        assert_eq!(
            counts(&r),
            pairs(&[("841969dffffffff", 3), ("841fb47ffffffff", 2), ("841fa4dffffffff", 1)])
        );
        let bounds = json!({"top_left": "POINT (4.9 52.4)", "bottom_right": "POINT (5.0 52.3)"});
        let r = a(json!({"geohex_grid": {"field": "at", "precision": 12, "bounds": bounds}}));
        assert_eq!(counts(&r).iter().map(|c| c.1).sum::<i64>(), 3);
        let r = a(
            json!({"geohex_grid": {"field": "at", "precision": 0, "size": 1}, "aggs": {"n": {"sum": {"field": "n"}}}}),
        );
        assert_eq!(
            (counts(&r), &r["buckets"][0]["n"]["value"]),
            (pairs(&[("801ffffffffffff", 4)]), &json!(6.0))
        );

        let line = |more: Value| {
            let mut b = json!({"point": {"field": "at"}, "sort": {"field": "n"}});
            b.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            json!({ "geo_line": b })
        };
        let r = a(line(json!({"include_sort": true})));
        let points: Vec<Value> = at.iter().map(|(_, lat, lon)| json!([lon, lat])).collect();
        let shape = json!({"type": "LineString", "coordinates": points});
        assert_eq!((&r["type"], &r["geometry"]), (&json!("Feature"), &shape));
        assert_eq!(r["properties"], json!({"complete": true, "sort_values": [0, 1, 2, 3, 4, 5]}));
        let r = a(line(json!({"size": 2, "sort_order": "DESC"})));
        assert_eq!(
            (&r["geometry"]["coordinates"][0], &r["properties"]),
            (&points[5], &json!({"complete": false}))
        );
        let r = a(json!({"terms": {"field": "city"}, "aggs": {"way": line(json!({}))}}));
        let n: Vec<usize> = buckets(&r)
            .iter()
            .map(|b| b["way"]["geometry"]["coordinates"].as_array().map_or(0, Vec::len))
            .collect();
        assert_eq!(n[..2], [3, 2], "{r}");
        for b in [
            json!({"geohex_grid": {"field": "at", "precision": 16}}),
            json!({"geohex_grid": {"field": "city"}}),
            json!({"geo_line": {"point": {"field": "at"}}}),
            line(json!({"size": 0})),
            line(json!({"size": 10_001})),
            line(json!({"sort_order": "up"})),
            json!({"geo_line": {"point": {"field": "city"}, "sort": {"field": "n"}}}),
        ] {
            refused(t, "places", b);
        }
    });
}

#[test]
fn categories_of_messages() {
    let mut docs = Vec::new();
    for i in 0..60 {
        docs.push(json!({"n": i, "level": "info", "msg": format!("User {i} logged in from 10.0.0.{} after {} ms", i % 9, i * 7)}));
        if i % 2 == 0 {
            docs.push(json!({"n": i, "level": "error", "msg": format!("Connection to host-{i}.example.com refused: attempt {i} of 5")}));
        }
        if i % 6 == 0 {
            docs.push(json!({"n": i, "level": "warn", "msg": format!("Disk almost full on /dev/sd{}, {i} % left", i % 3)}));
        }
    }
    docs.push(json!({"n": 1, "level": "info", "msg": "12345 678"}));
    docs.push(json!({"n": 1, "level": "info"}));
    let maps = json!({"properties": {"msg": {"type": "text"}, "level": {"type": "keyword"}}});
    both("logs", maps, &docs, |t| {
        let a = |b: Value| agg(t, "logs", b);
        let r = a(
            json!({"categorize_text": {"field": "msg"}, "aggs": {"l": {"terms": {"field": "level"}}, "n": {"max": {"field": "n"}}}}),
        );
        let l = counts(&r);
        assert_eq!(l[..3].iter().map(|c| c.1).collect::<Vec<_>>(), [60, 30, 10], "{r}");
        for (i, (word, level, max)) in
            [("logged", "info", 59.0), ("refused", "error", 58.0), ("Disk", "warn", 54.0)].iter().enumerate()
        {
            let b = &r["buckets"][i];
            assert!(
                b["key"].as_str().unwrap().contains(word) && b["regex"].as_str().unwrap().contains(word),
                "{b}"
            );
            assert_eq!(counts(&b["l"]), pairs(&[(level, l[i].1)]));
            assert_eq!(b["n"]["value"], json!(max));
        }
        let r = a(json!({"categorize_text": {"field": "msg", "size": 1, "min_doc_count": 20}}));
        assert_eq!(buckets(&r).len(), 1);
        let r = a(json!({"categorize_text": {"field": "msg", "min_doc_count": 20}}));
        assert_eq!(buckets(&r).len(), 2);
        // What a filter finds is taken out before.
        let r = a(
            json!({"categorize_text": {"field": "msg", "categorization_filters": ["logged.*", "Connection.*", "Disk.*"]}}),
        );
        assert!(!r.to_string().contains("logged") && !r.to_string().contains("Disk"), "{r}");
        for b in [
            json!({"field": "msg", "categorization_filters": ["("]}),
            json!({"field": "msg", "categorization_analyzer": "standard"}),
            json!({"field": "n"}),
            json!({"field": "msg", "similarity_threshold": 101}),
            json!({"field": "msg", "size": 0}),
            json!({}),
        ] {
            refused(t, "logs", json!({ "categorize_text": b }));
        }
    });
}

/// Buckets of a width of their own hold the documents they say, below and above others as well.
#[test]
fn widths_that_vary() {
    let docs: Vec<Value> = (0..300)
        .map(|i| json!({"n": i, "kind": (["a", "b"][i % 2]), "v": (i % 3) as f64 * 1000.0 + (i % 10) as f64}))
        .collect();
    let maps = json!({"properties": {"kind": {"type": "keyword"}}});
    both("widths", maps, &docs, |t| {
        let subs = json!({"low": {"min": {"field": "v"}}, "high": {"max": {"field": "v"}}, "mean": {"avg": {"field": "v"}}, "few": {"top_hits": {"size": 2}}});
        let one = json!({"variable_width_histogram": {"field": "v", "buckets": 3}, "aggs": subs});
        let whole = agg(t, "widths", one.clone());
        let by_kind = agg(t, "widths", json!({"terms": {"field": "kind"}, "aggs": {"w": one}}));
        let parts: Vec<&Value> = buckets(&by_kind).iter().map(|b| &b["w"]).collect();
        for (r, n) in [(&whole, 100), (parts[0], 50), (parts[1], 50)] {
            assert_eq!(buckets(r).len(), 3, "{r}");
            for (i, b) in buckets(r).iter().enumerate() {
                assert_eq!(b["doc_count"], n, "{r}");
                let v = |k: &str| b[k]["value"].as_f64().unwrap();
                assert_eq!((b["min"].as_f64(), b["max"].as_f64()), (Some(v("low")), Some(v("high"))), "{b}");
                assert!((b["key"].as_f64().unwrap() - v("mean")).abs() < 1e-6, "{b}");
                assert_eq!((v("low") / 1000.0).floor() as usize, i);
                assert_eq!(b["few"]["hits"]["total"]["value"], n);
                assert_eq!(b["few"]["hits"]["hits"].as_array().unwrap().len(), 2);
            }
        }
        for b in [
            json!({"field": "v", "buckets": 0}),
            json!({"field": "kind"}),
            json!({"field": "v", "buckets": 9, "shard_size": 1}),
        ] {
            refused(t, "widths", json!({ "variable_width_histogram": b }));
        }
    });
}

#[test]
fn samples() {
    let docs: Vec<Value> = (0..200)
        .map(|i| json!({"n": i, "who": format!("w{}", i % 4), "msg": if i % 20 == 0 { "rare word rare rare" } else { "a word among many others that are here" }}))
        .collect();
    let maps = json!({"properties": {"who": {"type": "keyword"}, "msg": {"type": "text"}}});
    both("samples", maps, &docs, |t| {
        let ask = |a: Value| {
            let b = json!({"size": 0, "query": {"match": {"msg": "rare word"}}, "aggs": {"a": a}});
            t.ok("POST", "/samples/_search", b)["aggregations"]["a"].clone()
        };
        // The best ones are taken, from each part of the index as many as asked for.
        let subs = json!({"n": {"stats": {"field": "n"}}, "h": {"top_hits": {"size": 3}}, "w": {"terms": {"field": "who"}}});
        let r = ask(json!({"sampler": {"shard_size": 2}, "aggs": subs}));
        let n = r["doc_count"].as_i64().unwrap();
        assert!((2..=6).contains(&n), "{r}");
        assert_eq!((&r["n"]["count"], counts(&r["w"]).iter().map(|c| c.1).sum::<i64>()), (&json!(n), n));
        let hits = r["h"]["hits"]["hits"].as_array().unwrap();
        assert!(hits.iter().all(|h| h["_source"]["msg"].as_str().unwrap().starts_with("rare")), "{r}");
        assert!(hits.iter().all(|h| h["_score"].as_f64().unwrap() > 0.0));
        let r = ask(json!({"sampler": {"shard_size": 1000}, "aggs": subs}));
        assert_eq!((&r["doc_count"], &r["n"]["sum"]), (&json!(200), &json!(19900.0)));
        // At most one of each.
        let r = ask(json!({"diversified_sampler": {"field": "who", "shard_size": 100}, "aggs": subs}));
        let l = counts(&r["w"]);
        assert!(l.len() == 4 && l.iter().all(|c| (1..=3).contains(&c.1)), "{r}");
        // All are taken here, so that nothing has to be estimated.
        let r = ask(json!({"random_sampler": {"probability": 0.1, "seed": 5}, "aggs": subs}));
        assert_eq!((&r["doc_count"], &r["probability"], &r["seed"]), (&json!(200), &json!(0.1), &json!(5)));
        assert_eq!(r["n"]["sum"], 19900.0);
    });
}

/// Some numbers of which versions up to 0.7.1 had others.
#[test]
fn numbers() {
    let day = 86_400_000i64;
    // Nothing on the third day.
    let docs: Vec<Value> = [0, 1, 3, 4, 5]
        .iter()
        .enumerate()
        .map(|(i, d)| json!({"n": i, "at": 1_767_225_600_000i64 + d * day, "v": (i + 1) * 10, "same": 19}))
        .collect();
    let maps = json!({"properties": {"at": {"type": "date"}}});
    both("numbers", maps, &docs, |t| {
        let r = agg(t, "numbers", json!({"percentiles": {"field": "v", "percents": [0, 25, 50, 90, 100]}}));
        assert_eq!(
            r["values"],
            json!({"0.0": 10.0, "25.0": 20.0, "50.0": 30.0, "90.0": 46.0, "100.0": 50.0})
        );
        let r = agg(t, "numbers", json!({"boxplot": {"field": "v"}}));
        assert_eq!(
            (&r["q1"], &r["q2"], &r["q3"], &r["upper"]),
            (&json!(20.0), &json!(30.0), &json!(40.0), &json!(50.0))
        );
        let r = agg(
            t,
            "numbers",
            json!({
                "date_histogram": {"field": "at", "calendar_interval": "day"},
                "aggs": {
                    "v": {"sum": {"field": "v"}}, "avg": {"avg": {"field": "v"}}, "same": {"avg": {"field": "same"}},
                    "d": {"derivative": {"buckets_path": "avg", "unit": "day"}},
                    "w": {"moving_fn": {"buckets_path": "same", "window": 3, "script": "MovingFunctions.linearWeightedAvg(values)"}},
                    "r": {"rate": {"field": "v", "unit": "hour"}}
                }
            }),
        );
        let b = buckets(&r);
        assert_eq!(b.len(), 6, "{r}");
        assert_eq!((&b[1]["d"]["value"], &b[1]["d"]["normalized_value"]), (&json!(10.0), &json!(10.0)));
        assert_eq!((&b[2]["d"]["value"], &b[3]["d"]["value"]), (&Value::Null, &Value::Null));
        assert_eq!(b[5]["w"]["value"], 19.0, "{r}");
        assert!((b[1]["r"]["value"].as_f64().unwrap() - 20.0 / 24.0).abs() < 1e-9);
    });
}

/// Options that versions up to 0.7.1 accepted and did nothing with. `bench/diff_aggs.py`
/// compares many more of them with Elasticsearch.
#[test]
fn options() {
    let day = 86_400_000i64;
    let start = 1_767_225_600_000i64;
    let docs: Vec<Value> = [0, 1, 3, 4, 5]
        .iter()
        .enumerate()
        .map(|(i, d)| json!({"n": i, "at": start + d * day, "v": (i + 1) * 1000, "k": if i % 2 == 0 { "a" } else { "b" }, "ip": "10.1.2.3"}))
        .chain([json!({"n": 5, "k": "c"})])
        .collect();
    let maps =
        json!({"properties": {"at": {"type": "date"}, "k": {"type": "keyword"}, "ip": {"type": "ip"}}});
    both("options", maps, &docs, |t| {
        let a = |b: Value| agg(t, "options", b);
        let keys = |b: Value| -> Vec<String> { counts(&a(b)).into_iter().map(|c| c.0).collect() };
        let days = |more: Value| {
            let mut h = json!({"field": "at", "calendar_interval": "day", "format": "d MMM"});
            h.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            let r =
                a(json!({"date_histogram": h, "aggs": {"v": {"max": {"field": "v", "format": "#,##0.0"}}}}));
            let text = |b: &Value| b["key_as_string"].as_str().unwrap().to_owned();
            buckets(&r).iter().map(text).collect::<Vec<_>>().join(", ")
        };
        // Order.
        assert_eq!(days(json!({})), "1 Jan, 2 Jan, 3 Jan, 4 Jan, 5 Jan, 6 Jan");
        assert_eq!(days(json!({"order": {"_key": "desc"}})), "6 Jan, 5 Jan, 4 Jan, 3 Jan, 2 Jan, 1 Jan");
        assert_eq!(
            days(json!({"order": {"v": "desc"}, "min_doc_count": 1})),
            "6 Jan, 5 Jan, 4 Jan, 2 Jan, 1 Jan"
        );
        assert_eq!(
            keys(json!({"histogram": {"field": "v", "interval": 2000, "order": {"_count": "desc"}}})),
            ["2000.0", "4000.0", "0.0"]
        );
        // Bounds: the bucket with the end in it is not there, the one with the beginning is.
        let hard = |b: Value| days(json!({"hard_bounds": b}));
        assert_eq!(hard(json!({"min": "2 Jan", "max": "5 Jan"})), "");
        assert_eq!(
            days(json!({"hard_bounds": {"min": start + day, "max": start + 4 * day}})),
            "2 Jan, 3 Jan, 4 Jan"
        );
        assert_eq!(days(json!({"hard_bounds": {"max": start + day + 1}})), "1 Jan");
        assert_eq!(days(json!({"extended_bounds": {"max": start + 6 * day}})).len(), 40 + 7);
        let numbers = |k: &str, b: Value| keys(json!({"histogram": {"field": "v", "interval": 1000, k: b}}));
        assert_eq!(numbers("hard_bounds", json!({"max": 2500})), ["1000.0", "2000.0"]);
        assert_eq!(numbers("hard_bounds", json!({"min": 3500})), ["4000.0", "5000.0"]);
        assert_eq!(numbers("extended_bounds", json!({"min": 0})).len(), 6);
        // Formats.
        let r = a(json!({"stats": {"field": "v", "format": "$#,##0.00"}}));
        assert_eq!((&r["max_as_string"], &r["sum_as_string"]), (&json!("$5,000.00"), &json!("$15,000.00")));
        let r =
            a(json!({"range": {"field": "v", "ranges": [{"to": 2000}, {"from": 2000}], "format": "0.0"}}));
        assert_eq!(counts(&r), pairs(&[("*-2000.0", 1), ("2000.0-*", 4)]));
        let range = |r: Value, f: &str| a(json!({"date_range": {"field": "at", "ranges": [r], "format": f}}));
        let r = range(json!({"from": "02/01/2026", "to": "05/01/2026"}), "dd/MM/yyyy");
        assert_eq!(counts(&r), pairs(&[("02/01/2026-05/01/2026", 2)]));
        let r = range(json!({"from": start / 1000 + 86_400}), "epoch_second");
        assert_eq!(counts(&r), pairs(&[("1767312000-*", 4)]));
        assert_eq!(counts(&range(json!({"to": 2027}), "yyyy")), pairs(&[("*-2027", 5)]));
        let r = a(
            json!({"date_range": {"field": "at", "ranges": [{"from": "2026-01-02"}], "time_zone": "+02:00"}}),
        );
        assert_eq!(counts(&r), pairs(&[("2026-01-02T00:00:00.000+02:00-*", 4)]));
        // Values for documents without one.
        let r = a(json!({"ip_prefix": {"field": "ip", "prefix_length": 8, "missing": "192.168.0.1"}}));
        assert_eq!(counts(&r), pairs(&[("10.0.0.0", 5), ("192.0.0.0", 1)]));
        let r = a(
            json!({"multi_terms": {"terms": [{"field": "k"}, {"field": "v", "missing": 7}], "size": 1, "order": {"_key": "desc"}}}),
        );
        assert_eq!(buckets(&r)[0]["key_as_string"], "c|7");
        // How it is written.
        let r = a(
            json!({"filters": {"keyed": false, "filters": {"x": {"term": {"k": "a"}}, "y": {"match_all": {}}}}}),
        );
        assert_eq!(counts(&r), pairs(&[("x", 3), ("y", 6)]));
        let r = a(json!({"terms": {"field": "k", "show_term_doc_count_error": true}}));
        assert_eq!(buckets(&r)[0]["doc_count_error_upper_bound"], 0);
        let r = a(json!({"top_hits": {"size": 1, "sort": [{"n": "desc"}], "track_scores": true}}));
        assert_eq!((&r["hits"]["max_score"], &r["hits"]["hits"][0]["_score"]), (&json!(1.0), &json!(1.0)));
        let r = a(json!({"extended_stats": {"field": "v", "sigma": 0}}));
        assert_eq!(r["std_deviation_bounds"]["upper"], 3000.0);
    });
}

/// What cannot be is an error, and not something else than was asked for.
#[test]
fn wrong_options() {
    let t = T::new();
    let maps = json!({"mappings": {"properties": {"at": {"type": "date"}, "k": {"type": "keyword"}}}});
    t.ok("PUT", "/wrong", maps);
    t.bulk("wrong", &[json!({"at": 1_767_225_600_000i64, "k": "a", "v": 1})]);
    let day =
        |k: &str, v: Value| json!({"date_histogram": {"field": "at", "calendar_interval": "day", k: v}});
    let ten = |k: &str, v: Value| json!({"histogram": {"field": "v", "interval": 10, k: v}});
    let terms =
        |k: &str, v: Value| json!({"terms": {"field": "k", k: v}, "aggs": {"s": {"stats": {"field": "v"}}}});
    for a in [
        terms("order", json!({"_count": "up"})),
        terms("order", json!({"nope": "asc"})),
        terms("order", json!({"s": "asc"})),
        terms("order", json!({"s.nope": "asc"})),
        terms("format", json!("0.0")),
        terms("size", json!(0)),
        day("order", json!("asc")),
        day("format", json!("yyyy-bb")),
        day("hard_bounds", json!({"min": "x"})),
        day("hard_bounds", json!({"min": 5, "max": 4})),
        day("extended_bounds", json!([1, 2])),
        ten("extended_bounds", json!({"min": 5, "max": 4})),
        ten("extended_bounds", json!({"from": 5})),
        ten("format", json!("0.0.0")),
        json!({"histogram": {"field": "v", "interval": 1, "hard_bounds": {"max": 5}, "extended_bounds": {"max": 6}}}),
        json!({"date_range": {"field": "at", "format": "dd/MM/yyyy", "ranges": [{"from": "2026-01-01"}]}}),
        json!({"date_range": {"field": "at", "format": "yyyyMMdd", "ranges": [{"from": 2026}]}}),
        json!({"date_range": {"field": "at", "time_zone": "Mars/Base", "ranges": [{"from": "2026"}]}}),
        json!({"extended_stats": {"field": "v", "sigma": -1}}),
        json!({"percentiles": {"field": "v", "percents": [101]}}),
        json!({"median_absolute_deviation": {"field": "v", "compression": 0}}),
        json!({"avg": {"field": "v", "order": "x"}}),
    ] {
        refused(&t, "wrong", a);
    }
}

/// Nothing of this may stop the server, and all of it has an answer soon.
#[test]
fn too_much() {
    let t = T::new();
    t.ok("PUT", "/much", json!({"mappings": {"properties": {"p": {"type": "geo_point"}, "msg": {"type": "text"}, "w": {"type": "keyword"}}}}));
    let docs: Vec<Value> = (0..300)
        .map(|i| json!({"n": i, "p": [i % 180, i % 90], "w": format!("w{}", i % 5), "msg": format!("line {i} of many")}))
        .collect();
    t.bulk("much", &docs);
    let kinds = [
        json!({"sampler": {"shard_size": 1000}}),
        json!({"variable_width_histogram": {"field": "n", "buckets": 4}}),
        json!({"categorize_text": {"field": "msg"}}),
        json!({"diversified_sampler": {"field": "w", "shard_size": 1000}}),
        json!({"significant_terms": {"field": "w", "min_doc_count": 1}}),
        json!({"geohex_grid": {"field": "p", "precision": 2}}),
    ];
    for deep in [6, 9, 18, 100, 3000] {
        // As text: so deep a value cannot even be dropped here.
        let mut a = r#"{"string_stats": {"field": "w"}}"#.to_string();
        for i in 0..deep {
            let k = kinds[i % kinds.len()].to_string();
            a = format!("{}, \"aggs\": {{\"x\": {a}}}}}", k.strip_suffix('}').unwrap());
        }
        let b = format!(r#"{{"size": 0, "aggs": {{"a": {a}}}}}"#);
        let (st, _, r) = t.raw("POST", "/much/_search", &b, "Content-Type: application/json\r\n");
        assert!(st == if deep < 10 { 200 } else { 400 }, "{deep}: {st} {}", &r[..r.len().min(300)]);
    }
    for most in [json!(2_147_483_647i64), json!(i64::MAX), json!(1e300), json!(-1), json!("many"), json!([])]
    {
        for (kind, option) in [
            ("sampler", "shard_size"),
            ("diversified_sampler", "shard_size"),
            ("diversified_sampler", "max_docs_per_value"),
            ("variable_width_histogram", "buckets"),
            ("variable_width_histogram", "shard_size"),
            ("categorize_text", "size"),
            ("categorize_text", "shard_size"),
            ("significant_terms", "size"),
            ("geohex_grid", "precision"),
            ("geohex_grid", "size"),
            ("ip_prefix", "prefix_length"),
        ] {
            let field = match kind {
                "categorize_text" => "msg",
                "variable_width_histogram" => "n",
                "geohex_grid" => "p",
                _ => "w",
            };
            let mut b = if kind == "sampler" { json!({}) } else { json!({ "field": field }) };
            b[option] = most.clone();
            let (st, r) = t.req("POST", "/much/_search", json!({"size": 0, "aggs": {"a": {kind: b}}}));
            assert!(st == 200 || st == 400, "{kind} {option} {most}: {st} {r}");
        }
    }
    assert_eq!(t.ok("GET", "/much/_count", Value::Null)["count"], 300);
}

/// From objects back to those around them, and to where there are none.
#[test]
fn objects_and_back() {
    let settings = json!({"properties": {"n": {"type": "long"}, "o": {"properties": {"x": {"type": "long"}}},
        "a": {"type": "nested", "properties": {"b": {"type": "nested"}}}, "z": {"type": "nested"}}});
    let docs: Vec<Value> = (0..9)
        .map(
            |n| json!({"n": n, "o": {"x": 1}, "a": [{"b": [{"w": 1}, {"w": 2}]}, {"v": 2}], "z": [{"v": 1}]}),
        )
        .collect();
    both("deep", settings, &docs, |t| {
        for (path, back, objects, there) in [
            ("a.b", None, 18, 9),
            ("a.b", Some("a"), 18, 9),
            ("a.b", Some("a.b"), 18, 18),
            ("a", None, 18, 9),
            ("a", Some("a"), 18, 18),
            // Nothing of that is around them.
            ("a", Some("a.b"), 18, 0),
            ("z", Some("a"), 9, 0),
            ("a", Some("o"), 18, 0),
            ("a", Some("none"), 18, 0),
            ("none", None, 0, 0),
            ("o", None, 0, 0),
        ] {
            let to = back.map_or(json!({}), |b| json!({"path": b}));
            let ends = json!({"r": {"reverse_nested": to, "aggs": {"m": {"max": {"field": "n"}}}}});
            let r = agg(t, "deep", json!({"nested": {"path": path}, "aggs": ends}));
            assert_eq!(r["doc_count"], objects, "{path} {back:?}: {r}");
            assert_eq!(r["r"]["doc_count"].as_i64().unwrap_or(0), there, "{path} {back:?}: {r}");
            let whole = there > 0 && back.is_none();
            assert_eq!(r["r"]["m"]["value"].as_f64(), whole.then_some(8.0), "{path} {back:?}: {r}");
        }
    });
}
