//! Dates down to the nanosecond. How requests answer is compared with a real Elasticsearch in `bench/diff_nanos.py`;
//! here it is about what becomes of them in merges, copies, several nodes and indices of older versions.

mod common;

use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use common::nodes::Nodes;
use common::{config, dir, wait, T};
use serde_json::{json, Value};

const NO: Value = Value::Null;
const MS: i64 = 1_000_000;
/// The first millisecond that most of the dates are in.
const BASE: i64 = 1_704_067_200_123 * MS;

/// Always gives the same numbers for the same seed.
struct Any(u64);

impl Any {
    fn n(&mut self, n: i64) -> i64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as i64 % n
    }

    /// Nanoseconds since 1970, most of them in the same few milliseconds.
    fn date(&mut self) -> i64 {
        let rest = [0, 1, 999_999, 999_998, 500_000, 456_789][self.n(6) as usize];
        BASE + self.n(4) * MS + if self.n(4) > 0 { rest } else { self.n(MS) }
    }
}

fn iso(ns: i64) -> String {
    DateTime::<Utc>::from_timestamp_nanos(ns).to_rfc3339_opts(SecondsFormat::Nanos, true)
}

/// The dates of a document, in `t` and in the objects of `o`.
type Dates = (Vec<i64>, Vec<i64>);
type Docs = BTreeMap<i64, Dates>;

fn docs(any: &mut Any, from: i64, n: i64) -> Docs {
    (from..from + n)
        .map(|i| {
            let mut some = |most| (0..any.n(most)).map(|_| any.date()).collect::<Vec<_>>();
            (i, (some(4), some(3)))
        })
        .collect()
}

fn mapping() -> Value {
    json!({"dynamic": "strict", "properties": {
        "n": {"type": "integer"}, "t": {"type": "date_nanos", "copy_to": "c"}, "c": {"type": "date_nanos"},
        "o": {"type": "nested", "properties": {"t": {"type": "date_nanos"}}},
    }})
}

fn write(t: &T, index: &str, docs: &Docs) {
    for part in docs.iter().collect::<Vec<_>>().chunks(40) {
        let text = |l: &[i64]| l.iter().map(|ns| json!(iso(*ns))).collect::<Vec<_>>();
        let mut b = String::new();
        for (n, (own, inside)) in part {
            let o: Vec<Value> = text(inside).into_iter().map(|t| json!({ "t": t })).collect();
            b += &format!(
                "{}\n{}\n",
                json!({"index": {"_id": n.to_string()}}),
                json!({"n": n, "t": text(own), "o": o})
            );
        }
        let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), json!(b));
        assert_eq!(r["errors"], false, "{r}");
    }
}

/// Asks for what is between two dates, and for all of them in order, and compares that with what was written.
/// `unit` is how many nanoseconds the index can tell apart.
#[track_caller]
fn check(t: &T, index: &str, docs: &Docs, unit: i64, seed: u64) {
    let mut any = Any(seed);
    let cut = |ns: i64| ns.div_euclid(unit) * unit;
    for _ in 0..25 {
        let (a, b) = (any.date(), any.date());
        let (lo, hi) = (a.min(b), a.max(b));
        let (from, to) = (any.n(3), any.n(3));
        let mut r = json!({});
        if from > 0 {
            r[if from == 1 { "gte" } else { "gt" }] = json!(iso(lo));
        }
        if to > 0 || from == 0 {
            r[if to == 1 { "lte" } else { "lt" }] = json!(iso(hi));
        }
        let fits = |ns: &i64| {
            let (ns, lo, hi) = (cut(*ns), cut(lo), cut(hi));
            (match from {
                0 => true,
                1 => ns >= lo,
                _ => ns > lo,
            }) && match to {
                0 if from > 0 => true,
                1 => ns <= hi,
                _ => ns < hi,
            }
        };
        // With a part of a millisecond, what it ends with belongs to it in an index that knows no more.
        if unit > 1 && (r.get("lt").is_some() || r.get("gt").is_some()) {
            continue;
        }
        let these = |of: &dyn Fn(&Dates) -> bool| -> Vec<i64> {
            docs.iter().filter(|(_, d)| of(d)).map(|(n, _)| *n).collect()
        };
        let own = these(&|d| d.0.iter().any(fits));
        assert_eq!(t.find(index, json!({"range": {"t": r}})), own, "{r}");
        assert_eq!(t.find(index, json!({"range": {"c": r}})), own, "{r}");
        let q = json!({"nested": {"path": "o", "query": {"range": {"o.t": r}}}});
        assert_eq!(t.find(index, q), these(&|d| d.1.iter().any(fits)), "{r}");
        let q = json!({"bool": {"must_not": {"range": {"t": r}}, "filter": {"range": {"n": {"gte": 7}}}}});
        let others = these(&|d| !d.0.iter().any(fits)).into_iter().filter(|n| *n >= 7).collect::<Vec<_>>();
        assert_eq!(t.find(index, q), others, "{r}");
        // Where another condition says which documents to look at.
        let few: Vec<i64> = docs.keys().filter(|n| *n % 9 == seed as i64 % 9).copied().collect();
        let q =
            json!({"bool": {"filter": [{"range": {"t": r}}, {"terms": {"n": few}}, {"range": {"c": r}}]}});
        let both = own.iter().filter(|n| few.contains(n)).copied().collect::<Vec<_>>();
        assert_eq!(t.find(index, q), both, "{r}");
        for n in few.iter().take(3) {
            let r = t.ok("POST", &format!("/{index}/_explain/{n}"), json!({"query": {"range": {"t": r}}}));
            assert_eq!(r["matched"], json!(own.contains(n)), "{r}");
        }
        let q = json!({"term": {"t": iso(a)}});
        assert_eq!(t.find(index, q), these(&|d| d.0.iter().any(|ns| cut(*ns) == cut(a))), "{}", iso(a));
    }
    for (order, size) in [("asc", 7), ("desc", 50)] {
        let mut want: Vec<(i64, i64)> = docs
            .iter()
            .map(|(n, d)| {
                let all = d.0.iter().map(|ns| cut(*ns));
                match order {
                    "asc" => (all.min().unwrap_or(i64::MAX), *n),
                    _ => (-all.max().unwrap_or(0), *n),
                }
            })
            .collect();
        want.sort_unstable();
        let (mut got, mut after) = (vec![], NO);
        loop {
            let mut b = json!({"size": size, "sort": [{"t": order}, "n"], "docvalue_fields": ["t"]});
            if !after.is_null() {
                b["search_after"] = after;
            }
            let r = t.ok("POST", &format!("/{index}/_search"), b);
            let hits = r["hits"]["hits"].as_array().unwrap();
            let Some(last) = hits.last() else { break };
            after = last["sort"].clone();
            for h in hits {
                let (ns, n) = (h["sort"][0].as_i64().unwrap(), h["sort"][1].as_i64().unwrap());
                got.push((if order == "asc" { ns } else { -ns }, n));
                let mut all: Vec<i64> = docs[&n].0.iter().map(|ns| cut(*ns)).collect();
                all.sort_unstable();
                let shown = h["fields"]["t"].as_array().map_or(&[][..], |l| l).iter();
                let shown: Vec<i64> = shown
                    .map(|v| DateTime::parse_from_rfc3339(v.as_str().unwrap()).unwrap())
                    .map(|d| d.timestamp_nanos_opt().unwrap())
                    .collect();
                assert_eq!(shown, all);
            }
        }
        assert_eq!(got, want, "{order}");
    }
}

#[test]
fn every_digit() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.snapshots.paths = vec![d.join("backup")];
    let mut t = T::with(cfg.clone(), d.clone());
    let mut any = Any(1);
    t.ok("PUT", "/i", json!({ "mappings": mapping() }));
    let mut all = docs(&mut any, 0, 200);
    write(&t, "i", &all);
    check(&t, "i", &all, 1, 2);
    // Some get other dates and some are gone.
    let again = docs(&mut any, 150, 100);
    write(&t, "i", &again);
    all.extend(again);
    for n in (0..250).step_by(11) {
        t.ok("DELETE", &format!("/i/_doc/{n}"), NO);
        all.remove(&n);
    }
    t.ok("POST", "/i/_refresh", NO);
    check(&t, "i", &all, 1, 3);
    t.ok("POST", "/i/_forcemerge?max_num_segments=1", NO);
    t.ok("POST", "/i/_refresh", NO);
    check(&t, "i", &all, 1, 4);

    t.ok("PUT", "/_snapshot/r", json!({"type": "fs", "settings": {"location": "r"}}));
    t.ok("PUT", "/_snapshot/r/s?wait_for_completion=true", NO);
    let b = json!({"rename_pattern": "^i$", "rename_replacement": "copy"});
    t.ok("POST", "/_snapshot/r/s/_restore?wait_for_completion=true", b);
    check(&t, "copy", &all, 1, 5);
    t.ok("PUT", "/other", json!({ "mappings": mapping() }));
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "i"}, "dest": {"index": "other"}}));
    check(&t, "other", &all, 1, 6);
    t.stop();
    let t = T::with(cfg, d);
    check(&t, "i", &all, 1, 7);
}

#[test]
fn on_several_nodes() {
    for copies in [None, Some(1)] {
        let change: fn(&mut pudu::config::Config) = match copies {
            None => |_| {},
            Some(_) => |c| c.cluster.as_mut().unwrap().copies = Some(1),
        };
        let mut l = Nodes::with(3, change);
        let b = json!({"settings": {"number_of_shards": 3}, "mappings": mapping()});
        l[0].ok("PUT", "/i", b);
        let mut all = docs(&mut Any(8), 0, 150);
        write(&l[1], "i", &all);
        for t in l.up() {
            check(t, "i", &all, 1, 9);
        }
        if copies.is_none() {
            l.stop(2);
            let more = docs(&mut Any(10), 150, 30);
            wait("the others", || l[0].req("POST", "/i/_refresh", NO).0 == 200);
            write(&l[0], "i", &more);
            all.extend(more);
            l.start(2);
            l.whole();
            wait("what it missed", || l[2].ok("GET", "/i/_count", NO)["count"] == all.len());
            check(&l[2], "i", &all, 1, 11);
        }
    }
}

/// Before version 0.27 an index had nothing after the milliseconds, and it does not get more.
#[test]
fn in_older_indices() {
    let mut t = T::new();
    let mut all = docs(&mut Any(12), 0, 120);
    t.ok("PUT", "/old", json!({ "mappings": mapping() }));
    t.stop();
    for f in std::fs::read_dir(t.dir.join("data/indices")).unwrap() {
        let f = f.unwrap().path().join("meta.json");
        let mut m: Value = serde_json::from_str(&std::fs::read_to_string(&f).unwrap()).unwrap();
        assert_eq!(m["settings"]["pudu.reads"], 6);
        m["settings"]["pudu.reads"] = json!(5);
        std::fs::write(&f, m.to_string()).unwrap();
    }
    let t = T::with(config(&t.dir.clone()), t.dir.clone());
    write(&t, "old", &all);
    check(&t, "old", &all, MS, 13);

    // Both kinds next to each other are in the right order.
    t.ok("PUT", "/new", json!({ "mappings": mapping() }));
    write(&t, "new", &all);
    check(&t, "new", &all, 1, 14);
    let r = t.ok("POST", "/old,new/_search", json!({"size": 1000, "sort": [{"t": "asc"}, "n"]}));
    let hits = r["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2 * all.len());
    let at = |h: &Value| h["sort"][0].as_i64().unwrap();
    assert!(hits.windows(2).all(|w| at(&w[0]) <= at(&w[1])), "{r}");
    assert!(hits.iter().any(|h| h["_index"] == "old" && at(h) % MS == 0 && at(h) < i64::MAX));

    // What was written is not lost, so that a copy has all of it.
    t.ok("PUT", "/copy", json!({ "mappings": mapping() }));
    t.ok("POST", "/_reindex?refresh=true", json!({"source": {"index": "old"}, "dest": {"index": "copy"}}));
    check(&t, "copy", &all, 1, 15);
    t.ok("POST", "/old/_forcemerge?max_num_segments=1", NO);
    t.ok("DELETE", "/old/_doc/5?refresh=true", NO);
    all.remove(&5);
    check(&t, "old", &all, MS, 16);
}

/// Queries that are kept in documents, which are asked about a document that is in no index.
#[test]
fn kept_queries() {
    let t = T::new();
    let b = json!({"mappings": {"properties": {"q": {"type": "percolator"}, "t": {"type": "date_nanos"}}}});
    t.ok("PUT", "/q", b);
    let mut any = Any(17);
    let l: Vec<(i64, i64)> =
        (0..200).map(|_| (any.date(), any.date())).map(|(a, b)| (a.min(b), a.max(b))).collect();
    let queries: Vec<Value> = l
        .iter()
        .enumerate()
        .map(|(n, (lo, hi))| json!({"n": n, "q": {"range": {"t": {"gt": iso(*lo), "lte": iso(*hi)}}}}))
        .collect();
    t.bulk("q", &queries);
    for _ in 0..30 {
        let ns = any.date();
        let want: Vec<i64> = (0..200).filter(|n| l[*n as usize].0 < ns && ns <= l[*n as usize].1).collect();
        let q = json!({"percolate": {"field": "q", "document": {"t": iso(ns)}}});
        assert_eq!(t.find("q", q), want, "{}", iso(ns));
    }
}

fn sorts(t: &T, b: Value) -> Vec<Value> {
    let r = t.ok("POST", "/i/_search", json!({"sort": [b]}));
    r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["sort"][0].clone()).collect()
}

/// What the numbers of a field can be taken as in a sort, and what becomes of several of them.
#[test]
fn numbers_to_sort_by() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"properties": {
        "t": {"type": "date_nanos"}, "d": {"type": "date"}, "f": {"type": "double"}, "s": {"type": "float"},
        "u": {"type": "unsigned_long"}, "b": {"type": "boolean"}, "k": {"type": "keyword"},
    }}}));
    t.bulk(
        "i",
        &[
            json!({"t": iso(BASE + 456_789), "d": iso(BASE), "f": [5.7, 1.2], "s": [0.1, 0.2], "u": [u64::MAX], "b": [true, false]}),
            json!({"t": [iso(BASE + 1), iso(BASE + 4)], "d": "1969-12-31", "f": -5.7, "s": 1.1, "u": [3, 5], "b": true}),
            json!({"k": "x"}),
        ],
    );
    let last = i64::MAX;
    for (sort, want) in [
        (json!({"t": "asc"}), json!([BASE + 1, BASE + 456_789, last])),
        (json!({"t": {"numeric_type": "date"}}), json!([BASE / MS, BASE / MS, last])),
        (
            json!({"t": {"numeric_type": "double", "missing": "_first"}}),
            json!(["-Infinity", 1704067200123.0, 1704067200123.0]),
        ),
        (
            json!({"t": {"numeric_type": "long", "missing": "_first"}}),
            json!([i64::MIN, BASE + 1, BASE + 456_789]),
        ),
        (json!({"t": {"missing": "_first"}}), json!([0, BASE + 1, BASE + 456_789])),
        (json!({"t": {"missing": 7, "order": "desc"}}), json!([BASE + 456_789, BASE + 4, 7])),
        (json!({"d": {"numeric_type": "date_nanos"}}), json!([-86_400_000 * MS, BASE, last])),
        (
            json!({"d": {"numeric_type": "double", "order": "desc"}}),
            json!([1704067200123.0, -86_400_000.0, "-Infinity"]),
        ),
        (json!({"f": {"numeric_type": "long"}}), json!([-5, 1, last])),
        (json!({"f": {"numeric_type": "date", "missing": 3}}), json!([-5, 1, 3])),
        (json!({"b": {"numeric_type": "double", "mode": "avg"}}), json!([0.5, 1.0, "Infinity"])),
        (json!({"b": {"mode": "sum", "order": "desc"}}), json!([1, 1, i64::MIN])),
        (json!({"u": {"mode": "avg"}}), json!([4, u64::MAX, u64::MAX])),
        (json!({"u": {"mode": "sum", "order": "desc"}}), json!([u64::MAX, 8, 0])),
        // Single precision is not shown with digits that it does not have.
        (json!({"s": "asc"}), json!([0.1, 1.1, "Infinity"])),
        (json!({"s": {"mode": "sum"}}), json!([0.3, 1.1, "Infinity"])),
        (json!({"no": {"unmapped_type": "unsigned_long"}}), json!([u64::MAX, u64::MAX, u64::MAX])),
        (json!({"no": {"unmapped_type": "unsigned_long", "missing": "_first"}}), json!([0, 0, 0])),
        (
            json!({"t": {"format": "strict_date_optional_time_nanos"}}),
            json!([
                "2024-01-01T00:00:00.123000001Z",
                "2024-01-01T00:00:00.123456789Z",
                "2262-04-11T23:47:16.854775807Z"
            ]),
        ),
        (
            json!({"t": {"format": "epoch_second", "order": "desc", "missing": 5}}),
            json!(["1704067200.123456789", "1704067200.123000004", "0.000000005"]),
        ),
    ] {
        assert_eq!(json!(sorts(&t, sort.clone())), want, "{sort}");
    }
    for (sort, why) in [
        (json!({"k": {"numeric_type": "long"}}), "non-numeric field, got keyword"),
        (json!({"f": {"numeric_type": "date_nanos"}}), "can only be [date_nanos] for dates"),
        (json!({"t": {"numeric_type": "int"}}), "must be [long, double, date, date_nanos], got int"),
        (json!({"t": {"numeric_type": 5}}), "doesn't support values of type: VALUE_NUMBER"),
        (json!({"_score": {"numeric_type": "long"}}), "[_score] unknown field [numeric_type]"),
    ] {
        let (st, r) = t.req("POST", "/i/_search", json!({"sort": [sort]}));
        assert!(st == 400 && r["error"]["reason"].as_str().unwrap().contains(why), "{sort}: {r}");
    }
    // The next page begins after a number as it was shown, or after a date.
    for (sort, after, want) in [
        (json!({"t": "asc"}), json!(BASE + 1), json!([BASE + 456_789, last])),
        (json!({"t": "asc"}), json!(iso(BASE + 1)), json!([BASE + 456_789, last])),
        (
            json!({"t": {"missing": "_first", "numeric_type": "long"}}),
            json!(i64::MIN),
            json!([BASE + 1, BASE + 456_789]),
        ),
        (json!({"d": {"numeric_type": "double"}}), json!("1969-12-31"), json!([1704067200123.0, "Infinity"])),
        (json!({"t": {"numeric_type": "double"}}), json!(1704067200123.0), json!(["Infinity"])),
        (json!({"t": {"numeric_type": "double"}}), json!("Infinity"), json!([])),
        (json!({"s": "asc"}), json!(0.1), json!([1.1, "Infinity"])),
    ] {
        let r = t.ok("POST", "/i/_search", json!({"sort": [sort], "search_after": [after]}));
        let got: Vec<&Value> = r["hits"]["hits"].as_array().unwrap().iter().map(|h| &h["sort"][0]).collect();
        assert_eq!(json!(got), want, "{sort} {after}");
    }
}

/// Some indices have milliseconds and others nanoseconds. Their dates come in order, and a page begins where the one before
/// it ends, whoever searches.
#[test]
fn both_kinds_of_dates() {
    for n in [1, 3] {
        let l = Nodes::with(n, |c| c.cluster.as_mut().unwrap().copies = Some(1));
        let mut any = Any(20);
        let mut want = vec![];
        for (i, ty) in ["date", "date_nanos", "date"].into_iter().enumerate() {
            let m = json!({"t": {"type": ty}, "n": {"type": "integer"}, "a": {"type": "alias", "path": "t"}});
            let b = json!({"settings": {"number_of_shards": n}, "mappings": {"properties": m}});
            l[0].ok("PUT", &format!("/i-{i}"), b);
            let all: Docs = (0..40).map(|k| (100 * i as i64 + k, (vec![any.date()], vec![]))).collect();
            let docs: Vec<Value> = all.iter().map(|(n, d)| json!({"n": n, "t": iso(d.0[0])})).collect();
            l[0].bulk(&format!("i-{i}"), &docs);
            want.extend(all.iter().map(|(n, d)| (if ty == "date" { d.0[0] / MS * MS } else { d.0[0] }, *n)));
        }
        want.sort_unstable();
        for (sort, down) in [
            (json!(["t", "n"]), false),
            (json!([{"t": "asc", "n": "asc"}]), false),
            (json!([{"a": {"order": "asc"}}, "n"]), false),
            (json!([{"t": {"order": "desc"}}, {"n": "desc"}]), true),
            (json!([{"t": "desc", "n": "desc"}]), true),
            (json!(["t:desc", "n:desc"]), true),
        ] {
            let (mut got, mut after) = (vec![], NO);
            while got.len() < 200 {
                let mut b = json!({"size": 7, "sort": sort});
                if !after.is_null() {
                    b["search_after"] = after;
                }
                let r = l[n - 1].ok("POST", "/i-*/_search", b);
                let hits = r["hits"]["hits"].as_array().unwrap();
                let Some(last) = hits.last() else { break };
                after = last["sort"].clone();
                got.extend(
                    hits.iter().map(|h| (h["sort"][0].as_i64().unwrap(), h["sort"][1].as_i64().unwrap())),
                );
            }
            if down {
                got.reverse();
            }
            assert_eq!(got, want, "{sort}");
        }
        // An index without the field has nothing to say about that, whatever Kibana supposes that it has.
        l[0].ok("PUT", "/i-3", json!({"mappings": {"properties": {"n": {"type": "integer"}}}}));
        l[0].bulk("i-3", &[json!({"n": 1000})]);
        for (sort, missing) in [
            (json!({}), NO),
            (json!({"unmapped_type": "boolean"}), json!(i64::MAX)),
            (json!({"unmapped_type": "boolean", "numeric_type": "date_nanos"}), json!(i64::MAX)),
            (json!({"unmapped_type": "date_nanos", "missing": "_first"}), json!(0)),
        ] {
            let r = l[0].ok("POST", "/i-*/_search", json!({"size": 200, "sort": [{"t": sort}, "n"]}));
            assert_eq!(r["_shards"]["failed"], 0, "{r}");
            let mut got: Vec<Value> = vec![];
            got.extend(r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["sort"].clone()));
            let at = if sort.get("missing").is_some() { got.remove(0) } else { got.pop().unwrap() };
            assert_eq!(at, json!([missing, 1000]), "{sort}");
            assert_eq!(got, want.iter().map(|(t, n)| json!([t, n])).collect::<Vec<_>>(), "{sort}");
        }
        l[0].ok("DELETE", "/i-3", NO);
        // Neither has one where it is something else, and then all stays as it was.
        l[0].ok("PUT", "/i-4", json!({"mappings": {"properties": {"t": {"type": "keyword"}}}}));
        l[0].bulk("i-4", &[json!({"t": "x"})]);
        let r = l[0].ok("POST", "/i-*/_search", json!({"size": 200, "sort": ["t"]}));
        assert_eq!((&r["_shards"]["failed"], r["hits"]["hits"].as_array().unwrap().len()), (&json!(0), 121));
        l[0].ok("DELETE", "/i-4", NO);
        // By themselves they are shown as what they are.
        let r = l[0].ok("POST", "/i-0,i-2/_search", json!({"sort": ["t"]}));
        assert!(r["hits"]["hits"][0]["sort"][0].as_i64().unwrap() < BASE / 1000, "{r}");
    }
}

/// What is left out of a date in a query is its begin or its end.
#[test]
fn ends() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"t": {"type": "date_nanos"}}}}));
    let l = ["2024-05-01T10:00:00.123456789Z", "2024-05-01T23:59:59.999999999Z", "2024-05-02T00:00:00Z"];
    t.bulk("i", &l.iter().enumerate().map(|(n, t)| json!({"n": n, "t": t})).collect::<Vec<_>>());
    let all: &[(Value, &[i64])] = &[
        (json!({"lte": "2024-05-01"}), &[0, 1]),
        (json!({"gt": "2024-05-01"}), &[2]),
        // Elasticsearch does not take these.
        (json!({"lte": "2024-05-01 23:59"}), &[0, 1]),
        (json!({"gt": "2024-05-01 23:59"}), &[2]),
        (json!({"lte": "2024-05-01||/d"}), &[0]),
        (json!({"lt": "2024-05-01||+1d/d"}), &[0, 1]),
        (json!({"lte": "2024-05-01T10:00:00.123"}), &[]),
        (json!({"lte": "2024-05-01T10:00:00"}), &[0]),
        (json!({"lte": 1714557600123i64}), &[0]),
        (json!({"gt": 1714557600123i64}), &[1, 2]),
        (json!({"gte": 1714557600124i64}), &[1, 2]),
        (json!({"gt": "1714557600.123456789", "format": "epoch_second"}), &[1, 2]),
        (json!({"gte": "1714557600.123456789", "format": "epoch_second"}), &[0, 1, 2]),
        (json!({"lt": "1714557600.123456789", "format": "epoch_second"}), &[]),
        (json!({"lte": "1714557600.123456789", "format": "epoch_second"}), &[0]),
        (json!({"gt": "1714557600123.456789", "format": "epoch_millis"}), &[1, 2]),
        (json!({"gte": "1714557600123.456789", "format": "epoch_millis"}), &[0, 1, 2]),
        (json!({"lt": "1714557600123.456789", "format": "epoch_millis"}), &[]),
        (json!({"lte": "1714557600123.456789", "format": "epoch_millis"}), &[0]),
        (json!({"gt": "1714557600", "format": "epoch_second"}), &[1, 2]),
        (json!({"gte": "1714557600", "format": "epoch_second"}), &[0, 1, 2]),
        (json!({"lt": "1714557600", "format": "epoch_second"}), &[]),
        (json!({"lte": "1714557600", "format": "epoch_second"}), &[0]),
        (json!({"gt": "1714557600123", "format": "epoch_millis"}), &[1, 2]),
        (json!({"gte": "1714557600123", "format": "epoch_millis"}), &[0, 1, 2]),
        (json!({"lt": "1714557600123", "format": "epoch_millis"}), &[]),
        (json!({"lte": "1714557600123", "format": "epoch_millis"}), &[0]),
        (json!({"gt": "2024-05", "format": "yyyy-MM"}), &[2]),
        (json!({"gte": "2024-05", "format": "yyyy-MM"}), &[0, 1, 2]),
        (json!({"lt": "2024-05", "format": "yyyy-MM"}), &[]),
        (json!({"lte": "2024-05", "format": "yyyy-MM"}), &[0, 1]),
        (json!({"gt": "2024-05-01 10", "format": "yyyy-MM-dd HH"}), &[1, 2]),
        (json!({"gte": "2024-05-01 10", "format": "yyyy-MM-dd HH"}), &[0, 1, 2]),
        (json!({"lt": "2024-05-01 10", "format": "yyyy-MM-dd HH"}), &[]),
        (json!({"lte": "2024-05-01 10", "format": "yyyy-MM-dd HH"}), &[0]),
        (json!({"gt": "2024-05-01 10:00:00.123456", "format": "yyyy-MM-dd HH:mm:ss.SSSSSS"}), &[0, 1, 2]),
        (json!({"gte": "2024-05-01 10:00:00.123456", "format": "yyyy-MM-dd HH:mm:ss.SSSSSS"}), &[0, 1, 2]),
        (json!({"lt": "2024-05-01 10:00:00.123456", "format": "yyyy-MM-dd HH:mm:ss.SSSSSS"}), &[]),
        (json!({"lte": "2024-05-01 10:00:00.123456", "format": "yyyy-MM-dd HH:mm:ss.SSSSSS"}), &[]),
    ];
    for (r, want) in all {
        assert_eq!(t.find("i", json!({"range": {"t": r}})), *want, "{r}");
    }
}

/// The last moment that there is, and how far away others are from one.
#[test]
fn near_and_far() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"t": {"type": "date_nanos"}}}}));
    let l = [BASE, BASE + 100, BASE + 300, BASE + MS, i64::MAX - 1, i64::MAX];
    t.bulk("i", &l.iter().enumerate().map(|(n, t)| json!({"n": n, "t": iso(*t)})).collect::<Vec<_>>());
    for (r, want) in [
        (json!({"gte": iso(i64::MAX)}), &[5][..]),
        (json!({"gt": iso(i64::MAX - 1)}), &[5]),
        (json!({"gt": iso(i64::MAX)}), &[]),
        (json!({"gt": iso(BASE + MS), "lt": iso(i64::MAX)}), &[4]),
    ] {
        assert_eq!(t.find("i", json!({"range": {"t": r}})), want, "{r}");
    }
    // A `date` can be further away than nanoseconds can count.
    t.ok("PUT", "/far", json!({"mappings": {"properties": {"d": {"type": "date"}}}}));
    t.bulk("far", &[json!({"d": "9999-12-31"}), json!({"d": "1500-01-01"}), json!({"d": iso(BASE)})]);
    let r = t.ok("POST", "/far/_search", json!({"sort": [{"d": {"numeric_type": "date_nanos"}}]}));
    let got: Vec<&Value> = r["hits"]["hits"].as_array().unwrap().iter().map(|h| &h["sort"][0]).collect();
    assert_eq!(json!(got), json!([i64::MIN, BASE, i64::MAX]));
    for (pivot, want) in [("100nanos", [1.0, 0.5, 0.25]), ("1micros", [1.0, 1.0 / 1.1, 1.0 / 1.3])] {
        let q = json!({"distance_feature": {"field": "t", "origin": iso(BASE), "pivot": pivot}});
        let r = t.ok("POST", "/i/_search", json!({"query": q}));
        for (n, score) in want.into_iter().enumerate() {
            let h = &r["hits"]["hits"][n];
            assert_eq!(h["_source"]["n"], n, "{pivot}: {r}");
            assert!((h["_score"].as_f64().unwrap() - score).abs() < 1e-6, "{pivot}: {h}");
        }
    }
}

/// What a date in a query means where clocks are not those of UTC.
#[test]
fn local_times() {
    let t = T::new();
    t.ok("PUT", "/i", json!({"mappings": {"properties": {"d": {"type": "date"}}}}));
    // A quarter of an hour apart, around both changes of the clocks in 2024.
    let times: Vec<i64> = [1_711_756_800_000, 1_729_900_800_000]
        .iter()
        .flat_map(|from| (0..200).map(move |n| from + n * 900_000))
        .collect();
    t.bulk("i", &times.iter().map(|ms| json!({"n": ms, "d": ms})).collect::<Vec<_>>());
    let first = |v: Value, zone: &str| {
        let q = json!({"range": {"d": {"gte": v, "time_zone": zone}}});
        t.find("i", q)[0]
    };
    let utc = |s: &str| DateTime::parse_from_rfc3339(s).unwrap().timestamp_millis();
    for (v, want) in [
        (json!("2024-03-31T01:45:00"), "2024-03-31T00:45:00Z"),
        // This hour was left out, so that all of it is one later.
        (json!("2024-03-31T02:30:00"), "2024-03-31T01:30:00Z"),
        (json!("2024-03-31T03:00:00"), "2024-03-31T01:00:00Z"),
        (json!("2024-03-31T10:00:00||/d"), "2024-03-30T23:00:00Z"),
        // A day is as long as it is there, an hour is always one.
        (json!("2024-04-01T00:30:00||-1d"), "2024-03-30T23:30:00Z"),
        (json!("2024-04-01T00:30:00||-24h"), "2024-03-30T22:30:00Z"),
        // This one was there twice: the first of them, or the one that is as far from UTC as what it was made from.
        (json!("2024-11-27T02:30:00||-1M"), "2024-10-27T01:30:00Z"),
        (json!("2024-10-27T02:30:00"), "2024-10-27T00:30:00Z"),
        (json!("2024-10-27T02:30:00||/h"), "2024-10-27T00:00:00Z"),
        (json!("2024-10-27T02:30:00||+1h/h"), "2024-10-27T01:00:00Z"),
        (json!("2024-10-27T00:30:00Z||+1h"), "2024-10-27T01:30:00Z"),
        // So are numbers, although they count from a moment that is the same everywhere.
        (json!(1_711_843_200_000i64), "2024-03-30T23:00:00Z"),
        (json!("1711843200000"), "2024-03-30T23:00:00Z"),
        (json!("1711843200000||+2h"), "2024-03-31T01:00:00Z"),
    ] {
        assert_eq!(first(v.clone(), "Europe/Paris"), utc(want), "{v}");
    }
    assert_eq!(first(json!(1_711_843_200_000i64), "-05:00"), utc("2024-03-31T05:00:00Z"));
    assert_eq!(first(json!(1_711_843_200_000i64), "UTC"), utc("2024-03-31T00:00:00Z"));
    let q = json!({"range": {"d": {"lte": "2024-10-27T02:30:00||/h", "time_zone": "Europe/Paris"}}});
    assert_eq!(t.find("i", q).last(), Some(&utc("2024-10-27T00:45:00Z")));
}
