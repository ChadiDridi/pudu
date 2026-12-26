//! ES|QL and SQL. Whether the answers are those of Elasticsearch is what `bench/diff_table.py` finds out;
//! here it is about reading them page by page, from several nodes, and about queries that ask for too much.

mod common;

use std::time::{Duration, Instant};

use common::nodes::Nodes;
use common::*;
use pudu::config::Config;
use serde_json::{json, Value};

fn docs(from: i64, n: i64) -> Vec<Value> {
    let one = |n: i64| {
        let mut d = json!({
            "@timestamp": 1_733_000_000_000i64 + n * 61_000,
            "n": n,
            "level": (["info", "warn", "error"][(n % 3) as usize]),
            "took": n as f64 / 4.0,
            "message": format!("{} request {n} of host {}", if n % 5 == 0 { "slow" } else { "quick" }, n % 7),
            "ip": format!("10.0.{}.{}", n % 4, n % 250),
            "tags": if n % 2 == 0 { json!(["x", format!("t{}", n % 6)]) } else { json!("y") },
        });
        if n % 10 == 9 {
            d.as_object_mut().unwrap().remove("level");
        }
        d
    };
    (from..from + n).map(one).collect()
}

fn esql(t: &T, q: &str) -> Value {
    let (st, v) = t.req("POST", "/_query", json!({ "query": q }));
    assert_eq!(st, 200, "{q}: {v}");
    v
}

fn sql(t: &T, q: &str) -> Value {
    let (st, v) = t.req("POST", "/_sql", json!({ "query": q }));
    assert_eq!(st, 200, "{q}: {v}");
    v
}

fn rows(v: &Value) -> Vec<Value> {
    let v = v.get("values").or(v.get("rows")).unwrap_or_else(|| panic!("{v}"));
    v.as_array().unwrap().clone()
}

/// The rows, in any order.
fn set(v: &Value) -> Vec<String> {
    let mut l: Vec<String> = rows(v).iter().map(Value::to_string).collect();
    l.sort();
    l
}

/// All pages of a query, and how many. `node` tells who is asked for which one.
fn pages<'a>(node: impl Fn(usize) -> &'a T, q: &str, size: usize) -> (Vec<Value>, usize) {
    let (mut l, mut n) = (Vec::new(), 0);
    let mut b = json!({"query": q, "fetch_size": size});
    loop {
        let (st, v) = node(n).req("POST", "/_sql", b);
        assert_eq!(st, 200, "{q}: {v}");
        let r = rows(&v);
        assert!(r.len() <= size, "{q}: {} rows", r.len());
        assert_eq!(v.get("columns").is_some(), n == 0, "{q}: {v}");
        l.extend(r);
        n += 1;
        match v.get("cursor") {
            Some(c) => b = json!({ "cursor": c }),
            None => return (l, n),
        }
    }
}

/// Several segments, some of the documents gone or written again.
fn fill(t: &T, index: &str) {
    let types = json!({"properties": {"@timestamp": {"type": "date"}, "ip": {"type": "ip"}}});
    t.ok("PUT", &format!("/{index}"), json!({ "mappings": types }));
    for i in 0..5 {
        t.bulk(index, &docs(i * 80, 80));
    }
    let gone = json!({"query": {"range": {"n": {"gte": 70, "lt": 95}}}});
    assert_eq!(t.ok("POST", &format!("/{index}/_delete_by_query?refresh=true"), gone)["deleted"], 25);
    let again = json!({"query": {"range": {"n": {"gte": 200, "lt": 220}}}});
    assert_eq!(t.ok("POST", &format!("/{index}/_update_by_query?refresh=true"), again)["updated"], 20);
}

const PAGED: [&str; 14] = [
    "SELECT n FROM logs",
    "SELECT n, level, took FROM logs",
    "SELECT n, ip, message, \"@timestamp\" FROM logs",
    "SELECT n FROM logs WHERE n > 100",
    "SELECT n FROM logs WHERE LENGTH(level) = 4",
    "SELECT n FROM logs WHERE n % 17 = 3",
    "SELECT n FROM logs WHERE n + 0 > 390",
    "SELECT n FROM logs LIMIT 50",
    "SELECT n FROM logs WHERE LENGTH(level) = 4 LIMIT 41",
    "SELECT n FROM logs LIMIT 7",
    "SELECT n FROM logs WHERE n < 0",
    "SELECT n, UCASE(level) FROM logs ORDER BY took DESC",
    "SELECT n % 50 AS g, COUNT(*) FROM logs GROUP BY n % 50",
    "SELECT n FROM \"log*\"",
];

#[test]
fn page_after_page() {
    let t = T::new();
    fill(&t, "logs");
    t.bulk("log-other", &docs(1000, 30));
    for q in PAGED {
        let whole = sql(&t, q);
        assert!(whole.get("cursor").is_none(), "{q}");
        for size in [1, 7, 50, 1000] {
            if size == 1 && !q.contains("LIMIT") {
                continue;
            }
            let (l, n) = pages(|_| &t, q, size);
            if q.contains("ORDER BY") {
                assert_eq!(l, rows(&whole), "{q} by {size}");
            }
            let l = json!({ "rows": l });
            // Without an order, any rows will do, but none of them twice.
            if q.contains("LIMIT") {
                let (a, b) = (set(&l), set(&whole));
                assert_eq!(a.len(), b.len(), "{q} by {size}");
                assert!(a.windows(2).all(|w| w[0] != w[1]), "{q} by {size}: {a:?}");
            } else {
                assert_eq!(set(&l), set(&whole), "{q} by {size}");
            }
            assert!(n <= rows(&whole).len() / size + 2, "{q} by {size}: {n} pages");
        }
    }
    assert_eq!(rows(&sql(&t, PAGED[0])).len(), 375);
    assert_eq!(rows(&sql(&t, PAGED[13])).len(), 405);
    // What is written or deleted between two pages does not change what is read.
    for q in ["SELECT n FROM logs", "SELECT n FROM logs WHERE LENGTH(message) > 3"] {
        let v = t.ok("POST", "/_sql", json!({"query": q, "fetch_size": 100}));
        let (mut l, before) = (rows(&v), rows(&sql(&t, "SELECT COUNT(*) FROM logs"))[0][0].clone());
        t.bulk("logs", &docs(5000, 10));
        t.ok(
            "POST",
            "/logs/_delete_by_query?refresh=true",
            json!({"query": {"range": {"n": {"gte": 300, "lt": 310}}}}),
        );
        t.ok("POST", "/logs/_forcemerge?max_num_segments=1", Value::Null);
        let mut c = v["cursor"].clone();
        while c.is_string() {
            let v = t.ok("POST", "/_sql", json!({ "cursor": c }));
            l.extend(rows(&v));
            c = v["cursor"].clone();
        }
        assert_eq!(json!(l.len()), before, "{q}");
        t.ok(
            "POST",
            "/logs/_delete_by_query?refresh=true",
            json!({"query": {"range": {"n": {"gte": 5000}}}}),
        );
        t.bulk("logs", &docs(300, 10));
    }
    // One that was closed or read to the end is gone.
    let v = t.ok("POST", "/_sql", json!({"query": "SELECT n FROM logs", "fetch_size": 10}));
    let c = json!({"cursor": v["cursor"]});
    assert_eq!(t.ok("POST", "/_sql/close", c.clone())["succeeded"], true);
    assert_eq!(t.req("POST", "/_sql", c.clone()).0, 404);
    assert_eq!(t.ok("POST", "/_sql/close", c)["succeeded"], false);
    let b = json!({"query": "SELECT n FROM logs", "fetch_size": 10, "page_timeout": "50ms"});
    let c = json!({"cursor": t.ok("POST", "/_sql", b)["cursor"]});
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(t.req("POST", "/_sql", c).0, 404);
}

const TABLES: [&str; 24] = [
    "FROM logs | KEEP n, level, took, tags, ip",
    "FROM logs | STATS COUNT(*), SUM(n), AVG(took), MIN(ip), MAX(@timestamp), COUNT_DISTINCT(level)",
    "FROM logs | STATS c = COUNT(*), s = SUM(took) BY level",
    "FROM logs | STATS c = COUNT(*) BY tags",
    "FROM logs | STATS MEDIAN(took), PERCENTILE(n, 90), MEDIAN_ABSOLUTE_DEVIATION(n)",
    "FROM logs | STATS STD_DEV(took), VARIANCE(n) BY level",
    "FROM logs | STATS COUNT(*) BY b = BUCKET(@timestamp, 1 hour)",
    "FROM logs | STATS COUNT(*) BY b = BUCKET(n, 10, 0, 400)",
    "FROM logs | STATS TOP(n, 5, \"desc\"), VALUES(level)",
    "FROM logs | WHERE level == \"warn\" AND n % 7 == 2 | STATS COUNT(*), MAX(n)",
    "FROM logs | EVAL x = LENGTH(message) | STATS SUM(x) BY x",
    "FROM logs | SORT took DESC | LIMIT 12 | KEEP n",
    "FROM logs | SORT level, n DESC | LIMIT 33 | KEEP level, n",
    "FROM logs | SORT n | LIMIT 20 | STATS SUM(n) BY level",
    "FROM logs | WHERE MATCH(message, \"slow\") | STATS COUNT(*)",
    "FROM logs | WHERE message LIKE \"*host 3\" | SORT n | KEEP n",
    "FROM logs | DISSECT message \"%{speed} request %{}\" | STATS COUNT(*) BY speed",
    "FROM logs | MV_EXPAND tags | STATS COUNT(*) BY tags, level",
    "FROM logs | RENAME n AS m | DROP took | SORT m DESC | LIMIT 5",
    "FROM logs METADATA _index, _id | STATS COUNT_DISTINCT(_id) BY _index",
    "FROM log* METADATA _index | STATS COUNT(*) BY _index",
    "FROM logs | GROK message \"%{WORD:how} request %{INT:which:int}\" | STATS SUM(which) BY how",
    "FROM logs | LOOKUP JOIN levels ON level | STATS COUNT(*) BY weight",
    "FROM logs | WHERE tags IS NULL OR level IS NULL | STATS COUNT(*)",
];

/// Two of the nodes have each part.
fn two(c: &mut Config) {
    c.cluster.as_mut().unwrap().copies = Some(2);
}

#[test]
fn several_nodes_answer_like_one() {
    let (one, l) = (T::new(), Nodes::with(3, two));
    let lookup = json!({"settings": {"index": {"mode": "lookup"}}, "mappings": {"properties": {
        "level": {"type": "keyword"}, "weight": {"type": "long"}}}});
    for t in [&one, &l[0]] {
        fill(t, "logs");
        t.bulk("log-other", &docs(1000, 30));
        t.ok("PUT", "/levels", lookup.clone());
        t.bulk("levels", &[json!({"level": "info", "weight": 1}), json!({"level": "error", "weight": 9})]);
    }
    assert_eq!(
        l[0].ok("GET", "/logs/_settings", Value::Null)["logs"]["settings"]["index"]["number_of_shards"],
        "3"
    );
    for q in TABLES {
        let want = esql(&one, q);
        assert!(!rows(&want).is_empty(), "{q}");
        for t in l.up() {
            let v = esql(t, q);
            assert_eq!(v["columns"], want["columns"], "{q}");
            assert!(v.get("is_partial").is_none_or(|p| p == false), "{q}: {v}");
            match q.contains("SORT") && !q.contains("STATS") {
                true => same(&json!(rows(&v)), &json!(rows(&want)), q),
                false => same(&sorted(&v), &sorted(&want), q),
            }
        }
    }
    // As deep as it may be.
    let sum = " + 1".repeat(290);
    let (a, b) = ("ABS(".repeat(90), ")".repeat(90));
    for q in [
        format!("FROM logs | EVAL x = n{sum} | STATS SUM(x)"),
        format!("FROM logs | EVAL x = {a}n{b} | STATS SUM(x)"),
        format!(
            "FROM logs | WHERE {a}n{b} > 100 AND {} n == 2{} | STATS COUNT(*)",
            "NOT (".repeat(90),
            ")".repeat(90)
        ),
        format!("FROM logs | WHERE n == 1{} | STATS COUNT(*)", " OR n + 0 == 7".repeat(290)),
    ] {
        let want = sorted(&esql(&one, &q));
        l.up().for_each(|t| same(&sorted(&esql(t, &q)), &want, &q));
    }
    for q in PAGED {
        let want = sql(&one, q);
        for t in l.up() {
            let v = sql(t, q);
            match q.contains("LIMIT") {
                true => assert_eq!(rows(&v).len(), rows(&want).len(), "{q}"),
                false => assert_eq!(set(&v), set(&want), "{q}"),
            }
        }
        // Each page is asked of another node.
        let (v, _) = pages(|n| &l[n % 3], q, 29);
        let v = set(&json!({ "rows": v }));
        match q.contains("LIMIT") {
            true => assert_eq!(v.len(), rows(&want).len(), "{q}"),
            false => assert_eq!(v, set(&want), "{q}"),
        }
    }
    // Reading may take longer than a page may take to be asked for.
    let mut v = l[0].ok(
        "POST",
        "/_sql",
        json!({"query": "SELECT n FROM logs", "fetch_size": 90, "page_timeout": "2s"}),
    );
    let mut n = rows(&v).len();
    while v["cursor"].is_string() {
        std::thread::sleep(Duration::from_millis(900));
        v = l[1].ok("POST", "/_sql", json!({"cursor": v["cursor"]}));
        n += rows(&v).len();
    }
    assert_eq!(n, 375);
    // An answer that is kept is there for all of them.
    let b = json!({"query": TABLES[2], "keep_on_completion": true});
    let id = l[1].ok("POST", "/_query/async", b)["id"].as_str().unwrap().to_string();
    for t in l.up() {
        let v = t.ok("GET", &format!("/_query/async/{id}"), Value::Null);
        assert_eq!(sorted(&v), sorted(&esql(&one, TABLES[2])));
    }
    l[2].ok("DELETE", &format!("/_query/async/{id}"), Value::Null);
    assert!(l.up().all(|t| t.req("GET", &format!("/_query/async/{id}"), Value::Null).0 == 404));
}

#[test]
fn a_node_that_is_gone() {
    let mut l = Nodes::with(3, two);
    fill(&l[0], "logs");
    let want = set(&esql(&l[0], TABLES[2]));
    // Each part is on another node, too.
    l.stop(2);
    wait("the others to answer alone", || {
        l.up().all(|t| {
            let (st, v) = t.req("POST", "/_query", json!({"query": TABLES[2]}));
            st == 200 && set(&v) == want
        })
    });
}

fn sorted(v: &Value) -> Value {
    let mut l = rows(v);
    l.sort_by_key(|r| r.to_string());
    // The values of a list have no order when they come from several nodes.
    for v in l.iter_mut().flat_map(|r| r.as_array_mut().unwrap()) {
        if let Value::Array(l) = v {
            l.sort_by_key(Value::to_string);
        }
    }
    json!(l)
}

/// Whether both are the same, but for the last digits of decimals that were added up in another order.
fn same(a: &Value, b: &Value, at: &str) {
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{at}: {a} and {b}");
            x.iter().zip(y).for_each(|(x, y)| same(x, y, at));
        }
        (Value::Number(x), Value::Number(y)) if x.is_f64() && y.is_f64() => {
            let (x, y) = (x.as_f64().unwrap(), y.as_f64().unwrap());
            assert!((x - y).abs() <= 1e-9 * x.abs().max(1.0), "{at}: {x} and {y}");
        }
        _ => assert_eq!(a, b, "{at}"),
    }
}

/// Queries that would take forever or all memory if they were taken by their word. Each is either
/// answered or refused, and soon.
#[test]
fn queries_that_ask_for_too_much() {
    let t = T::new();
    fill(&t, "logs");
    let aliases = |n: usize| {
        let mut l = vec!["n + n AS a1".to_string()];
        l.extend((2..n).map(|i| format!("a{} + a{} AS a{i}", i - 1, i - 1)));
        format!("SELECT {} FROM logs LIMIT 1", l.join(", "))
    };
    let evals = |n: usize| {
        let l: Vec<String> = (1..n).map(|i| format!("a{i} = a{} + a{}", i - 1, i - 1)).collect();
        format!("FROM logs | EVAL a0 = n, {} | KEEP a1 | LIMIT 1", l.join(", "))
    };
    let many = |n: usize| (0..n).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
    let mut queries = vec![
        ("_sql", aliases(60)),
        ("_sql", aliases(250)),
        ("_sql", format!("SELECT n FROM logs WHERE n IN ({})", many(140_000))),
        ("_sql", format!("SELECT n FROM logs WHERE n + 1 IN ({})", many(140_000))),
        (
            "_sql",
            format!(
                "SELECT n FROM logs WHERE \"@timestamp\" + INTERVAL 1 DAY IN ({}'x')",
                "'2024-12-01', ".repeat(60_000)
            ),
        ),
        ("_sql", format!("SELECT n FROM logs WHERE n = 1{}", " OR n = 2".repeat(50_000))),
        ("_sql", format!("SELECT n FROM logs WHERE n > 1{}", " AND LENGTH(level) > 2".repeat(10_000))),
        ("_sql", format!("SELECT 1{} FROM logs LIMIT 1", " + 1".repeat(100_000))),
        ("_sql", format!("SELECT {} FROM logs", vec!["*"; 20_000].join(", "))),
        ("_sql", format!("SELECT {} FROM logs LIMIT 1", vec!["n"; 100_000].join(", "))),
        ("_sql", "SELECT REPEAT(message, 1000000) FROM logs".into()),
        ("_sql", "SELECT REPEAT(REPEAT(REPEAT('abcdefgh', 10000), 10000), 10000)".into()),
        ("_sql", "SELECT SPACE(2000000000) FROM logs".into()),
        ("_sql", "SELECT n FROM logs WHERE message RLIKE '(((((a*)*)*)*)*)*b'".into()),
        ("_sql", format!("SELECT n FROM logs WHERE message LIKE '{}'", "%a".repeat(20_000))),
        ("_sql", format!("SELECT COUNT(*) FROM logs GROUP BY {}", vec!["n"; 5_000].join(", "))),
        ("_sql", format!("SELECT '{}'", "a".repeat(2_000_000))),
        ("_query", evals(250)),
        ("_query", evals(5_000)),
        ("_query", format!("FROM logs{}", " | EVAL x = n | DROP x".repeat(10_000))),
        (
            "_query",
            format!(
                "ROW a = [{}]{}",
                many(1000),
                " | MV_EXPAND a | EVAL a = [1, 2, 3, 4, 5, 6, 7, 8, 9]".repeat(9)
            ),
        ),
        ("_query", "FROM logs | EVAL m = REPEAT(message, 100000) | STATS VALUES(m)".into()),
        ("_query", "ROW a = REPEAT(\"abcdefgh\", 100000) | EVAL a = REPEAT(a, 100000)".into()),
        ("_query", format!("FROM logs | WHERE message RLIKE \"{}\"", "(a|b|c)*{1000}".repeat(100))),
        ("_query", format!("FROM logs | GROK message \"{}\"", "%{GREEDYDATA:a}".repeat(500))),
        ("_query", format!("FROM {} | LIMIT 1", vec!["logs"; 50_000].join(","))),
        ("_query", "FROM logs | LIMIT 100000000 | SORT message".into()),
        ("_query", "FROM logs | STATS COUNT(*) BY BUCKET(n, 0.0000001)".into()),
        ("_query", "FROM logs | STATS COUNT(*) BY BUCKET(@timestamp, 1 millisecond)".into()),
        ("_query", format!("FROM logs | WHERE n == 1{}", " OR n + 1 == 2".repeat(290))),
    ];
    // Names that stand for something with a name, and so on. No single one of them is deep.
    for one in ["ABS(#)", "-#", "CASE WHEN # = 1 THEN # ELSE 2 END", "ABS(ABS(ABS(ABS(ABS(ABS(#))))))"] {
        for n in [350, 5_000] {
            let l: Vec<String> =
                (1..n).map(|i| format!("{} AS a{i}", one.replace('#', &format!("a{}", i - 1)))).collect();
            let (l, last) = (l.join(", "), format!("a{}", n - 1));
            for rest in ["LIMIT 1", "WHERE # > 0", "ORDER BY #", "GROUP BY #", "GROUP BY n HAVING # > 0"] {
                queries.push(("_sql", format!("SELECT n AS a0, {l} FROM logs {}", rest.replace('#', &last))));
            }
        }
    }
    // The same thing within itself again and again: as deep as it may be, and much deeper.
    for n in [15, 45, 90, 30_000] {
        for (a, x, b) in [
            ("(", "n", ")"),
            ("-", "n", ""),
            ("+", "n", ""),
            ("- (", "n", ")"),
            ("ABS(", "n", ")"),
            ("ABS(", "n + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1", ")"),
            ("CASE(n == 1, 1, ", "n", ")"),
            ("COALESCE(n, ", "n", ")"),
            ("[", "1", "]"),
            ("{\"a\": ", "1", "}"),
            ("NOT ", "n == 1", ""),
            ("NOT (", "n == 1", ")"),
            ("n == 1 OR (n + 1 == 2 AND ", "n == 3", ")"),
            ("n IN (1, ", "n", ")"),
            ("", "n", "::long"),
            ("MATCH(message, ", "\"a\"", ")"),
            ("QSTR(\"", "a", "\")"),
            ("\"", "a", "\""),
            ("`", "a", "`"),
            ("/*", "n", "*/"),
        ] {
            queries.push(("_query", format!("FROM logs | EVAL a = {}{x}{}", a.repeat(n), b.repeat(n))));
            queries.push(("_query", format!("FROM logs | WHERE {}{x}{}", a.repeat(n), b.repeat(n))));
            queries.push((
                "_query",
                format!("FROM logs | STATS a = SUM({}{x}{}) BY n", a.repeat(n), b.repeat(n)),
            ));
        }
        for (a, x, b) in [
            ("(", "n", ")"),
            ("-", "n", ""),
            ("- (", "n", ")"),
            ("ABS(", "n", ")"),
            ("ABS(", "n + 1 + 1 + 1 + 1 + 1 + 1 + 1 + 1", ")"),
            ("CASE WHEN n = 1 THEN 1 ELSE ", "n", " END"),
            ("CASE ", "n", " WHEN 1 THEN 2 END"),
            ("CASE n WHEN 1 THEN ", "n", " END"),
            ("CAST(", "n", " AS LONG)"),
            ("{fn ABS(", "n", ")}"),
            ("{", "n", "}"),
            ("{d ", "'2024-01-01'", "}"),
            ("INTERVAL ", "1", " DAY"),
            ("NOT ", "n = 1", ""),
            ("NOT (", "n = 1", ")"),
            ("NOT (n BETWEEN 1 AND ", "n", ")"),
            ("n BETWEEN ", "1", " AND 2"),
            ("n = 1 OR (n + 1 = 2 AND ", "n = 3", ")"),
            ("n IN (1, ", "n", ")"),
            ("", "n", "::BIGINT"),
            ("COUNT(DISTINCT ", "n", ")"),
            ("(SELECT ", "n", ")"),
            ("'", "a", "'"),
            ("\"", "a", "\""),
            ("/*", "n", "*/"),
        ] {
            queries.push(("_sql", format!("SELECT {}{x}{} FROM logs", a.repeat(n), b.repeat(n))));
            queries.push(("_sql", format!("SELECT n FROM logs WHERE {}{x}{}", a.repeat(n), b.repeat(n))));
            queries.push((
                "_sql",
                format!("SELECT COUNT(*) FROM logs GROUP BY {}{x}{}", a.repeat(n), b.repeat(n)),
            ));
            queries.push(("_sql", format!("SELECT n FROM logs ORDER BY {}{x}{}", a.repeat(n), b.repeat(n))));
        }
        for (a, x, b) in [("SELECT * FROM (", "SELECT n FROM logs", ")"), ("(", "SELECT n FROM logs", ")")] {
            queries.push(("_sql", format!("{}{x}{}", a.repeat(n), b.repeat(n))));
        }
    }
    let slow = std::sync::Mutex::new(Vec::new());
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..4 {
            let (t, slow, queries, next) = (&t, &slow, &queries, &next);
            s.spawn(move || {
                while let Some((p, q)) = queries.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                {
                    let start = Instant::now();
                    let (st, v) = t.req("POST", &format!("/{p}"), json!({ "query": q }));
                    let took = start.elapsed();
                    let short: String = q.chars().take(90).collect();
                    let v: String = v.to_string().chars().take(200).collect();
                    if took > Duration::from_secs(1) {
                        println!("{took:>10.1?} {st} {short} -> {v}");
                    }
                    if !matches!(st, 200 | 400 | 413 | 429) || took > Duration::from_secs(10) {
                        slow.lock().unwrap().push(format!("{took:?} {st} {short}: {v}"));
                    }
                }
            });
        }
    });
    assert!(slow.lock().unwrap().is_empty(), "{:#?}", slow.lock().unwrap());
    // It still works after all of that.
    assert_eq!(rows(&sql(&t, "SELECT COUNT(*) FROM logs"))[0][0], 375);
}
