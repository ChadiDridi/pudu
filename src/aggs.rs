//! Aggregations.
//!
//! A request is parsed once, resolved against the mapping of each index, then run on each segment.
//! Within a segment buckets are numbered, and a child aggregation gets `(document, bucket)` pairs,
//! so nesting costs no allocation per bucket. Segments produce [`Partial`] results with keys that
//! mean the same everywhere, which are merged and finally rendered.

use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde_json::{json, Map, Value};
use tantivy::query::{EnableScoring, Weight};
use tantivy::{BitSet, DocId, Searcher, SegmentReader};

use crate::columns::Col;
use crate::dates::{self, Zone};
use crate::error::EsError;
use crate::mapping::Target;
use crate::query::Ctx;
use crate::sketch::{hash_bytes, mix, Distinct, Quantiles};

/// Same default as `search.max_buckets`.
const MAX_BUCKETS: usize = 65_536;
/// A segment only reports its largest terms beyond this many.
const MAX_SEGMENT_TERMS: usize = 50_000;
/// Distinct (parent, key) pairs one segment may hold, to bound memory.
const MAX_SEGMENT_BUCKETS: usize = 2_000_000;

#[derive(Clone, Debug)]
pub struct Agg {
    pub name: String,
    kind: Kind,
    subs: Vec<Agg>,
    pipes: Vec<Pipe>,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    Fixed(i64),
    Calendar(char),
}

/// How a date histogram cuts time.
#[derive(Clone, Copy, Debug)]
struct Rounding {
    step: Step,
    offset: i64,
    zone: Zone,
}

impl Rounding {
    /// The `[start, end)` of the bucket holding the UTC time `v`.
    fn bucket(&self, v: i64) -> (i64, i64) {
        let t = v.saturating_sub(self.offset);
        let local = self.zone.to_local(t);
        let (s, e) = self.step.bucket(local);
        // Subtracting keeps the two hours apart that look the same when clocks go back.
        let start = t.saturating_sub(local.saturating_sub(s));
        let start =
            if self.zone.offset(start) == self.zone.offset(t) { start } else { self.zone.from_local(s) };
        let mut end = self.zone.from_local(e);
        if end <= t || matches!((self.step, self.zone), (Step::Fixed(n), Zone::Named(_)) if n <= 3_600_000) {
            end = start.saturating_add(e.saturating_sub(s));
        }
        (start.saturating_add(self.offset), end.saturating_add(self.offset))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Metric {
    Avg,
    Sum,
    Min,
    Max,
    Stats,
    Extended,
    Count,
}

#[derive(Clone, Debug)]
struct Pipe {
    name: String,
    kind: String,
    path: Vec<String>,
}

#[derive(Clone, Debug)]
enum Filter {
    Regex(regex::Regex),
    List(Vec<String>),
}

impl Filter {
    fn parse(v: &Value) -> Result<Filter> {
        match v {
            Value::String(s) => Ok(Filter::Regex(
                regex::Regex::new(&format!("^(?:{s})$")).map_err(|e| EsError::parsing(e.to_string()))?,
            )),
            Value::Array(a) => Ok(Filter::List(a.iter().map(plain).collect())),
            _ => perr("[terms] include and exclude must be a regular expression or a list"),
        }
    }

    fn matches(&self, s: &str) -> bool {
        match self {
            Filter::Regex(r) => r.is_match(s),
            Filter::List(l) => l.iter().any(|x| x == s),
        }
    }
}

#[derive(Clone, Debug)]
enum Kind {
    Terms {
        field: String,
        size: usize,
        order: Vec<(String, bool)>,
        min_doc_count: u64,
        missing: Option<String>,
        include: Option<Filter>,
        exclude: Option<Filter>,
    },
    DateHistogram {
        field: String,
        rounding: Rounding,
        min_doc_count: u64,
        bounds: Option<(Value, Value)>,
        format: Option<String>,
    },
    Histogram {
        field: String,
        interval: f64,
        offset: f64,
        min_doc_count: u64,
        bounds: Option<(f64, f64)>,
    },
    Range {
        field: String,
        ranges: Vec<(String, Option<f64>, Option<f64>)>,
        date: bool,
        keyed: bool,
    },
    /// Names are `None` for the anonymous form.
    Filters {
        queries: Vec<(Option<String>, Value)>,
        /// Name of the bucket for documents that no filter matches.
        other: Option<String>,
    },
    Filter {
        query: Value,
    },
    /// All documents, whatever the query. Runs on its own, see `search::run`.
    Global,
    Missing {
        field: String,
    },
    Metric {
        field: String,
        op: Metric,
    },
    Cardinality {
        field: String,
    },
    Percentiles {
        field: String,
        percents: Vec<f64>,
        keyed: bool,
    },
}

fn perr<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.parse().ok())
}

impl Agg {
    pub fn is_global(&self) -> bool {
        matches!(self.kind, Kind::Global)
    }
}

pub fn parse(v: &Value, now: i64) -> Result<Vec<Agg>> {
    Ok(parse_level(v, now, 0)?.0)
}

fn parse_level(v: &Value, now: i64, depth: usize) -> Result<(Vec<Agg>, Vec<Pipe>)> {
    if depth > 10 {
        return perr("aggregations are nested too deeply");
    }
    let Some(o) = v.as_object() else {
        return perr("[aggs] must be an object");
    };
    let (mut aggs, mut pipes) = (vec![], vec![]);
    for (name, def) in o {
        let Some(def) = def.as_object() else {
            return perr(format!("aggregation [{name}] must be an object"));
        };
        let mut ty = None;
        let mut children = None;
        for (k, v) in def {
            match k.as_str() {
                "aggs" | "aggregations" => children = Some(v),
                "meta" => {}
                _ if ty.is_none() => ty = Some((k.as_str(), v)),
                k => {
                    return perr(format!(
                        "Found two aggregation type definitions in [{name}]: [{}] and [{k}]",
                        ty.unwrap().0
                    ))
                }
            }
        }
        let Some((ty, body)) = ty else {
            return perr(format!("Missing definition for aggregation [{name}]"));
        };
        if let "derivative" | "cumulative_sum" | "avg_bucket" | "max_bucket" | "min_bucket" | "sum_bucket" =
            ty
        {
            let Some(path) = body.get("buckets_path").and_then(Value::as_str) else {
                return perr(format!("[{name}] requires [buckets_path]"));
            };
            let path = path.split('>').map(|s| s.trim().to_string()).collect();
            pipes.push(Pipe { name: name.clone(), kind: ty.to_string(), path });
            continue;
        }
        let kind = parse_kind(name, ty, body, now)?;
        if depth > 0 && matches!(kind, Kind::Global) {
            return perr(format!(
                "Aggregator [{name}] of type [global] can only be defined as a top level aggregation"
            ));
        }
        let (subs, sub_pipes) = match children {
            Some(c) => parse_level(c, now, depth + 1)?,
            None => (vec![], vec![]),
        };
        if kind.is_metric() && !subs.is_empty() {
            return perr(format!("Aggregator [{name}] of type [{ty}] cannot accept sub-aggregations"));
        }
        aggs.push(Agg { name: name.clone(), kind, subs, pipes: sub_pipes });
    }
    if depth == 0 && !pipes.is_empty() {
        // Sibling pipelines at the top level hang off a hidden root; see `finish`.
        aggs.push(Agg {
            name: String::new(),
            kind: Kind::Filters { queries: vec![], other: None },
            subs: vec![],
            pipes: std::mem::take(&mut pipes),
        });
    }
    Ok((aggs, pipes))
}

fn parse_kind(name: &str, ty: &str, b: &Value, now: i64) -> Result<Kind> {
    let field = || match b.get("field").and_then(Value::as_str) {
        Some(f) => Ok(f.to_string()),
        None if b.get("script").is_some() => perr("scripts are not supported"),
        None => perr(format!("Required one of fields [field], but none were specified in [{name}]")),
    };
    let min_doc_count = |d| b.get("min_doc_count").and_then(Value::as_u64).unwrap_or(d);
    let keyed = |d| b.get("keyed").and_then(Value::as_bool).unwrap_or(d);
    let bounds = b.get("extended_bounds").map(|x| (x["min"].clone(), x["max"].clone()));
    Ok(match ty {
        "terms" => {
            let mut order = Vec::new();
            let parts: Vec<&Value> = match b.get("order") {
                Some(Value::Array(a)) => a.iter().collect(),
                Some(o) => vec![o],
                None => vec![],
            };
            for (k, v) in parts.into_iter().filter_map(Value::as_object).flatten() {
                let k = if k == "_term" { "_key" } else { k };
                order.push((k.to_string(), plain(v).eq_ignore_ascii_case("asc")));
            }
            if order.is_empty() {
                order.push(("_count".into(), false));
            }
            Kind::Terms {
                field: field()?,
                size: b.get("size").and_then(Value::as_u64).unwrap_or(10).clamp(1, MAX_BUCKETS as u64)
                    as usize,
                order,
                min_doc_count: min_doc_count(1).max(1),
                missing: b.get("missing").map(plain),
                include: b.get("include").map(Filter::parse).transpose()?,
                exclude: b.get("exclude").map(Filter::parse).transpose()?,
            }
        }
        "date_histogram" => {
            let get = |k: &str| b.get(k).and_then(Value::as_str);
            let calendar = |s: &str| {
                Some(Step::Calendar(match s {
                    "minute" | "1m" => 'm',
                    "hour" | "1h" => 'h',
                    "day" | "1d" => 'd',
                    "week" | "1w" => 'w',
                    "month" | "1M" => 'M',
                    "quarter" | "1q" => 'q',
                    "year" | "1y" => 'y',
                    _ => return None,
                }))
            };
            let fixed = |s: &str| dates::parse_duration(s).filter(|n| *n > 0).map(Step::Fixed);
            let step = match (get("fixed_interval"), get("calendar_interval"), get("interval")) {
                (Some(s), ..) => fixed(s),
                (_, Some(s), _) => calendar(s),
                (_, _, Some(s)) => calendar(s).or_else(|| fixed(s)),
                _ => return perr("Invalid interval specified, must be non-null and non-empty"),
            };
            let Some(step) = step else {
                return perr(format!("unable to parse the interval of [{name}]"));
            };
            let tz = match get("time_zone") {
                None => Zone::UTC,
                Some(z) => match Zone::parse(z) {
                    Some(o) => o,
                    None => return perr(format!("unknown time_zone [{z}]")),
                },
            };
            let offset = match get("offset") {
                None => 0,
                Some(s) => {
                    let (sign, n) = match s.strip_prefix('-') {
                        Some(r) => (-1, r),
                        None => (1, s.trim_start_matches('+')),
                    };
                    match dates::parse_duration(n) {
                        Some(ms) => sign * ms,
                        None => return perr(format!("failed to parse offset [{s}]")),
                    }
                }
            };
            Kind::DateHistogram {
                field: field()?,
                rounding: Rounding { step, offset, zone: tz },
                min_doc_count: min_doc_count(0),
                bounds,
                format: get("format").filter(|f| !f.contains("date_optional_time")).map(|f| {
                    if f == "epoch_millis" {
                        f.to_string()
                    } else {
                        dates::joda_to_chrono(f)
                    }
                }),
            }
        }
        "histogram" => {
            let interval = b.get("interval").and_then(number).unwrap_or(0.0);
            if interval <= 0.0 {
                return perr("[interval] must be >0 for histogram aggregation");
            }
            Kind::Histogram {
                field: field()?,
                interval,
                offset: b.get("offset").and_then(number).unwrap_or(0.0),
                min_doc_count: min_doc_count(0),
                bounds: bounds.and_then(|(a, b)| Some((number(&a)?, number(&b)?))),
            }
        }
        "range" | "date_range" => {
            let date = ty == "date_range";
            let val = |v: Option<&Value>| -> Result<Option<f64>> {
                let Some(v) = v.filter(|v| !v.is_null()) else {
                    return Ok(None);
                };
                let n =
                    if date { dates::parse_math(&plain(v), now, false).map(|x| x as f64) } else { number(v) };
                match n {
                    Some(n) => Ok(Some(n)),
                    None => perr(format!("[{name}]: bad range bound {v}")),
                }
            };
            let show = |v: Option<f64>| match v {
                None => "*".to_string(),
                Some(v) if date => dates::format_ms(v as i64),
                Some(v) => format!("{v:?}"),
            };
            let mut ranges = Vec::new();
            for r in b.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                let (from, to) = (val(r.get("from"))?, val(r.get("to"))?);
                let key = r.get("key").map(plain).unwrap_or_else(|| format!("{}-{}", show(from), show(to)));
                ranges.push((key, from, to));
            }
            if ranges.is_empty() {
                return perr(format!("No [ranges] specified for the [{name}] aggregation"));
            }
            Kind::Range { field: field()?, ranges, date, keyed: keyed(false) }
        }
        "filter" => Kind::Filter { query: b.clone() },
        "filters" => Kind::Filters {
            queries: match b.get("filters") {
                Some(Value::Object(o)) => o.iter().map(|(k, v)| (Some(k.clone()), v.clone())).collect(),
                Some(Value::Array(a)) => a.iter().map(|v| (None, v.clone())).collect(),
                _ => return perr(format!("[{name}] requires [filters]")),
            },
            other: match (b.get("other_bucket_key"), b.get("other_bucket")) {
                (Some(k), _) => Some(plain(k)),
                (_, Some(Value::Bool(true))) => Some("_other_".into()),
                _ => None,
            },
        },
        "global" => Kind::Global,
        "missing" => Kind::Missing { field: field()? },
        "avg" => Kind::Metric { field: field()?, op: Metric::Avg },
        "sum" => Kind::Metric { field: field()?, op: Metric::Sum },
        "min" => Kind::Metric { field: field()?, op: Metric::Min },
        "max" => Kind::Metric { field: field()?, op: Metric::Max },
        "stats" => Kind::Metric { field: field()?, op: Metric::Stats },
        "extended_stats" => Kind::Metric { field: field()?, op: Metric::Extended },
        "value_count" => Kind::Metric { field: field()?, op: Metric::Count },
        "cardinality" => Kind::Cardinality { field: field()? },
        "percentiles" => Kind::Percentiles {
            field: field()?,
            percents: b.get("percents").and_then(Value::as_array).map_or_else(
                || vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0],
                |a| a.iter().filter_map(number).collect(),
            ),
            keyed: keyed(true),
        },
        other => return perr(format!("Unknown aggregation type [{other}]")),
    })
}

impl Kind {
    fn is_metric(&self) -> bool {
        matches!(self, Kind::Metric { .. } | Kind::Cardinality { .. } | Kind::Percentiles { .. })
    }

    fn field(&self) -> Option<&str> {
        match self {
            Kind::Terms { field, .. }
            | Kind::DateHistogram { field, .. }
            | Kind::Histogram { field, .. }
            | Kind::Range { field, .. }
            | Kind::Missing { field }
            | Kind::Metric { field, .. }
            | Kind::Cardinality { field }
            | Kind::Percentiles { field, .. } => Some(field),
            Kind::Filter { .. } | Kind::Filters { .. } | Kind::Global => None,
        }
    }
}

/// An aggregation resolved against one index.
pub struct Plan {
    agg: Agg,
    target: Target,
    weights: Vec<Arc<dyn Weight>>,
    subs: Vec<Plan>,
}

pub fn plan(aggs: &[Agg], ctx: &Ctx<'_>, s: &Searcher) -> Result<Vec<Plan>> {
    aggs.iter()
        .map(|a| {
            let target = a.kind.field().map_or(Target::Unmapped, |f| ctx.mapping.resolve(f));
            if let Target::Text(p) = &target {
                if !matches!(a.kind, Kind::Missing { .. }) {
                    return Err(EsError::bad(
                        "illegal_argument_exception",
                        format!("Fielddata is disabled on [{p}]. Text fields cannot be aggregated or sorted on, use a keyword field such as [{p}.keyword]"),
                    )
                    .into());
                }
            }
            let queries: Vec<&Value> = match &a.kind {
                Kind::Filter { query } => vec![query],
                Kind::Filters { queries, .. } => queries.iter().map(|(_, q)| q).collect(),
                _ => vec![],
            };
            let mut weights: Vec<Arc<dyn Weight>> = Vec::new();
            for q in queries {
                weights.push(ctx.parse(q)?.weight(EnableScoring::disabled_from_searcher(s))?.into());
            }
            if let (Kind::Missing { field }, Target::Text(_)) = (&a.kind, &target) {
                // Text has no column; its field name is indexed instead.
                let q = ctx.parse(&json!({"exists": {"field": field}}))?;
                weights.push(q.weight(EnableScoring::disabled_from_searcher(s))?.into());
            }
            Ok(Plan { agg: a.clone(), target, weights, subs: plan(&a.subs, ctx, s)? })
        })
        .collect()
}

/// A bucket key that means the same in every segment.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    /// Integers, dates (ms), histogram steps, positions in a list of ranges or filters.
    I(i64),
    Bool(bool),
    /// Bits of a float.
    F(u64),
    S(String),
}

#[derive(Clone, Debug, Default)]
pub struct Bucket {
    count: u64,
    subs: Vec<Partial>,
}

#[derive(Clone, Debug)]
pub enum Partial {
    /// Buckets, and how many documents a pruned term may have had.
    Buckets(FxHashMap<Key, Bucket>, u64),
    Stats(Stats),
    Distinct(Distinct),
    Quantiles(Quantiles),
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    count: u64,
    sum: f64,
    squares: f64,
    min: f64,
    max: f64,
}

impl Default for Stats {
    fn default() -> Self {
        Stats { count: 0, sum: 0.0, squares: 0.0, min: f64::INFINITY, max: f64::NEG_INFINITY }
    }
}

impl Partial {
    fn empty(k: &Kind) -> Partial {
        match k {
            Kind::Metric { .. } => Partial::Stats(Stats::default()),
            Kind::Cardinality { .. } => Partial::Distinct(Distinct::default()),
            Kind::Percentiles { .. } => Partial::Quantiles(Quantiles::default()),
            _ => Partial::Buckets(FxHashMap::default(), 0),
        }
    }

    fn merge(&mut self, o: Partial) {
        match (self, o) {
            (Partial::Buckets(a, ea), Partial::Buckets(b, eb)) => {
                *ea += eb;
                for (k, v) in b {
                    match a.entry(k) {
                        std::collections::hash_map::Entry::Vacant(e) => {
                            e.insert(v);
                        }
                        std::collections::hash_map::Entry::Occupied(mut e) => {
                            let t = e.get_mut();
                            t.count += v.count;
                            merge(&mut t.subs, v.subs);
                        }
                    }
                }
            }
            (Partial::Stats(a), Partial::Stats(b)) => {
                a.count += b.count;
                a.sum += b.sum;
                a.squares += b.squares;
                a.min = a.min.min(b.min);
                a.max = a.max.max(b.max);
            }
            (Partial::Distinct(a), Partial::Distinct(b)) => a.merge(b),
            (Partial::Quantiles(a), Partial::Quantiles(b)) => a.merge(b),
            _ => unreachable!("partial results of different aggregations"),
        }
    }
}

pub fn merge(a: &mut Vec<Partial>, b: Vec<Partial>) {
    if a.is_empty() {
        *a = b;
    } else {
        a.iter_mut().zip(b).for_each(|(x, y)| x.merge(y));
    }
}

enum Work {
    Terms { col: Col, dense: Vec<u32>, missing: bool },
    Date { col: Col, rounding: Rounding, cur: (i64, i64) },
    Histogram { col: Col, interval: f64, offset: f64 },
    Range { col: Col, ranges: Vec<(Option<f64>, Option<f64>)> },
    Filters(Vec<BitSet>, bool),
    All,
    Missing(Col, Option<BitSet>),
    Stats(Col, Vec<Stats>),
    Distinct(Col, Vec<u64>, Vec<Distinct>),
    Quantiles(Col, Vec<Quantiles>),
}

/// An aggregation running on one segment.
pub struct Run {
    plan: Arc<Vec<Plan>>,
    nodes: Vec<Node>,
}

struct Node {
    work: Work,
    ids: FxHashMap<(u32, u64), u32>,
    /// `(parent bucket, raw key)` of each bucket.
    keys: Vec<(u32, u64)>,
    counts: Vec<u64>,
    last: Option<((u32, u64), u32)>,
    subs: Vec<Node>,
    docs: Vec<DocId>,
    buckets: Vec<u32>,
}

/// Raw key of the bucket for documents without a value.
const MISSING: u64 = u64::MAX;
const UNSET: u32 = u32::MAX;

fn bitset(w: &dyn Weight, r: &SegmentReader) -> tantivy::Result<BitSet> {
    let mut b = BitSet::with_max_value(r.max_doc());
    w.for_each_no_score(r, &mut |docs| {
        docs.iter().for_each(|&d| {
            b.insert(d);
        })
    })?;
    Ok(b)
}

impl Node {
    fn open(p: &Plan, r: &SegmentReader, root: bool) -> tantivy::Result<Node> {
        let col = Col::open(r, &p.target)?;
        let work = match &p.agg.kind {
            Kind::Terms { missing, .. } => {
                let dense = match &col {
                    Col::S(_, s) if root && s.num_terms() <= 1 << 20 => vec![UNSET; s.num_terms()],
                    _ => vec![],
                };
                Work::Terms { col, dense, missing: missing.is_some() }
            }
            Kind::DateHistogram { rounding, .. } => Work::Date { col, rounding: *rounding, cur: (0, 0) },
            Kind::Histogram { interval, offset, .. } => {
                Work::Histogram { col, interval: *interval, offset: *offset }
            }
            Kind::Range { ranges, .. } => {
                Work::Range { col, ranges: ranges.iter().map(|r| (r.1, r.2)).collect() }
            }
            Kind::Filter { .. } | Kind::Filters { .. } => Work::Filters(
                p.weights.iter().map(|w| bitset(&**w, r)).collect::<tantivy::Result<_>>()?,
                matches!(p.agg.kind, Kind::Filters { other: Some(_), .. }),
            ),
            Kind::Global => Work::All,
            Kind::Missing { .. } => {
                Work::Missing(col, p.weights.first().map(|w| bitset(&**w, r)).transpose()?)
            }
            Kind::Metric { .. } => Work::Stats(col, vec![]),
            Kind::Cardinality { .. } => {
                let mut hashes = Vec::new();
                if let Col::S(_, s) = &col {
                    hashes.reserve_exact(s.num_terms());
                    let mut st = s.dictionary().stream()?;
                    while st.advance() {
                        hashes.push(hash_bytes(st.key()));
                    }
                }
                Work::Distinct(col, hashes, vec![])
            }
            Kind::Percentiles { .. } => Work::Quantiles(col, vec![]),
        };
        Ok(Node {
            work,
            ids: FxHashMap::default(),
            keys: vec![],
            counts: vec![],
            last: None,
            subs: p.subs.iter().map(|s| Node::open(s, r, false)).collect::<tantivy::Result<_>>()?,
            docs: vec![],
            buckets: vec![],
        })
    }

    fn collect(&mut self, docs: &[DocId], parents: &[u32]) {
        let Node { work, ids, keys, counts, last, subs, docs: out_docs, buckets: out, .. } = self;
        let nest = !subs.is_empty();
        out_docs.clear();
        out.clear();
        fn grow<T: Default>(v: &mut Vec<T>, i: u32) -> &mut T {
            if v.len() <= i as usize {
                v.resize_with(i as usize + 1, T::default);
            }
            &mut v[i as usize]
        }
        let mut hit = |i: usize, key: u64| {
            let k = (parents[i], key);
            let id = match last {
                Some((lk, id)) if *lk == k => *id,
                _ => {
                    if keys.len() >= MAX_SEGMENT_BUCKETS && !ids.contains_key(&k) {
                        return; // reported as an error by `finish`
                    }
                    let id = *ids.entry(k).or_insert_with(|| {
                        keys.push(k);
                        counts.push(0);
                        keys.len() as u32 - 1
                    });
                    *last = Some((k, id));
                    id
                }
            };
            counts[id as usize] += 1;
            if nest {
                out_docs.push(docs[i]);
                out.push(id);
            }
        };
        // Different values of one document can fall into the same bucket: count it once.
        let mut in_doc = (usize::MAX, Vec::new());
        let mut first = |i: usize, key: u64| {
            if in_doc.0 != i {
                in_doc = (i, vec![]);
            }
            let new = !in_doc.1.contains(&key);
            if new {
                in_doc.1.push(key);
            }
            new
        };
        match work {
            Work::Terms { col, dense, missing } => {
                if *missing {
                    let mut seen = vec![false; docs.len()];
                    col.each(docs, |i, v| {
                        seen[i] = true;
                        hit(i, v);
                    });
                    seen.iter().enumerate().filter(|(_, s)| !**s).for_each(|(i, _)| hit(i, MISSING));
                } else if !dense.is_empty() {
                    col.each(docs, |i, v| {
                        let slot = &mut dense[v as usize];
                        if *slot == UNSET {
                            *slot = keys.len() as u32;
                            keys.push((0, v));
                            counts.push(0);
                        }
                        counts[*slot as usize] += 1;
                        if nest {
                            out_docs.push(docs[i]);
                            out.push(*slot);
                        }
                    });
                } else {
                    col.each(docs, hit);
                }
            }
            Work::Date { col, rounding, cur } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let v = c.as_i64(v);
                    if v < cur.0 || v >= cur.1 {
                        *cur = rounding.bucket(v);
                    }
                    let key = cur.0 as u64;
                    if !multi || first(i, key) {
                        hit(i, key);
                    }
                });
            }
            Work::Histogram { col, interval, offset } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let key = ((c.as_f64(v) - *offset) / *interval).floor() as i64 as u64;
                    if !multi || first(i, key) {
                        hit(i, key);
                    }
                });
            }
            Work::Range { col, ranges } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let v = c.as_f64(v);
                    for (n, (lo, hi)) in ranges.iter().enumerate() {
                        let inside = lo.is_none_or(|l| v >= l) && hi.is_none_or(|h| v < h);
                        if inside && (!multi || first(i, n as u64)) {
                            hit(i, n as u64);
                        }
                    }
                });
            }
            Work::Filters(sets, other) => {
                for (n, s) in sets.iter().enumerate() {
                    (0..docs.len()).filter(|&i| s.contains(docs[i])).for_each(|i| hit(i, n as u64));
                }
                if *other {
                    let rest = |i: &usize| !sets.iter().any(|s| s.contains(docs[*i]));
                    (0..docs.len()).filter(rest).for_each(|i| hit(i, sets.len() as u64));
                }
            }
            Work::All => (0..docs.len()).for_each(|i| hit(i, 0)),
            Work::Missing(_, Some(present)) => {
                (0..docs.len()).filter(|&i| !present.contains(docs[i])).for_each(|i| hit(i, 0));
            }
            Work::Missing(col, None) => {
                let mut seen = vec![false; docs.len()];
                col.each(docs, |i, _| seen[i] = true);
                (0..docs.len()).filter(|&i| !seen[i]).for_each(|i| hit(i, 0));
            }
            Work::Stats(col, st) => {
                let c = &*col;
                c.each_number(docs, |i, v| {
                    let v = c.as_f64(v);
                    let s = grow(st, parents[i]);
                    s.count += 1;
                    s.sum += v;
                    s.squares += v * v;
                    s.min = s.min.min(v);
                    s.max = s.max.max(v);
                });
            }
            Work::Distinct(col, hashes, st) => {
                let c = &*col;
                c.each(docs, |i, v| {
                    let h = match c {
                        Col::S(..) => hashes[v as usize],
                        // The same number must hash alike whatever the column type.
                        _ => mix(c.as_f64(v).to_bits()),
                    };
                    grow(st, parents[i]).add(h);
                });
            }
            Work::Quantiles(col, st) => {
                let c = &*col;
                c.each_number(docs, |i, v| grow(st, parents[i]).add(c.as_f64(v)));
            }
        }
        if nest && !out.is_empty() {
            for s in subs {
                s.collect(out_docs, out);
            }
        }
    }

    /// One result per parent bucket.
    fn finish(self, p: &Plan, parents: usize) -> tantivy::Result<Vec<Partial>> {
        fn wrap<T: Default>(mut v: Vec<T>, n: usize, f: fn(T) -> Partial) -> Vec<Partial> {
            v.resize_with(n, T::default);
            v.into_iter().map(f).collect()
        }
        let work = match self.work {
            Work::Stats(_, v) => return Ok(wrap(v, parents, Partial::Stats)),
            Work::Distinct(_, _, v) => return Ok(wrap(v, parents, Partial::Distinct)),
            Work::Quantiles(_, v) => return Ok(wrap(v, parents, Partial::Quantiles)),
            w => w,
        };
        let n = self.keys.len();
        if n >= MAX_SEGMENT_BUCKETS {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "aggregation [{}] makes too many buckets, narrow the query",
                p.agg.name
            )));
        }
        let mut subs: Vec<std::vec::IntoIter<Partial>> = Vec::new();
        for (s, sp) in self.subs.into_iter().zip(&p.subs) {
            subs.push(s.finish(sp, n)?.into_iter());
        }
        let mut out: Vec<(FxHashMap<Key, Bucket>, u64)> = vec![Default::default(); parents];
        // Rare terms are dropped when there are too many to name.
        let mut floor = 0;
        if let Kind::Terms { order, .. } = &p.agg.kind {
            if n > MAX_SEGMENT_TERMS && order[0].0 == "_count" && !order[0].1 {
                let mut c = self.counts.clone();
                floor = *c.select_nth_unstable_by(MAX_SEGMENT_TERMS, |a, b| b.cmp(a)).1;
                out.iter_mut().for_each(|o| o.1 = floor);
            }
        }
        let mut names = match &work {
            Work::Terms { col: col @ Col::S(..), .. } => {
                let kept =
                    self.keys.iter().zip(&self.counts).filter(|((_, o), c)| **c >= floor && *o != MISSING);
                col.strings(&kept.map(|((_, o), _)| *o).collect::<Vec<_>>())?
            }
            _ => vec![],
        }
        .into_iter();
        for (&(parent, raw), &count) in self.keys.iter().zip(&self.counts) {
            let subs: Vec<Partial> = subs.iter_mut().map(|s| s.next().unwrap()).collect();
            if count < floor {
                continue;
            }
            let key = match &work {
                Work::Terms { col, .. } => match &p.agg.kind {
                    Kind::Terms { missing: Some(m), .. } if raw == MISSING => missing_key(m, &p.target),
                    Kind::Terms { include, exclude, .. } => {
                        let k = match (col, &p.target) {
                            (Col::S(..), _) => Key::S(names.next().unwrap_or_default()),
                            (Col::B(_), _) => Key::Bool(raw == 1),
                            (_, Target::Double(_)) => Key::F(col.as_f64(raw).to_bits()),
                            (Col::U(_), _) if raw > i64::MAX as u64 => Key::F((raw as f64).to_bits()),
                            _ => Key::I(col.as_i64(raw)),
                        };
                        if include.is_some() || exclude.is_some() {
                            let s = k.text();
                            if include.as_ref().is_some_and(|f| !f.matches(&s))
                                || exclude.as_ref().is_some_and(|f| f.matches(&s))
                            {
                                continue;
                            }
                        }
                        k
                    }
                    _ => unreachable!(),
                },
                _ => Key::I(raw as i64),
            };
            let b = out[parent as usize].0.entry(key).or_default();
            b.count += count;
            merge(&mut b.subs, subs);
        }
        Ok(out.into_iter().map(|(b, e)| Partial::Buckets(b, e)).collect())
    }
}

fn missing_key(m: &str, t: &Target) -> Key {
    match t {
        Target::Long(_) | Target::Date(_) => m.parse().map_or(Key::S(m.into()), Key::I),
        Target::Double(_) => m.parse::<f64>().map_or(Key::S(m.into()), |f| Key::F(f.to_bits())),
        Target::Bool(_) if m == "true" || m == "false" => Key::Bool(m == "true"),
        _ => Key::S(m.into()),
    }
}

impl Step {
    /// The `[start, end)` of the bucket holding `v`.
    fn bucket(self, v: i64) -> (i64, i64) {
        match self {
            Step::Fixed(n) => {
                let s = v.div_euclid(n).saturating_mul(n);
                (s, s.saturating_add(n))
            }
            Step::Calendar(u) => {
                let s = dates::floor(dates::to_utc(v), u);
                match s.and_then(|s| Some((s.timestamp_millis(), dates::add(s, 1, u)?.timestamp_millis()))) {
                    Some(r) => r,
                    None => (v, v + 1),
                }
            }
        }
    }
}

impl Run {
    pub fn open(plan: Arc<Vec<Plan>>, r: &SegmentReader) -> tantivy::Result<Run> {
        let nodes = plan.iter().map(|p| Node::open(p, r, true)).collect::<tantivy::Result<_>>()?;
        Ok(Run { plan, nodes })
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn collect(&mut self, docs: &[DocId]) {
        const ZEROS: [u32; 64] = [0; 64];
        for c in docs.chunks(64) {
            self.nodes.iter_mut().for_each(|n| n.collect(c, &ZEROS[..c.len()]));
        }
    }

    pub fn finish(self) -> tantivy::Result<Vec<Partial>> {
        let mut out = Vec::new();
        for (n, p) in self.nodes.into_iter().zip(self.plan.iter()) {
            out.push(n.finish(p, 1)?.pop().unwrap());
        }
        Ok(out)
    }
}

impl Key {
    fn text(&self) -> String {
        match self {
            Key::I(i) => i.to_string(),
            Key::Bool(b) => b.to_string(),
            Key::F(f) => f64::from_bits(*f).to_string(),
            Key::S(s) => s.clone(),
        }
    }

    fn cmp(&self, o: &Key) -> std::cmp::Ordering {
        match (self, o) {
            (Key::F(a), Key::F(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            _ => Ord::cmp(self, o),
        }
    }
}

/// Renders the merged results. `date_fields` tells which `terms` fields hold dates.
pub fn finish(
    aggs: &[Agg],
    mut parts: Vec<Partial>,
    is_date: &dyn Fn(&str) -> bool,
    now: i64,
) -> Result<Map<String, Value>> {
    let mut budget = MAX_BUCKETS;
    if parts.is_empty() {
        parts = aggs.iter().map(|a| Partial::empty(&a.kind)).collect();
    }
    let (real, pipes): (Vec<&Agg>, Vec<&Agg>) = aggs.iter().partition(|a| !a.name.is_empty());
    let mut out = render_all(real.into_iter(), parts, is_date, now, &mut budget)?;
    for p in pipes.iter().flat_map(|a| &a.pipes) {
        sibling(p, &mut out);
    }
    Ok(out)
}

type IsDate<'a> = &'a dyn Fn(&str) -> bool;

fn render_all<'a>(
    aggs: impl Iterator<Item = &'a Agg>,
    parts: Vec<Partial>,
    is_date: IsDate<'_>,
    now: i64,
    budget: &mut usize,
) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    for (a, p) in aggs.zip(parts) {
        out.insert(a.name.clone(), render(a, p, is_date, now, budget)?);
    }
    Ok(out)
}

fn finite(v: f64) -> Value {
    if v.is_finite() {
        json!(v)
    } else {
        Value::Null
    }
}

impl Stats {
    fn get(&self, what: &str) -> f64 {
        let n = self.count as f64;
        if self.count == 0 && !matches!(what, "count" | "value_count" | "sum") {
            return f64::NAN;
        }
        let var = (self.squares / n - (self.sum / n).powi(2)).max(0.0);
        let sampled = if self.count > 1 { var * n / (n - 1.0) } else { f64::NAN };
        match what {
            "count" | "value_count" => n,
            "sum" => self.sum,
            "avg" => self.sum / n,
            "min" => self.min,
            "max" => self.max,
            "sum_of_squares" => self.squares,
            "variance" | "variance_population" => var,
            "variance_sampling" => sampled,
            "std_deviation" | "std_deviation_population" => var.sqrt(),
            "std_deviation_sampling" => sampled.sqrt(),
            _ => f64::NAN,
        }
    }
}

/// The number an `order` or a `buckets_path` refers to: `metric` or `metric.part`.
fn sort_value(aggs: &[Agg], parts: &[Partial], path: &str) -> f64 {
    let (name, part) = path.split_once('.').unwrap_or((path, ""));
    let Some(i) = aggs.iter().position(|a| a.name == name) else {
        return f64::NAN;
    };
    match (&parts[i], &aggs[i].kind) {
        (Partial::Stats(s), Kind::Metric { op, .. }) => match op {
            Metric::Avg => s.get("avg"),
            Metric::Sum => s.get("sum"),
            Metric::Min => s.get("min"),
            Metric::Max => s.get("max"),
            Metric::Count => s.get("count"),
            Metric::Stats | Metric::Extended => s.get(part),
        },
        (Partial::Distinct(d), _) => d.estimate() as f64,
        (Partial::Quantiles(q), _) => q.at(&[part.parse().unwrap_or(50.0)])[0].unwrap_or(f64::NAN),
        (Partial::Buckets(b, _), _) => b.values().map(|b| b.count as f64).sum(),
        _ => f64::NAN,
    }
}

fn render(a: &Agg, p: Partial, is_date: IsDate<'_>, now: i64, budget: &mut usize) -> Result<Value> {
    let (mut map, error) = match p {
        Partial::Stats(s) => {
            let Kind::Metric { op, field } = &a.kind else { unreachable!() };
            let v = |w: &str| finite(s.get(w));
            let mut o = match op {
                Metric::Avg => json!({"value": v("avg")}),
                Metric::Sum => json!({"value": v("sum")}),
                Metric::Min => json!({"value": v("min")}),
                Metric::Max => json!({"value": v("max")}),
                Metric::Count => json!({"value": s.count}),
                Metric::Stats | Metric::Extended => {
                    json!({"count": s.count, "min": v("min"), "max": v("max"), "avg": v("avg"), "sum": v("sum")})
                }
            };
            if *op == Metric::Extended {
                for k in [
                    "sum_of_squares",
                    "variance",
                    "variance_population",
                    "variance_sampling",
                    "std_deviation",
                    "std_deviation_population",
                    "std_deviation_sampling",
                ] {
                    o[k] = v(k);
                }
                for (suffix, k) in [
                    ("", "std_deviation"),
                    ("_population", "std_deviation_population"),
                    ("_sampling", "std_deviation_sampling"),
                ] {
                    let bound = |sign: f64| finite(s.get("avg") + sign * 2.0 * s.get(k));
                    o["std_deviation_bounds"][format!("upper{suffix}")] = bound(1.0);
                    o["std_deviation_bounds"][format!("lower{suffix}")] = bound(-1.0);
                }
            }
            if let (true, Some(ms)) = (is_date(field), o["value"].as_f64()) {
                o["value_as_string"] = json!(dates::format_ms(ms as i64));
            }
            return Ok(o);
        }
        Partial::Distinct(d) => return Ok(json!({"value": d.estimate()})),
        Partial::Quantiles(q) => {
            let Kind::Percentiles { percents, keyed, .. } = &a.kind else { unreachable!() };
            let vals = q.at(percents);
            let it = percents.iter().zip(vals);
            return Ok(if *keyed {
                json!({"values": it.map(|(p, v)| (format!("{p:?}"), json!(v))).collect::<Map<_, _>>()})
            } else {
                json!({"values": it.map(|(p, v)| json!({"key": p, "value": v})).collect::<Vec<_>>()})
            });
        }
        Partial::Buckets(b, e) => (b, e),
    };
    let mut bucket = |head: Value, b: Bucket| -> Result<Value> {
        if *budget == 0 {
            let m =
                format!("Trying to create too many buckets. Must be less than or equal to: [{MAX_BUCKETS}]");
            return Err(EsError::bad("too_many_buckets_exception", m).into());
        }
        *budget -= 1;
        let mut o = head;
        o["doc_count"] = json!(b.count);
        let subs =
            if b.subs.is_empty() { a.subs.iter().map(|s| Partial::empty(&s.kind)).collect() } else { b.subs };
        let mut r = render_all(a.subs.iter(), subs, is_date, now, budget)?;
        for p in a.pipes.iter().filter(|p| p.kind.ends_with("_bucket")) {
            sibling(p, &mut r);
        }
        o.as_object_mut().unwrap().extend(r);
        Ok(o)
    };
    let mut out = match &a.kind {
        Kind::Terms { field, size, order, min_doc_count, .. } => {
            let mut v: Vec<(Key, Bucket)> =
                map.into_iter().filter(|(_, b)| b.count >= *min_doc_count).collect();
            let keys: Vec<Vec<f64>> = v
                .iter()
                .map(|(_, b)| {
                    order
                        .iter()
                        .map(|(o, _)| match o.as_str() {
                            "_count" => b.count as f64,
                            "_key" => 0.0,
                            path => sort_value(&a.subs, &b.subs, path),
                        })
                        .collect()
                })
                .collect();
            let mut idx: Vec<usize> = (0..v.len()).collect();
            idx.sort_by(|&x, &y| {
                for (n, (o, asc)) in order.iter().enumerate() {
                    let c = if o == "_key" { v[x].0.cmp(&v[y].0) } else { keys[x][n].total_cmp(&keys[y][n]) };
                    // Buckets without a value go last either way.
                    let c = match (keys[x][n].is_nan(), keys[y][n].is_nan()) {
                        (false, false) if !asc => c.reverse(),
                        (a, b) if a != b => a.cmp(&b),
                        _ => c,
                    };
                    if c.is_ne() {
                        return c;
                    }
                }
                v[x].0.cmp(&v[y].0)
            });
            let other: u64 = idx.iter().skip(*size).map(|&i| v[i].1.count).sum();
            let date = is_date(field);
            let mut buckets = Vec::new();
            for &i in idx.iter().take(*size) {
                let (k, b) = std::mem::replace(&mut v[i], (Key::I(0), Bucket::default()));
                let head = match k {
                    Key::I(ms) if date => json!({"key": ms, "key_as_string": dates::format_ms(ms)}),
                    Key::I(n) => json!({"key": n}),
                    Key::Bool(b) => json!({"key": u8::from(b), "key_as_string": b.to_string()}),
                    Key::F(f) => json!({"key": f64::from_bits(f)}),
                    Key::S(s) => json!({"key": s}),
                };
                buckets.push(bucket(head, b)?);
            }
            json!({"doc_count_error_upper_bound": error, "sum_other_doc_count": other, "buckets": buckets})
        }
        Kind::DateHistogram { rounding, min_doc_count, bounds, format, .. } => {
            let mut keys: Vec<i64> =
                map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
            if *min_doc_count == 0 {
                let mut lo = keys.iter().min().copied();
                let mut hi = keys.iter().max().copied();
                if let Some((a, b)) = bounds {
                    let start = |v: &Value| {
                        dates::parse_math_in(&plain(v), now, false, rounding.zone)
                            .map(|v| rounding.bucket(v).0)
                    };
                    lo = [lo, start(a)].into_iter().flatten().min();
                    hi = [hi, start(b)].into_iter().flatten().max();
                }
                keys.clear();
                if let (Some(mut t), Some(hi)) = (lo, hi) {
                    while t <= hi && keys.len() <= MAX_BUCKETS {
                        keys.push(t);
                        t = rounding.bucket(t).1;
                    }
                }
            }
            keys.sort_unstable();
            let mut buckets = Vec::new();
            for k in keys {
                let s = match format.as_deref() {
                    Some("epoch_millis") => k.to_string(),
                    Some(f) => dates::to_utc(rounding.zone.to_local(k)).format(f).to_string(),
                    None => rounding.zone.format_ms(k),
                };
                let b = map.remove(&Key::I(k)).unwrap_or_default();
                buckets.push(bucket(json!({"key_as_string": s, "key": k}), b)?);
            }
            json!({ "buckets": buckets })
        }
        Kind::Histogram { interval, offset, min_doc_count, bounds, .. } => {
            let mut keys: Vec<i64> =
                map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
            if *min_doc_count == 0 {
                let b = bounds.map(|(a, b)| [a, b].map(|v| ((v - offset) / interval).floor() as i64));
                let lo = keys.iter().copied().chain(b.map(|b| b[0])).min();
                let hi = keys.iter().copied().chain(b.map(|b| b[1])).max();
                if let (Some(lo), Some(hi)) = (lo, hi) {
                    keys = (lo..=hi).take(MAX_BUCKETS + 1).collect();
                }
            }
            keys.sort_unstable();
            let mut buckets = Vec::new();
            for k in keys {
                let b = map.remove(&Key::I(k)).unwrap_or_default();
                buckets.push(bucket(json!({"key": k as f64 * interval + offset}), b)?);
            }
            json!({ "buckets": buckets })
        }
        Kind::Range { ranges, date, keyed, .. } => {
            let mut buckets = Vec::new();
            for (i, (key, lo, hi)) in ranges.iter().enumerate() {
                let mut head = json!({"key": key});
                for (n, v) in [("from", lo), ("to", hi)] {
                    if let Some(v) = v {
                        head[n] = json!(v);
                        if *date {
                            head[format!("{n}_as_string")] = json!(dates::format_ms(*v as i64));
                        }
                    }
                }
                buckets.push(bucket(head, map.remove(&Key::I(i as i64)).unwrap_or_default())?);
            }
            if *keyed {
                let m: Map<String, Value> = buckets
                    .into_iter()
                    .map(|mut b| (plain(&b.as_object_mut().unwrap().shift_remove("key").unwrap()), b))
                    .collect();
                json!({ "buckets": m })
            } else {
                json!({ "buckets": buckets })
            }
        }
        Kind::Filters { queries, other } => {
            let (mut named, mut list) = (Map::new(), vec![]);
            let anonymous = queries.first().is_some_and(|(n, _)| n.is_none());
            let names = queries.iter().map(|(n, _)| n).chain(other.is_some().then_some(other));
            for (i, name) in names.enumerate() {
                let b = bucket(json!({}), map.remove(&Key::I(i as i64)).unwrap_or_default())?;
                match name {
                    Some(n) if !anonymous => {
                        named.insert(n.clone(), b);
                    }
                    _ => list.push(b),
                }
            }
            json!({ "buckets": if list.is_empty() { Value::Object(named) } else { Value::Array(list) } })
        }
        Kind::Filter { .. } | Kind::Missing { .. } | Kind::Global => {
            return bucket(json!({}), map.remove(&Key::I(0)).unwrap_or_default())
        }
        Kind::Metric { .. } | Kind::Cardinality { .. } | Kind::Percentiles { .. } => unreachable!(),
    };
    if let Some(Value::Array(buckets)) = out.get_mut("buckets") {
        for p in a.pipes.iter().filter(|p| !p.kind.ends_with("_bucket")) {
            let (mut prev, mut sum) = (None, 0.0);
            for b in buckets.iter_mut() {
                let v = follow(b, &p.path);
                let r = if p.kind == "derivative" {
                    let d = v.zip(prev).map(|(v, p): (f64, f64)| v - p);
                    prev = v.or(prev);
                    d
                } else {
                    sum += v.unwrap_or(0.0);
                    Some(sum)
                };
                if let Some(r) = r {
                    b[&p.name] = json!({"value": r});
                }
            }
        }
    }
    Ok(out)
}

fn int(k: &Key) -> i64 {
    if let Key::I(i) = k {
        *i
    } else {
        0
    }
}

/// Reads a rendered value: `_count`, `metric`, `metric.part`, or through single buckets.
fn follow(b: &Value, path: &[String]) -> Option<f64> {
    let (last, parents) = path.split_last()?;
    let mut v = b;
    for p in parents {
        v = v.get(p)?;
    }
    if last == "_count" {
        return v.get("doc_count")?.as_f64();
    }
    if let Some(m) = v.get(last) {
        return m.get("value").or_else(|| m.get("doc_count"))?.as_f64();
    }
    let (name, part) = last.split_once('.')?;
    let m = v.get(name)?;
    m.get(part).or_else(|| m.get("values")?.get(part))?.as_f64()
}

/// `max_bucket` and friends: one number out of the buckets of a neighbour.
fn sibling(p: &Pipe, level: &mut Map<String, Value>) {
    let Some((first, rest)) = p.path.split_first() else {
        return;
    };
    let empty = vec![];
    let buckets = level.get(first).and_then(|a| a["buckets"].as_array()).unwrap_or(&empty);
    let vals: Vec<(f64, &Value)> = buckets.iter().filter_map(|b| Some((follow(b, rest)?, b))).collect();
    let sum: f64 = vals.iter().map(|v| v.0).sum();
    let best = |max: bool| {
        let v = vals.iter().map(|v| v.0).reduce(if max { f64::max } else { f64::min });
        let keys: Vec<String> = vals
            .iter()
            .filter(|(x, _)| Some(*x) == v)
            .map(|(_, b)| plain(b.get("key_as_string").unwrap_or(&b["key"])))
            .collect();
        json!({"value": v, "keys": keys})
    };
    let r = match p.kind.as_str() {
        "sum_bucket" => json!({"value": sum}),
        "avg_bucket" => json!({"value": finite(sum / vals.len() as f64)}),
        k => best(k == "max_bucket"),
    };
    level.insert(p.name.clone(), r);
}
