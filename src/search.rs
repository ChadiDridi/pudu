//! Running a search body over a set of indices.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BinaryHeap};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde_json::{json, Map, Value};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::StrColumn;
use tantivy::query::{AllQuery, BooleanQuery, EnableScoring, Query};
use tantivy::{BitSet, DocAddress, DocId, Score, Searcher, SegmentOrdinal, SegmentReader, TERMINATED};

use crate::aggs::{self, Partial, Plan, Run};
use crate::columns::{self, Col};
use crate::dates;
use crate::docs::{self, Bound, DocHost, Failure, Program, Runtime, Type};
use crate::error::EsError;
use crate::geo;
use crate::mapping::{FieldType, Mapping, Span, Target};
use crate::query::{term_word, Ctx, Inner, KNN};
use crate::scan::{self, Level};
use crate::storage::{analyzer, glob, stored, Idx};

/// Same default as `index.max_result_window`.
pub const MAX_WINDOW: usize = 10_000;
const MAX_SORT: usize = 4;

/// The indices a search runs on, frozen at one point in time.
pub type Snapshot = Vec<(Arc<Idx>, Searcher)>;

pub fn snapshot(indices: Vec<Arc<Idx>>) -> Result<Snapshot> {
    indices.into_iter().map(|i| i.searcher().map(|s| (i, s))).collect()
}

pub fn newest_timestamp(i: &Idx) -> Result<Option<i64>> {
    let s = i.searcher()?;
    Ok(s.segment_readers().iter().filter_map(|r| columns::time_range(r, &i.fields)).map(|r| r.1).max())
}

#[derive(Clone, Debug, PartialEq)]
enum SortBy {
    Score,
    /// Position in the snapshot: unique, so it makes paging stable.
    Doc,
    Field(String),
    /// Metres from the closest of some points, and how long the unit to show is.
    Distance(String, Vec<geo::Point>, f64),
    Script(String),
}

#[derive(Clone)]
struct Sort {
    by: SortBy,
    desc: bool,
    missing_first: bool,
    /// What documents without a value are sorted as.
    missing: Option<SortVal>,
    /// Of several values, what counts. Otherwise it is the one that sorts first.
    mode: Option<Mode>,
    format: Option<String>,
    nested: Option<Value>,
    script: Option<(Program, Type)>,
}

impl Sort {
    fn by(by: SortBy, desc: bool) -> Sort {
        Sort {
            by,
            desc,
            missing_first: false,
            missing: None,
            mode: None,
            format: None,
            nested: None,
            script: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
    Min,
    Max,
    Sum,
    Avg,
    Median,
}

impl Mode {
    /// One number for several. Only for those that are not one of them.
    fn of(self, l: &mut [f64]) -> f64 {
        let n = l.len();
        let sum = || l.iter().sum::<f64>();
        match self {
            Mode::Sum => sum(),
            Mode::Median => {
                l.sort_by(f64::total_cmp);
                if n % 2 == 1 {
                    l[n / 2]
                } else {
                    (l[n / 2 - 1] + l[n / 2]) / 2.0
                }
            }
            _ => sum() / n as f64,
        }
    }
}

#[derive(Clone, Debug)]
pub enum SortVal {
    Null,
    I(i64),
    F(f64),
    S(String),
}

impl SortVal {
    fn parse(v: &Value) -> SortVal {
        match v {
            Value::Null => SortVal::Null,
            Value::Number(n) => n.as_i64().map_or_else(|| SortVal::F(n.as_f64().unwrap_or(0.0)), SortVal::I),
            Value::String(s) => SortVal::S(s.clone()),
            v => SortVal::S(v.to_string()),
        }
    }

    /// A date in a text becomes the number the column has.
    fn dated(self, t: &Target) -> Result<SortVal> {
        match (&self, t) {
            (SortVal::S(s), Target::Date(_)) => match dates::parse_date(s) {
                Some(ms) => Ok(SortVal::I(ms)),
                None => perr(format!("failed to parse date field [{s}] in search_after")),
            },
            _ => Ok(self),
        }
    }

    fn cmp(&self, o: &SortVal) -> Ordering {
        use SortVal::*;
        match (self, o) {
            (I(a), I(b)) => a.cmp(b),
            (I(a), F(b)) => (*a as f64).total_cmp(b),
            (F(a), I(b)) => a.total_cmp(&(*b as f64)),
            (F(a), F(b)) => a.total_cmp(b),
            (S(a), S(b)) => a.cmp(b),
            (S(_), _) => Ordering::Greater,
            (_, S(_)) => Ordering::Less,
            _ => Ordering::Equal,
        }
    }

    pub fn json(&self) -> Value {
        match self {
            SortVal::Null => Value::Null,
            SortVal::I(i) => json!(i),
            SortVal::F(f) => json!(f),
            SortVal::S(s) => json!(s),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub index: usize,
    /// The place of its segment in the order they were written.
    pub rank: u32,
    pub addr: DocAddress,
    pub score: Option<f32>,
    pub sort: Vec<SortVal>,
    /// The value that hits are collapsed on.
    pub group: Option<SortVal>,
    /// What `top_metrics` asked for.
    pub extra: Vec<Value>,
}

/// A parsed search body, independent of any index.
pub struct Request {
    pub query: Value,
    pub from: usize,
    pub size: usize,
    sort: Vec<Sort>,
    explicit_sort: bool,
    after: Option<Vec<SortVal>>,
    aggs: Vec<aggs::Agg>,
    /// `global` aggregations, which look at all documents and need a run of their own.
    globals: Vec<aggs::Agg>,
    source: SourceFilter,
    highlight: Option<Highlight>,
    fields: Vec<Wanted>,
    script_fields: Vec<(String, Program)>,
    runtime: Vec<Arc<Runtime>>,
    knn: Vec<Value>,
    post_filter: Option<Value>,
    collapse: Option<String>,
    min_score: Option<f32>,
    /// Show `_version`, and `_seq_no` with `_primary_term`.
    version: bool,
    seq_no: bool,
    now: i64,
}

/// A field to show, or a pattern for several.
struct Wanted {
    name: String,
    format: Option<String>,
    unmapped: bool,
    column: bool,
}

fn perr<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

impl Request {
    pub fn parse(b: &Value) -> Result<Request> {
        let empty = Map::new();
        let o = match b {
            Value::Object(o) => o,
            Value::Null => &empty,
            _ => return perr("search body must be an object"),
        };
        for (k, v) in o {
            let known = matches!(
                k.as_str(),
                "query" | "from" | "size" | "sort" | "search_after" | "aggs" | "aggregations" | "_source" | "highlight"
                    | "fields" | "docvalue_fields" | "min_score" | "pit" | "script_fields" | "runtime_mappings"
                    | "knn" | "post_filter" | "collapse"
                    // These change nothing here: totals are always exact, and there are no shards.
                    | "track_total_hits" | "track_scores" | "timeout" | "terminate_after" | "version"
                    | "seq_no_primary_term" | "stored_fields" | "explain" | "profile" | "stats"
            );
            let blank = v.as_object().is_some_and(Map::is_empty)
                || v.as_array().is_some_and(Vec::is_empty)
                || v.is_null();
            if !known && !blank {
                return perr(format!("search option [{k}] is not supported"));
            }
        }
        let now = dates::now_ms();
        let num = |k: &str, d: usize| match o.get(k) {
            None | Some(Value::Null) => Ok(d),
            Some(v) => match v.as_u64().or_else(|| v.as_str()?.parse().ok()) {
                Some(n) => Ok(n as usize),
                None => perr(format!("[{k}] must be a positive integer")),
            },
        };
        let (from, size) = (num("from", 0)?, num("size", 10)?);
        if from.saturating_add(size) > MAX_WINDOW {
            let m = format!("Result window is too large, from + size must be less than or equal to: [{MAX_WINDOW}]. Use search_after or the scroll API for more");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let mut sort = parse_sort(o.get("sort"))?;
        let explicit_sort = !sort.is_empty();
        if !explicit_sort {
            sort.push(Sort::by(SortBy::Score, true));
        }
        let after = match o.get("search_after") {
            Some(Value::Array(a)) => {
                if a.len() != sort.len() {
                    return perr(format!(
                        "search_after has {} value(s) but sort has {}.",
                        a.len(),
                        sort.len()
                    ));
                }
                Some(a.iter().map(SortVal::parse).collect())
            }
            _ => None,
        };
        let mut fields = Vec::new();
        for k in ["fields", "docvalue_fields"] {
            for f in o.get(k).and_then(Value::as_array).into_iter().flatten() {
                match f.as_str().or_else(|| f.get("field")?.as_str()) {
                    Some(name) => fields.push(Wanted {
                        name: name.into(),
                        format: f.get("format").and_then(Value::as_str).map(str::to_string),
                        unmapped: f.get("include_unmapped") == Some(&json!(true)),
                        column: k == "docvalue_fields",
                    }),
                    None => return perr(format!("[{k}] needs the names of fields")),
                }
            }
        }
        let mut script_fields = Vec::new();
        for (name, f) in o.get("script_fields").and_then(Value::as_object).into_iter().flatten() {
            script_fields.push((name.clone(), Program::new(&f["script"])?));
        }
        let knn = match o.get("knn") {
            Some(Value::Array(a)) => a.clone(),
            Some(k @ Value::Object(_)) => vec![k.clone()],
            _ => vec![],
        };
        for k in knn.iter().filter_map(Value::as_object).flat_map(Map::keys) {
            if !KNN.contains(&k.as_str()) && k != "boost" && k != "_name" {
                return perr(format!("[knn] does not support [{k}]"));
            }
        }
        let collapse = match o.get("collapse").filter(|c| !c.is_null()) {
            Some(c) if c.get("inner_hits").is_some() => {
                return perr("[collapse] does not support [inner_hits]")
            }
            Some(c) => match c["field"].as_str() {
                Some(f) => Some(f.to_string()),
                None => return perr("[collapse] requires a [field]"),
            },
            None => None,
        };
        let source = match o.get("_source") {
            // Asking for computed fields only is asking for just those.
            None if !script_fields.is_empty() => SourceFilter::None,
            s => SourceFilter::parse(s),
        };
        let (globals, aggs) = match o.get("aggs").or_else(|| o.get("aggregations")) {
            Some(a) if !a.is_null() => aggs::parse(a, now)?.into_iter().partition(aggs::Agg::is_global),
            _ => (vec![], vec![]),
        };
        Ok(Request {
            query: match o.get("query").filter(|q| !q.is_null()) {
                Some(q) => q.clone(),
                // Vectors alone are a query as well.
                None if o.contains_key("knn") => json!({"match_none": {}}),
                None => json!({"match_all": {}}),
            },
            from,
            size,
            sort,
            explicit_sort,
            after,
            aggs,
            globals,
            source,
            highlight: o.get("highlight").and_then(Highlight::parse),
            fields,
            script_fields,
            runtime: Runtime::parse_all(o.get("runtime_mappings"))?,
            knn,
            post_filter: o.get("post_filter").filter(|q| !q.is_null()).cloned(),
            collapse,
            min_score: o.get("min_score").and_then(Value::as_f64).map(|s| s as f32),
            version: o.get("version") == Some(&json!(true)),
            seq_no: o.get("seq_no_primary_term") == Some(&json!(true)),
            now,
        })
    }
}

impl Request {
    pub fn sorts_by_score(&self) -> bool {
        self.sort.iter().any(|s| s.by == SortBy::Score)
    }

    pub fn plan_sort(&self, ctx: &Ctx<'_>) -> Result<Vec<SortPlan>> {
        self.sort.iter().map(|s| plan_sort(ctx, s, ctx.fields.names)).collect()
    }

    pub fn sort_hits(&self, hits: &mut [Hit]) {
        hits.sort_by(|a, b| self.compare(a, b));
    }

    pub fn compare(&self, a: &Hit, b: &Hit) -> Ordering {
        compare(&self.sort, a, b)
    }

    pub fn sort_fields(&self) -> impl Iterator<Item = &str> {
        self.sort.iter().filter_map(|s| if let SortBy::Field(f) = &s.by { Some(f.as_str()) } else { None })
    }

    /// Like `shown_sort`, with dates written out.
    pub fn shown_dates(&self, h: &Hit, dates: &std::collections::HashSet<String>) -> Value {
        let vals = h.sort.iter().zip(&self.sort).map(|(v, s)| match (v, &s.by) {
            (SortVal::I(ms), SortBy::Field(f)) if dates.contains(f) => json!(dates::format_ms(*ms)),
            _ => v.json(),
        });
        vals.collect()
    }

    /// The values a hit was sorted by.
    pub fn shown_sort(&self, h: &Hit) -> Value {
        let vals = h.sort.iter().zip(&self.sort).map(|(v, s)| match (v, &s.format) {
            (SortVal::I(ms), Some(f)) if matches!(s.by, SortBy::Field(_)) => dates::format_as(*ms, f),
            _ => v.json(),
        });
        vals.collect()
    }
}

fn parse_sort(v: Option<&Value>) -> Result<Vec<Sort>> {
    let list = match v {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
    };
    let mut out = Vec::new();
    let simple = |name: &str, order: Option<&str>| {
        let by = match name {
            "_score" => SortBy::Score,
            "_doc" | "_shard_doc" => SortBy::Doc,
            f => SortBy::Field(f.to_string()),
        };
        let desc = order.map_or(by == SortBy::Score, |o| o.eq_ignore_ascii_case("desc"));
        Sort::by(by, desc)
    };
    for s in &list {
        match s {
            Value::String(s) => match s.split_once(':') {
                Some((f, o)) => out.push(simple(f, Some(o))),
                None => out.push(simple(s, None)),
            },
            Value::Object(o) => {
                for (f, d) in o {
                    let get = |k: &str| d.get(k).and_then(Value::as_str);
                    let mut s = simple(f, d.as_str().or_else(|| get("order")));
                    match f.as_str() {
                        "_geo_distance" => {
                            let known = [
                                "order",
                                "unit",
                                "mode",
                                "distance_type",
                                "ignore_unmapped",
                                "validation_method",
                                "nested",
                            ];
                            let l: Vec<_> = d
                                .as_object()
                                .into_iter()
                                .flatten()
                                .filter(|(k, _)| !known.contains(&k.as_str()))
                                .collect();
                            let [(field, at)] = l[..] else {
                                return perr("[_geo_distance] sorting requires one field");
                            };
                            let unit = geo::unit(get("unit").unwrap_or("m"));
                            let (Some(points), Some(unit)) = (geo::points(at), unit) else {
                                return perr("[_geo_distance] has a malformed point or unit");
                            };
                            s.by = SortBy::Distance(field.clone(), points, unit);
                            // Nowhere is far away.
                            s.missing_first = s.desc;
                        }
                        "_script" => {
                            let ty = match get("type") {
                                Some("number") => Type::Double,
                                Some("string") => Type::Text,
                                _ => return perr("[_script] sorting requires the [type] number or string"),
                            };
                            let p = Program::new(d.get("script").unwrap_or(&Value::Null))?;
                            s.by = SortBy::Script(f.clone());
                            s.script = Some((p, ty));
                        }
                        _ => {}
                    }
                    match d.get("missing") {
                        None | Some(Value::Null) => {}
                        Some(Value::String(m)) if m == "_last" => {}
                        Some(Value::String(m)) if m == "_first" => s.missing_first = true,
                        Some(v) => s.missing = Some(SortVal::parse(v)),
                    }
                    s.mode = match get("mode") {
                        None => None,
                        Some("min") => Some(Mode::Min),
                        Some("max") => Some(Mode::Max),
                        Some("sum") => Some(Mode::Sum),
                        Some("avg") => Some(Mode::Avg),
                        Some("median") => Some(Mode::Median),
                        Some(m) => return perr(format!("Unknown SortMode [{m}]")),
                    };
                    s.format = get("format").map(str::to_string);
                    s.nested = d.get("nested").cloned();
                    out.push(s);
                }
            }
            _ => return perr("malformed sort"),
        }
    }
    if out.len() > MAX_SORT {
        return perr(format!("at most {MAX_SORT} sort fields are supported"));
    }
    Ok(out)
}

/// Values are mapped to integers whose order is the requested one, best first.
pub type RankKey = [u64; MAX_SORT];

const LAST: u64 = u64::MAX;

fn rank_i(v: i64) -> u64 {
    tantivy::i64_to_u64(v)
}

fn rank_f(v: f64) -> u64 {
    tantivy::f64_to_u64(v)
}

pub struct SortColumn {
    by: SortBy,
    col: Col,
    desc: bool,
    missing: u64,
    /// Whether that is a value to be shown.
    given: bool,
    mode: Option<Mode>,
    /// Added to the document number for [`SortBy::Doc`].
    base: i64,
    /// The values are in the objects of a `nested` field: which ones, and the whole documents.
    nested: Option<(BitSet, Level)>,
}

impl SortColumn {
    /// Strings use odd ranks, which leaves room for a `search_after` value that is not in
    /// the dictionary of this segment.
    fn rank(&self, raw: u64) -> u64 {
        let r = match &self.by {
            SortBy::Distance(_, from, unit) => {
                let p = geo::unpack(raw as i64);
                rank_f(from.iter().map(|f| geo::distance(*f, p)).fold(f64::MAX, f64::min) / unit)
            }
            _ if self.col.is_text() => raw * 2 + 1,
            _ if self.col.is_int() => rank_i(raw as i64),
            _ if self.col.is_float() => rank_f(f64::from_bits(raw)),
            _ => raw,
        };
        self.turned(r)
    }

    /// The same for a number made of several values.
    fn rank_number(&self, v: f64) -> u64 {
        self.turned(match &self.by {
            SortBy::Distance(..) => rank_f(v),
            _ if self.col.is_int() => rank_i(v.round() as i64),
            _ => rank_f(v),
        })
    }

    fn number(&self, raw: u64) -> f64 {
        match &self.by {
            SortBy::Distance(_, from, unit) => {
                let p = geo::unpack(raw as i64);
                from.iter().map(|f| geo::distance(*f, p)).fold(f64::MAX, f64::min) / unit
            }
            _ => self.col.as_f64(raw),
        }
    }

    fn turned(&self, r: u64) -> u64 {
        if self.desc {
            !r
        } else {
            r
        }
    }

    fn rank_of(&self, v: &SortVal) -> tantivy::Result<u64> {
        let f = |v: &SortVal| match v {
            SortVal::I(i) => *i as f64,
            SortVal::F(f) => *f,
            _ => 0.0,
        };
        let r = match (v, &self.by, &self.col) {
            (SortVal::Null, ..) => return Ok(self.missing),
            (_, SortBy::Score | SortBy::Distance(..), _) => rank_f(f(v)),
            (_, SortBy::Doc, _) => rank_i(f(v) as i64),
            (SortVal::S(s), _, Col::S(_, c)) => return self.rank_str(s, c),
            (SortVal::S(s), _, Col::Sorted(_, l, _)) => match l.binary_search(s) {
                Ok(i) => i as u64 * 2 + 1,
                Err(i) => i as u64 * 2,
            },
            (SortVal::I(i), _, c) if c.is_int() => rank_i(*i),
            (_, _, c) if c.is_float() => rank_f(f(v)),
            (_, _, c) if c.is_int() => rank_i(f(v) as i64),
            (SortVal::S(s), _, Col::B(_)) => u64::from(s == "true"),
            (SortVal::I(i), _, Col::B(_)) => u64::from(*i != 0),
            _ => f(v) as u64,
        };
        Ok(if self.desc { !r } else { r })
    }

    fn rank_str(&self, s: &str, c: &StrColumn) -> tantivy::Result<u64> {
        let r = match c.dictionary().term_ord(s.as_bytes())? {
            Some(o) => o * 2 + 1,
            None => {
                // The number of terms before it.
                let mut st = c.dictionary().range().ge(s.as_bytes()).into_stream()?;
                if st.advance() {
                    st.term_ord() * 2
                } else {
                    c.num_terms() as u64 * 2
                }
            }
        };
        Ok(if self.desc { !r } else { r })
    }

    fn value(&self, rank: u64) -> SortVal {
        if self.by != SortBy::Score && self.by != SortBy::Doc && rank == self.missing && !self.given {
            return SortVal::Null;
        }
        let r = if self.desc { !rank } else { rank };
        match (&self.by, &self.col) {
            (SortBy::Score | SortBy::Distance(..), _) => SortVal::F(tantivy::u64_to_f64(r)),
            (SortBy::Doc, _) => SortVal::I(tantivy::u64_to_i64(r)),
            (_, c) if c.is_float() => SortVal::F(tantivy::u64_to_f64(r)),
            (_, c) if c.is_int() => SortVal::I(tantivy::u64_to_i64(r)),
            (_, c) if c.is_text() => SortVal::S(self.col.string(r / 2)),
            (_, Col::B(_)) => SortVal::I(r as i64),
            _ => SortVal::I(r as i64),
        }
    }
}

type Sets = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<BitSet> + Send + Sync>;

struct Main {
    index: usize,
    ranks: Vec<u32>,
    sort: Vec<SortPlan>,
    top: usize,
    after: Option<Vec<SortVal>>,
    aggs: Arc<Vec<Plan>>,
    min_score: Option<f32>,
    /// Hits have to be in here, but documents that are not still count for aggregations.
    post: Option<Sets>,
    collapse: Option<Target>,
}

pub struct SortPlan {
    sort: Sort,
    target: Target,
    /// Which objects of a `nested` field the values come from.
    nested: Option<Sets>,
    names: tantivy::schema::Field,
    /// The `nested` field whose objects are sorted.
    path: Option<String>,
}

/// For each value that hits are collapsed on, the best one.
type Groups = FxHashMap<Option<u64>, (RankKey, DocId)>;

struct SegMain {
    at: At,
    count: u64,
    top: usize,
    sort: Vec<SortColumn>,
    after: Option<RankKey>,
    heap: BinaryHeap<(RankKey, DocId)>,
    aggs: Run,
    min_score: Option<f32>,
    post: Option<BitSet>,
    groups: Option<(Col, Groups)>,
    docs: Vec<DocId>,
    scores: Vec<Score>,
    keys: Vec<RankKey>,
}

#[derive(Default)]
struct Fruit {
    count: u64,
    hits: Vec<Hit>,
    aggs: Vec<Partial>,
}

fn compare(sort: &[Sort], a: &Hit, b: &Hit) -> Ordering {
    for (n, s) in sort.iter().enumerate() {
        let (x, y) = (&a.sort[n], &b.sort[n]);
        let c = match (x, y) {
            (SortVal::Null, SortVal::Null) => Ordering::Equal,
            (SortVal::Null, _) => {
                if s.missing_first {
                    Ordering::Less
                } else {
                    Ordering::Greater
                }
            }
            (_, SortVal::Null) => {
                if s.missing_first {
                    Ordering::Greater
                } else {
                    Ordering::Less
                }
            }
            _ if s.desc => x.cmp(y).reverse(),
            _ => x.cmp(y),
        };
        if c.is_ne() {
            return c;
        }
    }
    (a.index, a.rank, a.addr.doc_id).cmp(&(b.index, b.rank, b.addr.doc_id))
}

/// Where a segment is: the index, its number in there, and its place in the order of writing.
#[derive(Clone, Copy)]
pub struct At {
    pub index: usize,
    pub segment: u32,
    pub rank: u32,
}

/// The columns that hits are sorted by.
pub fn open_sort(plans: &[SortPlan], at: At, r: &SegmentReader) -> tantivy::Result<Vec<SortColumn>> {
    let mut sort = Vec::new();
    for p in plans {
        let s = &p.sort;
        let mut col = Col::open(r, &p.target)?;
        if let (Col::Calc(c), Target::Runtime(b)) = (&col, &p.target) {
            if c.ty() == Type::Text {
                let highest = s.mode.map_or(s.desc, |m| m == Mode::Max);
                let calc = docs::Calc::open(b, r)?;
                let level = Level::open(r, p.names, p.path.as_deref())?;
                let live = |d| level.contains(d) && !r.is_deleted(d);
                col = calc.sorted(r.max_doc(), highest, |d| p.nested.is_some() || live(d));
            }
        }
        let nested = match &p.nested {
            Some(f) => Some((f(r)?, Level::open(r, p.names, None)?)),
            None => None,
        };
        let mut c = SortColumn {
            by: s.by.clone(),
            col,
            desc: s.desc,
            missing: if s.missing_first { 0 } else { LAST },
            given: false,
            mode: s.mode,
            base: doc_base(at.index, at.rank),
            nested,
        };
        if let Some(v) = &s.missing {
            c.missing = c.rank_of(v)?;
            c.given = true;
        }
        sort.push(c);
    }
    Ok(sort)
}

/// The keys of up to 64 documents. The smallest sorts first.
pub fn rank(sort: &[SortColumn], docs: &[DocId], scores: &[Score], keys: &mut Vec<RankKey>) {
    keys.clear();
    keys.resize(docs.len(), [0; MAX_SORT]);
    for (n, c) in sort.iter().enumerate() {
        match c.by {
            SortBy::Score => {
                for (k, &s) in keys.iter_mut().zip(scores) {
                    k[n] = c.rank_score(s);
                }
            }
            SortBy::Doc => {
                for (k, &d) in keys.iter_mut().zip(docs) {
                    let r = rank_i(c.base | i64::from(d));
                    k[n] = if c.desc { !r } else { r };
                }
            }
            SortBy::Field(_) | SortBy::Distance(..) | SortBy::Script(_) => {
                keys.iter_mut().for_each(|k| k[n] = c.missing);
                let mut set = [false; 64];
                if let Some(m) = c.mode.filter(|m| !matches!(m, Mode::Min | Mode::Max)) {
                    let mut all: Vec<Vec<f64>> = vec![vec![]; docs.len()];
                    match &c.nested {
                        None => c.col.each_number(docs, |i, raw| all[i].push(c.number(raw))),
                        Some((objects, whole)) => {
                            for (i, d) in docs.iter().enumerate() {
                                for o in (whole.start(*d)..*d).filter(|o| objects.contains(*o)) {
                                    c.col.each_number(&[o], |_, raw| all[i].push(c.number(raw)));
                                }
                            }
                        }
                    }
                    for (k, l) in keys.iter_mut().zip(&mut all).filter(|(_, l)| !l.is_empty()) {
                        k[n] = c.rank_number(m.of(l));
                    }
                    continue;
                }
                // Of several values, the one that sorts best counts, unless told otherwise.
                let worst = c.mode.is_some_and(|m| (m == Mode::Max) != c.desc);
                let mut take = |i: usize, r| {
                    if !set[i] || (r < keys[i][n]) != worst {
                        keys[i][n] = r;
                    }
                    set[i] = true;
                };
                match &c.nested {
                    // By far the most frequent: the newest first.
                    None if matches!((&c.col, &c.by), (Col::I(_), SortBy::Field(_))) => {
                        c.col.each(docs, |i, raw| take(i, c.turned(rank_i(raw as i64))));
                    }
                    None => c.col.each(docs, |i, raw| take(i, c.rank(raw))),
                    Some((objects, whole)) => {
                        for (i, d) in docs.iter().enumerate() {
                            let own = (whole.start(*d)..*d).filter(|o| objects.contains(*o));
                            own.for_each(|o| c.col.each(&[o], |_, raw| take(i, c.rank(raw))));
                        }
                    }
                }
            }
        }
    }
}

/// What was sorted by, from a key, and the score if that is part of it.
pub fn sort_values(sort: &[SortColumn], k: RankKey) -> (Vec<SortVal>, Option<f32>) {
    let vals: Vec<SortVal> = sort.iter().zip(k).map(|(c, r)| c.value(r)).collect();
    let score = sort.iter().position(|c| c.by == SortBy::Score).map(|i| match vals[i] {
        SortVal::F(f) => f as f32,
        _ => 0.0,
    });
    (vals, score)
}

fn doc_base(index: usize, rank: u32) -> i64 {
    ((index as i64) << 48) | (i64::from(rank) << 32)
}

impl Collector for Main {
    type Fruit = Fruit;
    type Child = SegMain;

    fn for_segment(&self, segment: SegmentOrdinal, r: &SegmentReader) -> tantivy::Result<SegMain> {
        let rank = self.ranks.get(segment as usize).copied().unwrap_or(segment);
        let at = At { index: self.index, segment, rank };
        let sort = open_sort(&self.sort, at, r)?;
        let after = match &self.after {
            Some(a) => {
                let mut k = [0; MAX_SORT];
                for (n, (c, v)) in sort.iter().zip(a).enumerate() {
                    k[n] = c.rank_of(v)?;
                }
                Some(k)
            }
            None => None,
        };
        Ok(SegMain {
            at,
            count: 0,
            top: self.top,
            sort,
            after,
            heap: BinaryHeap::new(),
            aggs: Run::open(self.aggs.clone(), r, at)?,
            min_score: self.min_score,
            post: self.post.as_ref().map(|f| f(r)).transpose()?,
            groups: match &self.collapse {
                Some(t) => Some((Col::open(r, t)?, Groups::default())),
                None => None,
            },
            docs: Vec::with_capacity(64),
            scores: Vec::with_capacity(64),
            keys: vec![],
        })
    }

    fn requires_scoring(&self) -> bool {
        self.min_score.is_some()
            || self.aggs.iter().any(Plan::needs_scores)
            || (self.top > 0 && self.sort.iter().any(|p| p.sort.by == SortBy::Score))
    }

    fn merge_fruits(&self, f: Vec<tantivy::Result<Fruit>>) -> tantivy::Result<Fruit> {
        let mut out = Fruit::default();
        for f in f {
            let f = f?;
            out.count += f.count;
            out.hits.extend(f.hits);
            aggs::merge(&mut out.aggs, f.aggs);
        }
        Ok(out)
    }
}

impl SegMain {
    fn block(&mut self, docs: &[DocId], scores: &[Score]) {
        if !self.aggs.is_empty() {
            self.aggs.collect(docs, scores);
        }
        let (mut kept, mut kept_scores) = (vec![], vec![]);
        let (docs, scores) = match &self.post {
            Some(b) => {
                for (i, d) in docs.iter().enumerate().filter(|(_, d)| b.contains(**d)) {
                    kept.push(*d);
                    kept_scores.extend(scores.get(i));
                }
                (&kept[..], &kept_scores[..])
            }
            None => (docs, scores),
        };
        self.count += docs.len() as u64;
        if self.top == 0 {
            return;
        }
        let keys = &mut self.keys;
        rank(&self.sort, docs, scores, keys);
        if let Some((col, groups)) = &mut self.groups {
            let mut of = [None; 64];
            col.each(docs, |i, raw| of[i] = of[i].or(Some(raw)));
            for ((k, &d), g) in keys.iter().zip(docs).zip(of) {
                if self.after.is_some_and(|a| *k <= a) {
                    continue;
                }
                let best = groups.entry(g).or_insert((*k, d));
                *best = (*best).min((*k, d));
            }
            return;
        }
        for (k, &d) in keys.iter().zip(docs) {
            if self.after.is_some_and(|a| *k <= a) {
                continue;
            }
            let e = (*k, d);
            if self.heap.len() < self.top {
                self.heap.push(e);
            } else if let Some(mut worst) = self.heap.peek_mut() {
                if e < *worst {
                    *worst = e;
                }
            }
        }
    }

    fn flush(&mut self) {
        let (docs, scores) = (std::mem::take(&mut self.docs), std::mem::take(&mut self.scores));
        self.block(&docs, &scores);
        (self.docs, self.scores) = (docs, scores);
        self.docs.clear();
        self.scores.clear();
    }
}

impl SortColumn {
    fn rank_score(&self, s: Score) -> u64 {
        let r = rank_f(f64::from(s));
        if self.desc {
            !r
        } else {
            r
        }
    }
}

impl SegmentCollector for SegMain {
    type Fruit = tantivy::Result<Fruit>;

    fn collect(&mut self, doc: DocId, score: Score) {
        if self.min_score.is_some_and(|m| score < m) {
            return;
        }
        self.docs.push(doc);
        self.scores.push(score);
        if self.docs.len() == 64 {
            self.flush();
        }
    }

    fn collect_block(&mut self, docs: &[DocId]) {
        for c in docs.chunks(64) {
            self.block(c, &[]);
        }
    }

    fn harvest(mut self) -> tantivy::Result<Fruit> {
        self.flush();
        let (mut found, mut groups) =
            (std::mem::take(&mut self.heap).into_sorted_vec(), FxHashMap::default());
        if let Some((col, g)) = &mut self.groups {
            found = g.values().copied().collect();
            found.sort_unstable();
            found.truncate(self.top);
            for (raw, (_, d)) in g.iter() {
                let v = match raw {
                    None => SortVal::Null,
                    Some(r) if col.is_text() => SortVal::S(col.string(*r)),
                    Some(r) if col.is_float() => SortVal::F(col.as_f64(*r)),
                    Some(r) => SortVal::I(col.as_i64(*r)),
                };
                groups.insert(*d, v);
            }
        }
        let hits = found
            .into_iter()
            .map(|(k, d)| {
                let (sort, score) = sort_values(&self.sort, k);
                Hit {
                    index: self.at.index,
                    rank: self.at.rank,
                    addr: DocAddress::new(self.at.segment, d),
                    score,
                    sort,
                    group: groups.remove(&d),
                    extra: vec![],
                }
            })
            .collect();
        Ok(Fruit { count: self.count, hits, aggs: self.aggs.finish()? })
    }
}

pub struct Response {
    took: u128,
    pub total: u64,
    shards: usize,
    /// How to show the total.
    pub show: Total,
    max_score: Option<f32>,
    /// Rendered hits: `_source` is copied as stored, without parsing it.
    pub hits: Vec<String>,
    pub aggs: Option<Value>,
}

#[derive(Clone, Copy, Default, PartialEq)]
pub enum Total {
    #[default]
    Object,
    /// The way it was before Elasticsearch 7.
    Number,
    Hidden,
}

impl Response {
    /// `extra` is put first: `"_scroll_id":"x",` for instance.
    pub fn to_json(&self, extra: &str) -> String {
        let n = self.shards;
        let max = self.max_score.map_or("null".into(), |s| json!(s).to_string());
        let total = match self.show {
            Total::Object => format!("\"total\":{{\"value\":{},\"relation\":\"eq\"}},", self.total),
            Total::Number => format!("\"total\":{},", self.total),
            Total::Hidden => String::new(),
        };
        let mut s = format!(
            "{{{extra}\"took\":{},\"timed_out\":false,\"_shards\":{{\"total\":{n},\"successful\":{n},\"skipped\":0,\"failed\":0}},\"hits\":{{{total}\"max_score\":{max},\"hits\":[{}]}}",
            self.took, self.hits.join(",")
        );
        if let Some(a) = &self.aggs {
            let _ = write!(s, ",\"aggregations\":{a}");
        }
        s.push('}');
        s
    }
}

/// Which documents of a segment a query matches.
fn sets(q: &dyn Query, s: &Searcher) -> Result<Sets> {
    let w = q.weight(EnableScoring::disabled_from_searcher(s))?;
    Ok(Arc::new(move |r| scan::bitset(&*w, r)))
}

pub fn count(snap: &Snapshot, q: &Value, runtime: Option<&Value>) -> Result<u64> {
    let (now, failure) = (dates::now_ms(), Failure::default());
    let runtime = Runtime::parse_all(runtime)?;
    let mut n = 0;
    for (idx, s) in snap {
        let q = {
            let m = idx.mapping.read();
            Ctx::new(idx.fields, &m, s, &runtime, now, failure.clone()).parse(q)?
        };
        n += q.count(s)? as u64;
        failure.check()?;
    }
    Ok(n)
}

/// How many documents there are, without counting the objects of `nested` fields.
pub fn documents(snap: &Snapshot) -> Result<u64> {
    let mut n = 0;
    for (idx, s) in snap {
        let m = idx.mapping.read();
        n += match m.has_nested() {
            true => {
                let ctx = Ctx::new(idx.fields, &m, s, &[], 0, Failure::default());
                ctx.whole(Box::new(AllQuery)).count(s)? as u64
            }
            false => s.num_docs(),
        };
    }
    Ok(n)
}

/// A query for one index, and where to look for the errors of its scripts after it ran.
pub fn query_for(idx: &Idx, s: &Searcher, q: &Value) -> Result<(Box<dyn Query>, Failure)> {
    let failure = Failure::default();
    let m = idx.mapping.read();
    let q = Ctx::new(idx.fields, &m, s, &[], dates::now_ms(), failure.clone()).parse(q)?;
    Ok((q, failure))
}

/// The documents of an index that match a query.
pub fn matches(idx: &Idx, s: &Searcher, q: &Value) -> Result<std::collections::HashSet<DocAddress>> {
    let (q, failure) = query_for(idx, s, q)?;
    let found = s.search(&q, &tantivy::collector::DocSetCollector)?;
    failure.check()?;
    Ok(found)
}

/// Objects of a `nested` field to show with each hit.
struct Objects<'a> {
    name: String,
    path: String,
    request: Arc<Request>,
    sort: Vec<SortPlan>,
    shown: Shown<'a>,
}

/// What a hit needs from its index to be rendered.
struct Shown<'a> {
    idx: &'a Idx,
    searcher: &'a Searcher,
    mapping: Mapping,
    query: Box<dyn Query>,
    inner: Vec<Objects<'a>>,
    /// Runtime fields and scripts to show, by segment.
    computed: Vec<(String, Arc<Bound>)>,
    scripts: Vec<(String, Program)>,
    env: Option<Arc<docs::Env>>,
    #[allow(clippy::type_complexity)]
    open: RefCell<BTreeMap<u32, (Vec<Col>, Vec<DocHost>)>>,
}

fn plan_sort(ctx: &Ctx<'_>, s: &Sort, names: tantivy::schema::Field) -> Result<SortPlan> {
    let field = match &s.by {
        SortBy::Field(f) | SortBy::Distance(f, ..) => Some(f),
        _ => None,
    };
    let target = match (&s.script, field) {
        (Some((p, ty)), _) => Target::Runtime(Arc::new(Bound::script(p.clone(), *ty, None, ctx.env()))),
        (_, Some(f)) => ctx.resolve(f),
        _ => Target::Unmapped,
    };
    match (&s.by, &target) {
        (SortBy::Distance(..), Target::Geo(_) | Target::Unmapped) => {}
        (SortBy::Distance(f, ..), _) => {
            return perr(format!("[_geo_distance] sorting needs a geo_point, not [{f}]"))
        }
        (_, Target::Text(p)) => {
            let m = format!("Fielddata is disabled on [{p}]. Text fields cannot be sorted on, use a keyword field such as [{p}.keyword]");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        (SortBy::Field(f), Target::Geo(_) | Target::Vector(..) | Target::Range(..)) => {
            let m = format!("can't sort on field [{f}] of this type, see _geo_distance for points");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        (SortBy::Field(f), t) => {
            let text = match t {
                Target::Keyword(_) | Target::Ip(_) | Target::Bool(_) | Target::Index(_) => true,
                Target::Runtime(b) => matches!(b.ty, Type::Text | Type::Bool),
                _ => false,
            };
            if text && s.mode.is_some_and(|m| !matches!(m, Mode::Min | Mode::Max)) {
                let m = format!("we only support AVG, MEDIAN and SUM on number based fields, not on [{f}]");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        _ => {}
    }
    // Values inside of nested objects are found with or without being told where they are.
    let around = field.and_then(|f| ctx.mapping.nested_around(f).pop());
    let nested = match (&s.nested, around) {
        (Some(n), at) => {
            let Some(path) = n["path"].as_str().map(str::to_string).or(at) else {
                return perr("[nested] sorting requires a [path]");
            };
            let level = json!({"nested": {"path": path, "query": {"match_all": {}}}});
            ctx.parse(&level)?;
            let ctx = ctx.inside(Some(path.clone()));
            let filter = match n.get("filter") {
                Some(f) => Some(sets(&*ctx.parse(f)?, ctx.searcher)?),
                None => None,
            };
            let names = ctx.fields.names;
            Some(Arc::new(move |r: &SegmentReader| {
                let level = Level::open(r, names, Some(&path))?;
                let filter = filter.as_ref().map(|f| f(r)).transpose()?;
                let mut out = BitSet::with_max_value(r.max_doc());
                (0..r.max_doc())
                    .filter(|d| level.contains(*d) && filter.as_ref().is_none_or(|f| f.contains(*d)))
                    .for_each(|d| {
                        out.insert(d);
                    });
                Ok(out)
            }) as Sets)
        }
        _ => None,
    };
    Ok(SortPlan { sort: s.clone(), target, nested, names, path: ctx.path.clone() })
}

/// Finds the vectors closest to those asked for, over all indices.
fn nearest(snap: &Snapshot, req: &Request, failure: &Failure) -> Result<Vec<Vec<scan::Found>>> {
    let mut out: Vec<Vec<scan::Found>> = snap.iter().map(|_| vec![]).collect();
    for b in &req.knn {
        let k = match b.get("k").and_then(Value::as_u64) {
            Some(k) => k as usize,
            None => req.size.max(1),
        };
        let boost = b.get("boost").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        let mut all = Vec::new();
        for (n, (idx, s)) in snap.iter().enumerate() {
            let m = idx.mapping.read();
            let ctx = Ctx::new(idx.fields, &m, s, &req.runtime, req.now, failure.clone());
            all.extend(ctx.nearest(b, k, 0)?.into_iter().map(|h| (n, h)));
        }
        all.sort_by(|a, b| b.1 .2.total_cmp(&a.1 .2).then((a.0, a.1 .0, a.1 .1).cmp(&(b.0, b.1 .0, b.1 .1))));
        all.truncate(k);
        for (n, (idx, s)) in snap.iter().enumerate() {
            let own = all.iter().filter(|h| h.0 == n).map(|(_, h)| (h.0, h.1, h.2 * boost)).collect();
            let m = idx.mapping.read();
            out[n].push(Ctx::new(idx.fields, &m, s, &[], req.now, failure.clone()).found(own));
        }
    }
    Ok(out)
}

pub fn run(snap: &Snapshot, req: &Request) -> Result<Response> {
    let t0 = Instant::now();
    let mut out = Fruit::default();
    let mut globals = Vec::new();
    let mut shown = Vec::new();
    let mut info = aggs::Info { now: req.now, ..Default::default() };
    let failure = Failure::default();
    let near = nearest(snap, req, &failure)?;
    let top = req.from + req.size;
    for (n, ((idx, s), near)) in snap.iter().zip(near).enumerate() {
        let (main, q) = {
            let m = idx.mapping.read();
            let ctx = Ctx::new(idx.fields, &m, s, &req.runtime, req.now, failure.clone());
            let mut q = ctx.parse(&req.query)?;
            if !near.is_empty() {
                let near = near.into_iter().map(|f| Box::new(f) as Box<dyn Query>);
                q = Box::new(BooleanQuery::union(std::iter::once(q).chain(near).collect()));
            }
            let inner = std::mem::take(&mut *ctx.inner.borrow_mut());
            let post = match &req.post_filter {
                Some(f) => Some(sets(&*ctx.parse(f)?, s)?),
                None => None,
            };
            let mut sort = Vec::new();
            for s in &req.sort {
                sort.push(plan_sort(&ctx, s, idx.fields.names)?);
            }
            let after = match &req.after {
                Some(a) => Some(
                    a.iter()
                        .zip(&sort)
                        .map(|(v, p)| v.clone().dated(&p.target))
                        .collect::<Result<Vec<_>>>()?,
                ),
                None => None,
            };
            let plans = aggs::plan(&req.aggs, &ctx, &mut info)?;
            if !req.globals.is_empty() {
                let plans = aggs::plan(&req.globals, &ctx, &mut info)?;
                let all = Main {
                    index: n,
                    ranks: vec![],
                    sort: vec![],
                    top: 0,
                    after: None,
                    aggs: Arc::new(plans),
                    min_score: None,
                    post: None,
                    collapse: None,
                };
                aggs::merge(&mut globals, s.search(&ctx.whole(Box::new(AllQuery)), &all)?.aggs);
            }
            let main = Main {
                index: n,
                ranks: idx.ranks(s)?,
                sort,
                top: if req.size == 0 { 0 } else { top },
                after,
                aggs: Arc::new(plans),
                min_score: req.min_score,
                post,
                collapse: match &req.collapse {
                    Some(f) => match ctx.resolve(f) {
                        t @ (Target::Text(_) | Target::Geo(_) | Target::Vector(..) | Target::Range(..)) => {
                            return perr(format!("cannot collapse on field [{f}] of type {t:?}"))
                        }
                        t => Some(t),
                    },
                    None => None,
                },
            };
            shown.push(Shown::new(&ctx, (idx, s), req, q.box_clone(), inner)?);
            (main, q)
        };
        if req.size == 0 && req.aggs.is_empty() && req.min_score.is_none() && main.post.is_none() {
            out.count += q.count(s)? as u64;
            continue;
        }
        let f = s.search(&q, &main)?;
        out.count += f.count;
        out.hits.extend(f.hits);
        aggs::merge(&mut out.aggs, f.aggs);
    }
    failure.check()?;
    out.hits.sort_by(|a, b| compare(&req.sort, a, b));
    if req.collapse.is_some() {
        let mut seen = std::collections::HashSet::new();
        out.hits.retain(|h| seen.insert(h.group.as_ref().map(|g| g.json().to_string())));
    }
    let max_score = out.hits.iter().filter_map(|h| h.score).reduce(f32::max);
    let mut hits = Vec::new();
    for h in out.hits.iter().skip(req.from).take(req.size) {
        hits.push(render_hit(&shown[h.index], req, h)?);
    }
    let mut aggs = None;
    for (defs, parts, total) in [(&req.aggs, out.aggs, out.count), (&req.globals, globals, 0)] {
        if !defs.is_empty() {
            info.total = total;
            let v = aggs::finish(defs, parts, &info, snap)?;
            aggs.get_or_insert_with(Map::new).extend(v);
        }
    }
    failure.check()?;
    let aggs = aggs.map(Value::Object);
    Ok(Response {
        show: Total::default(),
        took: t0.elapsed().as_millis(),
        total: out.count,
        shards: snap.len(),
        max_score,
        hits,
        aggs,
    })
}

fn render_hit(on: &Shown<'_>, req: &Request, h: &Hit) -> Result<String> {
    let (idx, s) = (on.idx, on.searcher);
    let (id, src) = stored(s, &idx.fields, h.addr)?;
    let score = h.score.map_or("null".into(), |s| json!(s).to_string());
    let mut o = format!("{{\"_index\":{},\"_id\":{},\"_score\":{score}", json!(idx.name), json!(id));
    if req.version || req.seq_no {
        let st = idx.stamp(s, h.addr)?;
        if req.version {
            let _ = write!(o, ",\"_version\":{}", st.version);
        }
        if req.seq_no {
            let _ = write!(o, ",\"_seq_no\":{},\"_primary_term\":1", st.seq);
        }
    }
    let parse = req.highlight.is_some()
        || !req.fields.is_empty()
        || !on.inner.is_empty()
        || req.source.needs_parsing();
    let parsed: Option<Value> = if parse { Some(serde_json::from_str(&src)?) } else { None };
    match (&req.source, &parsed) {
        (SourceFilter::None, _) => {}
        (f, Some(v)) if f.needs_parsing() => {
            let _ = write!(o, ",\"_source\":{}", f.apply(v));
        }
        _ => {
            let _ = write!(o, ",\"_source\":{src}");
        }
    }
    let mut fields = Map::new();
    if let (Some(v), false) = (&parsed, req.fields.is_empty()) {
        on.fields(v, &req.fields.iter().collect::<Vec<_>>(), &mut fields);
    }
    on.computed(h, &req.fields, &mut fields)?;
    if let (Some(f), Some(g)) = (&req.collapse, h.group.as_ref().filter(|g| !matches!(g, SortVal::Null))) {
        fields.entry(f.as_str()).or_insert_with(|| json!([g.json()]));
    }
    if !fields.is_empty() {
        let _ = write!(o, ",\"fields\":{}", Value::Object(fields));
    }
    if let Some(v) = &parsed {
        if let Some(hl) = &req.highlight {
            let m = hl.run(&*on.query, idx, v);
            if !m.is_empty() {
                let _ = write!(o, ",\"highlight\":{}", Value::Object(m));
            }
        }
        if !on.inner.is_empty() {
            let r = on.searcher.segment_reader(h.addr.segment_ord);
            let first = Level::open(r, idx.fields.names, None)?.start(h.addr.doc_id);
            let _ = write!(o, ",\"inner_hits\":{}", on.inner_hits(h, first, (h.addr.doc_id, &id, v))?);
        }
    }
    if req.explicit_sort {
        let _ = write!(o, ",\"sort\":{}", req.shown_sort(h));
    }
    o.push('}');
    Ok(o)
}

/// Renders the hits of a request that is part of another one: `top_hits`.
pub struct Renderer<'a> {
    request: Arc<Request>,
    shown: Vec<Shown<'a>>,
    failure: Failure,
}

impl<'a> Renderer<'a> {
    pub fn new(snap: &'a Snapshot, request: Arc<Request>, now: i64) -> Result<Renderer<'a>> {
        let failure = Failure::default();
        let mut shown = Vec::new();
        for (idx, s) in snap {
            let m = idx.mapping.read();
            let ctx = Ctx::new(idx.fields, &m, s, &request.runtime, now, failure.clone());
            shown.push(Shown::new(&ctx, (idx, s), &request, Box::new(AllQuery), vec![])?);
        }
        Ok(Renderer { request, shown, failure })
    }

    pub fn render(&self, hits: impl Iterator<Item = Hit>) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        for h in hits {
            let on = &self.shown[h.index];
            out.push(match on.nested(&self.request, &h)? {
                Some(v) => v,
                None => serde_json::from_str(&render_hit(on, &self.request, &h)?)?,
            });
        }
        self.failure.check()?;
        Ok(out)
    }
}

impl<'a> Shown<'a> {
    fn new(
        ctx: &Ctx<'_>,
        (idx, searcher): (&'a Idx, &'a Searcher),
        req: &Request,
        query: Box<dyn Query>,
        inner: Vec<Inner>,
    ) -> Result<Shown<'a>> {
        let names = ctx.mapping.runtime.values().chain(&req.runtime);
        let wanted = names.filter(|r| req.fields.iter().any(|w| glob(&w.name, &r.name)));
        let computed: BTreeMap<_, _> = wanted
            .filter_map(|r| match ctx.resolve(&r.name) {
                Target::Runtime(b) => Some((r.name.clone(), b)),
                _ => None,
            })
            .collect();
        let mut objects = Vec::new();
        for i in inner {
            let ctx = ctx.inside(Some(i.path.clone()));
            let sort = i.request.plan_sort(&ctx)?;
            let shown = Shown::new(&ctx, (idx, searcher), &i.request, i.query, i.inner)?;
            objects.push(Objects { name: i.name, path: i.path, request: i.request, sort, shown });
        }
        Ok(Shown {
            idx,
            searcher,
            mapping: if req.fields.is_empty() { Mapping::default() } else { ctx.mapping.clone() },
            query,
            inner: objects,
            computed: computed.into_iter().collect(),
            scripts: req.script_fields.clone(),
            env: (!req.script_fields.is_empty()).then(|| ctx.env()),
            open: RefCell::default(),
        })
    }

    /// A hit that is an object in a `nested` field.
    fn nested(&self, req: &Request, h: &Hit) -> Result<Option<Value>> {
        let m = self.idx.mapping.read();
        if !m.has_nested() {
            return Ok(None);
        }
        let (r, d) = (self.searcher.segment_reader(h.addr.segment_ord), h.addr.doc_id);
        let whole = Level::open(r, self.idx.fields.names, None)?;
        let Some(root) = whole.around(d, r.max_doc()).filter(|root| *root != d) else { return Ok(None) };
        let (id, src) = stored(self.searcher, &self.idx.fields, DocAddress::new(h.addr.segment_ord, root))?;
        for path in m.nested_paths() {
            if Level::open(r, self.idx.fields.names, Some(&path))?.contains(d) {
                let mut o = self.object_hit(req, h, &path, (root, &id, &serde_json::from_str(&src)?))?;
                o["sort"] = req.shown_sort(h);
                return Ok(Some(o));
            }
        }
        Ok(None)
    }

    /// Where an object is in its document, whose objects start at `first`, and the object.
    fn object(
        &self,
        r: &SegmentReader,
        around: &[String],
        first: DocId,
        root: DocId,
        d: DocId,
        source: Value,
    ) -> Result<(Value, Value)> {
        let (mut start, mut v, mut at) = (first, source, String::new());
        let mut steps = Vec::new();
        for p in around {
            let l = Level::open(r, self.idx.fields.names, Some(p))?;
            let own = l.around(d, root).unwrap_or(d);
            let offset = (start..own).filter(|x| l.contains(*x)).count();
            start = (start..own).rev().find(|x| l.contains(*x)).map_or(start, |x| x + 1);
            let key = p[at.len()..].trim_start_matches('.').to_string();
            v = object_at(&v, &key, offset);
            steps.push((key, offset));
            at.clone_from(p);
        }
        let mut nested = Value::Null;
        for (k, n) in steps.into_iter().rev() {
            let mut o = json!({"field": k, "offset": n});
            if !nested.is_null() {
                o["_nested"] = nested;
            }
            nested = o;
        }
        Ok((nested, v))
    }

    /// Values of the source under the names of the fields they went to, as the `fields` option
    /// shows them.
    fn fields(&self, v: &Value, wanted: &[&Wanted], out: &mut Map<String, Value>) {
        self.fields_at(v, "", wanted, out);
    }

    fn fields_at(&self, v: &Value, path: &str, wanted: &[&Wanted], out: &mut Map<String, Value>) {
        let mut found: Vec<(String, Value)> = Vec::new();
        self.collect(v, path, wanted, &mut found);
        for (p, v) in found {
            out.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().push(v);
        }
        for (name, l) in out.iter_mut() {
            // Columns have their values in order.
            if let (Some(l), true) =
                (l.as_array_mut(), wanted.iter().any(|w| w.column && glob(&w.name, name)))
            {
                l.sort_by(|a, b| match (a.as_f64(), b.as_f64()) {
                    (Some(a), Some(b)) => a.total_cmp(&b),
                    _ => a.as_str().cmp(&b.as_str()),
                });
                if l.first().is_some_and(Value::is_string) {
                    l.dedup();
                }
            }
        }
    }

    fn collect(&self, v: &Value, path: &str, wanted: &[&Wanted], out: &mut Vec<(String, Value)>) {
        let m = &self.mapping;
        let whole = matches!(
            m.fields.get(path),
            Some(
                FieldType::GeoPoint
                    | FieldType::Vector(_)
                    | FieldType::Flattened
                    | FieldType::Range(_)
                    | FieldType::Disabled
            )
        );
        match v {
            Value::Null => {}
            Value::Object(o) if !whole => {
                if m.is_nested(path) {
                    let mut inner = Vec::new();
                    for (k, v) in o {
                        self.collect(v, &format!("{path}.{k}"), wanted, &mut inner);
                    }
                    let mut obj = Map::new();
                    for (p, v) in inner {
                        let p = p[path.len() + 1..].to_string();
                        obj.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().push(v);
                    }
                    if !obj.is_empty() {
                        out.push((path.to_string(), Value::Object(obj)));
                    }
                    return;
                }
                for (k, v) in o {
                    let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                    self.collect(v, &p, wanted, out);
                }
            }
            Value::Array(a) if !whole || a.iter().any(Value::is_object) => {
                a.iter().for_each(|v| self.collect(v, path, wanted, out));
            }
            v => {
                let ty = m.fields.get(path);
                let mut names = vec![(path.to_string(), ty)];
                names.extend(m.copies(path).map(|s| (s.clone(), m.fields.get(s))));
                if matches!(ty, Some(FieldType::Text { keyword: Some(max) }) if v.as_str().is_none_or(|s| s.len() <= *max))
                {
                    names.push((format!("{path}.keyword"), ty));
                }
                names.extend(m.sub_fields(path).map(|s| (s.clone(), m.fields.get(s))));
                names.extend(m.aliases().filter(|(_, to)| *to == path).map(|(a, _)| (a.clone(), ty)));
                for (name, ty) in names {
                    let Some(w) = wanted.iter().find(|w| glob(&w.name, &name)) else { continue };
                    if ty.is_none() && !w.unmapped && w.name.contains('*') {
                        continue;
                    }
                    let shown = match ty {
                        Some(FieldType::Disabled) if !w.unmapped => continue,
                        Some(FieldType::Date) => {
                            let ms = match v {
                                Value::Number(n) => {
                                    n.as_i64().map(|n| if m.in_seconds(path) { n * 1000 } else { n })
                                }
                                v => v.as_str().and_then(dates::parse_date),
                            };
                            ms.map_or_else(
                                || v.clone(),
                                |ms| {
                                    dates::format_as(
                                        ms,
                                        w.format.as_deref().unwrap_or("strict_date_optional_time"),
                                    )
                                },
                            )
                        }
                        Some(FieldType::Range(Span::Date)) if v.is_object() => {
                            let f = w.format.as_deref().unwrap_or("strict_date_optional_time");
                            let end = |v: &Value| match v {
                                Value::Number(n) => n.as_i64(),
                                v => v.as_str().and_then(dates::parse_date),
                            };
                            let ends = v.as_object().into_iter().flatten();
                            ends.map(|(k, v)| {
                                (k.clone(), end(v).map_or(v.clone(), |ms| dates::format_as(ms, f)))
                            })
                            .collect::<Map<_, _>>()
                            .into()
                        }
                        Some(FieldType::Vector(_)) if v.is_array() => {
                            out.extend(v.as_array().into_iter().flatten().map(|x| (name.clone(), x.clone())));
                            continue;
                        }
                        Some(FieldType::GeoPoint) => {
                            for (lat, lon) in geo::points(v).unwrap_or_default() {
                                out.push((name.clone(), json!({"type": "Point", "coordinates": [lon, lat]})));
                            }
                            continue;
                        }
                        Some(FieldType::Text { .. } | FieldType::Keyword { .. }) if !v.is_string() => {
                            json!(v.to_string())
                        }
                        Some(FieldType::Ip) => {
                            match v.as_str().and_then(|s| s.parse::<std::net::IpAddr>().ok()) {
                                Some(ip) => json!(ip.to_string()),
                                None => v.clone(),
                            }
                        }
                        Some(FieldType::Long) => {
                            let n = v.as_str().and_then(|s| s.trim().parse::<i64>().ok());
                            n.map_or_else(|| v.clone(), |n| json!(n))
                        }
                        Some(FieldType::Double) => {
                            let n = v.as_str().and_then(|s| s.trim().parse::<f64>().ok());
                            n.map_or_else(|| v.clone(), |n| json!(n))
                        }
                        _ => v.clone(),
                    };
                    out.push((name, shown));
                }
            }
        }
    }

    /// Runtime fields and `script_fields`.
    fn computed(&self, h: &Hit, wanted: &[Wanted], out: &mut Map<String, Value>) -> Result<()> {
        if self.computed.is_empty() && self.scripts.is_empty() {
            return Ok(());
        }
        let mut open = self.open.borrow_mut();
        if let Entry::Vacant(e) = open.entry(h.addr.segment_ord) {
            let r = self.searcher.segment_reader(h.addr.segment_ord);
            let mut cols = Vec::new();
            for (_, b) in &self.computed {
                cols.push(Col::open(r, &Target::Runtime(b.clone()))?);
            }
            let hosts = self
                .env
                .iter()
                .flat_map(|e| self.scripts.iter().map(|(_, p)| DocHost::new(e.clone(), r, Some(p))));
            e.insert((cols, hosts.collect()));
        }
        let (cols, hosts) = &open[&h.addr.segment_ord];
        for ((name, b), c) in self.computed.iter().zip(cols) {
            let mut l = Vec::new();
            c.each_number(&[h.addr.doc_id], |_, raw| {
                let f = wanted.iter().find(|w| glob(&w.name, name)).and_then(|w| w.format.as_deref());
                l.push(match (b.ty, f) {
                    (Type::Date, Some(f)) => dates::format_as(raw as i64, f),
                    _ => docs::show(b.ty, raw, c),
                });
            });
            if l.is_empty() {
                out.shift_remove(name);
            } else {
                out.insert(name.clone(), Value::Array(l));
            }
        }
        for ((name, _), host) in self.scripts.iter().zip(hosts) {
            host.score.set(h.score.unwrap_or(0.0).into());
            if let Some(v) = host.run(h.addr.doc_id) {
                out.insert(name.clone(), docs::shown(&v));
            }
        }
        Ok(())
    }

    /// An object of a `nested` field, in the document `whole`: its number, id and source.
    fn object_hit(&self, req: &Request, h: &Hit, path: &str, whole: (DocId, &str, &Value)) -> Result<Value> {
        let (root, id, source) = whole;
        let r = self.searcher.segment_reader(h.addr.segment_ord);
        let names = self.idx.fields.names;
        // How to get to the object: through which nested fields, and which one of each.
        let around = [self.idx.mapping.read().nested_around(path), vec![path.to_string()]].concat();
        let first = Level::open(r, names, None)?.start(root);
        let (nested, v) = self.object(r, &around, first, root, h.addr.doc_id, source.clone())?;
        let mut o = json!({"_index": self.idx.name, "_id": id, "_nested": nested, "_score": h.score});
        if req.source != SourceFilter::None {
            o["_source"] = req.source.within(path, &v);
        }
        let mut fields = Map::new();
        if !req.fields.is_empty() {
            let (columns, others): (Vec<&Wanted>, Vec<&Wanted>) = req.fields.iter().partition(|w| w.column);
            self.fields_at(&v, path, &others, &mut fields);
            for (k, v) in v.as_object().into_iter().flatten() {
                let mut own = Map::new();
                self.fields_at(v, &format!("{path}.{k}"), &columns, &mut own);
                fields.extend(own);
            }
        }
        self.computed(h, &req.fields, &mut fields)?;
        if !fields.is_empty() {
            o["fields"] = Value::Object(fields);
        }
        if let Some(hl) = &req.highlight {
            let whole = path.rsplit('.').fold(v.clone(), |v, k| json!({ k: v }));
            let m = hl.run(&*self.query, self.idx, &whole);
            if !m.is_empty() {
                o["highlight"] = Value::Object(m);
            }
        }
        if !self.inner.is_empty() {
            let start = Level::open(r, names, Some(path))?.start(h.addr.doc_id).max(first);
            o["inner_hits"] = self.inner_hits(h, start, whole)?;
        }
        Ok(o)
    }

    /// The objects of `nested` fields, among those from `first` on, that made something match.
    fn inner_hits(&self, h: &Hit, first: DocId, whole: (DocId, &str, &Value)) -> Result<Value> {
        let r = self.searcher.segment_reader(h.addr.segment_ord);
        let mut out = Map::new();
        for i in &self.inner {
            let level = Level::open(r, self.idx.fields.names, Some(&i.path))?;
            let w = i.shown.query.weight(EnableScoring::enabled_from_searcher(self.searcher))?;
            let mut s = w.scorer(r, 1.0)?;
            let (mut docs, mut scores) = (vec![], vec![]);
            let mut d = if s.doc() < first { s.seek(first) } else { s.doc() };
            while d != TERMINATED && d < h.addr.doc_id {
                if level.contains(d) {
                    docs.push(d);
                    scores.push(s.score());
                }
                d = s.advance();
            }
            let sort =
                open_sort(&i.sort, At { index: h.index, segment: h.addr.segment_ord, rank: h.rank }, r)?;
            let (mut found, mut keys) = (vec![], vec![]);
            for (docs, scores) in docs.chunks(64).zip(scores.chunks(64)) {
                rank(&sort, docs, scores, &mut keys);
                found.extend(keys.iter().copied().zip(docs.iter().copied()));
            }
            found.sort_unstable();
            let max = scores.iter().copied().reduce(f32::max);
            let max = max.filter(|_| i.request.sorts_by_score() && i.request.size > 0);
            let mut hits = Vec::new();
            for (k, d) in found.iter().skip(i.request.from).take(i.request.size) {
                let (sort, score) = sort_values(&sort, *k);
                let addr = DocAddress::new(h.addr.segment_ord, *d);
                let h = Hit { index: h.index, rank: h.rank, addr, score, sort, group: None, extra: vec![] };
                let mut v = i.shown.object_hit(&i.request, &h, &i.path, whole)?;
                if i.request.explicit_sort {
                    v["sort"] = i.request.shown_sort(&h);
                }
                hits.push(v);
            }
            let total = json!({"value": found.len(), "relation": "eq"});
            out.insert(i.name.clone(), json!({"hits": {"total": total, "max_score": max, "hits": hits}}));
        }
        Ok(Value::Object(out))
    }
}

/// The nth object at a path, counting those in lists of lists.
fn object_at(v: &Value, path: &str, n: usize) -> Value {
    fn visit<'a>(v: &'a Value, path: &[&str], left: &mut usize) -> Option<&'a Value> {
        match (v, path) {
            (Value::Array(a), _) => a.iter().find_map(|v| visit(v, path, left)),
            (Value::Object(_), []) if *left == 0 => Some(v),
            (Value::Object(_), []) => {
                *left -= 1;
                None
            }
            (Value::Object(o), _) => (1..=path.len())
                .find_map(|i| Some((o.get(&path[..i].join("."))?, i)))
                .and_then(|(v, i)| visit(v, &path[i..], left)),
            _ => None,
        }
    }
    let mut left = n;
    visit(v, &path.split('.').collect::<Vec<_>>(), &mut left).cloned().unwrap_or(Value::Null)
}

/// Every match in the requested order, for the scroll API: no window limit.
pub fn all_matches(snap: &Snapshot, req: &Request, limit: usize) -> Result<Vec<(usize, DocAddress)>> {
    let mut hits = Vec::new();
    let failure = Failure::default();
    for (n, (idx, s)) in snap.iter().enumerate() {
        let (q, sort) = {
            let m = idx.mapping.read();
            let ctx = Ctx::new(idx.fields, &m, s, &req.runtime, req.now, failure.clone());
            let sort =
                req.sort.iter().map(|s| plan_sort(&ctx, s, idx.fields.names)).collect::<Result<_>>()?;
            (ctx.parse(&req.query)?, sort)
        };
        let c = Main {
            index: n,
            ranks: idx.ranks(s)?,
            sort,
            top: limit + 1,
            after: None,
            aggs: Arc::new(vec![]),
            min_score: None,
            post: None,
            collapse: None,
        };
        hits.extend(s.search(&q, &c)?.hits);
        if hits.len() > limit {
            let m = format!("scroll is limited to {limit} documents, narrow the query or use search_after");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
    }
    failure.check()?;
    hits.sort_by(|a, b| compare(&req.sort, a, b));
    Ok(hits.into_iter().map(|h| (h.index, h.addr)).collect())
}

/// Renders documents found by [`all_matches`].
pub fn fetch(snap: &Snapshot, addrs: &[(usize, DocAddress)], total: u64) -> Result<Response> {
    let t0 = Instant::now();
    let mut hits = Vec::new();
    for (i, a) in addrs {
        let (idx, s) = &snap[*i];
        let (id, src) = stored(s, &idx.fields, *a)?;
        hits.push(format!(
            "{{\"_index\":{},\"_id\":{},\"_score\":null,\"_source\":{src}}}",
            json!(idx.name),
            json!(id)
        ));
    }
    Ok(Response {
        show: Total::default(),
        took: t0.elapsed().as_millis(),
        total,
        shards: snap.len(),
        max_score: None,
        hits,
        aggs: None,
    })
}

/// The `_source` option of searches and gets.
#[derive(Clone, Debug, PartialEq)]
pub enum SourceFilter {
    All,
    None,
    Some { includes: Vec<String>, excludes: Vec<String> },
}

impl SourceFilter {
    pub fn parse(v: Option<&Value>) -> SourceFilter {
        let list = |v: Option<&Value>| match v {
            Some(Value::String(s)) => s.split(',').map(str::to_string).collect(),
            Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            _ => vec![],
        };
        match v {
            Some(Value::Bool(false)) => SourceFilter::None,
            Some(Value::String(s)) if s == "false" => SourceFilter::None,
            Some(Value::String(s)) if s == "true" => SourceFilter::All,
            Some(v @ (Value::String(_) | Value::Array(_))) => {
                SourceFilter::Some { includes: list(Some(v)), excludes: vec![] }
            }
            Some(Value::Object(o)) => SourceFilter::Some {
                includes: list(o.get("includes").or_else(|| o.get("include"))),
                excludes: list(o.get("excludes").or_else(|| o.get("exclude"))),
            },
            _ => SourceFilter::All,
        }
    }

    pub fn needs_parsing(&self) -> bool {
        matches!(self, SourceFilter::Some { .. })
    }

    pub fn apply(&self, v: &Value) -> Value {
        self.within("", v)
    }

    /// The same for an object found at a path.
    fn within(&self, path: &str, v: &Value) -> Value {
        match self {
            SourceFilter::Some { includes, excludes } => {
                prune(v, path, includes, excludes, includes.is_empty()).unwrap_or_else(|| json!({}))
            }
            _ => v.clone(),
        }
    }
}

fn prune(v: &Value, path: &str, inc: &[String], exc: &[String], kept: bool) -> Option<Value> {
    match v {
        Value::Object(o) => {
            let mut out = Map::new();
            for (k, v) in o {
                let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                if exc.iter().any(|e| glob(e, &p)) {
                    continue;
                }
                let kept = kept || inc.iter().any(|i| glob(i, &p));
                if let Some(v) = prune(v, &p, inc, exc, kept) {
                    out.insert(k.clone(), v);
                }
            }
            (kept || !out.is_empty()).then_some(Value::Object(out))
        }
        Value::Array(a) if a.iter().any(Value::is_object) => {
            let l: Vec<Value> = a.iter().filter_map(|v| prune(v, path, inc, exc, kept)).collect();
            (kept || !l.is_empty()).then_some(Value::Array(l))
        }
        v => kept.then(|| v.clone()),
    }
}

/// Visits all values of a document with their dotted path.
fn flat(v: &Value, path: &str, f: &mut impl FnMut(&str, &Value)) {
    match v {
        Value::Object(o) => {
            for (k, v) in o {
                if path.is_empty() {
                    flat(v, k, f)
                } else {
                    flat(v, &format!("{path}.{k}"), f)
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|v| flat(v, path, f)),
        Value::Null => {}
        v => f(path, v),
    }
}

struct Highlight {
    fields: Vec<String>,
    pre: String,
    post: String,
    size: usize,
    count: usize,
}

impl Highlight {
    fn parse(v: &Value) -> Option<Highlight> {
        let tag =
            |k: &str, d: &str| v.get(k).and_then(|t| t.get(0).or(Some(t))?.as_str()).unwrap_or(d).to_string();
        let num = |k: &str, d: u64| v.get(k).and_then(Value::as_u64).unwrap_or(d) as usize;
        let fields = match v.get("fields")? {
            Value::Object(o) => o.keys().cloned().collect(),
            Value::Array(a) => {
                a.iter().filter_map(Value::as_object).flat_map(|o| o.keys().cloned()).collect()
            }
            _ => vec![],
        };
        Some(Highlight {
            fields,
            pre: tag("pre_tags", "<em>"),
            post: tag("post_tags", "</em>"),
            size: num("fragment_size", 100),
            count: num("number_of_fragments", 5),
        })
    }

    fn run(&self, q: &dyn Query, idx: &Idx, doc: &Value) -> Map<String, Value> {
        let mut words: Vec<(String, String)> = Vec::new(); // (path, word)
        q.query_terms(&mut |t, _| {
            if t.field() == idx.fields.text || t.field() == idx.fields.keyword {
                if let (Some(p), Some(w)) = (t.get_json_path(), term_word(t)) {
                    words.push((p.replace('\u{1}', "."), w.to_lowercase()));
                }
            }
        });
        let mut out = Map::new();
        flat(doc, "", &mut |p, v| {
            if !self.fields.iter().any(|f| glob(f.strip_suffix(".keyword").unwrap_or(f), p)) {
                return;
            }
            let Some(text) = v.as_str() else { return };
            let mut spans: Vec<(usize, usize)> = Vec::new();
            if words.iter().any(|(q, w)| q == p && *w == text.to_lowercase()) {
                spans.push((0, text.len()));
            } else {
                let mut a = analyzer();
                let mut st = a.token_stream(text);
                while st.advance() {
                    let t = st.token();
                    if words.iter().any(|(q, w)| q == p && *w == t.text) {
                        spans.push((t.offset_from, t.offset_to));
                    }
                }
            }
            let frags = self.fragments(text, &spans);
            if !frags.is_empty() {
                out.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().extend(frags);
            }
        });
        out
    }

    fn fragments(&self, text: &str, spans: &[(usize, usize)]) -> Vec<Value> {
        let mut out = Vec::new();
        let mut i = 0;
        let whole = self.count == 0;
        while i < spans.len() && (whole || out.len() < self.count) {
            let edge = |mut p: usize| {
                p = p.min(text.len());
                while !text.is_char_boundary(p) {
                    p -= 1;
                }
                p
            };
            let start = if whole || text.len() <= self.size {
                0
            } else {
                edge(spans[i].0.saturating_sub(self.size / 4))
            };
            let end = if whole { text.len() } else { edge((start + self.size).max(spans[i].1)) };
            let (mut s, mut pos) = (String::new(), start);
            while i < spans.len() && spans[i].1 <= end {
                let (a, b) = spans[i];
                let _ = write!(s, "{}{}{}{}", &text[pos..a], self.pre, &text[a..b], self.post);
                pos = b;
                i += 1;
            }
            s.push_str(&text[pos..end]);
            out.push(json!(s));
            // A span cut by the end of the fragment starts the next one.
        }
        out
    }
}
