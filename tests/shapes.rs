//! Shapes on the map: `geo_shape` fields and what can be asked about them. How this answers is compared with a real
//! Elasticsearch; this is about many of them, changes, several nodes and who may see what.

mod common;

use common::nodes::Nodes;
use common::{config, dir, T};
use pudu::config::{Config, User};
use serde_json::{json, Value};

/// Always gives the same numbers for the same seed.
struct Any(u64);

impl Any {
    fn n(&mut self, n: i64) -> i64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as i64 % n
    }

    /// The left, lower, right and upper edge.
    fn block(&mut self) -> [i64; 4] {
        let (x, y) = (self.n(20) - 10, self.n(20) - 10);
        [x, y, x + 1 + self.n(8), y + 1 + self.n(8)]
    }
}

fn polygon([a, b, c, d]: [i64; 4]) -> Value {
    json!({"type": "Polygon", "coordinates": [[[a, b], [c, b], [c, d], [a, d], [a, b]]]})
}

fn index() -> Value {
    json!({"mappings": {"properties": {"s": {"type": "geo_shape"}, "n": {"type": "long"}}}})
}

fn ids(t: &T, index: &str, q: Value) -> Vec<String> {
    let r = t.ok("POST", &format!("/{index}/_search"), json!({"query": q, "size": 1000, "_source": false}));
    let mut l: Vec<String> =
        r["hits"]["hits"].as_array().unwrap().iter().map(|h| h["_id"].as_str().unwrap().into()).collect();
    assert_eq!(r["hits"]["total"]["value"], l.len());
    l.sort();
    l
}

fn shaped(shape: Value, how: &str) -> Value {
    json!({"geo_shape": {"s": {"shape": shape, "relation": how}}})
}

/// Every document has one block, or two, or none. What is right can be told from their edges.
fn check(t: &T, index: &str, all: &[Vec<[i64; 4]>], r: &mut Any) {
    for _ in 0..25 {
        let q = r.block();
        let meets = |d: &[i64; 4]| d[0] <= q[2] && q[0] <= d[2] && d[1] <= q[3] && q[1] <= d[3];
        let within = |d: &[i64; 4]| q[0] <= d[0] && q[1] <= d[1] && d[2] <= q[2] && d[3] <= q[3];
        let holds = |d: &[i64; 4]| d[0] < q[0] && d[1] < q[1] && q[2] < d[2] && q[3] < d[3];
        let of = |f: &dyn Fn(&[[i64; 4]]) -> bool| {
            let mut l: Vec<String> = all
                .iter()
                .enumerate()
                .filter(|(_, d)| !d.is_empty() && f(d))
                .map(|(i, _)| i.to_string())
                .collect();
            l.sort();
            l
        };
        assert_eq!(ids(t, index, shaped(polygon(q), "intersects")), of(&|d| d.iter().any(meets)), "{q:?}");
        assert_eq!(ids(t, index, shaped(polygon(q), "disjoint")), of(&|d| !d.iter().any(meets)), "{q:?}");
        assert_eq!(ids(t, index, shaped(polygon(q), "within")), of(&|d| d.iter().all(within)), "{q:?}");
        // Two blocks that overlap may hold together what none of them does, which nobody finds out.
        if all.iter().all(|d| d.len() == 1) {
            assert_eq!(ids(t, index, shaped(polygon(q), "contains")), of(&|d| d.iter().any(holds)), "{q:?}");
        }
        let b =
            json!({"geo_bounding_box": {"s": {"left": q[0], "bottom": q[1], "right": q[2], "top": q[3]}}});
        assert_eq!(ids(t, index, b), of(&|d| d.iter().any(meets)), "{q:?}");
    }
}

fn write(t: &T, index: &str, all: &[Vec<[i64; 4]>]) {
    let mut b = String::new();
    for (i, d) in all.iter().enumerate() {
        let s: Vec<Value> = d.iter().map(|b| polygon(*b)).collect();
        let s = match &s[..] {
            [] => Value::Null,
            [one] => one.clone(),
            l => json!(l),
        };
        b += &format!("{}\n{}\n", json!({"index": {"_id": i.to_string()}}), json!({"s": s, "n": i}));
    }
    let r = t.ok("POST", &format!("/{index}/_bulk?refresh=true"), Value::String(b));
    assert_eq!(r["errors"], false, "{r}");
}

fn many(r: &mut Any, n: usize, most: i64) -> Vec<Vec<[i64; 4]>> {
    (0..n).map(|_| (0..=r.n(most)).map(|_| r.block()).collect()).collect()
}

#[test]
fn many_of_them() {
    let mut t = T::new();
    let mut r = Any(3);
    for (name, most) in [("one", 1), ("more", 2)] {
        t.ok("PUT", &format!("/{name}"), index());
        let mut all = many(&mut r, 300, most);
        write(&t, name, &all);
        check(&t, name, &all, &mut r);
        // Others in their places, in segments that are merged.
        for _ in 0..3 {
            all = many(&mut r, 300, most);
            write(&t, name, &all);
        }
        t.ok("POST", &format!("/{name}/_forcemerge?max_num_segments=1"), Value::Null);
        check(&t, name, &all, &mut r);
        t.stop();
        t = T::with(config(&t.dir), t.dir.clone());
        check(&t, name, &all, &mut r);
    }
}

/// As many without a shape as there are with two. Together they have as many boxes as there are documents.
#[test]
fn some_have_none() {
    let t = T::new();
    let mut r = Any(11);
    t.ok("PUT", "/x", index());
    let all: Vec<_> = (0..400).map(|n| (0..[0, 2, 1, 1][n % 4]).map(|_| r.block()).collect()).collect();
    write(&t, "x", &all);
    check(&t, "x", &all, &mut r);
}

fn divided(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
    c.snapshots.paths = vec![c.data.parent().unwrap().join("backup")];
}

#[test]
fn on_several_nodes() {
    let l = Nodes::with(3, divided);
    let mut r = Any(5);
    let t = l.up().next().unwrap();
    let mut own = index();
    own["settings"] = json!({"number_of_shards": 3});
    t.ok("PUT", "/x", own);
    let all = many(&mut r, 200, 1);
    write(t, "x", &all);
    let aggs = json!({"size": 0, "aggs": {
        "b": {"geo_bounds": {"field": "s"}}, "c": {"geo_centroid": {"field": "s"}},
        "g": {"geotile_grid": {"field": "s", "precision": 5, "size": 1000}},
    }});
    let mut first = None;
    for t in l.up() {
        t.ok("POST", "/x/_refresh", Value::Null);
        check(t, "x", &all, &mut r);
        let a = t.ok("POST", "/x/_search", aggs.clone())["aggregations"].clone();
        // The order in which nodes add up changes the last digits.
        let near = |v: &Value| (v.as_f64().unwrap() * 1e6).round();
        let c = &a["c"]["location"];
        let own = (a["b"].clone(), a["g"].clone(), a["c"]["count"].clone(), near(&c["lat"]), near(&c["lon"]));
        assert_eq!(own.2, 200);
        assert_eq!(first.get_or_insert(own.clone()), &own);
    }
    // One index that is in one piece says the same.
    let one = T::new();
    one.ok("PUT", "/x", index());
    write(&one, "x", &all);
    let a = one.ok("POST", "/x/_search", aggs)["aggregations"].clone();
    assert_eq!((a["b"].clone(), a["g"].clone()), first.map(|f| (f.0, f.1)).unwrap());
}

#[test]
fn what_is_asked_with() {
    let t = T::new();
    t.ok("PUT", "/x", index());
    t.ok("PUT", "/shapes", json!({"mappings": {"properties": {"shape": {"type": "geo_shape"}}}}));
    t.ok(
        "PUT",
        "/shapes/_doc/a?refresh=true",
        json!({"shape": "BBOX (0, 5, 5, 0)", "in": {"other": "POINT (20 20)"}}),
    );
    for (id, s) in [("p", "POINT (1 1)"), ("q", "POINT (20 20)"), ("l", "LINESTRING (4 4, 9 9)")] {
        t.ok("PUT", &format!("/x/_doc/{id}?refresh=true"), json!({"s": s}));
    }
    let by = |i: Value, how: &str| json!({"geo_shape": {"s": {"indexed_shape": i, "relation": how}}});
    assert_eq!(ids(&t, "x", by(json!({"id": "a"}), "intersects")), ["l", "p"]);
    assert_eq!(ids(&t, "x", by(json!({"id": "a", "index": "shapes", "path": "shape"}), "within")), ["p"]);
    assert_eq!(ids(&t, "x", by(json!({"id": "a", "path": "in.other"}), "intersects")), ["q"]);
    let (s, v) = t.req("POST", "/x/_search", json!({"query": by(json!({"id": "b"}), "within")}));
    assert!(s == 400 && v.to_string().contains("Shape with ID [b] not found"), "{v}");

    // It counts as nothing, unless it is said to count.
    let score = |q: Value| t.ok("POST", "/x/_search", json!({"query": q}))["hits"]["max_score"].clone();
    assert_eq!(score(json!({"geo_shape": {"s": {"shape": "POINT (1 1)"}}})), 0.0);
    assert_eq!(score(json!({"geo_shape": {"s": {"shape": "POINT (1 1)"}, "boost": 3}})), 3.0);

    // The queries for points.
    let near = |km: u32| json!({"geo_distance": {"distance": format!("{km}km"), "s": {"lat": 0, "lon": 1}}});
    assert_eq!(ids(&t, "x", near(112)), ["p"]);
    assert_eq!(ids(&t, "x", near(100)), [""; 0]);
    assert_eq!(ids(&t, "x", json!({"geo_grid": {"s": {"geohash": "s0"}}})), ["l", "p"]);
    assert_eq!(ids(&t, "x", json!({"exists": {"field": "s"}})).len(), 3);
    for q in [json!({"term": {"s": "POINT (1 1)"}}), json!({"range": {"s": {"gte": 1}}})] {
        assert_eq!(t.req("POST", "/x/_search", json!({"query": q})).0, 400, "{q}");
    }
    for b in [
        json!({"sort": ["s"]}),
        json!({"collapse": {"field": "s"}}),
        json!({"docvalue_fields": ["s"]}),
        json!({"aggs": {"a": {"terms": {"field": "s"}}}}),
        json!({"aggs": {"a": {"value_count": {"field": "s"}}}}),
        json!({"aggs": {"a": {"geotile_grid": {"field": "s", "precision": 29}}}, "query": by(json!({"id": "a"}), "intersects")}),
    ] {
        let (s, v) = t.req("POST", "/x/_search", b.clone());
        assert_eq!(s, 400, "{b}: {v}");
    }
}

#[test]
fn kept_and_shown() {
    let t = T::new();
    t.ok(
        "PUT",
        "/x",
        json!({"settings": {"index.mapping.ignore_malformed": false}, "mappings": {"properties": {
            "s": {"type": "geo_shape"}, "l": {"type": "geo_shape", "orientation": "left"},
            "z": {"type": "geo_shape", "ignore_z_value": false},
            "o": {"type": "nested", "properties": {"s": {"type": "geo_shape"}, "k": {"type": "keyword"}}},
        }}}),
    );
    assert_eq!(
        t.ok("GET", "/x/_mapping", Value::Null)["x"]["mappings"]["properties"]["l"]["orientation"],
        "LEFT"
    );
    let wide =
        json!({"type": "Polygon", "coordinates": [[[-100, 0], [100, 0], [100, 10], [-100, 10], [-100, 0]]]});
    let mut back = wide.clone();
    back["coordinates"][0].as_array_mut().unwrap().reverse();
    t.ok("PUT", "/x/_doc/1?refresh=true", json!({"s": wide, "l": back}));
    let f = json!({"fields": ["s", {"field": "l", "format": "wkt"}], "_source": false});
    let r = t.ok("POST", "/x/_search", f)["hits"]["hits"][0]["fields"].clone();
    assert_eq!(r["s"][0]["type"], "Polygon");
    assert!(r["l"][0].as_str().unwrap().starts_with("MULTIPOLYGON"), "{r}");
    // The direction has to be known after a restart too.
    let q = |f: &str| json!({"geo_shape": {f: {"shape": "POINT (0 5)"}}});
    assert_eq!((ids(&t, "x", q("s")).len(), ids(&t, "x", q("l")).len()), (1, 0));

    let (s, v) = t.req("PUT", "/x/_doc/2", json!({"z": "POINT (1 2 3)"}));
    assert!(s == 400 && v.to_string().contains("[ignore_z_value] parameter is [false]"), "{v}");
    t.ok(
        "PUT",
        "/x/_doc/3?refresh=true",
        json!({"o": [{"s": "POINT (1 1)", "k": "a"}, {"s": "POINT (2 2)", "k": "b"}]}),
    );
    let both = |k: &str| {
        let all = json!([{"term": {"o.k": k}}, {"geo_shape": {"o.s": {"shape": "BBOX (0, 1.5, 1.5, 0)"}}}]);
        json!({"nested": {"path": "o", "query": {"bool": {"must": all}}}})
    };
    assert_eq!((ids(&t, "x", both("a")).len(), ids(&t, "x", both("b")).len()), (1, 0));

    let s = json!({"source": "doc['s'].size() == 0 ? 0 : doc['s'].getBoundingBox().topLeft().lat"});
    let r = t.ok(
        "POST",
        "/x/_search",
        json!({"query": {"ids": {"values": ["1"]}}, "script_fields": {"a": {"script": s}}}),
    );
    let top = r["hits"]["hits"][0]["fields"]["a"][0].as_f64().unwrap();
    assert!((top - 10.0).abs() < 1e-6, "{r}");

    // Queries that are kept in documents.
    t.ok(
        "PUT",
        "/p",
        json!({"mappings": {"properties": {"q": {"type": "percolator"}, "s": {"type": "geo_shape"}}}}),
    );
    t.ok(
        "PUT",
        "/p/_doc/in?refresh=true",
        json!({"q": {"geo_shape": {"s": {"shape": "BBOX (0, 5, 5, 0)"}}}}),
    );
    t.ok(
        "PUT",
        "/p/_doc/out?refresh=true",
        json!({"q": {"geo_shape": {"s": {"shape": "BBOX (6, 7, 7, 6)"}}}}),
    );
    assert_eq!(ids(&t, "p", json!({"percolate": {"field": "q", "document": {"s": "POINT (1 1)"}}})), ["in"]);
}

const PW: &str = "correct horse battery";

/// Shapes of documents that somebody may not see are not to be asked with, and nothing tells about those that are
/// hidden among the ones to be found.
#[test]
fn hidden_shapes() {
    let d = dir();
    let mut cfg = config(&d);
    cfg.auth.users = vec![User::new("root", pudu::auth::hash(PW).unwrap(), "admin")];
    let t = T::with(cfg, d);
    let ask = |user: &str, m: &str, path: &str, b: Value| {
        let auth = pudu::net::basic(user, PW);
        let h = format!("Authorization: {auth}\r\nContent-Type: application/json\r\n");
        let (st, _, text) = t.raw(m, path, &if b.is_null() { String::new() } else { b.to_string() }, &h);
        (st, serde_json::from_str::<Value>(&text).unwrap())
    };
    let root = |m: &str, path: &str, b: Value| {
        let (st, v) = ask("root", m, path, b);
        assert!(st < 300, "{path}: {v}");
    };
    let fields = json!({"mappings": {"properties": {"s": {"type": "geo_shape"}, "k": {"type": "keyword"}}}});
    for i in ["areas", "secret", "x"] {
        root("PUT", &format!("/{i}"), fields.clone());
    }
    for (path, k, s) in [
        ("areas/_doc/open", "a", "BBOX (0, 5, 5, 0)"),
        ("areas/_doc/hidden", "x", "BBOX (0, 5, 5, 0)"),
        ("secret/_doc/open", "a", "BBOX (0, 5, 5, 0)"),
        ("x/_doc/1", "a", "POINT (1 1)"),
        ("x/_doc/2", "x", "POINT (60 60)"),
    ] {
        root("PUT", &format!("/{path}?refresh=true"), json!({"k": k, "s": s}));
    }
    let part = json!({"bool": {"must_not": {"term": {"k": "x"}}}});
    let role = json!({"indices": [{"names": ["areas", "x"], "privileges": ["read"], "query": part}]});
    root("PUT", "/_security/role/some", role);
    root("PUT", "/_security/user/ann", json!({"password": PW, "roles": ["some"]}));

    let by = |index: &str, id: &str| {
        let i = json!({"index": index, "id": id, "path": "s"});
        ask("ann", "POST", "/x/_search", json!({"query": {"geo_shape": {"s": {"indexed_shape": i}}}}))
    };
    let (st, v) = by("areas", "open");
    assert!(st == 200 && v["hits"]["total"]["value"] == 1, "{v}");
    // One that is hidden looks like one that is not there.
    let (hidden, none) = (by("areas", "hidden"), by("areas", "nope"));
    assert_eq!((hidden.0, none.0), (400, 400));
    assert_eq!(hidden.1.to_string().replace("hidden", "nope"), none.1.to_string());
    let (st, v) = by("secret", "open");
    assert!(st == 403 && !v.to_string().contains("BBOX"), "{v}");

    // The box around all of them does not reach to the one that is hidden.
    let aggs = json!({"b": {"geo_bounds": {"field": "s"}}, "c": {"geo_centroid": {"field": "s"}},
        "g": {"geohash_grid": {"field": "s", "precision": 1}}});
    let (st, v) = ask("ann", "POST", "/x/_search", json!({"size": 0, "aggs": aggs}));
    let a = &v["aggregations"];
    assert!(st == 200 && a["b"]["bounds"]["top_left"]["lat"].as_f64().unwrap() < 2.0, "{v}");
    assert!(a["c"]["count"] == 1 && a["g"]["buckets"].as_array().unwrap().len() == 1, "{v}");
}

/// Shapes in tables: the index finds the same rows as looking at each of them.
#[test]
fn in_tables() {
    let t = T::new();
    let p = json!({"s": {"type": "geo_shape"}, "p": {"type": "geo_point"}, "n": {"type": "long"}});
    t.ok("PUT", "/t", json!({"mappings": {"properties": p}}));
    let mut any = Any(5);
    let l: Vec<Value> = (0..300)
        .map(|n| match n % 10 {
            0 => json!({ "n": n }),
            1 => {
                json!({"n": n, "s": [polygon(any.block()), polygon(any.block())], "p": [[1, 2], [n % 7, 5]]})
            }
            _ => json!({"n": n, "s": polygon(any.block()), "p": [any.n(30) - 10, any.n(30) - 10]}),
        })
        .collect();
    t.bulk("t", &l);
    let rows = |q: &str| t.ok("POST", "/_query", json!({ "query": q }))["values"].clone();
    let mut some = 0;
    for i in 0..60 {
        let [a, b, c, d] = any.block();
        let f = ["ST_INTERSECTS", "ST_DISJOINT", "ST_WITHIN", "ST_CONTAINS"][i % 4];
        let col = ["s", "p"][i / 4 % 2];
        let to = format!("TO_GEOSHAPE(\"POLYGON (({a} {b}, {c} {b}, {c} {d}, {a} {d}, {a} {b}))\")");
        let cond = if i % 3 == 0 { format!("{f}({to}, {col})") } else { format!("{f}({col}, {to})") };
        let found = rows(&format!("FROM t | WHERE {cond} | SORT n | KEEP n | LIMIT 1000"));
        let each = rows(&format!("FROM t | EVAL b = {cond} | SORT n | WHERE b | KEEP n | LIMIT 1000"));
        assert_eq!(found, each, "{cond}");
        some += usize::from(!found.as_array().unwrap().is_empty());
    }
    assert!(some > 30, "{some}");
    t.ok("PUT", "/v", json!({"mappings": {"properties": p}}));
    let d = |n: i32, s: &str, p: &str| json!({"n": n, "s": s, "p": p});
    t.bulk(
        "v",
        &[d(1, "POINT (1 2)", "2,1"), d(2, "POINT (1 2)", "2.3,1"), d(3, "BBOX (1, 2, 4, 3)", "2,1")],
    );
    assert_eq!(
        rows("FROM v | STATS c = COUNT(*) BY s | SORT c DESC"),
        json!([[2, "POINT (1.0 2.0)"], [1, "BBOX (1.0, 2.0, 4.0, 3.0)"]])
    );
    // Not as an index rounds them.
    assert_eq!(
        rows("FROM v | STATS c = COUNT(*) BY p | SORT c DESC"),
        json!([[2, "POINT (1.0 2.0)"], [1, "POINT (1.0 2.3)"]])
    );
    let r = t.ok("POST", "/_sql", json!({"query": "SELECT s FROM v ORDER BY n DESC LIMIT 1"}));
    assert_eq!(r["rows"], json!([["BBOX (1.0, 2.0, 4.0, 3.0)"]]), "{r}");
}

/// What pipelines make of circles and cells can be found.
#[test]
fn from_pipelines() {
    let t = T::new();
    let p = json!({"s": {"type": "geo_shape"}, "parent": {"type": "keyword"}});
    t.ok("PUT", "/t", json!({"mappings": {"properties": p}}));
    let circle = json!({"circle": {"field": "s", "shape_type": "geo_shape", "error_distance": 10}});
    let cell = json!({"geo_grid": {"field": "s", "tile_type": "geohex", "parent_field": "parent"}});
    t.ok("PUT", "/_ingest/pipeline/circle", json!({"processors": [circle]}));
    t.ok("PUT", "/_ingest/pipeline/cell", json!({"processors": [cell]}));
    // One over the date line, one around each pole.
    for (id, pipeline, s) in [
        ("round", "circle", json!("CIRCLE (30 10 1000)")),
        ("across", "circle", json!({"type": "Circle", "coordinates": [179.999, 0], "radius": "10km"})),
        ("north", "cell", json!("8001fffffffffff")),
        ("south", "cell", json!("80f3fffffffffff")),
    ] {
        t.ok("PUT", &format!("/t/_doc/{id}?pipeline={pipeline}&refresh=true"), json!({ "s": s }));
    }
    let at = |lon: f64, lat: f64| {
        let q = json!({"geo_shape": {"s": {"shape": {"type": "Point", "coordinates": [lon, lat]}}}});
        ids(&t, "t", q)
    };
    let none = [""; 0];
    assert_eq!(
        (at(30.0, 10.0089), at(30.0, 10.0091)),
        (vec!["round".into()], none.map(String::from).to_vec())
    );
    assert_eq!((at(179.95, 0.0), at(-179.95, 0.0)), (vec!["across".into()], vec!["across".into()]));
    for lon in [-179.0, -90.0, 0.0, 90.0, 179.0] {
        assert_eq!((at(lon, 89.0), at(lon, -89.0)), (vec!["north".into()], vec!["south".into()]), "{lon}");
    }
    let r = t.req("PUT", "/t/_doc/x?pipeline=circle", json!({"s": "CIRCLE (0 89.99 5000)"}));
    assert_eq!(r.0, 400);
    let why = r.1["error"]["caused_by"]["reason"].as_str().unwrap();
    assert!(why.contains("contains the north pole"), "{}", r.1);
}
