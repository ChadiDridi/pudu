//! Aggregations.
//!
//! A request is parsed once, resolved against the mapping of each index, then run on each segment.
//! Within a segment buckets are numbered, and a child aggregation gets `(document, bucket)` pairs,
//! so nesting costs no allocation per bucket. Segments produce [`Partial`] results with keys that
//! mean the same everywhere, which are merged and finally rendered.

mod category;
mod pipes;
mod render;
mod run;
mod sums;
mod typed;

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::asked::java_text;
use crate::dates::{self, Zone};
use crate::docs::{Program, Type};
use crate::error::{token, EsError};
use crate::formats::{self, Format};
use crate::geo;
use crate::search::{Request, MAX_WINDOW};

use pipes::Pipe;
use sums::Compared;

pub use crate::asked::Key;
pub use render::{finish, Info, More};
pub use run::{merge, plan, settle, Partial, Plan, Run};
pub use typed::{typed, Kind as Named};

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
    counts(l) || l.iter().any(|a| looks_back(&a.subs))
}

/// Whether any of them says how many documents it has seen.
pub fn counts(l: &[Agg]) -> bool {
    l.iter().any(|a| matches!(a.kind, Kind::TopHits(_) | Kind::Terms { pick: Pick::Significant, .. }))
}

/// Same default as `search.max_buckets`.
const MAX_BUCKETS: usize = 65_536;

#[derive(Clone)]
pub struct Agg {
    pub name: String,
    /// What it is called in a request.
    ty: String,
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
    format: Option<Format>,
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
                const DAY: i64 = 86_400_000;
                let day = v.div_euclid(DAY);
                let days = |from: i64, to: i64| (from.saturating_mul(DAY), to.saturating_mul(DAY));
                let months = |n: i64| {
                    let (year, month, _) = formats::civil(day);
                    let first = (month - 1) / n * n + 1;
                    let next = if first + n > 12 { (year + 1, 1) } else { (year, first + n) };
                    days(formats::day_of(year, first, 1), formats::day_of(next.0, next.1, 1))
                };
                match u {
                    's' => Step::Fixed(1000).bucket(v),
                    'm' => Step::Fixed(60_000).bucket(v),
                    'h' | 'H' => Step::Fixed(3_600_000).bucket(v),
                    'w' => {
                        let monday = day - formats::weekday(day);
                        days(monday, monday + 7)
                    }
                    'M' => months(1),
                    'q' => months(3),
                    'y' => months(12),
                    _ => days(day, day + 1),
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
    /// With by how many deviations the bounds are away from the average.
    Extended(f64),
    Count,
}

#[derive(Clone, Debug)]
enum Filter {
    Regex(regex::Regex),
    List(Vec<Value>),
    /// One of several parts of all values.
    Part(u64, u64),
    /// How they begin, whether small and capital letters are the same, and what they come after.
    Start {
        start: String,
        fold: bool,
        after: Option<String>,
    },
}

/// Only `_terms_enum` asks for values that begin with something.
pub const START: &str = "pudu_start";

impl Filter {
    fn parse(v: &Value) -> Result<Filter> {
        match v {
            Value::String(s) => Ok(Filter::Regex(
                regex::Regex::new(&format!("^(?:{s})$")).map_err(|e| EsError::parsing(e.to_string()))?,
            )),
            Value::Array(a) => Ok(Filter::List(a.clone())),
            Value::Object(o) if o.contains_key(START) => Ok(Filter::Start {
                start: plain(&o[START]),
                fold: o.get("fold") == Some(&Value::Bool(true)),
                after: o.get("after").and_then(Value::as_str).map(Into::into),
            }),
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
            Filter::List(l) => l.iter().any(|x| plain(x) == s),
            Filter::Part(p, n) => crate::sketch::hash_bytes(s.as_bytes()) % n == *p,
            Filter::Start { start, fold, .. } => {
                let s = s.as_bytes().get(..start.len());
                s.is_some_and(|s| s == start.as_bytes() || *fold && s.eq_ignore_ascii_case(start.as_bytes()))
            }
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
    Hex,
}

/// What a document with several values counts as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Mode {
    Avg,
    Sum,
    Min,
    Max,
    Median,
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

/// How much more frequent a term is, as one number.
#[derive(Clone)]
enum Rise {
    Jlh,
    /// These count terms that are rarer here only if told to. The background has the documents
    /// here in it, unless told otherwise.
    Mutual(bool, bool),
    ChiSquare(bool, bool),
    Gnd(bool),
    Percentage,
    Script(Program),
}

/// What makes a term significant.
#[derive(Clone)]
struct Versus {
    rise: Rise,
    /// What the documents here are compared with, if not with all.
    others: Option<Value>,
}

/// Terms from the words of a text.
#[derive(Clone)]
struct Words {
    /// Where the text is, if not in the field itself.
    from: Vec<String>,
    /// Leaves out what is copied from one text to the next.
    new: bool,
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
        versus: Option<Box<Versus>>,
        words: Option<Words>,
        /// Each bucket says how far its count may be off.
        errors: bool,
    },
    /// `after` is only used by `composite`, which goes through all buckets in order.
    Tuples {
        parts: Vec<Part>,
        size: usize,
        after: Option<Map<String, Value>>,
        composite: bool,
        order: Vec<(String, bool)>,
        min_doc_count: u64,
        errors: bool,
    },
    DateHistogram {
        field: String,
        rounding: Rounding,
        min_doc_count: u64,
        /// The limits as they were given. Only the field can read them, see `run::settled`.
        raw: Value,
        /// There are buckets from here to there, also without documents.
        bounds: Limits<i64>,
        /// Buckets beyond these are left out.
        hard: Limits<i64>,
        keyed: bool,
        order: Vec<(String, bool)>,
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
        bounds: Limits<f64>,
        hard: Limits<f64>,
        keyed: bool,
        order: Vec<(String, bool)>,
    },
    Range {
        field: String,
        /// As they were given, for the field to read.
        raw: Vec<(Option<String>, Value, Value)>,
        /// With a name if it was given one.
        ranges: Vec<Span>,
        date: bool,
        keyed: bool,
        /// Ranges of the distance from a point, in a unit of so many metres.
        from: Option<(geo::Point, f64)>,
        zone: Zone,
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
        /// Otherwise those with names are in a list too.
        keyed: bool,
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
    /// The children of this kind that the documents have, or the parents of those among them that are.
    Kin {
        up: bool,
        child: String,
    },
    /// All documents, whatever the query. Runs on its own, see `search::run`.
    Global,
    /// A `random_sampler`. It takes every document, so what it says is exact.
    Chance {
        seed: Value,
        probability: f64,
    },
    /// The documents with the best scores in each part of an index, and with not too many for any
    /// value of a field.
    Best {
        field: String,
        size: usize,
        per: usize,
    },
    /// Networks of some size.
    Prefix {
        field: String,
        v6: bool,
        bits: u32,
        append: bool,
        keyed: bool,
        min_doc_count: u64,
    },
    /// Not more than so many buckets of numbers that are close to each other.
    Clusters {
        field: String,
        buckets: usize,
        /// How many a segment keeps.
        fine: usize,
        /// From how many values it finds the first ones.
        first: usize,
    },
    /// Texts that say the same about different things.
    Categories {
        field: String,
        size: usize,
        min_doc_count: u64,
        threshold: f64,
        /// What to take out of the texts.
        without: Vec<regex::Regex>,
    },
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
    /// Lengths and characters of texts, with how frequent each one is if wanted.
    Text {
        field: String,
        spread: bool,
    },
    /// What a box plot shows.
    Boxes {
        field: String,
    },
    /// How some numbers vary, each of them and any two together.
    Together {
        parts: Vec<Part>,
        mode: Mode,
    },
    /// How likely it is that two groups differ by chance.
    Test {
        a: Box<Part>,
        b: Box<Part>,
        /// Who is in the groups.
        filters: [Option<Value>; 2],
        how: Compared,
    },
    /// How many documents there are in a unit of time, or how much of a field.
    Rate {
        field: String,
        values: bool,
        /// Counts values instead of adding them.
        count: bool,
        unit: Option<Step>,
    },
    /// The way through some points.
    Line {
        point: Box<Part>,
        sort: Box<Part>,
        size: usize,
        desc: bool,
        with_sort: bool,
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

    /// Whether the scores of documents are looked at.
    pub fn needs_scores(&self) -> bool {
        let own = match &self.kind {
            Kind::TopHits(r) => r.wants_scores(),
            Kind::TopMetrics { request, .. } => request.sorts_by_score(),
            Kind::Scripted(_) | Kind::Best { .. } => true,
            _ => false,
        };
        own || self.subs.iter().any(Agg::needs_scores)
    }
}

pub fn parse(v: &Value) -> Result<Vec<Agg>> {
    let l = parse_level(v, 0)?.0;
    rates(&l, None)?;
    Ok(l)
}

/// Checks that each `rate` is in buckets of time, and that it has a unit that fits them.
fn rates(l: &[Agg], around: Option<Step>) -> Result<()> {
    let bad = |m: String| Err(EsError::bad("illegal_argument_exception", m).into());
    for a in l {
        let step = match &a.kind {
            Kind::DateHistogram { rounding, .. } => Some(rounding.step),
            Kind::Tuples { parts, composite: true, .. } => {
                let mut dates = parts.iter().filter_map(|p| match p.cut {
                    Cut::Date(r) => Some(r.step),
                    _ => None,
                });
                dates.next().filter(|_| dates.next().is_none()).or(around)
            }
            _ => around,
        };
        if let Kind::Rate { unit, .. } = &a.kind {
            let months = |s: Step| matches!(s, Step::Calendar('M' | 'q' | 'y'));
            match (step, unit) {
                (None, _) => return bad("The rate aggregation can only be used inside a date histogram aggregation or composite aggregation with one date histogram value source".into()),
                // A day is not always the same part of a month, but a month is no number of days.
                (Some(s), Some(u)) if months(*u) && !months(s) => {
                    return bad(format!("[{}] cannot use a unit of months in buckets that are not made of months", a.name))
                }
                _ => {}
            }
        }
        rates(&a.subs, step)?;
    }
    Ok(())
}

fn parse_level(v: &Value, depth: usize) -> Result<(Vec<Agg>, Vec<Pipe>)> {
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
        let (kind, input) = parse_kind(name, ty, body)?;
        if depth > 0 && matches!(kind, Kind::Global) {
            return perr(format!(
                "Aggregator [{name}] of type [global] can only be defined as a top level aggregation"
            ));
        }
        if depth > 0 && matches!(kind, Kind::Chance { .. }) {
            return perr(format!("[random_sampler] aggregation [{name}] cannot have a parent aggregation"));
        }
        let (subs, sub_pipes) = match children {
            Some(c) => parse_level(c, depth + 1)?,
            None => (vec![], vec![]),
        };
        if let Some(order) = kind.order() {
            for (path, _) in order {
                if !["_key", "_count"].contains(&path.as_str()) && !sorts(&subs, path) {
                    let m = format!("Invalid aggregation order path [{path}]. The provided aggregation [{path}] either does not exist, or is a pipeline aggregation, or has no single value to sort the buckets by.");
                    return Err(EsError::bad("invalid_path", m).into());
                }
            }
        }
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
        aggs.push(Agg { name: name.clone(), ty: ty.into(), kind, input, subs, pipes: sub_pipes, meta });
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
            ty: String::new(),
            kind: Kind::Filters { queries: vec![], other: None, keyed: true },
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
    const HARMLESS: [&str; 10] = [
        "execution_hint",
        "collect_mode",
        "shard_size",
        "shard_min_doc_count",
        "value_type",
        "precision_threshold",
        "tdigest",
        "hdr",
        "rewrite",
        "track_total_hits",
    ];
    const FORMATTED: [&str; 38] = [
        "avg",
        "sum",
        "min",
        "max",
        "stats",
        "extended_stats",
        "value_count",
        "percentiles",
        "percentile_ranks",
        "boxplot",
        "median_absolute_deviation",
        "weighted_avg",
        "rate",
        "terms",
        "rare_terms",
        "significant_terms",
        "histogram",
        "date_histogram",
        "auto_date_histogram",
        "variable_width_histogram",
        "range",
        "date_range",
        "missing",
        "string_stats",
        "matrix_stats",
        "t_test",
        "derivative",
        "cumulative_sum",
        "serial_diff",
        "moving_fn",
        "normalize",
        "bucket_script",
        "avg_bucket",
        "max_bucket",
        "min_bucket",
        "sum_bucket",
        "stats_bucket",
        "extended_stats_bucket",
    ];
    let formatted = FORMATTED.contains(&ty) || ty == "percentiles_bucket";
    for k in b.as_object().into_iter().flat_map(Map::keys) {
        if !(keys.contains(&k.as_str()) || HARMLESS.contains(&k.as_str()) || k == "format" && formatted) {
            return perr(format!("[{name}] of type [{ty}] does not support [{k}]"));
        }
    }
    Ok(())
}

/// By what buckets are sorted, and whether upwards.
fn parse_order(name: &str, b: &Value, default: (&str, bool)) -> Result<Vec<(String, bool)>> {
    let list = match b.get("order") {
        None | Some(Value::Null) => return Ok(vec![(default.0.into(), default.1)]),
        Some(Value::Array(a)) => &a[..],
        Some(o) => std::slice::from_ref(o),
    };
    let mut order = Vec::new();
    for o in list {
        let Some(o) = o.as_object() else {
            return perr(format!("[order] of [{name}] must be an object or a list of them, and not {o}"));
        };
        // Of several in one object the last one counts, as in Elasticsearch.
        let Some((k, v)) = o.iter().next_back() else { continue };
        let up = match plain(v).to_ascii_lowercase().as_str() {
            "asc" => true,
            "desc" => false,
            d => return perr(format!("Unknown order direction [{d}] in [{name}]")),
        };
        order.push((if k == "_term" || k == "_time" { "_key".into() } else { k.clone() }, up));
    }
    if order.is_empty() {
        return perr(format!("Must specify at least one field for [order] in [{name}]"));
    }
    if order.len() > 100 {
        return perr(format!("[order] of [{name}] can have 100 parts and no more, not {}", order.len()));
    }
    Ok(order)
}

/// The aggregation that the last part of a path is about, and which of its numbers. Names may have
/// dots in them.
fn metric<'a>(aggs: &[Agg], path: &'a str) -> Option<(usize, &'a str)> {
    let fits = |(i, a): (usize, &Agg)| {
        let rest = path.strip_prefix(a.name.as_str())?;
        let part = match rest.strip_prefix('.') {
            Some(p) => p,
            None if rest.is_empty() => rest,
            None => rest.strip_prefix('[')?.strip_suffix(']')?,
        };
        Some((i, part))
    };
    aggs.iter().enumerate().filter_map(fits).min_by_key(|x| x.1.len())
}

/// Whether buckets can be sorted by what is behind a path.
fn sorts(aggs: &[Agg], path: &str) -> bool {
    let single = |k: &Kind| {
        matches!(
            k,
            Kind::Filter { .. }
                | Kind::Nested { .. }
                | Kind::Reverse { .. }
                | Kind::Kin { .. }
                | Kind::Global
                | Kind::Chance { .. }
                | Kind::Best { .. }
                | Kind::Missing { .. }
        )
    };
    if let Some((outer, rest)) = path.split_once('>') {
        let a = aggs.iter().find(|a| a.name == outer.trim() && single(&a.kind));
        return a.is_some_and(|a| rest == "_count" || sorts(&a.subs, rest));
    }
    let Some((i, part)) = metric(aggs, path) else { return false };
    let one_of = |l: &[f64]| part.parse().is_ok_and(|p| l.contains(&p));
    match &aggs[i].kind {
        Kind::Metric { op: op @ (Metric::Stats | Metric::Extended(_)), .. } => {
            ["count", "sum", "min", "max", "avg"].contains(&part)
                || *op != Metric::Stats
                    && [
                        "sum_of_squares",
                        "variance",
                        "variance_population",
                        "variance_sampling",
                        "std_deviation",
                        "std_deviation_population",
                        "std_deviation_sampling",
                        "std_upper",
                        "std_lower",
                    ]
                    .contains(&part)
        }
        Kind::Metric { .. }
        | Kind::Cardinality { .. }
        | Kind::Deviation { .. }
        | Kind::Weighted { .. }
        | Kind::Test { .. }
        | Kind::Rate { .. } => ["", "value"].contains(&part),
        Kind::Percentiles { percents, .. } => one_of(percents),
        Kind::Ranks { values, .. } => one_of(values),
        Kind::Boxes { .. } => render::BOXES.contains(&part),
        Kind::TopMetrics { fields, .. } => fields.iter().any(|f| f == part),
        k => single(k) && ["", "doc_count", "_count"].contains(&part),
    }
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
    let input =
        Input { script, missing: b.get("missing").filter(|m| !m.is_null()).cloned(), format: format(b) };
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

fn format(b: &Value) -> Option<Format> {
    b.get("format").and_then(Value::as_str).map(Format::parse)
}

/// Which percentiles to find.
fn percents(name: &str, b: &Value) -> Result<Vec<f64>> {
    let l = match b.get("percents") {
        None => return Ok(vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0]),
        Some(Value::Array(a)) => a.iter().map(number).collect(),
        Some(v) => number(v).map(|v| vec![v]),
    };
    match l {
        Some(l) if l.is_empty() => perr(format!("[percents] of [{name}] must not be empty")),
        Some(l) if l.iter().all(|p| (0.0..=100.0).contains(p)) => Ok(l),
        _ => perr(format!("[percents] of [{name}] must be numbers from 0 to 100")),
    }
}

/// From where to where there are buckets. Either end can be missing.
pub type Limits<T> = (Option<T>, Option<T>);

/// A range to count in, with a name if it was given one.
type Span = (Option<String>, Option<f64>, Option<f64>);

/// Puts ranges in the order of where they begin.
fn arrange(l: &mut [Span]) {
    l.sort_by(|a, b| {
        let n = |v: Option<f64>, d| v.unwrap_or(d);
        let by = n(a.1, f64::NEG_INFINITY).total_cmp(&n(b.1, f64::NEG_INFINITY));
        by.then(n(a.2, f64::INFINITY).total_cmp(&n(b.2, f64::INFINITY)))
    });
}

/// `extended_bounds` and `hard_bounds` of a histogram.
fn limits<T: Copy + PartialOrd + std::fmt::Debug>(
    name: &str,
    b: &Value,
    read: impl Fn(&Value) -> Result<T, String>,
) -> Result<(Limits<T>, Limits<T>)> {
    let of = |key: &str| -> Result<Limits<T>> {
        let Some(v) = b.get(key) else { return Ok((None, None)) };
        let Some(o) = v.as_object() else {
            return perr(format!("[{key}] of [{name}] must be an object with [min] and [max]"));
        };
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "min" | "max")) {
            return perr(format!("[{key}] of [{name}] has an unknown field [{k}]"));
        }
        let end = |k: &str| match o.get(k).filter(|v| !v.is_null()) {
            None => Ok(None),
            Some(v) => match read(v) {
                Ok(v) => Ok(Some(v)),
                Err(m) => perr(format!("failed to parse [{key}.{k}] of [{name}]: {m}")),
            },
        };
        match (end("min")?, end("max")?) {
            (Some(lo), Some(hi)) if lo > hi => perr(format!(
                "[{key}.min][{lo:?}] cannot be greater than [{key}.max][{hi:?}] for histogram aggregation [{name}]"
            )),
            both => Ok(both),
        }
    };
    let (more, hard) = (of("extended_bounds")?, of("hard_bounds")?);
    let out = |a: Option<T>, b: Option<T>| a.zip(b).is_some_and(|(a, b)| a < b);
    if out(more.0, hard.0) || out(hard.1, more.1) {
        return perr(format!("[extended_bounds] of [{name}] have to be inside its [hard_bounds]"));
    }
    Ok((more, hard))
}

/// How exact percentiles are to be. They are more exact than that, but nonsense is an error.
fn exactness(name: &str, ty: &str, b: &Value) -> Result<()> {
    let (digest, hdr) = (b.get("tdigest"), b.get("hdr"));
    if digest.is_some() && hdr.is_some() {
        return perr(format!("[{name}] can have [tdigest] or [hdr], and not both"));
    }
    for v in [b.get("compression"), digest.and_then(|d| d.get("compression"))].into_iter().flatten() {
        let least = if ty == "median_absolute_deviation" { f64::MIN_POSITIVE } else { 0.0 };
        if number(v).is_none_or(|v| v < least) {
            return perr(format!("[compression] of [{name}] is too small: [{v}]"));
        }
    }
    match hdr.and_then(|h| h.get("number_of_significant_value_digits")).map(number) {
        Some(n) if !n.is_some_and(|n| (0.0..=5.0).contains(&n)) => {
            perr(format!("[numberOfSignificantValueDigits] of [{name}] must be between 0 and 5"))
        }
        _ => Ok(()),
    }
}

fn sigma(name: &str, b: &Value) -> Result<f64> {
    match b.get("sigma").map(number) {
        None => Ok(2.0),
        Some(Some(s)) if s >= 0.0 => Ok(s),
        Some(Some(s)) => {
            perr(format!("[sigma] must be greater than or equal to 0. Found [{s:?}] in [{name}]"))
        }
        Some(None) => perr(format!("[sigma] of [{name}] must be a number")),
    }
}

/// An option that is a whole number, also in quotes, and at least `least`.
fn whole(name: &str, b: &Value, key: &str, default: u64, least: u64) -> Result<u64> {
    let Some(v) = b.get(key) else { return Ok(default) };
    // What comes after the point does not count.
    let n = v.as_i64().or_else(|| v.as_f64().filter(|f| f.abs() < 1e15).map(|f| f as i64));
    match n.or_else(|| v.as_str()?.parse().ok()) {
        Some(n) if n > i64::from(i32::MAX) && !key.ends_with("min_doc_count") => {
            perr(format!("[{key}] of [{name}] is out of range of int: {n} is more than 2147483647"))
        }
        Some(n) if n >= least as i64 => Ok(n as u64),
        Some(n) => perr(match least {
            0 => format!("[{key}] must be greater than or equal to 0. Found [{n}] in [{name}]"),
            _ => format!("[{key}] must be greater than {}. Found [{n}] in [{name}]", least - 1),
        }),
        None => perr(format!("[{key}] of [{name}] must be a whole number and not {v}")),
    }
}

fn parse_kind(name: &str, ty: &str, b: &Value) -> Result<(Kind, Input)> {
    const SOURCE: [&str; 3] = ["field", "script", "missing"];
    let with = |keys: &[&'static str]| known(name, ty, b, &[&SOURCE[..], keys].concat());
    let input = |ty: Type| parse_input(name, b, ty);
    let whole = |k: &str, default: u64, least: u64| whole(name, b, k, default, least);
    let min_doc_count = |d| whole("min_doc_count", d, 0);
    let keyed = |d| b.get("keyed").and_then(Value::as_bool).unwrap_or(d);
    let size = |d: u64| whole("size", d, 1).map(|n| n.min(MAX_BUCKETS as u64) as usize);
    whole("shard_size", 1, 1)?;
    whole("shard_min_doc_count", 0, 0)?;
    exactness(name, ty, b)?;
    let none = Input { format: format(b), ..Input::default() };
    let errors = b.get("show_term_doc_count_error") == Some(&json!(true));
    Ok(match ty {
        "terms" | "rare_terms" | "significant_terms" | "significant_text" => {
            let significant = ty.starts_with("significant");
            let mut keys = vec!["size", "min_doc_count", "include", "exclude"];
            keys.extend(match ty {
                "terms" => &["order", "show_term_doc_count_error"][..],
                "rare_terms" => &["max_doc_count", "precision"],
                _ => &["background_filter"],
            });
            if ty == "significant_text" {
                keys.extend(["source_fields", "filter_duplicate_text"]);
            }
            let rise = Rise::parse(name, b)?;
            if let Some((k, _)) = rise.as_ref().filter(|_| significant) {
                keys.push(k);
            }
            with(&keys)?;
            let (field, input) = input(Type::Text)?;
            let pick = match ty {
                "rare_terms" => Pick::Rare(whole("max_doc_count", 1, 1)?),
                "terms" => Pick::Common,
                _ => Pick::Significant,
            };
            let versus = significant.then(|| {
                let others = b.get("background_filter").filter(|f| !f.is_null()).cloned();
                Box::new(Versus { rise: rise.map_or(Rise::Jlh, |r| r.1), others })
            });
            let words = (ty == "significant_text").then(|| Words {
                from: strings(b.get("source_fields")),
                new: b.get("filter_duplicate_text") == Some(&json!(true)),
            });
            let order = parse_order(name, b, ("_count", matches!(pick, Pick::Rare(_))))?;
            let kind = Kind::Terms {
                field,
                size: if matches!(pick, Pick::Rare(_)) { MAX_BUCKETS } else { size(10)? },
                order,
                min_doc_count: min_doc_count(if pick == Pick::Significant { 3 } else { 1 })?.max(1),
                include: b.get("include").map(Filter::parse).transpose()?,
                exclude: b.get("exclude").map(Filter::parse).transpose()?,
                pick,
                versus,
                words,
                errors,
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
                let own: &[&str] = match ty.as_str() {
                    "date_histogram" => {
                        &["interval", "fixed_interval", "calendar_interval", "time_zone", "offset", "format"]
                    }
                    "histogram" => &["interval"],
                    "geotile_grid" => &["precision"],
                    _ => &[],
                };
                let keys = &["field", "script", "order", "missing_bucket", "missing_order"][..];
                known(n, "composite", d, &[keys, own].concat())?;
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
                size: size(10)?,
                after,
                composite: true,
                order: vec![],
                min_doc_count: 1,
                errors: false,
            };
            (kind, none)
        }
        "multi_terms" => {
            known(name, ty, b, &["terms", "size", "order", "min_doc_count", "show_term_doc_count_error"])?;
            let mut parts = Vec::new();
            for (i, t) in b.get("terms").and_then(Value::as_array).into_iter().flatten().enumerate() {
                known(&format!("{name}.terms"), ty, t, &[&SOURCE[..], &["format"]].concat())?;
                parts.push(parse_part(&i.to_string(), t, Cut::Value, Type::Text)?);
            }
            if parts.len() < 2 {
                return perr(
                    "The [terms] parameter in the aggregation [multi_terms] must have at least 2 fields",
                );
            }
            let kind = Kind::Tuples {
                parts,
                size: size(10)?,
                after: None,
                composite: false,
                order: parse_order(name, b, ("_count", false))?,
                min_doc_count: min_doc_count(1)?.max(1),
                errors,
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
            let rounding = parse_rounding(name, b)?;
            limits(name, b, |v| match v {
                Value::Number(_) | Value::String(_) => Ok(()),
                v => Err(format!("it does not support values like [{v}]")),
            })?;
            let mut raw = Value::Null;
            for k in ["extended_bounds", "hard_bounds"] {
                if let Some(v) = b.get(k) {
                    raw[k] = v.clone();
                }
            }
            let kind = Kind::DateHistogram {
                field,
                min_doc_count: min_doc_count(0)?,
                raw,
                bounds: (None, None),
                hard: (None, None),
                rounding,
                keyed: keyed(false),
                order: parse_order(name, b, ("_key", true))?,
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
            let target = whole("buckets", 10, 1)?.min(13_107) as usize;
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
            let real = |v: &Value| number(v).ok_or_else(|| format!("[{}]", plain(v)));
            let (bounds, hard) = limits(name, b, real)?;
            let kind = Kind::Histogram {
                field,
                interval,
                offset: b.get("offset").and_then(number).unwrap_or(0.0),
                min_doc_count: min_doc_count(0)?,
                bounds,
                hard,
                keyed: keyed(false),
                order: parse_order(name, b, ("_key", true))?,
            };
            (kind, input)
        }
        "range" | "date_range" | "geo_distance" => {
            let date = ty == "date_range";
            with(match ty {
                "geo_distance" => &["ranges", "keyed", "origin", "unit", "distance_type"][..],
                "date_range" => &["ranges", "keyed", "time_zone"],
                _ => &["ranges", "keyed"],
            })?;
            let zone = match b.get("time_zone").map(plain) {
                None => Zone::UTC,
                Some(z) => match Zone::parse(&z) {
                    Some(z) => z,
                    None => return perr(format!("unknown time_zone [{z}]")),
                },
            };
            let (mut raw, mut ranges) = (vec![], vec![]);
            for r in b.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                let end = |k: &str| match r.get(k) {
                    None | Some(Value::Null) => Ok(Value::Null),
                    Some(v @ (Value::Number(_) | Value::String(_))) => Ok(v.clone()),
                    Some(v) => perr(format!("[range] {k} doesn't support values like [{v}] in [{name}]")),
                };
                let (from, to) = (end("from")?, end("to")?);
                let key = r.get("key").map(plain);
                if ty == "geo_distance" {
                    let far = |v: &Value| match (v, number(v)) {
                        (Value::Null, _) => Ok(None),
                        (_, Some(n)) => Ok(Some(n)),
                        _ => perr(format!("[{name}]: bad range bound {v}")),
                    };
                    let (from, to) = (far(&from)?, far(&to)?);
                    // Named after what was asked for, which is not the same as from 0.
                    let show = |v: Option<f64>| v.map_or("*".to_string(), java_text);
                    let key = key.unwrap_or_else(|| format!("{}-{}", show(from), show(to)));
                    ranges.push((Some(key), from.or(Some(0.0)), to));
                } else {
                    raw.push((key, from, to));
                }
            }
            arrange(&mut ranges);
            if raw.is_empty() && ranges.is_empty() {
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
            (Kind::Range { field, raw, ranges, date, keyed: keyed(false), from, zone }, input)
        }
        "ip_range" => {
            with(&["ranges", "keyed"])?;
            let (mut ranges, mut shown) = (vec![], vec![]);
            for r in b.get("ranges").and_then(Value::as_array).into_iter().flatten() {
                let ip = |k: &str| match r.get(k).filter(|v| !v.is_null()).map(plain) {
                    None => Ok(None),
                    Some(s) => match crate::fields::ip(&json!(s)) {
                        Ok(ip) => Ok(Some((crate::query::ip_num(ip), ip.to_string()))),
                        Err(m) => perr(m),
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
        "geohash_grid" | "geotile_grid" | "geohex_grid" => {
            with(&["precision", "size", "bounds"])?;
            let (grid, d, max) = match ty {
                "geohash_grid" => (Grid::Hash, 5, 12),
                "geotile_grid" => (Grid::Tile, 7, 29),
                _ => (Grid::Hex, 6, 15),
            };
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
            (Kind::Cells { field, grid, precision, size: size(10_000)?, bounds }, input)
        }
        "filter" if b.as_object().is_none_or(Map::is_empty) => {
            let m = "query malformed, empty clause found";
            return Err(EsError::bad("illegal_argument_exception", m).into());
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
                keyed: keyed(true),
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
        "children" | "parent" => {
            if let Some((_, v)) =
                b.as_object().into_iter().flatten().find(|(k, v)| *k != "type" || !v.is_string())
            {
                return perr(format!("Unexpected token {} in [{name}].", token(v)));
            }
            let Some(child) = b.get("type").and_then(Value::as_str) else {
                return perr(format!("Missing [child_type] field for {ty} aggregation [{name}]"));
            };
            (Kind::Kin { up: ty == "parent", child: child.into() }, none)
        }
        "global" => {
            known(name, ty, b, &[])?;
            (Kind::Global, none)
        }
        "random_sampler" => {
            known(name, ty, b, &["probability", "seed"])?;
            let Some(probability) = b.get("probability").and_then(number) else {
                return perr(format!("[random_sampler] aggregation [{name}] must have [probability] set"));
            };
            if !(probability > 0.0 && probability <= 0.5 || probability == 1.0) {
                return perr("[probability] must be between 0.0 and 0.5 or exactly 1.0");
            }
            (Kind::Chance { seed: b.get("seed").cloned().unwrap_or(json!(0)), probability }, none)
        }
        "sampler" | "diversified_sampler" => {
            let size = whole("shard_size", 100, 1)?.min(MAX_BUCKETS as u64);
            if ty == "sampler" {
                known(name, ty, b, &[])?;
                return Ok((Kind::Best { field: String::new(), size: size as usize, per: usize::MAX }, none));
            }
            known(name, ty, b, &["field", "script", "max_docs_per_value"])?;
            let (field, input) = input(Type::Text)?;
            let per = whole("max_docs_per_value", 1, 0)? as usize;
            (Kind::Best { field, size: size as usize, per }, input)
        }
        "ip_prefix" => {
            with(&["prefix_length", "is_ipv6", "append_prefix_length", "keyed", "min_doc_count"])?;
            let flag = |k: &str| b.get(k) == Some(&json!(true));
            let v6 = flag("is_ipv6");
            let max = if v6 { 128 } else { 32 };
            if b.get("prefix_length").is_none() {
                return perr(format!("Required [prefix_length] of [ip_prefix] in [{name}]"));
            }
            let bits = whole("prefix_length", 0, 0)?;
            if bits > max {
                return perr(format!("[prefix_length] must be in range [0, {max}] while value is [{bits}]"));
            }
            let (field, input) = input(Type::Text)?;
            let kind = Kind::Prefix {
                field,
                v6,
                bits: bits as u32,
                append: flag("append_prefix_length"),
                keyed: keyed(false),
                min_doc_count: min_doc_count(1)?.max(1),
            };
            (kind, input)
        }
        "variable_width_histogram" => {
            with(&["buckets", "initial_buffer"])?;
            let buckets = whole("buckets", 10, 1)?;
            if buckets > 10_000 {
                return perr(format!("[buckets] must be between 1 and 10000 for [{name}]"));
            }
            let fine = whole("shard_size", buckets * 50, 2)?;
            if fine * 3 / 4 < buckets {
                let few = fine * 3 / 4;
                return perr(format!(
                    "3/4 of shard_size must be at least buckets but was [{few}<{buckets}] for [{name}]"
                ));
            }
            let first = whole("initial_buffer", (fine * 10).min(50_000), 1)?;
            if first < buckets {
                return perr(format!(
                    "initial_buffer must be at least buckets but was [{first}<{buckets}] for [{name}]"
                ));
            }
            let fine = fine.min(100_000);
            let first = first.clamp(fine, 1_000_000);
            let (field, input) = input(Type::Double)?;
            let kind = Kind::Clusters {
                field,
                buckets: buckets as usize,
                fine: fine as usize,
                first: first as usize,
            };
            (kind, input)
        }
        "categorize_text" => {
            const KEYS: [&str; 6] = [
                "size",
                "min_doc_count",
                "similarity_threshold",
                "categorization_filters",
                "max_unique_tokens",
                "max_matched_tokens",
            ];
            known(name, ty, b, &[&["field"], &KEYS[..]].concat())?;
            let threshold = b.get("similarity_threshold").map_or(Some(70.0), number).unwrap_or(0.0);
            if !(1.0..=100.0).contains(&threshold) {
                return perr("[similarity_threshold] must be in the range [1, 100]");
            }
            let mut without = Vec::new();
            for f in strings(b.get("categorization_filters")) {
                match regex::Regex::new(&f) {
                    Ok(r) => without.push(r),
                    Err(e) => return perr(format!("bad expression in [categorization_filters]: {e}")),
                }
            }
            let (field, input) = input(Type::Text)?;
            let kind = Kind::Categories {
                field,
                size: size(10)?,
                min_doc_count: min_doc_count(1)?.max(1),
                threshold: threshold / 100.0,
                without,
            };
            (kind, input)
        }
        "missing" => {
            with(&[])?;
            let (field, input) = input(Type::Text)?;
            (Kind::Missing { field }, input)
        }
        "avg" | "sum" | "min" | "max" | "stats" | "extended_stats" | "value_count" => {
            with(if ty == "extended_stats" { &["sigma"] } else { &[] })?;
            let op = match ty {
                "avg" => Metric::Avg,
                "sum" => Metric::Sum,
                "min" => Metric::Min,
                "max" => Metric::Max,
                "stats" => Metric::Stats,
                "extended_stats" => Metric::Extended(sigma(name, b)?),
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
            (Kind::Percentiles { field, percents: percents(name, b)?, keyed: keyed(true) }, input)
        }
        "percentile_ranks" => {
            with(&["values", "keyed"])?;
            let values = b.get("values").and_then(Value::as_array).into_iter().flatten().map(number);
            let Some(values) = values.collect::<Option<Vec<f64>>>().filter(|l| !l.is_empty()) else {
                return perr(format!("[values] of [{name}] must be numbers, and at least one"));
            };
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
                Some(p) => {
                    known(&format!("{name}.{k}"), "part", p, &SOURCE)?;
                    parse_part(k, p, Cut::Value, Type::Double).map(Box::new)
                }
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
        "string_stats" => {
            with(&["show_distribution"])?;
            let (field, input) = input(Type::Text)?;
            (Kind::Text { field, spread: b.get("show_distribution") == Some(&json!(true)) }, input)
        }
        "boxplot" => {
            with(&["compression", "execution_hint"])?;
            let (field, input) = input(Type::Double)?;
            (Kind::Boxes { field }, input)
        }
        "matrix_stats" => {
            known(name, ty, b, &["fields", "missing", "mode"])?;
            let mode = match b.get("mode").map(|m| plain(m).to_lowercase()).as_deref() {
                None | Some("avg") => Mode::Avg,
                Some("sum") => Mode::Sum,
                Some("min") => Mode::Min,
                Some("max") => Mode::Max,
                Some("median") => Mode::Median,
                Some(m) => return perr(format!("Unknown mode [{m}] of [{name}]")),
            };
            let mut parts = Vec::new();
            for f in strings(b.get("fields")) {
                let one = json!({"field": f, "missing": b.get("missing").and_then(|m| m.get(&f))});
                parts.push(parse_part(&f, &one, Cut::Value, Type::Double)?);
            }
            if parts.is_empty() || parts.len() > 100 {
                return perr(format!("[{name}] needs between 1 and 100 [fields]"));
            }
            (Kind::Together { parts, mode }, none)
        }
        "t_test" => {
            known(name, ty, b, &["a", "b", "type"])?;
            let how = match b.get("type").map(plain).as_deref() {
                None | Some("heteroscedastic") => Compared::Welch,
                Some("homoscedastic") => Compared::Alike,
                Some("paired") => Compared::Paired,
                Some(t) => return perr(format!("[t_test] failed to parse field [type]: unknown [{t}]")),
            };
            let part = |k: &str| match b.get(k) {
                Some(p) => {
                    known(&format!("{name}.{k}"), "part", p, &[&SOURCE[..], &["filter"]].concat())?;
                    parse_part(k, p, Cut::Value, Type::Double).map(Box::new)
                }
                None => perr(format!("[{name}] requires [{k}]")),
            };
            let (one, two) = (part("a")?, part("b")?);
            let filters = ["a", "b"].map(|k| b[k].get("filter").filter(|f| !f.is_null()).cloned());
            let filtered = filters.iter().any(Option::is_some);
            if how == Compared::Paired && filtered {
                return perr("Paired t-test doesn't support filters");
            }
            if !filtered && b["a"].get("script").is_none() && b["a"] == b["b"] {
                return perr(format!(
                    "The same field [{}] is used for both population but no filters are specified.",
                    one.field
                ));
            }
            (Kind::Test { a: one, b: two, filters, how }, none)
        }
        "rate" => {
            with(&["unit", "mode"])?;
            let values = b.get("field").is_some() || b.get("script").is_some();
            let count = match b.get("mode").map(plain).as_deref() {
                Some(_) if !values => {
                    return perr("The mode parameter is only supported with field or script")
                }
                None | Some("sum") => false,
                Some("value_count") => true,
                Some(m) => return perr(format!("Unsupported mode [{m}] of [{name}]")),
            };
            const DAY: i64 = 86_400_000;
            let unit = match b.get("unit").map(plain).as_deref() {
                None => None,
                Some("second" | "1s") => Some(Step::Fixed(1000)),
                Some("minute" | "1m") => Some(Step::Fixed(60_000)),
                Some("hour" | "1h") => Some(Step::Fixed(3_600_000)),
                Some("day" | "1d") => Some(Step::Fixed(DAY)),
                Some("week" | "1w") => Some(Step::Fixed(7 * DAY)),
                Some("month" | "1M") => Some(Step::Calendar('M')),
                Some("quarter" | "1q") => Some(Step::Calendar('q')),
                Some("year" | "1y") => Some(Step::Calendar('y')),
                Some(u) => return perr(format!("[rate] failed to parse field [unit]: unknown [{u}]")),
            };
            let (field, input) = if values { input(Type::Double)? } else { (String::new(), none) };
            (Kind::Rate { field, values, count, unit }, input)
        }
        "geo_line" => {
            known(name, ty, b, &["point", "sort", "size", "sort_order", "include_sort"])?;
            let part = |k: &str, ty: Type| match b.get(k) {
                Some(p) => parse_part(k, p, Cut::Value, ty).map(Box::new),
                None => perr(format!("Required [{k}] of [geo_line] in [{name}]")),
            };
            let desc = match b.get("sort_order").map(|o| plain(o).to_ascii_lowercase()).as_deref() {
                None | Some("asc") => false,
                Some("desc") => true,
                Some(o) => return perr(format!("unknown [sort_order] [{o}] of [geo_line] in [{name}]")),
            };
            let size = whole("size", 10_000, 1)?;
            if size > 10_000 {
                return perr(format!("invalid [size] value [{size}], must be a positive integer <= 10000"));
            }
            let kind = Kind::Line {
                point: part("point", Type::Geo)?,
                sort: part("sort", Type::Double)?,
                size: size as usize,
                desc,
                with_sort: b.get("include_sort") == Some(&json!(true)),
            };
            (kind, none)
        }
        "top_hits" => {
            const KEYS: [&str; 13] = [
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
                "track_scores",
            ];
            known(name, ty, b, &KEYS)?;
            let mut b = b.as_object().cloned().unwrap_or_default();
            b.entry("size").or_insert(json!(3));
            let request = Request::parse(&Value::Object(b))?;
            request.within(MAX_WINDOW)?;
            (Kind::TopHits(Arc::new(request)), none)
        }
        "top_metrics" => {
            known(name, ty, b, &["metrics", "sort", "size"])?;
            let fields: Vec<String> = match b.get("metrics") {
                Some(Value::Array(a)) => a.iter().map(|m| plain(&m["field"])).collect(),
                Some(m) => vec![plain(&m["field"])],
                None => return perr(format!("[{name}] requires [metrics]")),
            };
            let request = json!({"size": b.get("size").unwrap_or(&json!(1)), "sort": b.get("sort")});
            let request = Request::parse(&request)?;
            request.within(MAX_WINDOW)?;
            (Kind::TopMetrics { request: Arc::new(request), fields }, none)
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

/// One text or a list of them.
fn strings(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(a)) => a.iter().map(plain).collect(),
        Some(Value::Null) | None => vec![],
        Some(v) => vec![plain(v)],
    }
}

impl Rise {
    /// The way to compare that a body asks for, with its name.
    fn parse(name: &str, b: &Value) -> Result<Option<(&'static str, Rise)>> {
        let mut found = None;
        for k in ["jlh", "mutual_information", "chi_square", "gnd", "percentage", "script_heuristic"] {
            let Some(v) = b.get(k) else { continue };
            if found.is_some() {
                return perr(format!("[{name}] can only have one way to compare terms"));
            }
            let flag = |f: &str, d: bool| v.get(f).and_then(Value::as_bool).unwrap_or(d);
            let superset = flag("background_is_superset", true);
            let rise = match k {
                "jlh" => Rise::Jlh,
                "mutual_information" => Rise::Mutual(flag("include_negatives", false), superset),
                "chi_square" => Rise::ChiSquare(flag("include_negatives", false), superset),
                "gnd" => Rise::Gnd(superset),
                "percentage" => Rise::Percentage,
                _ => Rise::Script(Program::new(v.get("script").unwrap_or(&Value::Null))?),
            };
            found = Some((k, rise));
        }
        Ok(found)
    }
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
                | Kind::Text { .. }
                | Kind::Boxes { .. }
                | Kind::Together { .. }
                | Kind::Test { .. }
                | Kind::Rate { .. }
                | Kind::Line { .. }
        )
    }

    /// What the buckets are sorted by, if a request can say that.
    fn order(&self) -> Option<&[(String, bool)]> {
        match self {
            Kind::Terms { order, .. }
            | Kind::Tuples { order, .. }
            | Kind::Histogram { order, .. }
            | Kind::DateHistogram { order, .. } => Some(order),
            _ => None,
        }
    }

    /// What a field would hold that an index does not have.
    fn holds(&self) -> Type {
        match self {
            Kind::Terms { .. }
            | Kind::Tuples { .. }
            | Kind::Missing { .. }
            | Kind::Cardinality { .. }
            | Kind::Metric { op: Metric::Count, .. }
            | Kind::Text { .. }
            | Kind::Categories { .. }
            | Kind::Best { .. }
            | Kind::IpRange { .. }
            | Kind::Prefix { .. } => Type::Text,
            Kind::DateHistogram { .. } | Kind::AutoDate { .. } | Kind::Range { date: true, .. } => Type::Date,
            Kind::Cells { .. }
            | Kind::Bounds { .. }
            | Kind::Centroid { .. }
            | Kind::Range { from: Some(_), .. } => Type::Geo,
            _ => Type::Double,
        }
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
            | Kind::Centroid { field }
            | Kind::Text { field, .. }
            | Kind::Boxes { field }
            | Kind::Rate { field, .. }
            | Kind::Best { field, .. }
            | Kind::Prefix { field, .. }
            | Kind::Clusters { field, .. }
            | Kind::Categories { field, .. } => Some(field),
            // All of them by name, so that a new one is not forgotten here.
            Kind::Tuples { .. }
            | Kind::Filters { .. }
            | Kind::Filter { .. }
            | Kind::Matrix { .. }
            | Kind::Nested { .. }
            | Kind::Reverse { .. }
            | Kind::Kin { .. }
            | Kind::Global
            | Kind::Chance { .. }
            | Kind::Weighted { .. }
            | Kind::Together { .. }
            | Kind::Test { .. }
            | Kind::Line { .. }
            | Kind::TopHits(_)
            | Kind::TopMetrics { .. }
            | Kind::Scripted(_) => None,
        }
    }
}
