//! Aggregations.
//!
//! A request is parsed once, resolved against the mapping of each index, then run on each segment.
//! Within a segment buckets are numbered, and a child aggregation gets `(document, bucket)` pairs,
//! so nesting costs no allocation per bucket. Segments produce [`Partial`] results with keys that
//! mean the same everywhere, which are merged and finally rendered.

mod pipes;
mod render;
mod run;

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::dates::{self, Zone};
use crate::docs::{Program, Type};
use crate::error::EsError;
use crate::geo;
use crate::search::Request;

use pipes::Pipe;
pub use render::{finish, Info, More};
pub use run::{merge, plan, Key, Partial, Plan, Run};

/// Collects all `top_hits` among some aggregations.
pub fn tops(l: &[Agg], out: &mut Vec<Arc<Request>>) {
    for a in l {
        if let Kind::TopHits(r) = &a.kind {
            out.push(r.clone());
        }
        tops(&a.subs, out);
    }
}

/// Whether the documents are needed again when the results are there.
pub fn looks_back(l: &[Agg]) -> bool {
    let own = |a: &Agg| matches!(a.kind, Kind::TopHits(_) | Kind::Terms { pick: Pick::Significant, .. });
    l.iter().any(|a| own(a) || looks_back(&a.subs))
}

/// Same default as `search.max_buckets`.
const MAX_BUCKETS: usize = 65_536;

#[derive(Clone)]
pub struct Agg {
    pub name: String,
    kind: Kind,
    /// Where values come from besides a field.
    input: Input,
    subs: Vec<Agg>,
    pipes: Vec<Pipe>,
    meta: Option<Value>,
}

#[derive(Clone, Default)]
struct Input {
    script: Option<(Program, Type)>,
    /// What documents without a value count as.
    missing: Option<Value>,
    format: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    Fixed(i64),
    Calendar(char),
}

/// How a date histogram cuts time.
#[derive(Clone, Copy, Debug)]
pub(super) struct Rounding {
    pub step: Step,
    pub offset: i64,
    pub zone: Zone,
}

impl Rounding {
    /// The `[start, end)` of the bucket holding the UTC time `v`.
    pub fn bucket(&self, v: i64) -> (i64, i64) {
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

/// The units `auto_date_histogram` tries, how many of each make a bucket, and their sign.
const AUTO: [(Step, &[i64], &str); 6] = [
    (Step::Fixed(1000), &[1, 5, 10, 30], "s"),
    (Step::Fixed(60_000), &[1, 5, 10, 30], "m"),
    (Step::Calendar('h'), &[1, 3, 12], "h"),
    (Step::Calendar('d'), &[1, 7], "d"),
    (Step::Calendar('M'), &[1, 3], "M"),
    (Step::Calendar('y'), &[1, 5, 10, 20, 50, 100], "y"),
];

/// The most buckets of a unit that can still become few enough by putting some together.
fn auto_limit(unit: usize, target: usize) -> usize {
    AUTO[unit].1[AUTO[unit].1.len() - 1] as usize * target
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
enum Filter {
    Regex(regex::Regex),
    List(Vec<String>),
    /// One of several parts of all values.
    Part(u64, u64),
}

impl Filter {
    fn parse(v: &Value) -> Result<Filter> {
        match v {
            Value::String(s) => Ok(Filter::Regex(
                regex::Regex::new(&format!("^(?:{s})$")).map_err(|e| EsError::parsing(e.to_string()))?,
            )),
            Value::Array(a) => Ok(Filter::List(a.iter().map(plain).collect())),
            Value::Object(o) => match (o.get("partition"), o.get("num_partitions")) {
                (Some(p), Some(n)) if n.as_u64() > p.as_u64() => {
                    Ok(Filter::Part(p.as_u64().unwrap_or(0), n.as_u64().unwrap_or(1)))
                }
                _ => perr("[include] needs [partition] and [num_partitions]"),
            },
            _ => perr("[terms] include and exclude must be a regular expression or a list"),
        }
    }

    fn matches(&self, s: &str) -> bool {
        match self {
            Filter::Regex(r) => r.is_match(s),
            Filter::List(l) => l.iter().any(|x| x == s),
            Filter::Part(p, n) => crate::sketch::hash_bytes(s.as_bytes()) % n == *p,
        }
    }
}

/// How raw values of a column become the values to group by.
#[derive(Clone, Copy, Debug)]
enum Cut {
    Value,
    Date(Rounding),
    Interval(f64, f64),
    Tile(u32),
}

/// One of the values a bucket of `composite` and `multi_terms` stands for.
#[derive(Clone)]
struct Part {
    name: String,
    field: String,
    input: Input,
    cut: Cut,
    desc: bool,
    /// Documents without a value get a bucket too.
    missing_bucket: bool,
    /// Those come first. By default they do when sorting upwards.
    missing_first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Grid {
    Hash,
    Tile,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pick {
    /// All with enough documents.
    Common,
    /// Only those with few.
    Rare(u64),
    /// Those more frequent here than elsewhere.
    Significant,
}

#[derive(Clone)]
#[allow(clippy::large_enum_variant)] // One per aggregation of a request.
enum Kind {
    Terms {
        field: String,
        size: usize,
        order: Vec<(String, bool)>,
        min_doc_count: u64,
        include: Option<Filter>,
        exclude: Option<Filter>,
        pick: Pick,
    },
    /// `after` is only used by `composite`, which goes through all buckets in order.
    Tuples {
        parts: Vec<Part>,
        size: usize,
        after: Option<Map<String, Value>>,
        composite: bool,
        order: Vec<(String, bool)>,
        min_doc_count: u64,
    },
    DateHistogram {
        field: String,
        rounding: Rounding,
        min_doc_count: u64,
        bounds: Option<(Value, Value)>,
        /// Buckets beyond these are left out.
        hard: Option<(Value, Value)>,
        keyed: bool,
    },
    /// About as many buckets as asked for, in the unit that fits.
    AutoDate {
        field: String,
        target: usize,
        /// The smallest unit, as its place in [`AUTO`].
        least: usize,
        zone: Zone,
    },
    Histogram {
        field: String,
        interval: f64,
        offset: f64,
        min_doc_count: u64,
        bounds: Option<(f64, f64)>,
        hard: Option<(f64, f64)>,
        keyed: bool,
    },
    Range {
        field: String,
        /// With a name if it was given one.
        ranges: Vec<(Option<String>, Option<f64>, Option<f64>)>,
        date: bool,
        keyed: bool,
        /// Ranges of the distance from a point, in a unit of so many metres.
        from: Option<(geo::Point, f64)>,
    },
    IpRange {
        field: String,
        ranges: Vec<(String, Option<u128>, Option<u128>)>,
        shown: Vec<(Option<String>, Option<String>)>,
        keyed: bool,
    },
    Cells {
        field: String,
        grid: Grid,
        precision: u32,
        size: usize,
        bounds: Option<geo::Shape>,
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
    /// A bucket for each filter and for every two of them, sorted by name.
    Matrix {
        queries: Vec<(String, Value)>,
        separator: String,
    },
    /// The objects of a `nested` field.
    Nested {
        path: String,
    },
    /// From those back to the document, or to the objects of a field around them.
    Reverse {
        path: Option<String>,
    },
    /// All documents, whatever the query. Runs on its own, see `search::run`.
    Global,
    /// Every document that comes: what samplers do here.
    All,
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
    Ranks {
        field: String,
        values: Vec<f64>,
        keyed: bool,
    },
    Deviation {
        field: String,
    },
    Weighted {
        value: Box<Part>,
        weight: Box<Part>,
    },
    Bounds {
        field: String,
        wrap: bool,
    },
    Centroid {
        field: String,
    },
    TopHits(Arc<Request>),
    TopMetrics {
        request: Arc<Request>,
        fields: Vec<String>,
    },
    Scripted(Arc<Scripts>),
}

/// The scripts of a `scripted_metric`.
struct Scripts {
    init: Option<Program>,
    map: Program,
    combine: Program,
    reduce: Program,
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

    /// Whether the result says something about documents that do not match the query.
    pub fn compares_with_all(&self) -> bool {
        matches!(self.kind, Kind::Terms { pick: Pick::Significant, .. })
            || self.subs.iter().any(Agg::compares_with_all)
    }

    /// Whether the scores of documents are looked at.
    pub fn needs_scores(&self) -> bool {
        let own = match &self.kind {
            Kind::TopHits(r) => r.sorts_by_score(),
            Kind::TopMetrics { request, .. } => request.sorts_by_score(),
            Kind::Scripted(_) => true,
            _ => false,
        };
        own || self.subs.iter().any(Agg::needs_scores)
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
        let meta = def.get("meta").cloned();
        if let Some(p) = Pipe::parse(name, ty, body, meta.clone())? {
            pipes.push(p);
            continue;
        }
        let (kind, input) = parse_kind(name, ty, body, now)?;
        if depth > 0 && matches!(kind, Kind::Global) {
            return perr(format!(
                "Aggregator [{name}] of type [global] can only be defined as a top level aggregation"
            ));
        }
        let (subs, sub_pipes) = match children {
            Some(c) => parse_level(c, now, depth + 1)?,
            None => (vec![], vec![]),
        };
        if kind.is_metric() && !(subs.is_empty() && sub_pipes.is_empty()) {
            return perr(format!("Aggregator [{name}] of type [{ty}] cannot accept sub-aggregations"));
        }
        let ordered = matches!(
            kind,
            Kind::DateHistogram { .. } | Kind::AutoDate { .. } | Kind::Histogram { .. } | Kind::Tuples { .. }
        );
        for p in &sub_pipes {
            p.check(|n| subs.iter().any(|a| a.name == n) || sub_pipes.iter().any(|p| p.name == n), ordered)?;
        }
        aggs.push(Agg { name: name.clone(), kind, input, subs, pipes: sub_pipes, meta });
    }
    for p in pipes.iter().filter(|_| depth == 0) {
        p.check(|n| aggs.iter().any(|a| a.name == n) || pipes.iter().any(|p| p.name == n), false)?;
        if !p.is_sibling() {
            return perr(format!("[{}] can only be used inside of an aggregation with buckets", p.name));
        }
    }
    if depth == 0 && !pipes.is_empty() {
        // Sibling pipelines at the top level hang off a hidden root; see `finish`.
        aggs.push(Agg {
            name: String::new(),
            kind: Kind::Filters { queries: vec![], other: None },
            input: Input::default(),
            subs: vec![],
            pipes: std::mem::take(&mut pipes),
            meta: None,
        });
    }
    Ok((aggs, pipes))
}

/// Fails on options that would change the result if they were ignored.
fn known(name: &str, ty: &str, b: &Value, keys: &[&str]) -> Result<()> {
    // Hints about how to do it, and how to write numbers.
    const HARMLESS: [&str; 12] = [
        "execution_hint",
        "collect_mode",
        "shard_size",
        "shard_min_doc_count",
        "show_term_doc_count_error",
        "value_type",
        "format",
        "precision_threshold",
        "tdigest",
        "hdr",
        "rewrite",
        "track_total_hits",
    ];
    for k in b.as_object().into_iter().flat_map(Map::keys) {
        if !keys.contains(&k.as_str()) && !HARMLESS.contains(&k.as_str()) {
            return perr(format!("[{name}] of type [{ty}] does not support [{k}]"));
        }
    }
    Ok(())
}

fn parse_order(b: &Value, default: &str) -> Vec<(String, bool)> {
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
        order.push((default.into(), false));
    }
    order
}

fn parse_rounding(name: &str, b: &Value) -> Result<Rounding> {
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
            "second" | "1s" => return Some(Step::Fixed(1000)),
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
    let zone = match get("time_zone") {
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
    Ok(Rounding { step, offset, zone })
}

/// `field`, `script`, `missing` and `format`. `ty` is what a script gives if nothing says so.
fn parse_input(name: &str, b: &Value, ty: Type) -> Result<(String, Input)> {
    let field = b.get("field").and_then(Value::as_str);
    let script = match b.get("script") {
        Some(s) => {
            let ty = match b.get("value_type").and_then(Value::as_str) {
                Some(t) => Type::parse(t)?,
                None => ty,
            };
            Some((Program::new(s)?, ty))
        }
        None => None,
    };
    if field.is_none() && script.is_none() {
        return perr(format!("Required one of fields [field, script], but none were specified in [{name}]"));
    }
    let format = b.get("format").and_then(Value::as_str).map(str::to_string);
    let input = Input { script, missing: b.get("missing").filter(|m| !m.is_null()).cloned(), format };
    Ok((field.unwrap_or_default().to_string(), input))
}

fn parse_part(name: &str, b: &Value, cut: Cut, ty: Type) -> Result<Part> {
    let (field, input) = parse_input(name, b, ty)?;
    let desc = b.get("order").is_some_and(|o| plain(o).eq_ignore_ascii_case("desc"));
    let missing_first = match b.get("missing_order").and_then(Value::as_str) {
        Some("first") => true,
        Some("last") => false,
        _ => !desc,
    };
    Ok(Part {
        name: name.into(),
        field,
        input,
        cut,
        desc,
        missing_bucket: b.get("missing_bucket") == Some(&json!(true)),
        missing_first,
    })
}

fn parse_kind(name: &str, ty: &str, b: &Value, now: i64) -> Result<(Kind, Input)> {
    const SOURCE: [&str; 3] = ["field", "script", "missing"];
    let with = |keys: &[&'static str]| known(name, ty, b, &[&SOURCE[..], keys].concat());
    let input = |ty: Type| parse_input(name, b, ty);
    let min_doc_count = |d| b.get("min_doc_count").and_then(Value::as_u64).unwrap_or(d);
    let keyed = |d| b.get("keyed").and_then(Value::as_bool).unwrap_or(d);
    let limits = |k: &str| b.get(k).map(|x| (x["min"].clone(), x["max"].clone()));
    let numbers = |k: &str| limits(k).and_then(|(a, b)| Some((number(&a)?, number(&b)?)));
    let size =
        |d: u64| b.get("size").and_then(Value::as_u64).unwrap_or(d).clamp(1, MAX_BUCKETS as u64) as usize;
    let none = Input::default();
    Ok(match ty {
        "terms" | "rare_terms" | "significant_terms" => {
            with(&[
                "size",
                "order",
                "min_doc_count",
                "include",
                "exclude",
                "max_doc_count",
                "precision",
                "jlh",
            ])?;
            let (field, input) = input(Type::Text)?;
            let pick = match ty {
                "rare_terms" => Pick::Rare(b.get("max_doc_count").and_then(Value::as_u64).unwrap_or(1)),
                "significant_terms" => Pick::Significant,
                _ => Pick::Common,
            };
            let mut order = parse_order(b, "_count");
            if pick != Pick::Common {
                order = vec![("_count".into(), matches!(pick, Pick::Rare(_)))];
            }
            let kind = Kind::Terms {
                field,
                size: if matches!(pick, Pick::Rare(_)) { MAX_BUCKETS } else { size(10) },
                order,
                min_doc_count: min_doc_count(if pick == Pick::Significant { 3 } else { 1 }).max(1),
                include: b.get("include").map(Filter::parse).transpose()?,
                exclude: b.get("exclude").map(Filter::parse).transpose()?,
                pick,
            };
            (kind, input)
        }
        "composite" => {
            known(name, ty, b, &["sources", "size", "after"])?;
            let mut parts = Vec::new();
            for s in b.get("sources").and_then(Value::as_array).into_iter().flatten() {
                let Some((n, def)) = s.as_object().and_then(|o| o.iter().next()) else {
                    return perr("[composite] sources must be objects");
                };
                let Some((ty, d)) = def.as_object().and_then(|o| o.iter().next()) else {
                    return perr(format!("[composite] source [{n}] must have a type"));
                };
                let (cut, script) = match ty.as_str() {
                    "terms" => (Cut::Value, Type::Text),
                    "date_histogram" => (Cut::Date(parse_rounding(n, d)?), Type::Date),
                    "histogram" => match d.get("interval").and_then(number) {
                        Some(i) if i > 0.0 => (Cut::Interval(i, 0.0), Type::Double),
                        _ => return perr("[interval] must be greater than 0"),
                    },
                    "geotile_grid" => {
                        let z = d.get("precision").and_then(Value::as_u64).unwrap_or(7).min(29);
                        (Cut::Tile(z as u32), Type::Geo)
                    }
                    t => return perr(format!("[composite] does not support sources of type [{t}]")),
                };
                parts.push(parse_part(n, d, cut, script)?);
            }
            if parts.is_empty() {
                return perr("Composite [sources] cannot be null or empty");
            }
            let after = b.get("after").and_then(Value::as_object).cloned();
            if after.as_ref().is_some_and(|a| parts.iter().any(|p| !a.contains_key(&p.name))) {
                return perr("[after] has a different number of values than there are sources");
            }
            let kind = Kind::Tuples {
                parts,
                size: size(10),
                after,
                composite: true,
                order: vec![],
                min_doc_count: 1,
            };
            (kind, none)
        }
        "multi_terms" => {
            known(name, ty, b, &["terms", "size", "order", "min_doc_count"])?;
            let mut parts = Vec::new();
            for (i, t) in b.get("terms").and_then(Value::as_array).into_iter().flatten().enumerate() {
                parts.push(parse_part(&i.to_string(), t, Cut::Value, Type::Text)?);
            }
            if parts.len() < 2 {
                return perr(
                    "The [terms] parameter in the aggregation [multi_terms] must have at least 2 fields",
                );
            }
            let kind = Kind::Tuples {
                parts,
                size: size(10),
                after: None,
                composite: false,
                order: parse_order(b, "_count"),
                min_doc_count: min_doc_count(1).max(1),
            };
            (kind, none)
        }
        "date_histogram" => {
            with(&[
                "interval",
                "fixed_interval",
                "calendar_interval",
                "time_zone",
                "offset",
                "min_doc_count",
                "extended_bounds",
                "hard_bounds",
                "keyed",
                "order",
            ])?;
            let (field, input) = input(Type::Date)?;
            let kind = Kind::DateHistogram {
                field,
                rounding: parse_rounding(name, b)?,
                min_doc_count: min_doc_count(0),
                bounds: limits("extended_bounds"),
                hard: limits("hard_bounds"),
                keyed: keyed(false),
            };
            (kind, input)
        }
        "auto_date_histogram" => {
            with(&["buckets", "minimum_interval", "time_zone"])?;
            let (field, input) = input(Type::Date)?;
            let least = match b.get("minimum_interval").and_then(Value::as_str) {
                None | Some("second") => 0,
                Some("minute") => 1,
                Some("hour") => 2,
                Some("day") => 3,
                Some("month") => 4,
                Some("year") => 5,
                Some(u) => return perr(format!("[minimum_interval] cannot be [{u}]")),
            };
            let zone = b.get("time_zone").map_or(Some(Zone::UTC), |z| Zone::parse(&plain(z)));
            let Some(zone) = zone else { return perr("unknown [time_zone]") };
            let target = b.get("buckets").and_then(Value::as_u64).unwrap_or(10).clamp(1, 13_107) as usize;
            (Kind::AutoDate { field, target, least, zone }, input)
        }
        "histogram" => {
            with(&[
                "interval",
                "offset",
                "min_doc_count",
                "extended_bounds",
                "hard_bounds",
                "keyed",
                "order",
            ])?;
            let interval = b.get("interval").and_then(number).unwrap_or(0.0);
            if interval <= 0.0 {
                return perr("[interval] must be >0 for histogram aggregation");
            }
            let (field, input) = input(Type::Double)?;
            let kind = Kind::Histogram {
                field,
                interval,
                offset: b.get("offset").and_then(number).unwrap_or(0.0),
                min_doc_count: min_doc_count(0),
                bounds: numbers("extended_bounds"),
                hard: numbers("hard_bounds"),
                keyed: keyed(false),
            };
            (kind, input)
        }
        "range" | "date_range" | "geo_distance" => {
            let date = ty == "date_range";
            with(match ty {
                "geo_distance" => &["ranges", "keyed", "origin", "unit", "distance_type"][..],
                _ => &["ranges", "keyed", "time_zone"],
            })?;
            let val = |v: Option<&Value>| -> Result<Option<f64>> {
                let Some(v) = v.filter(|v| !v.is_null()) else {
                    return Ok(None);
                };
                let math = || dates::parse_math(&plain(v), now, false).map(|x| x as f64);
                // A plain `range` can be about dates as well.
                let n = if date { math() } else { number(v).or_else(|| (ty == "range").then(math)?) };
                match n {
                    Some(n) => Ok(Some(n)),
                    None => perr(format!("[{name}]: bad range bound {v}")),
                }
            };
            let mut ranges = Vec::new();
            for r in b.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                let (mut from, to) = (val(r.get("from"))?, val(r.get("to"))?);
                if ty == "geo_distance" && r.get("key").is_none() {
                    // Named after what was asked for, which is not the same as from 0.
                    let show = |v: Option<f64>| v.map_or("*".to_string(), |v| format!("{v:?}"));
                    ranges.push((Some(format!("{}-{}", show(from), show(to))), from.or(Some(0.0)), to));
                    continue;
                }
                if ty == "geo_distance" {
                    from = from.or(Some(0.0));
                }
                ranges.push((r.get("key").map(plain), from, to));
            }
            ranges.sort_by(|a, b| {
                let n = |v: Option<f64>, d| v.unwrap_or(d);
                let by = n(a.1, f64::NEG_INFINITY).total_cmp(&n(b.1, f64::NEG_INFINITY));
                by.then(n(a.2, f64::INFINITY).total_cmp(&n(b.2, f64::INFINITY)))
            });
            if ranges.is_empty() {
                return perr(format!("No [ranges] specified for the [{name}] aggregation"));
            }
            let from = if ty == "geo_distance" {
                let unit = geo::unit(b.get("unit").and_then(Value::as_str).unwrap_or("m"));
                match (b.get("origin").and_then(geo::point), unit) {
                    (Some(p), Some(u)) => Some((p, u)),
                    _ => return perr(format!("[{name}] requires an [origin] and a known [unit]")),
                }
            } else {
                None
            };
            let (field, input) = input(if date { Type::Date } else { Type::Double })?;
            (Kind::Range { field, ranges, date, keyed: keyed(false), from }, input)
        }
        "ip_range" => {
            with(&["ranges", "keyed"])?;
            let (mut ranges, mut shown) = (vec![], vec![]);
            for r in b.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                let ip = |k: &str| match r.get(k).filter(|v| !v.is_null()).map(plain) {
                    None => Ok(None),
                    Some(s) => match s.parse() {
                        Ok(ip) => Ok(Some((crate::query::ip_num(ip), s))),
                        Err(_) => perr(format!("'{s}' is not an IP string literal.")),
                    },
                };
                let (mut lo, mut hi) = (ip("from")?, ip("to")?);
                let mut key = None;
                if let Some(m) = r.get("mask").map(plain) {
                    let net = m.split_once('/').and_then(|(a, n)| {
                        let ip: std::net::IpAddr = a.parse().ok()?;
                        let n: u32 = n.parse().ok()?;
                        let free = (if ip.is_ipv4() { 32u32 } else { 128 }).checked_sub(n)?;
                        let size = 1u128.checked_shl(free).unwrap_or(0);
                        let first = crate::query::ip_num(ip) & !size.wrapping_sub(1);
                        Some((first, first.checked_add(size)))
                    });
                    let Some((a, z)) = net else { return perr(format!("malformed mask [{m}]")) };
                    lo = Some((a, crate::query::ip_text(a)));
                    hi = z.map(|z| (z, crate::query::ip_text(z)));
                    key = Some(m);
                }
                let text = |v: &Option<(u128, String)>| v.as_ref().map_or("*".to_string(), |v| v.1.clone());
                let key =
                    r.get("key").map(plain).or(key).unwrap_or_else(|| format!("{}-{}", text(&lo), text(&hi)));
                ranges.push((key, lo.as_ref().map(|v| v.0), hi.as_ref().map(|v| v.0)));
                shown.push((lo.map(|v| v.1), hi.map(|v| v.1)));
            }
            let (field, input) = input(Type::Text)?;
            (Kind::IpRange { field, ranges, shown, keyed: keyed(false) }, input)
        }
        "geohash_grid" | "geotile_grid" => {
            with(&["precision", "size", "bounds"])?;
            let grid = if ty == "geohash_grid" { Grid::Hash } else { Grid::Tile };
            let (d, max) = if grid == Grid::Hash { (5, 12) } else { (7, 29) };
            let precision = match b.get("precision") {
                None => d,
                // `1km`: the longest hash whose cells are not smaller.
                Some(v) if grid == Grid::Hash && number(v).is_none() => {
                    let Some(m) = geo::length(v) else { return perr("malformed [precision]") };
                    let around = 2.0 * std::f64::consts::PI * geo::RADIUS;
                    (1..=12).rev().find(|n| around / 2f64.powi((5 * n + 1) / 2) >= m).unwrap_or(1) as u32
                }
                Some(v) => number(v).map_or(d, |n| n as u32),
            };
            if precision > max || precision == 0 && grid == Grid::Hash {
                return perr(format!("Invalid [precision] of {precision}, must be at most {max}"));
            }
            let (field, input) = input(Type::Geo)?;
            let bounds = b.get("bounds").map(geo::Shape::bounds).transpose()?;
            (Kind::Cells { field, grid, precision, size: size(10_000), bounds }, input)
        }
        "filter" => (Kind::Filter { query: b.clone() }, none),
        "filters" => {
            known(name, ty, b, &["filters", "other_bucket", "other_bucket_key", "keyed"])?;
            let kind = Kind::Filters {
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
            };
            (kind, none)
        }
        "adjacency_matrix" => {
            known(name, ty, b, &["filters", "separator"])?;
            let mut queries: Vec<(String, Value)> = match b.get("filters") {
                Some(Value::Object(o)) => o.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                _ => return perr(format!("[{name}] requires [filters]")),
            };
            queries.sort_by(|a, b| a.0.cmp(&b.0));
            let separator = b.get("separator").map_or("&".into(), plain);
            (Kind::Matrix { queries, separator }, none)
        }
        "nested" => match b.get("path").and_then(Value::as_str) {
            Some(p) => (Kind::Nested { path: p.into() }, none),
            None => return perr(format!("Missing [path] field for nested aggregation [{name}]")),
        },
        "reverse_nested" => {
            (Kind::Reverse { path: b.get("path").and_then(Value::as_str).map(str::to_string) }, none)
        }
        "global" => (Kind::Global, none),
        "sampler" | "random_sampler" => (Kind::All, none),
        "missing" => {
            with(&[])?;
            let (field, input) = input(Type::Text)?;
            (Kind::Missing { field }, input)
        }
        "avg" | "sum" | "min" | "max" | "stats" | "extended_stats" | "value_count" => {
            with(&["sigma"])?;
            if b.get("sigma").is_some_and(|s| s.as_f64() != Some(2.0)) {
                return perr("[sigma] can only be 2");
            }
            let op = match ty {
                "avg" => Metric::Avg,
                "sum" => Metric::Sum,
                "min" => Metric::Min,
                "max" => Metric::Max,
                "stats" => Metric::Stats,
                "extended_stats" => Metric::Extended,
                _ => Metric::Count,
            };
            let (field, input) = input(if op == Metric::Count { Type::Text } else { Type::Double })?;
            (Kind::Metric { field, op }, input)
        }
        "cardinality" => {
            with(&[])?;
            let (field, input) = input(Type::Text)?;
            (Kind::Cardinality { field }, input)
        }
        "percentiles" => {
            with(&["percents", "keyed"])?;
            let (field, input) = input(Type::Double)?;
            let kind = Kind::Percentiles {
                field,
                percents: b.get("percents").and_then(Value::as_array).map_or_else(
                    || vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0],
                    |a| a.iter().filter_map(number).collect(),
                ),
                keyed: keyed(true),
            };
            (kind, input)
        }
        "percentile_ranks" => {
            with(&["values", "keyed"])?;
            let values: Vec<f64> =
                b.get("values").and_then(Value::as_array).into_iter().flatten().filter_map(number).collect();
            if values.is_empty() {
                return perr(format!("[values] must not be empty: [{name}]"));
            }
            let (field, input) = input(Type::Double)?;
            (Kind::Ranks { field, values, keyed: keyed(true) }, input)
        }
        "median_absolute_deviation" => {
            with(&["compression"])?;
            let (field, input) = input(Type::Double)?;
            (Kind::Deviation { field }, input)
        }
        "weighted_avg" => {
            known(name, ty, b, &["value", "weight"])?;
            let part = |k: &str| match b.get(k) {
                Some(p) => parse_part(k, p, Cut::Value, Type::Double).map(Box::new),
                None => perr(format!("[{name}] requires [{k}]")),
            };
            (Kind::Weighted { value: part("value")?, weight: part("weight")? }, none)
        }
        "geo_bounds" => {
            with(&["wrap_longitude"])?;
            let (field, input) = input(Type::Geo)?;
            (Kind::Bounds { field, wrap: b.get("wrap_longitude") != Some(&json!(false)) }, input)
        }
        "geo_centroid" => {
            with(&[])?;
            let (field, input) = input(Type::Geo)?;
            (Kind::Centroid { field }, input)
        }
        "top_hits" => {
            const KEYS: [&str; 12] = [
                "from",
                "size",
                "sort",
                "_source",
                "highlight",
                "fields",
                "docvalue_fields",
                "script_fields",
                "version",
                "seq_no_primary_term",
                "stored_fields",
                "explain",
            ];
            known(name, ty, b, &KEYS)?;
            let mut b = b.as_object().cloned().unwrap_or_default();
            b.entry("size").or_insert(json!(3));
            (Kind::TopHits(Arc::new(Request::parse(&Value::Object(b))?)), none)
        }
        "top_metrics" => {
            known(name, ty, b, &["metrics", "sort", "size"])?;
            let fields: Vec<String> = match b.get("metrics") {
                Some(Value::Array(a)) => a.iter().map(|m| plain(&m["field"])).collect(),
                Some(m) => vec![plain(&m["field"])],
                None => return perr(format!("[{name}] requires [metrics]")),
            };
            let request = json!({"size": b.get("size").unwrap_or(&json!(1)), "sort": b.get("sort")});
            (Kind::TopMetrics { request: Arc::new(Request::parse(&request)?), fields }, none)
        }
        "scripted_metric" => {
            known(name, ty, b, &["init_script", "map_script", "combine_script", "reduce_script", "params"])?;
            let program = |k: &str| -> Result<Option<Program>> {
                let Some(s) = b.get(k) else { return Ok(None) };
                let mut s = if s.is_string() { json!({"source": s}) } else { s.clone() };
                for (k, v) in b.get("params").and_then(Value::as_object).into_iter().flatten() {
                    s["params"][k] = v.clone();
                }
                Program::new(&s).map(Some)
            };
            let need = |k: &str| match program(k)? {
                Some(p) => Ok(p),
                None => perr(format!("[{k}] must not be null: [{name}]")),
            };
            let s = Scripts {
                init: program("init_script")?,
                map: need("map_script")?,
                combine: need("combine_script")?,
                reduce: need("reduce_script")?,
            };
            (Kind::Scripted(Arc::new(s)), none)
        }
        other => return perr(format!("Unknown aggregation type [{other}]")),
    })
}

impl Kind {
    fn is_metric(&self) -> bool {
        matches!(
            self,
            Kind::Metric { .. }
                | Kind::Cardinality { .. }
                | Kind::Percentiles { .. }
                | Kind::Ranks { .. }
                | Kind::Deviation { .. }
                | Kind::Weighted { .. }
                | Kind::Bounds { .. }
                | Kind::Centroid { .. }
                | Kind::TopHits(_)
                | Kind::TopMetrics { .. }
                | Kind::Scripted(_)
        )
    }

    fn field(&self) -> Option<&str> {
        match self {
            Kind::Terms { field, .. }
            | Kind::DateHistogram { field, .. }
            | Kind::AutoDate { field, .. }
            | Kind::Histogram { field, .. }
            | Kind::Range { field, .. }
            | Kind::IpRange { field, .. }
            | Kind::Cells { field, .. }
            | Kind::Missing { field }
            | Kind::Metric { field, .. }
            | Kind::Cardinality { field }
            | Kind::Percentiles { field, .. }
            | Kind::Ranks { field, .. }
            | Kind::Deviation { field }
            | Kind::Bounds { field, .. }
            | Kind::Centroid { field } => Some(field),
            _ => None,
        }
    }
}
