//! Running a search body over a set of indices.

use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BinaryHeap};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::StrColumn;
use tantivy::query::{AllQuery, EnableScoring, Occur, Query, TermQuery};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocId, Score, Searcher, SeekDangerResult, SegmentOrdinal, SegmentReader};

use crate::aggs::{self, Key, Partial, Plan, Run};
use crate::asked::{self, Asked, Of};
use crate::columns::{self, Col, Numeric};
use crate::dates::{self, Fine, Zone};
use crate::docs::{self, Bound, DocHost, Failure, Program, Runtime, Type};
use crate::error::{token, EsError};
use crate::fields::{self, Num};
use crate::formats::Format;
use crate::geo;
use crate::halt::{self, Halt};
use crate::highlight::{self, Highlight};
use crate::lazy::{self, Sift, Sifted};
use crate::mapping::{FieldType, Mapping, Span, Target, IGNORED};
use crate::profile::{self, Collected, Fetched, Gauge, Lap, Phase, Sheet, Sheets};
use crate::query::percolate::Asking;
use crate::query::slice::{self, Slice};
use crate::query::why::{self, Why};
use crate::query::{self, term_word, Ctx, Inner, Inside, Kin, KNN};
use crate::remote::Clusters;
use crate::room::{Room, Taken};
use crate::scan::{self, Level, Numbers};
use crate::score::{Boosted, Q};
use crate::shards::read::{Far, Row, Visit};
use crate::storage::{analyzer, glob, ranks, setting, stored, Doc, Engine, Idx, Routes};
use crate::table;
use crate::version::{self, Version};

mod collapse;
mod named;
pub mod partial;
mod rescore;
pub mod retrieve;
pub mod scroll;
mod suggest;
pub mod values;
pub mod vectors;
pub mod whole;

use collapse::Collapse;
pub use named::SCORES as NAMED_SCORES;
use named::{Named, Names};
use partial::Broken;
use rescore::Rescore;
use retrieve::{Fusion, Known};
use scroll::{Edge, EDGE};
pub use suggest::Got;
use suggest::{Suggest, Suggested};
use values::{Wanted, Whence, IGNORED_VALUES};

/// Same default as `index.max_result_window`.
pub const MAX_WINDOW: usize = 10_000;
const MAX_SORT: usize = 4;

/// An index, or a part of one.
pub struct Place {
    /// Its number. What is sorted alike comes in the order of these.
    pub at: usize,
    pub idx: Arc<Idx>,
    pub searcher: Searcher,
    /// What has the documents of a divided index, which itself has none.
    part: Option<Arc<Idx>>,
    /// Which part of the index it is.
    number: usize,
}

impl Place {
    pub fn data(&self) -> &Idx {
        self.part.as_ref().unwrap_or(&self.idx)
    }

    /// Reads a document by id, including writes that are not searchable yet.
    pub fn get(&self, id: &str) -> Result<Option<Doc>> {
        let Some(part) = &self.part else { return self.idx.get(id) };
        // The part does not know what is hidden.
        let shown = |d: Doc| Doc { source: self.idx.mapping.read().source_seen(d.source), ..d };
        Ok(part.get(id)?.map(shown))
    }

    pub fn row(&self, a: DocAddress) -> Result<Row> {
        let ((id, source), st) =
            (stored(&self.searcher, &self.idx.mapping.read(), a)?, self.data().stamp(&self.searcher, a)?);
        let routing = self.data().routing(&self.searcher, a)?;
        Ok(Row { id, source, seq: st.seq, version: st.version, routing })
    }
}

/// The indices a search runs on, frozen at one point in time.
#[derive(Default)]
pub struct Snapshot {
    /// What is on this node. Divided indices are among them, because what a request asks for
    /// depends on their fields.
    here: Vec<Place>,
    /// The name of each index, and the number after its last place.
    names: Vec<(String, usize)>,
    /// The parts of divided indices.
    far: Option<Far>,
    /// What this server is called.
    node: String,
    /// For the hits that are shown.
    room: Arc<Room>,
    /// Whether it can go on without indices that cannot do what is asked.
    lenient: bool,
}

impl Snapshot {
    /// Says on a sheet where it is from.
    fn sign(&self, p: &Place, mut s: Sheet) -> Sheet {
        (s.node, s.shard) = (self.node.clone(), p.number);
        s
    }

    /// The names of the indices.
    pub fn indices(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(|n| n.0.as_str())
    }
}

/// The indices as they are now. Of those that are divided, only the parts that `routes` ask for.
pub fn snapshot(e: &Engine, indices: Vec<Arc<Idx>>, routes: &Routes) -> Result<Snapshot> {
    let mut s = Snapshot::on(e);
    let (mut divided, mut end) = (Vec::new(), 0);
    let mut foreign = Vec::new();
    for i in indices {
        let at = end;
        end += match (i.groups(), &i.abroad) {
            (_, Some(a)) => {
                foreign.push((at, i.clone()));
                a.places
            }
            (Some(g), _) => {
                let parts = routes.parts(&i);
                let n = parts.as_ref().map_or(g.len(), |p| p.len());
                divided.push((at, i.clone(), parts));
                n
            }
            (None, None) => 1,
        };
        s.names.push((i.name.clone(), end));
        s.here.push(Place { at, searcher: i.searcher()?, idx: i, part: None, number: 0 });
    }
    if !divided.is_empty() {
        s.far = Some(Far::new(e, &divided)?);
    }
    if !foreign.is_empty() {
        s.far.get_or_insert_with(Far::empty).abroad(&foreign);
    }
    Ok(s)
}

impl Snapshot {
    /// What is on this node, without the indices that these limits leave out.
    fn asked<'a, 'o>(&'a self, only: Option<&'o Value>) -> impl Iterator<Item = &'a Place> + use<'a, 'o> {
        self.here.iter().filter(move |p| !query::is_left_out(only, &p.idx.name))
    }

    /// Without any index.
    pub fn on(e: &Engine) -> Snapshot {
        let lenient = e.cluster().is_none_or(|c| c.may_leave_out());
        Snapshot { node: e.node_id(), room: e.room.clone(), lenient, ..Snapshot::default() }
    }

    /// Adds a part of an index on this node, with its number and which part it is.
    pub fn add(&mut self, (at, number): (usize, usize), idx: Arc<Idx>, part: Arc<Idx>, searcher: Searcher) {
        self.here.push(Place { at, idx, searcher, part: Some(part), number });
    }

    /// Everything on this node.
    pub fn here(&self) -> &[Place] {
        &self.here
    }

    pub fn place(&self, at: usize) -> Option<&Place> {
        self.here.iter().find(|p| p.at == at)
    }

    /// How many places there are.
    pub fn len(&self) -> usize {
        self.names.last().map_or(0, |n| n.1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether other groups have to be asked about a place.
    pub fn is_far(&self, at: usize) -> bool {
        self.far.as_ref().is_some_and(|f| f.has(at))
    }

    /// Stays as it is on other nodes too, as long as it is used at least this often.
    pub fn keep(&mut self, ttl: Duration) -> Result<()> {
        self.far.as_mut().map_or(Ok(()), |f| f.keep(ttl))
    }

    /// Says how often it is used from now on, for one that is kept.
    pub fn last(&self, ttl: Duration) {
        self.far.iter().for_each(|f| f.last(ttl));
    }

    /// The number after the last place.
    pub fn places(&self) -> usize {
        self.names.last().map_or(0, |n| n.1)
    }

    /// The other nodes can forget about it.
    pub fn close(&self) {
        self.far.iter().for_each(Far::close);
    }

    /// Runs the first steps of a plan everywhere.
    pub fn tables(&self, plan: &table::plan::Plan, q: &Value) -> Result<Vec<table::read::Part>> {
        let here = || table::read::find(self, plan, q);
        let Some(far) = &self.far else { return Ok(vec![here()?]) };
        let mut v = far.visit();
        let halt = halt::own();
        let (here, far) = std::thread::scope(|s| {
            let far = s.spawn(|| halt::during(&halt, || v.table(plan, q)));
            (here(), far.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
        });
        let mut l = vec![here?];
        l.extend(far?);
        Ok(l)
    }

    fn index_of(&self, at: usize) -> usize {
        self.names.partition_point(|n| n.1 <= at)
    }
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
    /// What documents without a value are sorted as, if not first or last.
    missing: Option<Value>,
    /// What the field would hold where there is none.
    unmapped: Type,
    /// Of several values, what counts. Otherwise it is the one that sorts first.
    mode: Option<Mode>,
    /// What the numbers of the field are taken as, if not as what they are.
    numeric: Option<Numeric>,
    /// What those of an index without the field would be, where `unmapped` does not say it all.
    like: Option<Of>,
    format: Option<Format>,
    nested: Option<Value>,
    script: Option<(Program, Type)>,
    /// Whether the script computes versions, which have their own order.
    versions: bool,
}

impl Sort {
    fn by(by: SortBy, desc: bool) -> Sort {
        Sort {
            by,
            desc,
            missing_first: false,
            missing: None,
            unmapped: Type::Text,
            mode: None,
            numeric: None,
            like: None,
            format: None,
            nested: None,
            script: None,
            versions: false,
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

    /// The same for whole numbers, which are only rounded where that is needed, and then upwards.
    fn of_whole(self, l: &mut [i128]) -> i128 {
        let round = |f: f64| (f + 0.5).floor() as i128;
        let (n, sum) = (l.len(), l.iter().sum::<i128>());
        match self {
            Mode::Sum => sum,
            Mode::Median => {
                l.sort_unstable();
                match n % 2 {
                    1 => l[n / 2],
                    _ => round((l[n / 2 - 1] as f64 + l[n / 2] as f64) / 2.0),
                }
            }
            _ if n == 1 => sum,
            _ => round(sum as f64 / n as f64),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SortVal {
    Null,
    I(i64),
    F(f64),
    S(String),
    /// Whole numbers that are too large for the others.
    U(u64),
    /// Addresses, which are not in the order of their texts.
    Ip(u128),
    Version(Version),
    /// A date down to the nanosecond. Nodes of before version 0.27 do not know these, and have no indices with them.
    T(Fine),
}

impl From<Key> for SortVal {
    fn from(k: Key) -> SortVal {
        match k {
            Key::Null | Key::Many(_) => SortVal::Null,
            Key::I(i) => SortVal::I(i),
            Key::U(u) => SortVal::U(u),
            Key::F(f) => SortVal::F(f64::from_bits(f)),
            Key::Bool(b) => SortVal::I(b.into()),
            Key::S(s) => SortVal::S(s),
            Key::Ip(n) => SortVal::Ip(n),
            Key::Version(v) => SortVal::Version(v),
        }
    }
}

impl SortPlan {
    /// A value in the form that the column has.
    /// In an index from before version 0.27, those of a `date_nanos` are milliseconds, but others see nanoseconds.
    fn form(&self, ctx: &Ctx<'_>, k: Key, number: bool) -> SortVal {
        match k {
            Key::I(ns) if self.of == Of::Nanos => SortVal::T(Fine::of(ns)),
            Key::I(ns) if number && ns != i64::MAX && self.coarse(ctx) => SortVal::I(Fine::of(ns).ms),
            k => k.into(),
        }
    }

    fn asked<'a>(&'a self, ctx: &'a Ctx<'_>) -> Asked<'a> {
        let mut asked = Asked::new(ctx, &self.target, self.sort.unmapped, self.sort.format.as_ref());
        asked.of = self.of;
        asked
    }

    fn coarse(&self, ctx: &Ctx<'_>) -> bool {
        self.of == Of::Date && self.sort.numeric.is_none() && ctx.rules(&self.target).nanos
    }

    /// Where the next page begins, in the form that the column has.
    fn next(&self, ctx: &Ctx<'_>, v: &Value) -> Result<SortVal> {
        let bad = |m: String| {
            let name = match &self.sort.by {
                SortBy::Field(f) | SortBy::Distance(f, ..) | SortBy::Script(f) => f,
                SortBy::Score => "_score",
                SortBy::Doc => "_doc",
            };
            let m = format!("Failed to parse search_after value for field [{name}]: {m}");
            EsError::bad("illegal_argument_exception", m)
        };
        let number = || fields::java_double(&fields::text(v)).ok_or_else(|| bad(format!("[{v}]")));
        Ok(match &self.sort.by {
            _ if v.is_null() => SortVal::Null,
            // As exact as scores are, or one that was shown would not be found again.
            SortBy::Score => SortVal::F(f64::from(number()? as f32)),
            SortBy::Distance(..) => SortVal::F(number()?),
            SortBy::Doc => SortVal::I(v.as_i64().map_or_else(|| number().map(|f| f as i64), Ok)?),
            SortBy::Field(_) | SortBy::Script(_) => {
                let asked = self.asked(ctx);
                let k = asked.next(v).or_else(|m| match &self.target {
                    // Sorted as decimal numbers, but shown as dates.
                    Target::Date(_) if self.of == Of::Real => asked.time(v).map(|ms| Key::real(ms as f64)),
                    _ => Err(m),
                });
                match self.form(ctx, k.map_err(bad)?, v.is_number()) {
                    SortVal::S(s) if self.sort.versions => SortVal::Version(Version(s)),
                    v => v,
                }
            }
        })
    }
}

impl SortVal {
    fn cmp(&self, o: &SortVal) -> Ordering {
        use SortVal::*;
        match (self, o) {
            (I(a), I(b)) => a.cmp(b),
            (I(a), F(b)) => (*a as f64).total_cmp(b),
            (F(a), I(b)) => a.total_cmp(&(*b as f64)),
            (F(a), F(b)) => a.total_cmp(b),
            (U(a), U(b)) => a.cmp(b),
            (I(_), U(_)) => Ordering::Less,
            (U(_), I(_)) => Ordering::Greater,
            (U(a), F(b)) => (*a as f64).total_cmp(b),
            (F(a), U(b)) => a.total_cmp(&(*b as f64)),
            (S(a), S(b)) => a.cmp(b),
            (Ip(a), Ip(b)) => a.cmp(b),
            (Version(a), Version(b)) => a.cmp(b),
            (T(a), T(b)) => a.cmp(b),
            // Another index has milliseconds there.
            (T(a), I(b)) => a.cmp(&Fine::from(*b)),
            (I(a), T(b)) => Fine::from(*a).cmp(b),
            (S(_), _) => Ordering::Greater,
            (_, S(_)) => Ordering::Less,
            _ => Ordering::Equal,
        }
    }

    pub fn json(&self) -> Value {
        match self {
            SortVal::Null => Value::Null,
            SortVal::I(i) => json!(i),
            SortVal::U(u) => json!(u),
            SortVal::Ip(n) => json!(query::ip_text(*n)),
            SortVal::Version(v) => json!(v.0),
            SortVal::F(f) if f.is_infinite() => json!(if *f > 0.0 { "Infinity" } else { "-Infinity" }),
            SortVal::F(f) => json!(f),
            SortVal::S(s) => json!(s),
            SortVal::T(t) => json!(t.ns()),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    #[serde(with = "crate::shards::read::text")]
    pub extra: Vec<Value>,
}

impl Hit {
    /// One that `completion` found, and not the query.
    fn suggested(index: usize, rank: u32, addr: DocAddress, score: f32) -> Hit {
        Hit { index, rank, addr, score: Some(score), sort: vec![], group: None, extra: vec![Value::Null] }
    }

    fn is_suggested(&self) -> bool {
        matches!(self.extra[..], [Value::Null])
    }
}

/// One of the vectors closest to the one asked for.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Near {
    pub at: usize,
    segment: u32,
    doc: DocId,
    score: Score,
}

impl Near {
    fn of(h: &Hit) -> Near {
        let (segment, doc) = (h.addr.segment_ord, h.addr.doc_id);
        Near { at: h.index, segment, doc, score: h.score.unwrap_or(0.0) }
    }
}

/// A parsed search body, independent of any index.
pub struct Request {
    pub query: Value,
    /// What of each index may be seen, see `query::limited`.
    only: Option<Value>,
    /// The indices whose words are no secret although `only` has a filter for them.
    open: Vec<String>,
    pub from: usize,
    pub size: usize,
    sort: Vec<Sort>,
    explicit_sort: bool,
    after: Option<After>,
    aggs: Vec<aggs::Agg>,
    /// `global` aggregations, which look at all documents and need a run of their own.
    globals: Vec<aggs::Agg>,
    source: SourceFilter,
    highlight: Option<Highlight>,
    fields: Vec<Wanted>,
    script_fields: Vec<(String, Program)>,
    runtime: Vec<Arc<Runtime>>,
    knn: Vec<Value>,
    /// What was found for `knn`, if somebody has looked already.
    known: Option<Arc<Known>>,
    /// Several searches that are put together before this one shows what they found.
    fused: Option<Arc<Fusion>>,
    post_filter: Option<Value>,
    /// More looks at the best hits.
    rescore: Vec<Rescore>,
    /// Only a part of what matches, and whether the others are of the same point in time.
    slice: Option<(Slice, bool)>,
    /// How much each index counts, by its name.
    boosts: Vec<(String, f32)>,
    /// Whether hits say how much the queries that have a name count.
    names: Names,
    collapse: Option<Collapse>,
    min_score: Option<f32>,
    /// How long to look. What was found until then is the answer.
    timeout: Option<Duration>,
    /// Show why hits count what they do.
    explain: bool,
    /// Whether that is so for them or for something in them.
    tell: bool,
    /// Hits without anything that is stored, not even their ids.
    pub bare: bool,
    /// Show `_version`, and `_seq_no` with `_primary_term`.
    version: bool,
    /// Hits have a score even if they are sorted by something else.
    track_scores: bool,
    seq_no: bool,
    suggest: Suggest,
    /// Whether nothing but suggestions is asked for, so that nothing has to be searched.
    only_suggests: bool,
    /// Where to write down how long everything takes, if that is asked for.
    profile: Option<Arc<Sheets>>,
    now: i64,
}

/// Where hits begin.
#[derive(Clone)]
enum After {
    /// After what these values are sorted to.
    Values(Vec<Value>),
    /// After this hit, also among those that are sorted alike.
    Hit(Box<Edge>),
}

fn perr<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

impl Request {
    /// Writes down how long everything takes, or does not, whatever its body says.
    pub fn measure(&mut self, to: Option<&Arc<Sheets>>) {
        self.profile = to.cloned();
    }

    /// Whether some documents are hidden from those who ask.
    fn hides(&self) -> bool {
        query::hides(self.only.as_ref())
    }

    pub fn parse(b: &Value) -> Result<Request> {
        Request::parse_at(b, dates::now_ms())
    }

    /// Fails if more hits are wanted than there can be at once.
    pub fn within(&self, most: usize) -> Result<()> {
        let n = self.from.saturating_add(self.size);
        if n <= most {
            return Ok(());
        }
        let m = format!("Result window is too large, from + size must be less than or equal to: [{most}] but was [{n}]. See the scroll api for a more efficient way to request large data sets, or use [search_after]. This limit can be set by changing the [index.max_result_window] index level setting.");
        Err(EsError::bad("illegal_argument_exception", m).into())
    }

    /// The same with another body, for which the same documents are found already.
    fn again(&self, b: &Value) -> Result<Request> {
        Ok(Request { known: self.known.clone(), ..Request::parse_at(b, self.now)? })
    }

    /// The same as if it had come at some time, in milliseconds.
    pub fn parse_at(b: &Value, now: i64) -> Result<Request> {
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
                    | "knn" | "retriever" | "post_filter" | "collapse" | "timeout" | "version" | "track_scores"
                    | "rescore" | "indices_boost" | "slice" | named::SCORES | EDGE
                    // These change nothing here: totals are always exact.
                    | "track_total_hits" | "terminate_after"
                    | "seq_no_primary_term" | "stored_fields" | "explain" | "profile" | "stats" | "suggest"
            );
            let blank = v.as_object().is_some_and(Map::is_empty)
                || v.as_array().is_some_and(Vec::is_empty)
                || v.is_null();
            if !known && !blank {
                return perr(format!("search option [{k}] is not supported"));
            }
        }
        let num = |k: &str, d: usize| match o.get(k) {
            None | Some(Value::Null) => Ok(d),
            // What comes after the point does not count.
            Some(v) => match v
                .as_u64()
                .or_else(|| v.as_f64().filter(|f| (0.0..1e15).contains(f)).map(|f| f as u64))
                .or_else(|| v.as_str()?.parse().ok())
            {
                Some(n) => Ok(n as usize),
                None => perr(format!("[{k}] must be a positive integer")),
            },
        };
        let on = |k: &str| match o.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(v) => match fields::text(v).as_str() {
                "true" => Ok(true),
                "false" => Ok(false),
                v => {
                    let m = format!("Failed to parse value [{v}] as only [true] or [false] are allowed.");
                    Err(EsError::bad("illegal_argument_exception", m))
                }
            },
        };
        let (from, size) = (num("from", 0)?, num("size", 10)?);
        let mut sort = parse_sort(o.get("sort"))?;
        let after_values = match o.get("search_after") {
            None | Some(Value::Null) => None,
            Some(Value::Array(l)) if l.is_empty() => {
                let m = "Values must contains at least one value.";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            Some(Value::Array(l)) => match l.iter().find(|v| v.is_array() || v.is_object()) {
                Some(v) => return perr(format!("Expected [VALUE_STRING] or [VALUE_NUMBER] or [VALUE_BOOLEAN] or [VALUE_NULL] but found [{}] inside search_after.", token(v))),
                None => Some(l),
            },
            Some(v) => return perr(format!("Unknown key for a {} in [search_after].", token(v))),
        };
        if after_values.is_some() && sort.is_empty() {
            let m = "Sort must contain at least one field.";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        // The best first is what happens anyway.
        let explicit_sort = !matches!(&sort[..], [] | [Sort { by: SortBy::Score, desc: true, .. }]);
        if sort.is_empty() {
            sort.push(Sort::by(SortBy::Score, true));
        }
        let after = match after_values {
            Some(a) => {
                if a.len() != sort.len() {
                    return perr(format!(
                        "search_after has {} value(s) but sort has {}.",
                        a.len(),
                        sort.len()
                    ));
                }
                Some(After::Values(a.clone()))
            }
            _ => match o.get(EDGE).map(Edge::parse).transpose()? {
                Some(e) if e.sort.len() == sort.len() => Some(After::Hit(Box::new(e))),
                Some(_) => return perr(format!("[{EDGE}] is only for Pudu itself")),
                None => None,
            },
        };
        let rescore = Rescore::parse_all(o.get("rescore"))?;
        if !rescore.is_empty() && (sort.len() > 1 || sort[0].by != SortBy::Score || !sort[0].desc) {
            let m = "Cannot use [sort] option in conjunction with [rescore].";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let mut fields = Vec::new();
        for k in ["fields", "docvalue_fields"] {
            for f in o.get(k).and_then(Value::as_array).into_iter().flatten() {
                match f.as_str().or_else(|| f.get("field")?.as_str()) {
                    Some(name) => fields.push(Wanted {
                        name: name.into(),
                        format: f.get("format").and_then(Value::as_str).map(Format::parse),
                        unmapped: f.get("include_unmapped") == Some(&json!(true)),
                        from: if k == "fields" { Whence::Source } else { Whence::Column },
                    }),
                    None => return perr(format!("[{k}] needs the names of fields")),
                }
            }
        }
        let stored: Option<Vec<&str>> = match o.get("stored_fields") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(vec![s]),
            Some(Value::Array(a)) if a.iter().all(Value::is_string) => {
                Some(a.iter().filter_map(Value::as_str).collect())
            }
            Some(_) => return perr("[stored_fields] needs the names of fields"),
        };
        let stored_source = stored.as_ref().is_none_or(|l| l.contains(&"_source"));
        let bare = stored.as_ref().is_some_and(|l| l.contains(&"_none_"));
        if bare && stored.as_ref().is_some_and(|l| l.len() > 1) {
            let m = "cannot combine _none_ with other fields";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        if bare && o.get("_source").is_some_and(|s| SourceFilter::parse(Some(s)) != SourceFilter::None) {
            let m = "Validation Failed: 1: [stored_fields] cannot be disabled if [_source] is requested;";
            return Err(EsError::bad("action_request_validation_exception", m).into());
        }
        for name in stored.into_iter().flatten().filter(|n| !n.starts_with('_')) {
            fields.push(Wanted { name: name.into(), format: None, unmapped: false, from: Whence::Stored });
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
        let collapse = o.get("collapse").map(Collapse::parse).transpose()?;
        if let (Some(c), Some(After::Values(_))) = (&collapse, &after) {
            if !matches!(&sort[..], [s] if s.by == SortBy::Field(c.field.clone())) {
                let m = "Cannot use [collapse] in conjunction with [search_after] unless the search is sorted on the same field. Multiple sort fields are not allowed.";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        let source = match o.get("_source") {
            // Asking for computed fields only is asking for just those.
            None if !script_fields.is_empty() || !stored_source => SourceFilter::None,
            s => SourceFilter::parse(s),
        };
        let (globals, aggs) = match o.get("aggs").or_else(|| o.get("aggregations")) {
            Some(a) if !a.is_null() => aggs::parse(a)?.into_iter().partition(aggs::Agg::is_global),
            _ => (vec![], vec![]),
        };
        let query = query_in(o);
        let open = query::opened(&query);
        let (only, query) = query::limits(&query);
        let explain = on("explain")?;
        Ok(Request {
            bare,
            explain,
            tell: explain
                || explains(query)
                || ["aggs", "aggregations"].iter().any(|k| o.get(*k).is_some_and(explains)),
            query: query.clone(),
            only: only.cloned(),
            open,
            from,
            size,
            sort,
            explicit_sort,
            after,
            aggs,
            globals,
            source,
            highlight: o.get("highlight").map(Highlight::parse).transpose()?,
            fields,
            script_fields,
            runtime: Runtime::parse_all(o.get("runtime_mappings"))?,
            knn,
            known: None,
            fused: match o.get("retriever") {
                None | Some(Value::Null) => None,
                Some(v) => Some(retrieve::read(v, size)?),
            },
            post_filter: o.get("post_filter").filter(|q| !q.is_null()).cloned(),
            rescore,
            slice: match o.get("slice") {
                Some(s) => Some((Slice::parse(s)?, o.contains_key("pit"))),
                None => None,
            },
            boosts: boosts(o.get("indices_boost"))?,
            names: Names::wanted(o),
            collapse,
            min_score: o.get("min_score").and_then(Value::as_f64).map(|s| s as f32),
            timeout: match o.get("timeout").filter(|t| !t.is_null()) {
                None => None,
                Some(t) => match t.as_str().map(|s| (s, dates::parse_duration(s))) {
                    Some((_, Some(n))) => Some(Duration::from_millis(n as u64)),
                    Some(("-1", _)) => None,
                    _ => {
                        let m = format!("failed to parse setting [timeout] with value [{}] as a time value: unit is missing or unrecognized", t.as_str().map_or_else(|| t.to_string(), str::to_string));
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                },
            },
            version: on("version")?,
            track_scores: on("track_scores")?,
            seq_no: on("seq_no_primary_term")?,
            suggest: Suggest::parse(o.get("suggest"))?,
            only_suggests: o.contains_key("suggest")
                && query::has_none(o.get("query"))
                && !["knn", "retriever", "aggs", "aggregations"]
                    .iter()
                    .any(|k| o.get(*k).is_some_and(|v| !v.is_null())),
            profile: profiled(o.get("profile"))?.then(Arc::default),
            now,
        })
    }
}

/// Whether everything is to be measured.
fn profiled(v: Option<&Value>) -> Result<bool> {
    let text = match v {
        None => return Ok(false),
        Some(Value::Bool(b)) => return Ok(*b),
        Some(Value::String(s)) => s,
        Some(v @ Value::Number(_)) => {
            let m = format!("Failed to parse: Current token ({}) not of boolean type", number_token(v));
            return Err(EsError::bad("x_content_parse_exception", m).into());
        }
        Some(v) => return perr(format!("Unknown key for a {} in [profile].", token(v))),
    };
    match text.as_str() {
        "true" => Ok(true),
        "false" | "" => Ok(false),
        v => {
            let m = format!("Failed to parse value [{v}] as only [true] or [false] are allowed.");
            Err(EsError::bad("illegal_argument_exception", m).into())
        }
    }
}

fn number_token(v: &Value) -> &'static str {
    if v.is_f64() {
        "VALUE_NUMBER_FLOAT"
    } else {
        "VALUE_NUMBER_INT"
    }
}

/// Whether hits somewhere in it are to be explained.
fn explains(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.iter().any(|(k, v)| k == "explain" && *v == json!(true) || explains(v)),
        Value::Array(l) => l.iter().any(explains),
        _ => false,
    }
}

/// `indices_boost`, where names stand for exactly one index.
fn boosts(v: Option<&Value>) -> Result<Vec<(String, f32)>> {
    let l = match v {
        None => return Ok(vec![]),
        Some(Value::Array(l)) => l,
        Some(v) => return perr(format!("Unknown key for a {} in [indices_boost].", token(v))),
    };
    let mut out = Vec::new();
    for v in l {
        let Some(o) = v.as_object() else {
            return perr(format!("Expected [START_OBJECT] in [null] but found [{}]", token(v)));
        };
        let mut o = o.iter();
        let Some((name, much)) = o.next() else {
            return perr("Expected [FIELD_NAME] in [indices_boost] but found [END_OBJECT]");
        };
        let Some(x) = much.as_f64().filter(|_| much.is_number()) else {
            return perr(format!("Expected [VALUE_NUMBER] in [indices_boost] but found [{}]", token(much)));
        };
        if o.next().is_some() {
            return perr("Expected [END_OBJECT] in [indices_boost] but found [FIELD_NAME]");
        }
        if x < 0.0 {
            let m = format!("[indices_boost] of [{name}] is negative");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        out.push((name.clone(), x as f32));
    }
    Ok(out)
}

/// The query of a search body, also if it has none.
pub fn query_in(body: &Map<String, Value>) -> Value {
    match body.get("query").filter(|q| !q.is_null()) {
        Some(q) => q.clone(),
        // Vectors alone are a query as well.
        None if body.contains_key("knn") => json!({"match_none": {}}),
        None => json!({"match_all": {}}),
    }
}

/// For the parts of a request that are about one index.
fn ctx_of<'a>(
    idx: &Idx,
    mapping: &'a Mapping,
    s: &'a Searcher,
    req: &'a Request,
    failure: &Failure,
) -> Ctx<'a> {
    let mut c = Ctx::new(idx.fields, mapping, s, &req.runtime, req.now, failure.clone());
    c.only = req.only.as_ref();
    // What is measured is shown with what Lucene calls it.
    c.tell = req.tell || req.profile.is_some();
    c.timed = req.profile.is_some();
    c
}

impl Request {
    /// Whether hits have a score, also if they are not sorted by it.
    pub fn wants_scores(&self) -> bool {
        self.track_scores || self.sorts_by_score()
    }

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

    /// Like `shown_sort`, with all values as their fields write them.
    pub fn shown_by<'l>(&self, h: &Hit, look: impl Fn(&str) -> &'l asked::Look) -> Value {
        let vals = h.sort.iter().zip(&self.sort).map(|(v, s)| match (v, &s.by) {
            (SortVal::I(n), SortBy::Field(f)) => match look(f) {
                asked::Look::Date(f) => json!(f.write(*n, Zone::UTC)),
                asked::Look::Bool => json!((*n != 0).to_string()),
                asked::Look::Plain => v.json(),
            },
            (SortVal::T(t), SortBy::Field(f)) => match look(f) {
                asked::Look::Date(f) => json!(f.write_fine(*t, Zone::UTC)),
                _ => v.json(),
            },
            (SortVal::F(f), SortBy::Score) => json!(fields::short(*f)),
            _ => v.json(),
        });
        vals.collect()
    }

    /// The values a hit was sorted by.
    /// `units` says what each of them is.
    fn shown_sort(&self, h: &Hit, units: &[Unit]) -> Value {
        let vals = h.sort.iter().zip(&self.sort).enumerate().map(|(n, (v, s))| match (v, &s.format) {
            (SortVal::I(ms), Some(Format { date: Ok(f), .. })) if matches!(s.by, SortBy::Field(_)) => {
                json!(f.write(*ms, Zone::UTC))
            }
            (SortVal::T(t), Some(Format { date: Ok(f), .. })) => json!(f.write_fine(*t, Zone::UTC)),
            (SortVal::F(ms), Some(Format { date: Ok(f), .. })) if s.numeric.is_some() => {
                json!(f.write(*ms as i64, Zone::UTC))
            }
            (SortVal::I(ms), _) if units.get(n) == Some(&Unit::Coarse) => json!(Fine::from(*ms).ns()),
            (SortVal::F(f), _) if f.is_finite() && units.get(n) == Some(&Unit::Short) => {
                json!(fields::short(*f))
            }
            (SortVal::F(f), _) if s.by == SortBy::Score => json!(fields::short(*f)),
            _ => v.json(),
        });
        vals.collect()
    }
}

/// What the values are that hits were sorted by, where that is not what others see.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Unit {
    /// Nothing but what they look like.
    Own,
    /// Milliseconds, for a field that counts nanoseconds.
    Coarse,
    /// Numbers of single precision, which have fewer digits.
    Short,
}

impl Unit {
    fn of(ctx: &Ctx<'_>, s: &Sort) -> Unit {
        let (SortBy::Field(f), None) = (&s.by, s.numeric) else { return Unit::Own };
        let t = ctx.resolve(f);
        match ctx.rules(&t) {
            r if r.nanos => Unit::Coarse,
            r if matches!(r.num, Some(Num::Float | Num::Half)) => Unit::Short,
            _ => Unit::Own,
        }
    }
}

fn numeric(by: &SortBy, v: &Value) -> Result<Numeric> {
    if *by == SortBy::Score {
        return perr("[_score] unknown field [numeric_type]");
    }
    let name = v.as_str().map(str::to_lowercase);
    Ok(match name.as_deref() {
        Some("long") => Numeric::Long,
        Some("double") => Numeric::Double,
        Some("date") => Numeric::Date,
        Some("date_nanos") => Numeric::Nanos,
        Some(n) => {
            return perr(format!(
                "[field_sort] failed to parse field [numeric_type]: invalid value for [numeric_type], must be [long, double, date, date_nanos], got {n}"
            ))
        }
        None => {
            return perr(format!("[field_sort] numeric_type doesn't support values of type: {}", token(v)))
        }
    })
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
                                Some("string" | "version") => Type::Text,
                                _ => {
                                    return perr(
                                        "[_script] sorting requires the [type] number, string or version",
                                    )
                                }
                            };
                            let p = Program::new(d.get("script").unwrap_or(&Value::Null))?;
                            s.by = SortBy::Script(f.clone());
                            s.script = Some((p, ty));
                            s.versions = get("type") == Some("version");
                        }
                        _ => {}
                    }
                    match d.get("missing") {
                        None | Some(Value::Null) => {}
                        Some(Value::String(m)) if m == "_last" => {}
                        Some(Value::String(m)) if m == "_first" => s.missing_first = true,
                        Some(v) => s.missing = Some(v.clone()),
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
                    if let Some(n) = d.get("numeric_type") {
                        s.numeric = Some(numeric(&s.by, n)?);
                    }
                    s.format = get("format").map(Format::parse);
                    s.unmapped = match get("unmapped_type") {
                        Some("date" | "date_nanos") => Type::Date,
                        Some("boolean") => Type::Bool,
                        Some("double" | "float" | "half_float" | "scaled_float") => Type::Double,
                        Some("long" | "integer" | "short" | "byte" | "unsigned_long") => Type::Long,
                        _ => Type::Text,
                    };
                    s.like = match get("unmapped_type") {
                        Some("date_nanos") => Some(Of::Nanos),
                        Some("unsigned_long") => Some(Of::Unsigned),
                        _ => None,
                    };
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

/// A search that is sorted by a field that is a `date` in some of the indices and a `date_nanos` in others. All of its
/// values have to be nanoseconds then, or nobody could tell what a number in `search_after` is.
pub fn in_one_unit(b: &Value, snap: &Snapshot) -> Option<Value> {
    let both = |f: &str| {
        if b.get("runtime_mappings").is_some_and(|r| r.get(f).is_some()) {
            return false;
        }
        let (mut coarse, mut fine) = (false, false);
        for p in &snap.here {
            let m = p.idx.mapping.read();
            match m.type_name(m.real(f)) {
                _ if m.runtime.contains_key(f) => return false,
                "date" => coarse = true,
                "date_nanos" => fine = true,
                // Where it is something else, there are no dates to sort by, or it does not exist.
                _ if matches!(m.resolve(f), Target::Unmapped) => {}
                _ => return false,
            }
        }
        coarse && fine
    };
    // One of the entries in `sort`, if something has to change there.
    let changed = |s: &Value| {
        let mut l: Vec<(&str, Value)> = match s {
            Value::String(s) => match s.split_once(':') {
                Some((f, o)) => vec![(f, json!({ "order": o }))],
                None => vec![(s, json!({}))],
            },
            Value::Object(o) => o.iter().map(|(f, o)| (f.as_str(), o.clone())).collect(),
            _ => return None,
        };
        let mut any = false;
        for (f, o) in &mut l {
            if let Value::String(order) = o {
                *o = json!({ "order": order });
            }
            if o.is_object() && o.get("numeric_type").is_none() && both(f) {
                o["numeric_type"] = json!("date_nanos");
                any = true;
            }
        }
        any.then(|| l.into_iter().map(|(f, o)| (f.to_string(), o)).collect::<Map<_, _>>().into())
    };
    let sort = b.get("sort")?;
    let l: Vec<&Value> = sort.as_array().map_or_else(|| vec![sort], |l| l.iter().collect());
    let new: Vec<Option<Value>> = l.iter().map(|s| changed(s)).collect();
    if new.iter().all(Option::is_none) {
        return None;
    }
    let mut b = b.clone();
    b["sort"] = new.into_iter().zip(l).map(|(new, s)| new.unwrap_or_else(|| s.clone())).collect();
    Some(b)
}

/// Values are mapped to integers whose order is the requested one, best first.
pub type RankKey = [u64; MAX_SORT];

/// A hit in the making: what it is sorted by, and the bits of its score.
pub type Ranked = (RankKey, DocId, u32);

/// The bits of the score at a place, if scores were asked for.
pub fn bits(scores: &[Score], i: usize) -> u32 {
    scores.get(i).map_or(0, |s| s.to_bits())
}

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
    /// The value that this stands for, if there is one.
    given: Option<SortVal>,
    versions: bool,
    /// Whether the numbers are nanoseconds since 1970.
    fine: bool,
    mode: Option<Mode>,
    /// Added to the document number for [`SortBy::Doc`].
    base: i64,
    numbers: Numbers,
    /// The values are in the objects of a `nested` field: which ones, and the whole documents.
    nested: Option<(Sifted, Level)>,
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
            _ if self.col.is_bool() => raw + 1,
            _ => raw,
        };
        self.turned(r)
    }

    /// The same for a number made of several values.
    fn rank_together(&self, m: Mode, l: &[u64]) -> u64 {
        let whole = |of: fn(u64) -> i128| m.of_whole(&mut l.iter().map(|raw| of(*raw)).collect::<Vec<_>>());
        self.turned(match &self.by {
            SortBy::Field(_) | SortBy::Script(_) if self.col.is_int() => {
                rank_i(whole(|raw| (raw as i64).into()).clamp(i64::MIN.into(), i64::MAX.into()) as i64)
            }
            SortBy::Field(_) if self.col.is_unsigned() => whole(u64::into).clamp(0, u64::MAX.into()) as u64,
            _ => rank_f(m.of(&mut l.iter().map(|raw| self.number(*raw)).collect::<Vec<_>>())),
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
            SortVal::U(u) => *u as f64,
            SortVal::F(f) => *f,
            _ => 0.0,
        };
        let r = match (v, &self.by, &self.col) {
            (SortVal::Null, ..) => return Ok(self.missing),
            (_, SortBy::Score | SortBy::Distance(..), _) => rank_f(f(v)),
            (SortVal::I(n), SortBy::Doc, _) => rank_i(*n),
            (_, SortBy::Doc, _) => rank_i(f(v) as i64),
            // No document has a value, so all that counts is what stands for that.
            (v, _, Col::Empty) => match self.given.as_ref().map(|g| v.cmp(g)) {
                Some(Ordering::Equal) => 2,
                Some(Ordering::Greater) => 3,
                Some(Ordering::Less) | None => 1,
            },
            (SortVal::S(s), _, Col::S(_, c)) => return self.rank_str(s, c),
            (SortVal::Ip(n), _, Col::Ips(_, _, l)) => match l.binary_search(n) {
                Ok(i) => i as u64 * 2 + 1,
                Err(i) => i as u64 * 2,
            },
            (SortVal::Version(v), _, Col::Versions(_, _, l)) => match l.binary_search(v) {
                Ok(i) => i as u64 * 2 + 1,
                Err(i) => i as u64 * 2,
            },
            (SortVal::S(s), _, Col::Words(w)) => match w.list().binary_search(s) {
                Ok(n) => n as u64 * 2 + 1,
                Err(n) => n as u64 * 2,
            },
            (SortVal::Version(v), _, Col::Sorted(_, l, _)) => {
                match l.binary_search_by(|s| version::order(s, &v.0)) {
                    Ok(i) => i as u64 * 2 + 1,
                    Err(i) => i as u64 * 2,
                }
            }
            (SortVal::S(s), _, Col::Sorted(_, l, _)) => match l.binary_search(s) {
                Ok(i) => i as u64 * 2 + 1,
                Err(i) => i as u64 * 2,
            },
            (SortVal::I(ms), _, c) if c.is_int() && self.fine => rank_i(Fine::from(*ms).ns()),
            (SortVal::T(t), _, c) if c.is_int() => rank_i(if self.fine { t.ns() } else { t.ms }),
            (SortVal::I(i), _, c) if c.is_int() => rank_i(*i),
            (SortVal::U(_), _, c) if c.is_int() => rank_i(i64::MAX),
            (_, _, c) if c.is_float() => rank_f(f(v)),
            (_, _, c) if c.is_int() => rank_i(f(v) as i64),
            // Between those and around them there is room for what is no boolean.
            (SortVal::I(i), _, c) if c.is_bool() => ((*i).clamp(-1, 2) + 1) as u64,
            (SortVal::I(i), ..) => (*i).max(0) as u64,
            (SortVal::U(u), ..) => *u,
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
        if self.by != SortBy::Score && self.by != SortBy::Doc && rank == self.missing {
            return self.given.clone().unwrap_or(SortVal::Null);
        }
        let r = if self.desc { !rank } else { rank };
        match (&self.by, &self.col) {
            (SortBy::Score | SortBy::Distance(..), _) => SortVal::F(tantivy::u64_to_f64(r)),
            (SortBy::Doc, _) => SortVal::I(tantivy::u64_to_i64(r)),
            (_, c) if c.is_float() => SortVal::F(tantivy::u64_to_f64(r)),
            (_, c) if c.is_int() && self.fine => SortVal::T(Fine::of(tantivy::u64_to_i64(r))),
            (_, c) if c.is_int() => SortVal::I(tantivy::u64_to_i64(r)),
            (_, Col::Ips(_, _, l)) => SortVal::Ip(l.get(r as usize / 2).copied().unwrap_or(0)),
            (_, Col::Versions(_, _, l)) => {
                l.get(r as usize / 2).cloned().map_or(SortVal::Null, SortVal::Version)
            }
            (_, c) if c.is_text() && self.versions => SortVal::Version(Version(self.col.string(r / 2))),
            (_, c) if c.is_text() => SortVal::S(self.col.string(r / 2)),
            (_, c) if c.is_bool() => SortVal::I(r as i64 - 1),
            _ => Key::unsigned(r).into(),
        }
    }
}

struct Main {
    index: usize,
    ranks: Vec<u32>,
    sort: Vec<SortPlan>,
    top: usize,
    after: Option<Vec<SortVal>>,
    /// The place of the hit that all others come after.
    edge: Option<(usize, u32, DocId)>,
    aggs: Arc<Vec<Plan>>,
    min_score: Option<f32>,
    /// Hits have to be in here, but documents that are not still count for aggregations.
    post: Option<Sift>,
    collapse: Option<Target>,
    halt: Arc<Halt>,
    track_scores: bool,
    /// Only for a search with `profile`.
    taken: Option<Arc<Collected>>,
}

#[derive(Clone)]
pub struct SortPlan {
    sort: Sort,
    target: Target,
    /// What the values are compared as, and what the column has to become for that.
    of: Of,
    cast: Option<Numeric>,
    /// What stands for no value. `None` for texts, which are first or last then.
    empty: Option<SortVal>,
    /// Which objects of a `nested` field the values come from.
    nested: Option<Sift>,
    names: tantivy::schema::Field,
    /// The `nested` field whose objects are sorted.
    path: Option<String>,
    /// Those whose objects do not count in the numbers of documents.
    hidden: Vec<String>,
}

/// For each value that hits are collapsed on, the best one.
type Groups = FxHashMap<Option<u64>, Ranked>;

struct SegMain {
    halt: Arc<Halt>,
    /// Whether some were left out because there was no time.
    late: bool,
    at: At,
    count: u64,
    top: usize,
    sort: Vec<SortColumn>,
    after: Option<RankKey>,
    /// Those that are sorted like `after` count from this document on.
    from: Option<DocId>,
    heap: BinaryHeap<Ranked>,
    /// The best score of all, if they are to have one whatever they are sorted by.
    best: Option<f32>,
    track_scores: bool,
    aggs: Run,
    min_score: Option<f32>,
    post: Option<Sifted>,
    groups: Option<(Col, Groups)>,
    docs: Vec<DocId>,
    scores: Vec<Score>,
    keys: Vec<RankKey>,
    taken: Option<Arc<Collected>>,
}

/// What was found in a segment, an index or several of them.
#[derive(Default, Serialize, Deserialize)]
pub struct Fruit {
    count: u64,
    pub hits: Vec<Hit>,
    /// The best score of all that match, if it was asked for.
    best: Option<f32>,
    aggs: Vec<Partial>,
    globals: Vec<Partial>,
    /// Whether the time was not enough to look at everything.
    late: bool,
}

impl Near {
    pub fn place(&self) -> (usize, DocAddress) {
        (self.at, DocAddress::new(self.segment, self.doc))
    }
}

impl Fruit {
    pub fn is_late(&self) -> bool {
        self.late
    }

    fn add(&mut self, f: Fruit) {
        self.count += f.count;
        self.late |= f.late;
        self.best = self.best.into_iter().chain(f.best).reduce(f32::max);
        self.hits.extend(f.hits);
        aggs::merge(&mut self.aggs, f.aggs);
        aggs::merge(&mut self.globals, f.globals);
    }

    /// Puts the hits in order. Of those that are collapsed, only the first stays.
    fn sort(&mut self, req: &Request) {
        self.hits.sort_by(|a, b| compare(&req.sort, a, b));
        if req.collapse.is_some() {
            let mut seen = std::collections::HashSet::new();
            self.hits.retain(|h| seen.insert(h.group.as_ref().map(|g| g.json().to_string())));
        }
    }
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
        if let Some(n) = p.cast {
            col = col.cast(n);
        }
        if let Target::Ip(_) = p.target {
            col = col.by_address()?;
        }
        if let Target::Version(_) = p.target {
            col = col.by_version()?;
        }
        if let (Col::Calc(c), Target::Runtime(b)) = (&col, &p.target) {
            if c.ty() == Type::Text {
                let highest = s.mode.map_or(s.desc, |m| m == Mode::Max);
                let calc = docs::Calc::open(b, r)?;
                let level = Level::open(r, p.names, p.path.as_deref())?;
                let live = |d| level.contains(d) && !r.is_deleted(d);
                let by = if s.versions { version::order } else { |a: &str, b: &str| a.cmp(b) };
                col = calc.sorted(r.max_doc(), highest, by, |d| p.nested.is_some() || live(d));
            }
        }
        let nested = match &p.nested {
            Some(f) => Some((f.open(r)?, Level::open(r, p.names, None)?)),
            None => None,
        };
        let mut c = SortColumn {
            by: s.by.clone(),
            col,
            desc: s.desc,
            missing: if s.missing_first { 0 } else { LAST },
            given: p.empty.clone(),
            versions: s.versions,
            fine: p.of == Of::Nanos,
            mode: s.mode,
            base: doc_base(at.index, at.rank),
            numbers: Numbers::open(r, p.names, &p.hidden)?,
            nested,
        };
        if let Some(v) = &p.empty {
            c.missing = c.rank_of(v)?;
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
                    let r = rank_i(c.base | i64::from(c.numbers.of(d)));
                    k[n] = if c.desc { !r } else { r };
                }
            }
            SortBy::Field(_) | SortBy::Distance(..) | SortBy::Script(_) => {
                keys.iter_mut().for_each(|k| k[n] = c.missing);
                let mut set = [false; 64];
                if let Some(m) = c.mode.filter(|m| !matches!(m, Mode::Min | Mode::Max)) {
                    let mut all: Vec<Vec<u64>> = vec![vec![]; docs.len()];
                    match &c.nested {
                        None => c.col.each_number(docs, |i, raw| all[i].push(raw)),
                        Some((objects, whole)) => {
                            for (i, d) in docs.iter().enumerate() {
                                for o in (whole.start(*d)..*d).filter(|o| objects.contains(*o)) {
                                    c.col.each_number(&[o], |_, raw| all[i].push(raw));
                                }
                            }
                        }
                    }
                    for (k, l) in keys.iter_mut().zip(&all).filter(|(_, l)| !l.is_empty()) {
                        k[n] = c.rank_together(m, l);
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

impl Main {
    /// Only counts what is found in a place.
    fn plain(index: usize) -> Main {
        Main {
            index,
            ranks: vec![],
            sort: vec![],
            top: 0,
            after: None,
            edge: None,
            aggs: Arc::default(),
            min_score: None,
            post: None,
            collapse: None,
            halt: halt::own(),
            track_scores: false,
            taken: None,
        }
    }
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
            halt: self.halt.clone(),
            late: false,
            at,
            count: 0,
            top: self.top,
            sort,
            after,
            from: self.edge.and_then(|(index, seg, doc)| match (at.index, at.rank).cmp(&(index, seg)) {
                Ordering::Less => None,
                Ordering::Equal => Some(doc + 1),
                Ordering::Greater => Some(0),
            }),
            heap: BinaryHeap::new(),
            best: None,
            track_scores: self.track_scores,
            aggs: Run::open(self.aggs.clone(), r, at)?,
            min_score: self.min_score,
            post: self.post.as_ref().map(|f| f.open(r)).transpose()?,
            groups: match &self.collapse {
                Some(t) => Some((Col::open(r, t)?, Groups::default())),
                None => None,
            },
            docs: Vec::with_capacity(64),
            scores: Vec::with_capacity(64),
            keys: vec![],
            taken: self.taken.clone(),
        })
    }

    fn requires_scoring(&self) -> bool {
        self.min_score.is_some()
            || self.aggs.iter().any(Plan::needs_scores)
            || (self.top > 0 && (self.track_scores || self.sort.iter().any(|p| p.sort.by == SortBy::Score)))
    }

    fn merge_fruits(&self, f: Vec<tantivy::Result<Fruit>>) -> tantivy::Result<Fruit> {
        let mut out = Fruit::default();
        for f in f {
            out.add(f?);
        }
        Ok(out)
    }
}

impl SegMain {
    fn block(&mut self, docs: &[DocId], scores: &[Score]) {
        if self.halt.is_over() {
            self.late = true;
            return;
        }
        if !self.aggs.is_empty() {
            let begin = Instant::now();
            self.aggs.collect(docs, scores);
            if let Some(t) = &self.taken {
                t.aggs.add(begin, docs.len() as u64);
            }
        }
        let Some(t) = self.taken.clone() else { return self.pick(docs, scores) };
        let begin = Instant::now();
        self.pick(docs, scores);
        t.hits.add(begin, docs.len() as u64);
    }

    /// Keeps the best of some documents.
    fn pick(&mut self, docs: &[DocId], scores: &[Score]) {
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
        if self.track_scores {
            self.best = scores.iter().copied().chain(self.best).reduce(f32::max);
        }
        let keys = &mut self.keys;
        rank(&self.sort, docs, scores, keys);
        let (after, from) = (self.after, self.from);
        let before = |k: &RankKey, d: DocId| {
            after.is_some_and(|a| *k < a || *k == a && from.is_none_or(|from| d < from))
        };
        if let Some((col, groups)) = &mut self.groups {
            let mut of = [None; 64];
            col.each(docs, |i, raw| of[i] = of[i].or(Some(raw)));
            for (i, ((k, &d), g)) in keys.iter().zip(docs).zip(of).enumerate() {
                if before(k, d) {
                    continue;
                }
                let e = (*k, d, bits(scores, i));
                let best = groups.entry(g).or_insert(e);
                *best = (*best).min(e);
            }
            return;
        }
        for (i, (k, &d)) in keys.iter().zip(docs).enumerate() {
            if before(k, d) {
                continue;
            }
            let e = (*k, d, bits(scores, i));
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
            for (raw, (_, d, _)) in g.iter() {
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
            .map(|(k, d, s)| {
                let (sort, score) = sort_values(&self.sort, k);
                let score = score.or(self.track_scores.then(|| f32::from_bits(s)));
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
        let aggs = halt::during(&self.halt, || self.aggs.finish())?;
        let late = self.late || self.halt.is_over();
        Ok(Fruit { count: self.count, hits, best: self.best, aggs, globals: vec![], late })
    }
}

pub struct Response {
    took: u128,
    pub total: u64,
    /// Whether some documents were not looked at because the time was over.
    pub late: bool,
    pub shards: Shards,
    /// How to show the total.
    pub show: Total,
    max_score: Option<f32>,
    /// Rendered hits: `_source` is copied as stored, without parsing it.
    pub hits: Vec<String>,
    /// Where these are, if somebody wants to say more about them.
    places: Vec<Hit>,
    pub aggs: Option<Value>,
    pub suggest: Suggested,
    /// Whether the names of suggestions say what kind they are of.
    pub typed: bool,
    /// The clusters that it was about, if there were others.
    pub clusters: Option<Clusters>,
    /// What these need.
    pub taken: Taken,
    /// How long everything took, if that was asked for.
    profile: Option<String>,
}

/// How many places were searched, how many of them could not be, and why.
#[derive(Default)]
pub struct Shards {
    total: usize,
    failed: Option<(usize, EsError)>,
    /// The same for each other cluster.
    others: Vec<(String, OfOne)>,
    /// The indices that could not do what was asked, and how many places each of them has.
    broken: Vec<(usize, String, EsError)>,
    /// What this server is called.
    node: String,
}

/// What became of the places of one cluster.
#[derive(Clone, Default)]
pub struct OfOne {
    pub total: usize,
    pub failed: usize,
    pub why: Option<EsError>,
    /// What is told about each index that could not do it.
    pub told: Vec<Value>,
    /// It was left out as a whole, for this reason.
    pub missing: Option<EsError>,
    pub took: Option<u128>,
    /// The time was over before all was looked at.
    pub late: bool,
}

impl Shards {
    /// Those of another cluster, or of this one.
    pub fn of(&self, cluster: Option<&str>) -> OfOne {
        if let Some(c) = cluster {
            return self.others.iter().find(|o| o.0 == c).map(|o| o.1.clone()).unwrap_or_default();
        }
        let own = self.broken.iter().filter(|b| cluster_of(&b.1).is_none());
        let sum = |f: fn(&OfOne) -> usize| {
            self.others.iter().filter(|o| o.1.missing.is_none()).map(|o| f(&o.1)).sum::<usize>()
        };
        let failed = self.failed().saturating_sub(sum(|o| o.failed));
        let gone = self.failed.as_ref().map(|f| &f.1).filter(|_| failed > 0);
        let told = own.map(|b| self.told(&b.1, &b.2)).collect();
        let total = self.total.saturating_sub(sum(|o| o.total));
        OfOne { total, failed, why: gone.cloned(), told, ..Default::default() }
    }

    fn new(snap: &Snapshot, visit: Option<&Visit<'_>>) -> Result<Shards> {
        let others = visit.map(Visit::others).unwrap_or_default();
        // Clusters that were left out are not counted.
        let left: usize = others.iter().filter(|o| o.1.missing.is_some()).map(|o| o.1.total).sum();
        let failed = visit.and_then(Visit::failures);
        let s = Shards { total: snap.len() - left, failed, others, broken: vec![], node: snap.node.clone() };
        match s.failed {
            // Then there is nothing to show.
            Some((n, e)) if n == s.total => Err(e.into()),
            _ => Ok(s),
        }
    }

    fn told(&self, index: &str, e: &EsError) -> Value {
        let mut why = e.json();
        if e.kind == "query_shard_exception" {
            why["index"] = json!(index);
        }
        json!({"shard": 0, "index": index, "node": self.node, "reason": why})
    }

    /// The same if some of the indices could not do it.
    fn without(mut self, snap: &Snapshot, broken: Broken) -> Result<Shards> {
        for (name, e) in broken.0 {
            let Some(n) = snap.names.iter().position(|x| x.0 == name) else { continue };
            let places = snap.names[n].1 - n.checked_sub(1).map_or(0, |n| snap.names[n].1);
            let told = self.told(&name, &e);
            let of = cluster_of(&name).and_then(|c| self.others.iter_mut().find(|o| o.0 == c));
            if let Some((_, o)) = of {
                if o.missing.is_some() {
                    continue;
                }
                o.failed = (o.failed + places).min(o.total);
                o.told.push(told);
            }
            self.broken.push((places, name, e));
        }
        // A cluster where no index can do it is left out as a whole.
        for (c, o) in &mut self.others {
            let why = self.broken.iter().find(|b| cluster_of(&b.1) == Some(c));
            if let (None, true, Some(b)) = (&o.missing, o.failed == o.total, why) {
                o.missing = Some(b.2.clone());
                self.total -= o.total;
                self.broken.retain(|b| cluster_of(&b.1) != Some(c));
            }
        }
        match self.failure() {
            Some(e) if self.failed() >= self.total => Err(e.clone().into()),
            _ => Ok(self),
        }
    }

    /// Whether something is missing, or a whole cluster was left out.
    pub fn is_partial(&self) -> bool {
        self.failure().is_some() || self.others.iter().any(|o| o.1.missing.is_some())
    }

    /// Why something is missing.
    pub fn failure(&self) -> Option<&EsError> {
        self.lost().or(self.broken.first().map(|b| &b.2))
    }

    /// Why there are places that could not be searched although they could do it.
    pub fn lost(&self) -> Option<&EsError> {
        self.failed.as_ref().map(|f| &f.1)
    }

    /// Whether there may be more in an index than what was found.
    pub fn is_unsure(&self, index: &str) -> bool {
        self.failed.is_some()
            || self.broken.iter().any(|b| b.1 == index)
            || self.others.iter().any(|o| o.1.missing.is_some() && cluster_of(index) == Some(&o.0))
    }

    fn failed(&self) -> usize {
        let n = self.failed.as_ref().map_or(0, |f| f.0) + self.broken.iter().map(|b| b.0).sum::<usize>();
        n.min(self.total)
    }

    pub fn json(&self) -> Value {
        let failed = self.failed();
        let mut o =
            json!({"total": self.total, "successful": self.total - failed, "skipped": 0, "failed": failed});
        let mut l: Vec<Value> = Vec::new();
        l.extend(self.broken.iter().map(|(_, name, e)| self.told(name, e)));
        l.extend(self.lost().map(|e| json!({"shard": 0, "index": null, "reason": e.json()})));
        if !l.is_empty() {
            o["failures"] = json!(l);
        }
        o
    }
}

/// The cluster in the name of an index.
fn cluster_of(index: &str) -> Option<&str> {
    index.split_once(':').map(|x| x.0)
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
    /// Adds what was measured.
    fn measured(mut self, snap: &Snapshot, req: &Request) -> Result<Response> {
        // Without an index, or with nothing but suggestions, there is nothing that could be.
        if let Some(p) = req.profile.as_ref().filter(|_| !snap.is_empty() && !req.only_suggests) {
            let name = |at| Some(snap.names.get(snap.index_of(at))?.0.clone());
            let text = p.json(name).to_string();
            self.taken.add(text.len())?;
            self.profile = Some(text);
        }
        Ok(self)
    }

    /// Says that some indices were left out.
    fn without(mut self, snap: &Snapshot, broken: Broken) -> Result<Response> {
        self.shards = self.shards.without(snap, broken)?;
        Ok(self)
    }

    /// Puts the types of aggregations and suggestions in front of their names.
    pub fn with_types(&mut self, snap: &Snapshot, body: &Value) {
        self.typed = true;
        let Some(out) = &mut self.aggs else { return };
        let own = body.get("runtime_mappings");
        let computed = |t: Type| match t {
            Type::Long | Type::Date | Type::Bool => aggs::Named::Whole,
            Type::Double => aggs::Named::Real,
            Type::Text | Type::Geo => aggs::Named::Text,
        };
        let kind = |f: &str| {
            if let Some(d) = own.and_then(|r| r.get(f)) {
                return Runtime::new(f, d).ok().map(|r| computed(r.ty));
            }
            snap.here.iter().find_map(|p| {
                let m = p.idx.mapping.read();
                if let Some(r) = m.runtime.get(f) {
                    return Some(computed(r.ty));
                }
                match m.resolve(f) {
                    Target::Unmapped => None,
                    Target::Long(_) | Target::Bool(_) | Target::Date(_) => Some(aggs::Named::Whole),
                    Target::Double(_) => Some(aggs::Named::Real),
                    _ => Some(aggs::Named::Text),
                }
            })
        };
        aggs::typed(out, body, &kind);
    }

    /// The hits as those inside of another one.
    fn inner(&self) -> Result<Value> {
        let l = self.hits.iter().map(|h| serde_json::from_str(h)).collect::<Result<Vec<Value>, _>>()?;
        let max = self.max_score.map(fields::score);
        Ok(json!({"hits": {"total": {"value": self.total, "relation": "eq"}, "max_score": max, "hits": l}}))
    }

    /// `extra` is put first: `"_scroll_id":"x",` for instance. What the text takes is given with it.
    pub fn to_json(self, extra: &str) -> (String, Taken) {
        let max = json!(self.max_score.map(fields::score));
        let total = match self.show {
            Total::Object => format!("\"total\":{{\"value\":{},\"relation\":\"eq\"}},", self.total),
            Total::Number => format!("\"total\":{},", self.total),
            Total::Hidden => String::new(),
        };
        let aggs = self.aggs.map(|a| a.to_string());
        let long =
            self.hits.iter().map(|h| h.len() + 1).sum::<usize>() + aggs.as_ref().map_or(0, String::len);
        let mut s = String::with_capacity(long + extra.len() + 300);
        let _ = write!(
            s,
            "{{{extra}\"took\":{},\"timed_out\":{},\"_shards\":{},",
            self.took,
            self.late,
            self.shards.json()
        );
        if let Some(c) = &self.clusters {
            let _ = write!(s, "\"_clusters\":{},", c.json(&self.shards, self.took));
        }
        let _ = write!(s, "\"hits\":{{{total}\"max_score\":{max},\"hits\":[");
        // Each is given back as soon as it is there, because all of them can be a lot.
        for (n, h) in self.hits.into_iter().enumerate() {
            s.extend((n > 0).then_some(','));
            s.push_str(&h);
        }
        s.push_str("]}");
        if let Some(a) = aggs {
            s.push_str(",\"aggregations\":");
            s.push_str(&a);
        }
        for (n, (kind, name, l)) in self.suggest.iter().enumerate() {
            let name = if self.typed { format!("{kind}#{name}") } else { name.clone() };
            s.push_str(if n == 0 { ",\"suggest\":{" } else { "," });
            let _ = write!(s, "{}:{l}", json!(name));
        }
        if !self.suggest.is_empty() {
            s.push('}');
        }
        if let Some(p) = self.profile {
            s.push_str(",\"profile\":");
            s.push_str(&p);
        }
        s.push('}');
        (s, self.taken)
    }
}

/// How many documents match a query, in each place on this node.
pub fn counts(snap: &Snapshot, q: &Value, runtime: Option<&Value>, now: i64) -> Result<Vec<(usize, u64)>> {
    let (only, q) = query::limits(q);
    let runtime = Runtime::parse_all(runtime)?;
    let count = |p: &Place| {
        let failure = Failure::new(query::hides(only));
        let q = {
            let m = p.idx.mapping.read();
            let mut ctx = Ctx::new(p.idx.fields, &m, &p.searcher, &runtime, now, failure.clone());
            ctx.only = only;
            ctx.visible(ctx.parse(q)?)?
        };
        let n = q.count(&p.searcher)? as u64;
        halt::check()?;
        failure.check()?;
        Ok(n)
    };
    let mut out = Vec::with_capacity(snap.here.len());
    let mut broken = Broken::default();
    for p in snap.asked(only) {
        match count(p) {
            Ok(n) => out.push((p.at, n)),
            Err(e) => broken.add(&p.idx.name, e)?,
        }
    }
    broken.check()?;
    Ok(out)
}

/// How many documents match a query, in each index.
pub fn count_each(snap: &Snapshot, q: &Value, runtime: Option<&Value>) -> Result<(Vec<u64>, Shards)> {
    let now = dates::now_ms();
    let ((l, visit), broken) = partial::ask(snap, q, |q| {
        let mut visit = snap.far.as_ref().map(Far::visit);
        let far = visit.as_mut().map_or(Ok(vec![]), |v| v.count(q, runtime, now, false));
        let (mut l, far) = partial::both(counts(snap, q, runtime, now), far)?;
        l.extend(far);
        Ok((l, visit))
    })?;
    let mut out = vec![0; snap.names.len()];
    l.into_iter().for_each(|(at, n)| out[snap.index_of(at)] += n);
    Ok((out, Shards::new(snap, visit.as_ref())?.without(snap, broken)?))
}

pub fn count(snap: &Snapshot, q: &Value, runtime: Option<&Value>) -> Result<(u64, Shards)> {
    let (l, s) = count_each(snap, q, runtime)?;
    Ok((l.into_iter().sum(), s))
}

/// How many documents there are on this node, without counting the objects of `nested` fields.
pub fn documents(snap: &Snapshot) -> Result<u64> {
    let mut n = 0;
    for p in &snap.here {
        let m = p.idx.mapping.read();
        n += match m.has_nested() {
            true => {
                let ctx = Ctx::new(p.idx.fields, &m, &p.searcher, &[], 0, Failure::default());
                ctx.whole(Box::new(AllQuery)).count(&p.searcher)? as u64
            }
            false => p.searcher.num_docs(),
        };
    }
    Ok(n)
}

/// In how many documents on this node each of some terms is, or in how many of those that match a query.
pub fn frequencies(
    snap: &Snapshot,
    field: &str,
    keys: &[Key],
    among: Option<&Value>,
    now: i64,
) -> Result<Vec<u64>> {
    let mut out = vec![0; keys.len()];
    for p in snap.asked(among.and_then(|q| query::limits(q).0)) {
        let s = &p.searcher;
        let (target, within) = {
            let failure = Failure::new(among.is_some_and(|q| query::hides(query::limits(q).0)));
            let m = p.idx.mapping.read();
            let mut ctx = Ctx::new(p.idx.fields, &m, s, &[], now, failure.clone());
            let within = match among {
                Some(q) => {
                    let (only, q) = query::limits(q);
                    ctx.only = only;
                    let q = ctx.visible(ctx.parse(q)?)?;
                    let w = q.weight(EnableScoring::disabled_from_searcher(s))?;
                    let l = s.segment_readers().iter().map(|r| scan::bitset(&*w, r));
                    Some(l.collect::<tantivy::Result<Vec<_>>>()?)
                }
                None => None,
            };
            failure.check()?;
            (m.resolve(field), within)
        };
        for (n, k) in out.iter_mut().zip(keys) {
            let word =
                if let Key::S(_) | Key::Ip(_) | Key::Version(_) = k { k.text() } else { String::new() };
            let q: Box<dyn Query> = match query::word_term(&p.idx.fields, &target, &word) {
                Some(t) if within.is_none() => {
                    *n += s.doc_freq(&t)?;
                    continue;
                }
                Some(t) => Box::new(TermQuery::new(t, IndexRecordOption::Basic)),
                None => {
                    let m = p.idx.mapping.read();
                    let ctx = Ctx::new(p.idx.fields, &m, s, &[], now, Failure::default());
                    ctx.parse(&json!({"term": {field: k.json()}}))?
                }
            };
            let Some(within) = &within else {
                *n += q.count(s)? as u64;
                continue;
            };
            let w = q.weight(EnableScoring::disabled_from_searcher(s))?;
            for (r, set) in s.segment_readers().iter().zip(within) {
                let alive = |d: DocId| r.alive_bitset().is_none_or(|a| a.is_alive(d));
                w.for_each_no_score(r, &mut |docs| {
                    *n += docs.iter().filter(|d| set.contains(**d) && alive(**d)).count() as u64;
                })?;
            }
        }
    }
    Ok(out)
}

/// A query for one index, and where to look for the errors of its scripts after it ran.
pub fn query_for(idx: &Idx, s: &Searcher, q: &Value) -> Result<(Box<dyn Query>, Failure)> {
    let failure = Failure::new(query::hides(query::limits(q).0));
    let m = idx.mapping.read();
    let mut ctx = Ctx::new(idx.fields, &m, s, &[], dates::now_ms(), failure.clone());
    let (only, q) = query::limits(q);
    ctx.only = only;
    let q = ctx.visible(ctx.parse(q)?)?;
    Ok((q, failure))
}

/// How Lucene would write a query on an index. Fails if there is something wrong with it. If not all documents may be
/// seen, it says nothing about the words that there are.
pub fn said(idx: &Idx, q: &Value, hidden: bool) -> Result<String> {
    let s = idx.searcher()?;
    let m = idx.mapping.read();
    let mut ctx = Ctx::new(idx.fields, &m, &s, &[], dates::now_ms(), Failure::default());
    ctx.tell = true;
    let q = ctx.parse(q)?;
    Ok(if hidden { "the query is valid".into() } else { query::why::shown(&*q) })
}

/// The documents of a place that match a query, up to a number of them, in the order they were
/// written. That is the same on every node of a cluster.
pub fn written(p: &Place, q: &Value, max: usize) -> Result<Vec<DocAddress>> {
    let (q, failure) = query_for(&p.idx, &p.searcher, q)?;
    let found = p.idx.crew.search(&p.searcher, &q, &tantivy::collector::DocSetCollector)?;
    failure.check()?;
    let mut l = found
        .into_iter()
        .map(|a| Ok((p.data().stamp(&p.searcher, a)?.seq, a)))
        .collect::<Result<Vec<_>>>()?;
    l.sort_unstable();
    l.truncate(max);
    Ok(l.into_iter().map(|(_, a)| a).collect())
}

/// The documents of some indices that match a query, page by page.
pub struct Pages<'a> {
    snap: &'a Snapshot,
    visit: Option<Visit<'a>>,
    query: &'a Value,
    left: usize,
    next: usize,
    found: std::vec::IntoIter<DocAddress>,
    at: usize,
}

impl<'a> Pages<'a> {
    /// At most `max` documents. The snapshot has to be kept until they are read.
    pub fn new(snap: &'a Snapshot, query: &'a Value, max: usize) -> Pages<'a> {
        let visit = snap.far.as_ref().map(Far::visit);
        Pages { snap, visit, query, left: max, next: 0, found: vec![].into_iter(), at: 0 }
    }

    /// Up to `n` documents of one index, and its name.
    pub fn next(&mut self, n: usize) -> Result<Option<(&'a str, Vec<Row>)>> {
        while self.found.len() == 0 {
            if self.next == self.snap.len() {
                return Ok(None);
            }
            self.at = self.next;
            self.next += 1;
            let l = match (&mut self.visit, self.snap.is_far(self.at)) {
                (Some(v), true) => v.written(self.at, self.query, self.left)?,
                _ => match self.snap.place(self.at) {
                    Some(p) => written(p, self.query, self.left)?,
                    None => vec![],
                },
            };
            self.left -= l.len();
            self.found = l.into_iter();
        }
        let page: Vec<DocAddress> = self.found.by_ref().take(n).collect();
        let l = rows(self.snap, &mut self.visit, &page.iter().map(|a| (self.at, *a)).collect::<Vec<_>>())?;
        Ok(Some((&self.snap.names[self.snap.index_of(self.at)].0, l)))
    }
}

/// Reads documents.
fn rows(snap: &Snapshot, visit: &mut Option<Visit<'_>>, l: &[(usize, DocAddress)]) -> Result<Vec<Row>> {
    let gone = || EsError::new(404, "search_context_missing_exception", "a document is gone");
    let far = match visit {
        Some(v) if l.iter().any(|x| snap.is_far(x.0)) => v.read(l)?,
        _ => vec![],
    };
    let mut far = far.into_iter();
    l.iter()
        .map(|(at, a)| match far.next().flatten() {
            Some(r) => Ok(r),
            None if snap.is_far(*at) => Err(gone().into()),
            None => snap.place(*at).ok_or_else(gone)?.row(*a),
        })
        .collect()
}

/// Objects of a `nested` field to show with each hit, or its parent or children.
struct Objects<'a> {
    name: String,
    of: Inside,
    request: Arc<Request>,
    sort: Vec<SortPlan>,
    shown: Shown<'a>,
}

/// What a hit needs from its index to be rendered.
struct Shown<'a> {
    /// The number of the place.
    at: usize,
    idx: &'a Idx,
    searcher: &'a Searcher,
    mapping: Mapping,
    query: Box<dyn Query>,
    /// For each field to highlight, the query that is shown instead.
    marked: Vec<Option<Box<dyn Query>>>,
    inner: Vec<Objects<'a>>,
    /// Runtime fields and scripts to show, by segment.
    computed: Vec<(String, Arc<Bound>)>,
    scripts: Vec<(String, Program)>,
    env: Option<Arc<docs::Env>>,
    /// What `docvalue_fields` asks for.
    columns: Vec<(String, Target, Option<Format>)>,
    /// For each field that is sorted by.
    units: Vec<Unit>,
    open: RefCell<BTreeMap<u32, Opened>>,
    names: Named,
    /// Each `percolate` of the request.
    percolates: Vec<Arc<Asking>>,
    /// Only if hits are to be explained.
    reasons: Option<Reasons>,
    /// Only for a search with `profile`.
    taken: Option<Fetched>,
}

/// Where the scores of hits come from.
#[derive(Default)]
struct Reasons {
    /// Which part of the index it is, and on which node.
    shard: usize,
    node: String,
    /// The query without the closest vectors.
    query: Option<Q>,
    boost: f32,
    /// One for each `rescore`.
    again: Vec<Q>,
}

/// What it takes to show the documents of a segment.
struct Opened {
    computed: Vec<Col>,
    hosts: Vec<DocHost>,
    columns: Vec<Col>,
    ignored: Col,
}

fn plan_sort(ctx: &Ctx<'_>, s: &Sort, names: tantivy::schema::Field) -> Result<SortPlan> {
    let field = match &s.by {
        SortBy::Field(f) | SortBy::Distance(f, ..) => Some(f),
        _ => None,
    };
    let target = match (&s.script, field) {
        (Some((p, ty)), _) => Target::Runtime(Arc::new(Bound::script(p.clone(), *ty, None, ctx.env()))),
        (_, Some(f)) => ctx.column(f),
        _ => Target::Unmapped,
    };
    if let (Some(f), SortBy::Field(name)) = (&s.format, &s.by) {
        let wrong = match (&target, &f.date) {
            (Target::Date(_), Err(m)) => Some(m.clone()),
            (Target::Date(_) | Target::Unmapped, _) => None,
            (Target::Runtime(b), Ok(_)) if b.ty == Type::Date => None,
            _ => Some(format!("Field [{name}] does not support custom formats, only dates do")),
        };
        if let Some(m) = wrong {
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
    }
    ctx.sorts(field.map(String::as_str), &target)?;
    match (&s.by, &target) {
        (SortBy::Distance(..), Target::Geo(_) | Target::Unmapped) => {}
        (SortBy::Distance(f, ..), _) => {
            return perr(format!("[_geo_distance] sorting needs a geo_point, not [{f}]"))
        }
        (
            SortBy::Field(f),
            Target::Geo(_)
            | Target::Shape(_)
            | Target::Vector(..)
            | Target::Completion(_)
            | Target::Weights(..)
            | Target::Range(..),
        ) => {
            let m = match &target {
                Target::Geo(_) | Target::Shape(_) => format!(
                    "can't sort on {} field without using specific sorting feature, like geo_distance",
                    ctx.mapping.type_name(ctx.mapping.real(f))
                ),
                _ => format!("can't sort on field [{f}] of this type, see _geo_distance for points"),
            };
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        (SortBy::Field(f), t) => {
            let text = match t {
                Target::Keyword(_)
                | Target::Version(_)
                | Target::Ip(_)
                | Target::Index(_)
                | Target::Words(..) => true,
                Target::Runtime(b) => b.ty == Type::Text,
                _ => false,
            };
            if text && s.mode.is_some_and(|m| !matches!(m, Mode::Min | Mode::Max)) {
                let m = format!("we only support AVG, MEDIAN and SUM on number based fields, not on [{f}]");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        _ => {}
    }
    let (target, of, cast) = taken_as(ctx, s, target)?;
    let path = ctx.path.clone();
    let hidden = if s.by == SortBy::Doc { ctx.mapping.hidden_objects() } else { vec![] };
    let mut plan =
        SortPlan { sort: s.clone(), target, of, cast, empty: None, nested: None, names, path, hidden };
    // Without a value, a number is the least or the greatest that there is.
    let least = s.missing_first != s.desc;
    plan.empty = match (&s.by, &s.missing) {
        (SortBy::Score | SortBy::Doc | SortBy::Script(_), _) => None,
        (SortBy::Distance(..), _) => Some(SortVal::F(f64::INFINITY)),
        (_, Some(v)) => {
            let k = plan.asked(ctx).sorted_as(v);
            Some(plan.form(ctx, k.map_err(|m| EsError::bad("illegal_argument_exception", m))?, true))
        }
        _ => match of {
            Of::Real if least => Some(SortVal::F(f64::NEG_INFINITY)),
            Of::Real => Some(SortVal::F(f64::INFINITY)),
            Of::Unsigned if !least => Some(SortVal::U(u64::MAX)),
            Of::Unsigned => Some(SortVal::I(0)),
            Of::Nanos => Some(SortVal::T(match s.numeric {
                _ if !least => Fine::of(i64::MAX),
                Some(Numeric::Long) => Fine::of(i64::MIN),
                _ => Fine::default(),
            })),
            Of::Date if least && plan.coarse(ctx) => Some(SortVal::I(0)),
            Of::Whole | Of::Date | Of::Bool => Some(SortVal::I(if least { i64::MIN } else { i64::MAX })),
            Of::Text | Of::Ip | Of::Version | Of::Geo => None,
        },
    };
    // Values inside of nested objects are found with or without being told where they are.
    let around = field.and_then(|f| ctx.mapping.nested_around(f).pop());
    plan.nested = match (&s.nested, around) {
        (Some(n), at) => {
            let Some(path) = n["path"].as_str().map(str::to_string).or(at) else {
                return perr("[nested] sorting requires a [path]");
            };
            let level = json!({"nested": {"path": path, "query": {"match_all": {}}}});
            ctx.parse(&level)?;
            let ctx = ctx.inside(Some(path.clone()));
            let filter = match n.get("filter") {
                Some(f) => Some(Sift::new(&*ctx.parse(f)?, ctx.searcher)?),
                None => None,
            };
            Some(Sift::objects(ctx.fields.names, path, filter))
        }
        _ => None,
    };
    Ok(plan)
}

/// Where the numbers come from that a field is sorted by, what they are compared as, and what has to be made of the
/// column for that.
fn taken_as(ctx: &Ctx<'_>, s: &Sort, t: Target) -> Result<(Target, Of, Option<Numeric>)> {
    let of = |t: &Target| Asked::new(ctx, t, s.unmapped, None).of;
    let (own, fine) = (of(&t), ctx.rules(&t).nanos);
    // There is something between yes and no if several are put together.
    let counted = own == Of::Bool && s.mode.is_some_and(|m| !matches!(m, Mode::Min | Mode::Max));
    let numeric = s.numeric.or(counted.then_some(Numeric::Long));
    let (SortBy::Field(name), Some(n)) = (&s.by, numeric) else {
        let t = ctx.mapping.exact(t);
        let of = s.like.filter(|_| matches!(t, Target::Unmapped)).unwrap_or_else(|| of(&t));
        return Ok((t, of, None));
    };
    let bad = |m: String| Err(EsError::bad("illegal_argument_exception", m).into());
    let called = || ctx.mapping.type_name(ctx.mapping.real(name));
    Ok(match (n, own, t) {
        (_, Of::Text, Target::Unmapped) => (Target::Unmapped, own, None),
        // There is nothing to take as something else, but it has to fit what others have.
        (_, _, Target::Unmapped) => {
            let of = match n {
                Numeric::Long => Of::Whole,
                Numeric::Double => Of::Real,
                Numeric::Date => Of::Date,
                Numeric::Nanos => Of::Nanos,
            };
            (Target::Unmapped, of, None)
        }
        (_, Of::Text | Of::Ip | Of::Version | Of::Geo, _) => {
            return bad(format!(
                "[numeric_type] option cannot be set on a non-numeric field, got {}",
                called()
            ))
        }
        (Numeric::Long | Numeric::Nanos, _, Target::Date(p)) if fine => (Target::Nanos(p), Of::Nanos, None),
        (Numeric::Double, _, t) => (t, Of::Real, Some(n)),
        (Numeric::Nanos, Of::Date, t) => (t, Of::Nanos, Some(n)),
        (Numeric::Nanos, _, _) => {
            return bad(format!("[numeric_type] can only be [date_nanos] for dates, but [{name}] has none"))
        }
        (_, Of::Real | Of::Bool, t) => (t, Of::Whole, Some(n)),
        (_, own, t) => (t, own, None),
    })
}

/// Finds the vectors closest to those asked for, for each time that something was asked for.
pub fn nearest(snap: &Snapshot, req: &Request) -> Result<Vec<Vec<Near>>> {
    let failure = Failure::new(req.hides());
    let mut out = Vec::with_capacity(req.knn.len());
    let mut broken = Broken::default();
    for b in &req.knn {
        let k = req.neighbors(b);
        let mut all = Vec::new();
        for p in snap.asked(req.only.as_ref()) {
            let m = p.idx.mapping.read();
            let ctx = ctx_of(&p.idx, &m, &p.searcher, req, &failure);
            let measured = req.profile.as_ref().filter(|_| !snap.is_far(p.at) && ctx.may_measure());
            let gauge = measured.map(|_| Gauge::begin());
            let found = profile::during(gauge.as_ref(), || ctx.nearest(b, k, 0));
            match found.and_then(|l| failure.take().map(|_| l)) {
                Ok(l) => {
                    if let (Some(g), Some(sheets)) = (&gauge, measured) {
                        let field = fields::text(&b["field"]);
                        sheets.add(p.at, snap.sign(p, g.nearest((&field, k), ctx.compared.get())));
                    }
                    let near = l.into_iter();
                    all.extend(near.map(|(segment, doc, score)| Near { at: p.at, segment, doc, score }));
                }
                Err(e) => broken.add(&p.idx.name, e)?,
            }
        }
        out.push(all);
    }
    broken.check()?;
    Ok(req.closest(out))
}

/// A search of what is on this node.
struct Look<'a> {
    fruit: Fruit,
    shown: BTreeMap<usize, Shown<'a>>,
    info: aggs::Info,
}

/// The queries of a request for one index.
struct Asks {
    /// What it looks for, without the closest vectors.
    query: Q,
    post: Option<Q>,
    /// One for each `rescore`.
    again: Vec<Q>,
    /// The objects to show with each hit.
    inner: Vec<Inner>,
    /// Those that have a name, in any of the others.
    names: Vec<(String, Q)>,
    /// Each `percolate` in what it looks for.
    percolates: Vec<Arc<Asking>>,
}

fn asks(ctx: &Ctx<'_>, req: &Request) -> Result<Asks> {
    let query = ctx.parse(&req.query)?;
    let percolates = ctx.percolates.take();
    let post = req.post_filter.as_ref().map(|q| ctx.parse(q)).transpose()?;
    let inner = ctx.inner.take();
    let again = req.rescore.iter().map(|r| ctx.parse(&r.query)).collect::<Result<_>>()?;
    ctx.inner.borrow_mut().clear();
    Ok(Asks { query, post, again, inner, names: ctx.names.take(), percolates })
}

/// Lets hits know which of the searches for vectors that have a name found them, and how much each of these counts.
fn name_vectors(hits: &mut [Hit], near: &[Vec<Near>], knn: &[Value]) {
    for (l, b) in near.iter().zip(knn) {
        let Some(name) = b.get("_name").map(fields::text) else { continue };
        let boost = b.get("boost").and_then(Value::as_f64).unwrap_or(1.0) as f32;
        for n in l {
            let place = (n.at, n.segment, n.doc);
            let own = hits.iter_mut().filter(|h| (h.index, h.addr.segment_ord, h.addr.doc_id) == place);
            own.for_each(|h| h.extra.push(json!([name, n.score * boost])));
        }
    }
}

fn look<'a>(snap: &'a Snapshot, req: &Request, near: &[Vec<Near>], failure: &Failure) -> Result<Look<'a>> {
    let info = aggs::Info::new(req.now, req.only.clone());
    let mut l = Look { fruit: Fruit::default(), shown: BTreeMap::new(), info };
    let mut broken = Broken::default();
    for p in snap.asked(req.only.as_ref()) {
        if let Err(e) = look_at(p, snap, req, near, failure, &mut l).and_then(|_| failure.take()) {
            broken.add(&p.idx.name, e)?;
        }
    }
    halt::check()?;
    broken.check()?;
    failure.check()?;
    Ok(l)
}

/// Adds what is found in one place.
fn look_at<'a>(
    p: &'a Place,
    snap: &'a Snapshot,
    req: &Request,
    near: &[Vec<Near>],
    failure: &Failure,
    Look { fruit: out, shown, info }: &mut Look<'a>,
) -> Result<()> {
    let Place { at, idx, searcher: s, part, .. } = p;
    let mut gauge = req.profile.as_ref().map(|_| Gauge::begin());
    let (main, q, again, global) = {
        let m = idx.mapping.read();
        let ctx = ctx_of(idx, &m, s, req, failure);
        if snap.is_far(*at) || !ctx.may_measure() {
            gauge = None;
        }
        let gauge = gauge.as_ref();
        let Asks { query: mut q, post, again, inner, names, percolates } = asks(&ctx, req)?;
        let reasons = req.tell.then(|| Reasons::new(snap, p, req, &q, &again));
        if !near.is_empty() {
            let own = near.iter().zip(&req.knn).map(|(l, b)| {
                let boost = b.get("boost").and_then(Value::as_f64).unwrap_or(1.0) as f32;
                // This has none of the vectors of a divided index, only its fields.
                let own = l.iter().filter(|n| n.at == *at && !snap.is_far(*at));
                Box::new(ctx.found(own.map(|n| (n.segment, n.doc, n.score * boost)).collect()))
                    as Box<dyn Query>
            });
            q = query::boolean(std::iter::once(q).chain(own).map(|q| (Occur::Should, q)).collect());
        }
        if let Some((_, b)) = req.boosts.iter().find(|b| b.0 == idx.name) {
            q = Box::new(Boosted(q, *b));
        }
        if let Some((part, still)) = &req.slice {
            q = ctx.only_slice(q, part, *still)?;
        }
        let post = post.map(|p| profile::during(gauge, || Sift::new(&*p, s))).transpose()?;
        let mut sort = Vec::new();
        for s in &req.sort {
            sort.push(plan_sort(&ctx, s, idx.fields.names)?);
        }
        let (after, edge) = match &req.after {
            Some(After::Values(a)) => {
                let a = a.iter().zip(&sort).map(|(v, p)| p.next(&ctx, v)).collect::<Result<Vec<_>>>()?;
                (Some(a), None)
            }
            Some(After::Hit(e)) => (Some(e.sort.clone()), Some((e.index, e.rank, e.doc))),
            None => (None, None),
        };
        let mut plans = aggs::plan(&req.aggs, &ctx, info)?;
        if gauge.is_some() {
            aggs::measure(&mut plans);
        }
        let mut global = Arc::default();
        if !req.globals.is_empty() {
            let mut plans = aggs::plan(&req.globals, &ctx, info)?;
            if gauge.is_some() {
                aggs::measure(&mut plans);
            }
            let taken = gauge.map(|g| g.taken.clone());
            let all = Main { aggs: Arc::new(plans), taken, ..Main::plain(*at) };
            let f = idx.crew.search(s, &ctx.visible(ctx.whole(Box::new(AllQuery)))?, &all);
            halt::check()?;
            let mut f = f?;
            aggs::settle(&all.aggs, vec![&mut f.aggs], (*at, &[]))?;
            halt::check()?;
            out.late |= f.late;
            aggs::merge(&mut out.globals, f.aggs);
            global = all.aggs;
        }
        let main = Main {
            index: *at,
            ranks: part.as_ref().unwrap_or(idx).ranks(s)?,
            sort,
            top: req.top(),
            after,
            edge,
            aggs: Arc::new(plans),
            min_score: req.min_score,
            post,
            collapse: match req.collapse.as_ref().map(|c| &c.field) {
                Some(f) => match (ctx.resolve(f), ctx.mapping.type_name(ctx.mapping.real(f))) {
                    (
                        Target::Text(_)
                        | Target::Geo(_)
                        | Target::Shape(_)
                        | Target::Vector(..)
                        | Target::Completion(_)
                        | Target::Weights(..)
                        | Target::Queries(_)
                        | Target::Range(..),
                        ty,
                    )
                    | (Target::Keyword(_), ty @ ("join" | "parent")) => {
                        let m = format!("collapse is not supported for the field [{f}] of the type [{ty}]");
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                    (t, _) => Some(t),
                },
                None => None,
            },
            halt: halt::own(),
            track_scores: req.track_scores,
            taken: gauge.map(|g| g.taken.clone()),
        };
        let mut own = Shown::new(&ctx, (*at, idx, s), req, q.box_clone(), (inner, names))?;
        own.percolate(&percolates);
        own.name(req.names);
        own.explain(reasons);
        own.measure(gauge.is_some());
        shown.insert(*at, own);
        (main, ctx.visible(q)?, again, global)
    };
    let gauge = gauge.as_ref();
    if let Some(g) = gauge {
        g.ready();
    }
    if req.size == 0 && req.aggs.is_empty() && req.min_score.is_none() && main.post.is_none() {
        let n = match gauge {
            Some(_) => {
                let w = profile::weigh(gauge, &*q, EnableScoring::disabled_from_searcher(s))?;
                let each = s.segment_readers().iter().map(|r| Ok(u64::from(w.count(r)?)));
                each.sum::<tantivy::Result<u64>>()?
            }
            None => q.count(s)? as u64,
        };
        match halt::own().is_over() {
            true => out.late = true,
            false => out.count += n,
        }
        write_down(req, (snap, p), gauge, &main, &global);
        return Ok(());
    }
    if main.edge.is_some() && req.in_order() {
        // Nothing behind these can come before them.
        if out.hits.len() < req.top() {
            out.add(scroll::ahead(&main, &*q, s)?);
        }
        return Ok(());
    }
    let f = idx.crew.search_by(s, &main, |how| profile::weigh(gauge, &*q, how));
    halt::check()?;
    let mut f = f?;
    aggs::settle(&main.aggs, vec![&mut f.aggs], (*at, &main.ranks))?;
    halt::check()?;
    if !again.is_empty() {
        f.sort(req);
        f.hits.truncate(req.top());
        for (r, q) in req.rescore.iter().zip(&again) {
            r.run(&mut f.hits, s, |how| profile::weigh(gauge, &**q, how))?;
        }
        f.best = None;
    }
    write_down(req, (snap, p), gauge, &main, &global);
    name_vectors(&mut f.hits, near, &req.knn);
    out.add(f);
    // With many indices this can be a lot of hits, of which few are needed.
    if out.hits.len() > 2 * req.top() + 1000 {
        out.sort(req);
        out.hits.truncate(req.top());
    }
    Ok(())
}

/// Keeps what was measured in a place.
fn write_down(
    req: &Request,
    (snap, p): (&Snapshot, &Place),
    g: Option<&Gauge>,
    main: &Main,
    global: &[Plan],
) {
    let (Some(g), Some(sheets)) = (g, &req.profile) else { return };
    let hits = match main {
        m if m.top == 0 => profile::COUNTS,
        m if m.collapse.is_some() && !req.explicit_sort => "MultiCollector",
        m if m.collapse.is_some() => "SinglePassGroupingCollector",
        _ if req.explicit_sort => "SimpleFieldCollector",
        _ => "SimpleTopScoreDocCollector",
    };
    let names = [aggs::names(&main.aggs), aggs::names(global)].concat();
    let told = [aggs::told(&main.aggs), aggs::told(global)].concat();
    sheets.add(p.at, snap.sign(p, g.sheet(hits, &names, told)));
}

/// Searches what is on this node for another one. The hits are the best ones, in order, and shown
/// if that is wanted.
pub fn run_part(
    snap: &Snapshot,
    req: &Request,
    near: &[Vec<Near>],
    show: bool,
) -> Result<(Fruit, Vec<String>)> {
    let failure = Failure::new(req.hides());
    let halt = halt::own().within(req.timeout);
    let Look { mut fruit, shown, .. } = halt::during(&halt, || look(snap, req, near, &failure))?;
    fruit.sort(req);
    fruit.hits.truncate(req.top());
    let mut texts = Vec::new();
    if show {
        shown.values().try_for_each(|s| s.prepare(&fruit.hits))?;
        let mut taken = snap.room.start();
        for h in &fruit.hits {
            texts.push(render_hit(shown.get(&h.index), req, h, &mut taken)?);
        }
        fetched(snap, req, &shown);
    }
    failure.check()?;
    Ok((fruit, texts))
}

/// Shows hits of what is on this node: of a request, or of one of the `top_hits` in it.
pub fn show(snap: &Snapshot, req: &Request, top: Option<usize>, hits: Vec<Hit>) -> Result<Vec<String>> {
    if let Some(n) = top {
        let Some(r) = req.tops().get(n).cloned() else { return perr("there are not as many top_hits") };
        let l = Renderer::new(snap, r, req)?.render(hits, &mut snap.room.start())?;
        return Ok(l.into_iter().map(|v| v.to_string()).collect());
    }
    let failure = Failure::new(req.hides());
    let shown = showing(snap, req, &hits, &failure)?;
    let mut taken = snap.room.start();
    let one = |h: &Hit| render_hit(shown.get(&h.index), req, h, &mut taken);
    let l = hits.iter().map(one).collect::<Result<_>>()?;
    fetched(snap, req, &shown);
    failure.check()?;
    Ok(l)
}

/// Keeps what it took to show hits.
fn fetched(snap: &Snapshot, req: &Request, shown: &BTreeMap<usize, Shown<'_>>) {
    let Some(sheets) = &req.profile else { return };
    for (at, own) in shown {
        if let (Some(p), Some(s)) = (snap.place(*at), own.taken.as_ref().and_then(Fetched::sheet)) {
            sheets.add(*at, snap.sign(p, s));
        }
    }
}

/// What it takes to show those of some hits that are on this node.
fn showing<'a>(
    snap: &'a Snapshot,
    req: &Request,
    hits: &[Hit],
    failure: &Failure,
) -> Result<BTreeMap<usize, Shown<'a>>> {
    let mut shown = BTreeMap::new();
    for p in snap.here.iter().filter(|p| !snap.is_far(p.at) && hits.iter().any(|h| h.index == p.at)) {
        let m = p.idx.mapping.read();
        let ctx = ctx_of(&p.idx, &m, &p.searcher, req, failure);
        let a = asks(&ctx, req)?;
        let reasons = req.tell.then(|| Reasons::new(snap, p, req, &a.query, &a.again));
        let mut own = Shown::new(&ctx, (p.at, &p.idx, &p.searcher), req, a.query, (a.inner, a.names))?;
        own.percolate(&a.percolates);
        own.name(req.names);
        own.explain(reasons);
        own.measure(req.profile.is_some() && ctx.may_measure());
        own.prepare(hits)?;
        shown.insert(p.at, own);
    }
    Ok(shown)
}

/// Shows hits from everywhere, in their order. Those of a node that is gone are left out.
fn texts(
    snap: &Snapshot,
    req: &Request,
    body: &str,
    visit: &mut Option<Visit<'_>>,
    shown: &BTreeMap<usize, Shown<'_>>,
    hits: &[Hit],
) -> Result<(Vec<String>, Taken)> {
    let mut far = vec![];
    if let Some(v) = visit {
        let l = hits.iter().filter(|h| snap.is_far(h.index)).cloned().collect();
        far = v.show((body, req.now), None, l)?;
    }
    let mut taken = snap.room.start();
    far.iter().flatten().try_for_each(|h| taken.add(h.len()))?;
    let mut far = far.into_iter();
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        match snap.is_far(h.index) {
            true => out.extend(far.next().flatten()),
            false => out.push(render_hit(shown.get(&h.index), req, h, &mut taken)?),
        }
    }
    Ok((out, taken))
}

/// A setting of an index that is the most there may be of something.
fn most(idx: &Idx, name: &str, usual: usize) -> usize {
    let own = setting(&idx.settings.read(), name).and_then(fields::whole);
    own.map_or(usual, |n| n.max(1) as usize)
}

fn check_slices(snap: &Snapshot, req: &Request) -> Result<()> {
    let Some((s, still)) = &req.slice else { return Ok(()) };
    let (n, name) = (s.max.into(), if *still { "max_slices_per_pit" } else { "max_slices_per_scroll" });
    match snap.here.iter().map(|p| most(&p.idx, name, slice::MOST)).find(|most| n > *most) {
        Some(most) => Err(slice::too_many(n, most).into()),
        None => Ok(()),
    }
}

/// Fails if more hits are wanted than an index gives at once.
fn check_window(snap: &Snapshot, req: &Request) -> Result<()> {
    check_slices(snap, req)?;
    if let Some(Collapse { field, .. }) = &req.collapse {
        let failure = Failure::new(req.hides());
        let unknown = |p: &Place| {
            let m = p.idx.mapping.read();
            matches!(ctx_of(&p.idx, &m, &p.searcher, req, &failure).resolve(field), Target::Unmapped)
        };
        if !snap.here.is_empty() && snap.here.iter().all(unknown) {
            let m = format!("no mapping found for `{field}` in order to collapse on");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
    }
    for p in &snap.here {
        let hits = most(&p.idx, "max_result_window", MAX_WINDOW);
        req.within(hits)?;
        let again = most(&p.idx, "max_rescore_window", hits);
        if let Some(r) = req.rescore.iter().find(|r| r.window > again) {
            let m = format!("Rescore window [{}] is too large. It must be less than [{again}]. This prevents allocating massive heaps for storing the results to be rescored. This limit can be set by changing the [index.max_rescore_window] index level setting.", r.window);
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
    }
    Ok(())
}

/// Runs a request, whose body has to be given again for other nodes.
pub fn run(snap: &Snapshot, req: &Request, body: &Value) -> Result<Response> {
    let (r, broken) = run_telling(snap, req, body)?;
    r.without(snap, broken)?.measured(snap, req)
}

/// The same, with the indices that could not do it, which the answer does not know about.
fn run_telling(snap: &Snapshot, req: &Request, body: &Value) -> Result<(Response, Broken)> {
    check_window(snap, req)?;
    let halt = halt::own().within(req.timeout);
    let go = || partial::run(snap, (req, body), |req, body| run_some(snap, req, body, req.size));
    let (r, broken) = halt::during(&halt, go)?;
    Ok((r.0, broken))
}

/// A body without its suggestions, which are a question of their own for other nodes.
fn without_suggest(body: &Value) -> Cow<'_, Value> {
    match body.as_object() {
        Some(o) if o.contains_key("suggest") => {
            let mut o = o.clone();
            o.shift_remove("suggest");
            Cow::Owned(Value::Object(o))
        }
        _ => Cow::Borrowed(body),
    }
}

/// Looks for suggestions everywhere.
fn suggest(
    snap: &Snapshot,
    req: &Request,
    body: &Value,
    mut visit: Option<&mut Visit<'_>>,
    taken: &mut Taken,
) -> Result<Suggested> {
    if req.suggest.is_empty() || snap.is_empty() {
        return Ok(vec![]);
    }
    let here = suggest::look(snap, req)?;
    let far = match &mut visit {
        Some(v) => v.suggest(&body.to_string(), req.now)?,
        None => vec![],
    };
    suggest::finish(req, here, far, |hits, taken| options(snap, req, body, &mut visit, hits, taken), taken)
}

/// Shows the documents of suggestions. Nothing for those of a node that is gone.
fn options(
    snap: &Snapshot,
    req: &Request,
    body: &Value,
    visit: &mut Option<&mut Visit<'_>>,
    hits: &[Hit],
    taken: &mut Taken,
) -> Result<Vec<Option<String>>> {
    let failure = Failure::new(req.hides());
    let shown = showing(snap, req, hits, &failure)?;
    let mut far = match visit {
        Some(v) => {
            let l = hits.iter().filter(|h| snap.is_far(h.index)).cloned().collect();
            v.options((&without_suggest(body).to_string(), req.now), l)?
        }
        None => vec![],
    };
    far.iter().flatten().try_for_each(|h| taken.add(h.len()))?;
    let mut far = far.drain(..);
    let mut out = Vec::with_capacity(hits.len());
    for h in hits {
        out.push(match snap.is_far(h.index) {
            true => far.next().flatten(),
            false => Some(render_hit(shown.get(&h.index), req, h, taken)?),
        });
    }
    failure.check()?;
    Ok(out)
}

/// What there is of suggestions on this node, for another one.
pub fn suggestions(snap: &Snapshot, req: &Request) -> Result<Vec<Option<Got>>> {
    Ok(suggest::look(snap, req)?.into_iter().map(|x| x.0).collect())
}

/// Only suggestions, without a search.
fn run_suggest(snap: &Snapshot, req: &Request, body: &Value) -> Result<Response> {
    let t0 = Instant::now();
    let mut visit = snap.far.as_ref().map(Far::visit);
    let mut taken = snap.room.start();
    let suggest = suggest(snap, req, body, visit.as_mut(), &mut taken)?;
    Ok(Response {
        show: Total::default(),
        took: t0.elapsed().as_millis(),
        total: 0,
        late: halt::own().is_over(),
        shards: Shards::new(snap, visit.as_ref())?,
        max_score: None,
        hits: vec![],
        places: vec![],
        aggs: None,
        suggest,
        typed: false,
        clusters: None,
        taken,
        profile: None,
    })
}

/// The closest vectors here and on other nodes.
fn with_others(
    v: &mut Visit<'_>,
    req: &Request,
    body: &str,
    mut here: Vec<Vec<Near>>,
) -> Result<Vec<Vec<Near>>> {
    for l in v.nearest(body, req.now)? {
        here.iter_mut().zip(l).for_each(|(a, b)| a.extend(b));
    }
    Ok(req.closest(here))
}

/// The same for a search that does nothing else.
fn closest_everywhere(snap: &Snapshot, req: &Request, body: &Value) -> Result<Vec<Vec<Near>>> {
    let here = nearest(snap, req);
    let Some(far) = &snap.far else { return here };
    let mut v = far.visit();
    v.measure(req.profile.as_ref());
    with_others(&mut v, req, &body.to_string(), here?)
}

/// Shows only the first hits, and gives back the others.
fn run_some(snap: &Snapshot, req: &Request, body: &Value, first: usize) -> Result<(Response, Vec<Hit>)> {
    if let Some(f) = &req.fused {
        return retrieve::run(f, snap, req, body, first);
    }
    if req.only_suggests {
        return Ok((run_suggest(snap, req, body)?, vec![]));
    }
    let halt = halt::own();
    let t0 = Instant::now();
    let failure = Failure::new(req.hides());
    let mut near = match &req.known {
        Some(k) => k.near.clone(),
        None if req.knn.is_empty() => vec![],
        None => nearest(snap, req)?,
    };
    let mut visit = None;
    let (mut out, shown, mut info, text);
    match &snap.far {
        None => {
            text = String::new();
            Look { fruit: out, shown, info } = look(snap, req, &near, &failure)?;
        }
        Some(far) => {
            text = without_suggest(body).to_string();
            let mut v = far.visit();
            v.measure(req.profile.as_ref());
            if !req.knn.is_empty() && req.known.is_none() {
                near = with_others(&mut v, req, &text, near)?;
            }
            // Only what is not divided takes time here.
            let empty = snap.here.iter().all(|p| p.searcher.num_docs() == 0);
            let more =
                aggs::looks_back(&req.aggs) || aggs::looks_back(&req.globals) || !req.suggest.is_empty();
            let size = (req.from, req.size, first < req.size);
            let go = |v: &mut Visit<'_>| v.search((&text, req.now), &near, size, more, empty);
            let l;
            if empty {
                // What is wrong with a request shows here already.
                Look { fruit: out, shown, info } = look(snap, req, &near, &failure)?;
                l = go(&mut v)?;
            } else {
                let both = std::thread::scope(|s| {
                    let others = s.spawn(|| halt::during(&halt, || go(&mut v)));
                    let here = look(snap, req, &near, &failure);
                    (here, others.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                });
                (Look { fruit: out, shown, info }, l) = partial::both(both.0, both.1)?;
            }
            l.into_iter().for_each(|f| out.add(f));
            visit = Some(v);
        }
    }
    out.sort(req);
    if req.known.as_ref().is_some_and(|k| k.ranked) {
        out.hits.retain(|h| h.score != Some(0.0));
    }
    let best = || out.hits.iter().filter_map(|h| h.score).reduce(f32::max);
    // The best of all is only known if they are sorted by their scores, or if it was asked for.
    let max_score = out.best.or_else(|| if req.explicit_sort && !req.track_scores { None } else { best() });
    let mut page: Vec<Hit> = out.hits.into_iter().skip(req.from).take(req.size).collect();
    let left = page.split_off(first.min(page.len()));
    // The others are prepared by the node that has them.
    let own = shown.iter().filter(|x| !snap.is_far(*x.0));
    own.map(|x| x.1).try_for_each(|s| s.prepare(&page))?;
    let (mut hits, mut taken) = texts(snap, req, &text, &mut visit, &shown, &page)?;
    fetched(snap, req, &shown);
    let places = if req.explain && req.known.is_some() { page.clone() } else { vec![] };
    let broken = match &req.collapse {
        Some(c) => c.expand(snap, (req, body), &page, &mut hits, &mut taken)?,
        None => Broken::default(),
    };
    let mut aggs = None;
    for (defs, parts, total) in [(&req.aggs, out.aggs, out.count), (&req.globals, out.globals, 0)] {
        if !defs.is_empty() {
            info.total = total;
            if req.post_filter.is_some() && total == out.count && aggs::counts(defs) {
                info.total = unfiltered(snap, req, body)?;
            }
            let more = visit.as_mut().map(|v| aggs::More { visit: v, body: &text, tops: req.tops() });
            let v = aggs::finish(defs, parts, &info, (snap, req), more, &mut taken)?;
            aggs.get_or_insert_with(Map::new).extend(v);
        }
    }
    failure.check()?;
    let suggest = suggest(snap, req, body, visit.as_mut(), &mut taken)?;
    let r = Response {
        show: Total::default(),
        took: t0.elapsed().as_millis(),
        total: out.count,
        late: out.late,
        shards: Shards::new(snap, visit.as_ref())?.without(snap, broken)?,
        max_score,
        hits,
        places,
        aggs: aggs.map(Value::Object),
        suggest,
        typed: false,
        clusters: None,
        taken,
        profile: None,
    };
    Ok((r, left))
}

/// How many documents there are for aggregations, which do not care about `post_filter`.
fn unfiltered(snap: &Snapshot, req: &Request, body: &Value) -> Result<u64> {
    let mut b = body.clone();
    if let Some(o) = b.as_object_mut() {
        o.retain(|k, _| {
            matches!(
                k.as_str(),
                "query" | "knn" | "min_score" | "runtime_mappings" | "size" | "slice" | "pit"
            )
        });
    }
    Ok(run_some(snap, &req.again(&b)?, &b, 0)?.0.total)
}

impl Request {
    /// How many hits have to be found.
    fn top(&self) -> usize {
        if self.size == 0 {
            0
        } else {
            self.rescore.iter().map(|r| r.window).max().unwrap_or(0).max(self.from + self.size)
        }
    }

    /// How many vectors a part of `knn` wants.
    fn neighbors(&self, b: &Value) -> usize {
        b.get("k").and_then(Value::as_u64).map_or(self.size.max(1), |k| k as usize)
    }

    /// Of the closest vectors in several places, those that are the closest of all.
    fn closest(&self, mut l: Vec<Vec<Near>>) -> Vec<Vec<Near>> {
        for (l, b) in l.iter_mut().zip(&self.knn) {
            // Those of one index are in order already.
            l.sort_by(|a, b| b.score.total_cmp(&a.score).then(a.at.cmp(&b.at)));
            l.truncate(self.neighbors(b));
        }
        l
    }

    /// All `top_hits` in the aggregations, always in the same order.
    fn tops(&self) -> Vec<Arc<Request>> {
        let mut out = Vec::new();
        [&self.aggs, &self.globals].iter().for_each(|l| aggs::tops(l, &mut out));
        out
    }
}

/// Where Elasticsearch says that indices are if nothing else is known.
pub const TIER: &str = "data_content";

fn render_hit(on: Option<&Shown<'_>>, req: &Request, h: &Hit, taken: &mut Taken) -> Result<String> {
    let on = on.ok_or_else(|| anyhow::anyhow!("a hit of an index that was not searched"))?;
    let (idx, s) = (on.idx, on.searcher);
    if let Some(o) = if h.is_suggested() { on.nested(req, h)? } else { None } {
        taken.add_value(&o)?;
        return Ok(o.to_string());
    }
    let mut lap = Lap::new(on.taken.as_ref(), h.addr.segment_ord);
    let (id, src) = stored(s, &on.mapping, h.addr)?;
    lap.done(Phase::Stored, true);
    let score = h.score.map_or(Value::Null, fields::score_of);
    let mut o = String::from("{");
    if let Some(r) = on.reasons.as_ref().filter(|_| req.explain && !h.is_suggested()) {
        let shard = format!("[{}][{}]", idx.name, r.shard);
        let _ = write!(o, "\"_shard\":{},\"_node\":{},", json!(shard), json!(r.node));
    }
    let _ = write!(o, "\"_index\":{},", json!(idx.name));
    if !req.bare {
        let _ = write!(o, "\"_id\":{},", json!(id));
    }
    let _ = write!(o, "\"_score\":{score}");
    if req.version || req.seq_no {
        let st = idx.stamp(s, h.addr)?;
        if req.version {
            let _ = write!(o, ",\"_version\":{}", st.version);
            lap.done(Phase::Version, true);
        }
        if req.seq_no {
            let _ = write!(o, ",\"_seq_no\":{},\"_primary_term\":1", st.seq);
            lap.done(Phase::Number, true);
        }
    }
    let routing = idx.routing(s, h.addr)?;
    if let Some(r) = routing.as_ref().filter(|_| !req.bare) {
        let _ = write!(o, ",\"_routing\":{}", json!(r));
    }
    lap.done(Phase::Metadata, true);
    let parse = req.highlight.is_some()
        || !req.fields.is_empty()
        || !on.inner.is_empty()
        || req.source.needs_parsing();
    let parsed: Option<Value> = if parse { Some(source_of(&src)?) } else { None };
    match (&req.source, &parsed) {
        (SourceFilter::None, _) => {}
        _ if src.is_empty() => {}
        (f, Some(v)) if f.needs_parsing() => {
            let _ = write!(o, ",\"_source\":{}", f.apply(v));
        }
        _ => {
            let _ = write!(o, ",\"_source\":{src}");
        }
    }
    lap.done(Phase::Source, req.source != SourceFilter::None);
    let mut fields = Map::new();
    if let (Some(v), false) = (&parsed, req.fields.is_empty()) {
        let of = |p: Whence| req.fields.iter().filter(|w| w.from == p).collect::<Vec<_>>();
        on.fields(v, &of(Whence::Source), &mut fields);
        let stored = of(Whence::Stored);
        if !stored.is_empty() {
            let own = crate::storage::kept(s, &on.mapping, h.addr)?;
            let own = own.map(|s| source_of(&s)).transpose()?;
            on.stored(own.as_ref().unwrap_or(v), &stored, &mut fields);
        }
    }
    let columns = req.collapse.is_some() || req.fields.iter().any(|w| w.from == Whence::Column);
    if columns {
        lap.done(Phase::Fields, true);
    }
    let ignored = on.computed(h, &req.fields, &mut fields)?;
    for w in req.fields.iter().filter(|w| w.name.starts_with('_') && w.from != Whence::Stored) {
        let v = match (w.name.as_str(), w.from == Whence::Source) {
            ("_index", _) => json!(idx.name),
            ("_version", _) => json!(idx.stamp(s, h.addr)?.version),
            ("_id", true) => json!(id),
            ("_tier", true) => json!(TIER),
            ("_routing", true) if routing.is_some() => json!(routing),
            ("_ignored", _) if !ignored.is_empty() => {
                fields.insert(w.name.clone(), json!(ignored));
                continue;
            }
            _ => continue,
        };
        fields.insert(w.name.clone(), json!([v]));
    }
    if !ignored.is_empty() {
        let _ = write!(o, ",\"_ignored\":{}", json!(ignored));
    }
    if let Some(l) = fields.shift_remove(IGNORED_VALUES) {
        let _ = write!(o, ",\"ignored_field_values\":{l}");
    }
    if let (Some(c), Some(g)) = (&req.collapse, h.group.as_ref().filter(|g| !matches!(g, SortVal::Null))) {
        fields.entry(c.field.as_str()).or_insert_with(|| json!([g.json()]));
    }
    lap.done(if columns { Phase::Columns } else { Phase::Fields }, true);
    let mut marks = match (&parsed, &req.highlight) {
        (Some(v), Some(hl)) => on.highlighted(hl, h.addr, v, "")?,
        _ => Map::new(),
    };
    on.percolated(req.highlight.as_ref(), h.addr, (&mut fields, &mut marks))?;
    if !fields.is_empty() {
        let _ = write!(o, ",\"fields\":{}", Value::Object(fields));
    }
    if !marks.is_empty() {
        let _ = write!(o, ",\"highlight\":{}", Value::Object(marks));
    }
    lap.done(Phase::Highlight, req.highlight.is_some());
    if let Some(v) = &parsed {
        if !on.inner.is_empty() {
            let r = on.searcher.segment_reader(h.addr.segment_ord);
            let first = Level::open(r, idx.fields.names, None)?.start(h.addr.doc_id);
            let _ = write!(o, ",\"inner_hits\":{}", on.inner_hits(h, first, (h.addr.doc_id, &id, v))?);
        }
    }
    lap.done(Phase::InnerHits, !on.inner.is_empty());
    if req.explicit_sort && !h.is_suggested() {
        let _ = write!(o, ",\"sort\":{}", req.shown_sort(h, &on.units));
    }
    if let Some(l) = on.names.show.show(on.names_of(h)) {
        let _ = write!(o, ",\"matched_queries\":{l}");
    }
    lap.done(Phase::Names, !on.names.is_empty());
    if let Some(w) = if req.explain && !h.is_suggested() { on.why(req, h)? } else { None } {
        if on.reasons.as_ref().is_some_and(|r| r.query.as_ref().is_some_and(|q| why::is_about_one(&**q))) {
            let _ = write!(o, ",\"matched\":{}", w.matched);
        }
        let _ = write!(o, ",\"_explanation\":{}", w.json());
    }
    lap.done(Phase::Explain, req.explain);
    o.push('}');
    // Many of them wait for the others.
    o.shrink_to_fit();
    taken.add(o.len())?;
    Ok(o)
}

impl Reasons {
    fn new(snap: &Snapshot, p: &Place, req: &Request, q: &Q, again: &[Q]) -> Reasons {
        Reasons {
            shard: p.number,
            node: snap.node.clone(),
            query: Some(q.box_clone()),
            boost: req.boosts.iter().find(|b| b.0 == p.idx.name).map_or(1.0, |b| b.1),
            again: again.iter().map(|q| q.box_clone()).collect(),
        }
    }
}

/// Renders the hits of a request that is part of another one: `top_hits`.
pub struct Renderer<'a> {
    request: Arc<Request>,
    shown: BTreeMap<usize, Shown<'a>>,
    failure: Failure,
}

impl<'a> Renderer<'a> {
    /// `main` is the request around it, whose query matched the hits.
    pub fn new(snap: &'a Snapshot, request: Arc<Request>, main: &Request) -> Result<Renderer<'a>> {
        let failure = Failure::new(main.hides());
        let mut shown = BTreeMap::new();
        for p in snap.asked(main.only.as_ref()) {
            let m = p.idx.mapping.read();
            let ctx = ctx_of(&p.idx, &m, &p.searcher, main, &failure);
            let Asks { query, names, again, percolates, .. } = asks(&ctx, main)?;
            let reasons = main.tell.then(|| Reasons::new(snap, p, main, &query, &again));
            let place = (p.at, &*p.idx, &p.searcher);
            let mut own = Shown::new(&ctx, place, &request, query, (vec![], names))?;
            own.percolate(&percolates);
            own.name(main.names);
            own.explain(reasons);
            shown.insert(p.at, own);
        }
        Ok(Renderer { request, shown, failure })
    }

    pub fn render(&self, hits: Vec<Hit>, taken: &mut Taken) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        self.shown.values().try_for_each(|s| s.prepare(&hits))?;
        for h in hits {
            let on = self.shown.get(&h.index);
            let v = match on.map(|on| on.nested(&self.request, &h)).transpose()?.flatten() {
                Some(v) => v,
                None => serde_json::from_str(&render_hit(on, &self.request, &h, &mut Taken::default())?)?,
            };
            taken.add_value(&v)?;
            out.push(v);
        }
        self.failure.check()?;
        Ok(out)
    }
}

/// Where a document is in which it is shown what queries match.
struct Paper<'a> {
    index: &'a str,
    searcher: &'a Searcher,
    fields: &'a crate::storage::Fields,
    mapping: &'a Mapping,
    /// How long a text may be.
    limit: usize,
}

impl Paper<'_> {
    /// Shows what matches in a document, or in an object of it at a path. There is one query for each field.
    fn show(
        &self,
        hl: &Highlight,
        addr: DocAddress,
        (v, path): (&Value, &str),
        queries: &[&dyn Query],
    ) -> Result<Map<String, Value>> {
        let wanted = hl.fields.iter().map(|(name, _)| {
            let name = name.clone();
            Wanted { name, format: None, unmapped: false, from: Whence::Source }
        });
        let wanted: Vec<_> = wanted.collect();
        let mut all = Map::new();
        values::fields_at(self.mapping, v, path, &wanted.iter().collect::<Vec<_>>(), &mut all);
        let mut values = Map::new();
        all.shift_remove(IGNORED_VALUES);
        for (name, l) in all {
            self.spread(name, l, &mut values);
        }
        let holds = |q: &dyn Query| {
            let r = self.searcher.segment_reader(addr.segment_ord);
            let w = q.weight(EnableScoring::disabled_from_searcher(self.searcher));
            let found = w.and_then(|w| Ok(w.scorer(r, 1.0)?.seek_danger(addr.doc_id)));
            found.is_ok_and(|f| f == SeekDangerResult::Found)
        };
        let page = highlight::Page {
            index: self.index,
            doc: addr.doc_id,
            fields: self.fields,
            mapping: self.mapping,
            limit: self.limit,
            values,
            holds: &holds,
        };
        page.show(hl, queries)
    }

    /// Adds the values of a field, those in objects of `nested` fields under their own names.
    fn spread(&self, name: String, l: Value, out: &mut Map<String, Value>) {
        let Value::Array(l) = l else { return };
        if !self.mapping.is_nested(&name) {
            let to = out.entry(name).or_insert_with(|| json!([]));
            to.as_array_mut().unwrap().extend(l);
            return;
        }
        for (k, l) in
            l.into_iter().filter_map(|v| if let Value::Object(o) = v { Some(o) } else { None }).flatten()
        {
            self.spread(format!("{name}.{k}"), l, out);
        }
    }
}

impl<'a> Shown<'a> {
    fn new(
        ctx: &Ctx<'_>,
        (at, idx, searcher): (usize, &'a Idx, &'a Searcher),
        req: &Request,
        query: Q,
        (inner, names): (Vec<Inner>, Vec<(String, Q)>),
    ) -> Result<Shown<'a>> {
        check_formats(ctx, &req.fields)?;
        let runtime = ctx.mapping.runtime.values().chain(&req.runtime);
        let asked = req.fields.iter().filter(|w| w.from != Whence::Stored);
        let wanted = runtime.filter(|r| asked.clone().any(|w| glob(&w.name, &r.name)));
        let computed: BTreeMap<_, _> = wanted
            .filter_map(|r| match ctx.resolve(&r.name) {
                Target::Runtime(b) => Some((r.name.clone(), b)),
                _ => None,
            })
            .collect();
        let mut marked = Vec::new();
        for (_, o) in req.highlight.iter().flat_map(|h| &h.fields) {
            marked.push(o.query.as_ref().map(|q| ctx.parse(q)).transpose()?);
            ctx.inner.borrow_mut().clear();
        }
        let mut objects = Vec::new();
        for i in inner {
            let ctx = ctx.inside(match &i.of {
                Inside::Objects(path) => Some(path.clone()),
                Inside::Kin(_) => None,
            });
            let sort = i.request.plan_sort(&ctx)?;
            let shown = Shown::new(&ctx, (at, idx, searcher), &i.request, i.query, (i.inner, i.names))?;
            objects.push(Objects { name: i.name, of: i.of, request: i.request, sort, shown });
        }
        Ok(Shown {
            at,
            idx,
            searcher,
            columns: columns_of(ctx, &req.fields)?,
            mapping: if req.fields.is_empty() && req.highlight.is_none() {
                ctx.mapping.emptied()
            } else {
                ctx.mapping.clone()
            },
            query,
            marked,
            inner: objects,
            computed: computed.into_iter().collect(),
            scripts: req.script_fields.clone(),
            env: (!req.script_fields.is_empty()).then(|| ctx.env()),
            units: req.sort.iter().map(|s| Unit::of(ctx, s)).collect(),
            open: RefCell::default(),
            names: Named::new(names),
            percolates: vec![],
            reasons: None,
            taken: None,
        })
    }

    /// Whether to measure how long it takes to show the hits.
    fn measure(&mut self, on: bool) {
        self.taken = on.then(Fetched::default);
    }

    /// Lets hits know what it takes to explain them, also the objects inside.
    fn explain(&mut self, r: Option<Reasons>) {
        let Some(r) = r else { return };
        for o in &mut self.inner {
            let query = Some(o.shown.query.box_clone());
            o.shown.explain(Some(Reasons {
                node: r.node.clone(),
                query,
                boost: 1.0,
                shard: r.shard,
                again: vec![],
            }));
        }
        self.reasons = Some(r);
    }

    /// Why a hit counts what it does, and whether that is what a query for just this document asks.
    fn why(&self, req: &Request, h: &Hit) -> Result<Option<Why>> {
        let Some(Reasons { query: Some(q), boost, again, .. }) = &self.reasons else { return Ok(None) };
        let reader = self.searcher.segment_reader(h.addr.segment_ord);
        let hidden = self.idx.mapping.read().hidden_objects();
        let numbers = Numbers::open(reader, self.idx.fields.names, &hidden)?;
        let at = why::At { searcher: self.searcher, reader, doc: h.addr.doc_id, numbers: &numbers };
        let mut w = at.why(&**q, *boost)?;
        if let Some(s) = h.score.filter(|_| !req.knn.is_empty()) {
            w = w.with_vectors(s);
        }
        let now = again.iter().map(|q| at.why(&**q, 1.0)).collect::<Result<Vec<_>, _>>()?;
        let steps: Vec<_> =
            req.rescore.iter().zip(&now).map(|(r, n)| (r, n.matched.then(|| n.value()))).collect();
        // Only what was among the best has the new score.
        let looked = Rescore::looked(&steps, w.value(), h.score);
        for ((r, now), looked) in req.rescore.iter().zip(now).zip(looked) {
            w = r.why(w, looked.then_some(now));
        }
        Ok(Some(w))
    }

    /// Says which documents the stored queries were asked about, also to the objects inside.
    fn percolate(&mut self, l: &[Arc<Asking>]) {
        self.percolates = l.to_vec();
        self.inner.iter_mut().for_each(|o| o.shown.percolate(l));
    }

    /// Says how the names of queries are shown, also in the objects inside.
    fn name(&mut self, how: Names) {
        self.names.show = how;
        self.inner.iter_mut().for_each(|o| o.shown.name(how));
    }

    /// Has to be called with the hits that are to be shown.
    fn prepare(&self, hits: &[Hit]) -> Result<()> {
        let begin = Instant::now();
        self.names.look(self.at, self.searcher, hits)?;
        if let Some(t) = &self.taken {
            t.before(Phase::Names, begin);
        }
        Ok(())
    }

    /// Which queries match, and what they count.
    fn names_of(&self, h: &Hit) -> Vec<(String, Score)> {
        let mut l = self.names.of(h.addr);
        // The closest vectors are only known where they were compared.
        l.extend(h.extra.iter().filter_map(|v| Some((v[0].as_str()?.to_string(), v[1].as_f64()? as Score))));
        l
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
        let at = DocAddress::new(h.addr.segment_ord, root);
        let (id, src) = stored(self.searcher, &m, at)?;
        for path in m.nested_paths() {
            if Level::open(r, self.idx.fields.names, Some(&path))?.contains(d) {
                let mut o = self.object_hit(req, h, &path, (root, &id, &source_of(&src)?))?;
                if !h.is_suggested() {
                    o["sort"] = req.shown_sort(h, &self.units);
                }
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
        values::fields_at(&self.mapping, v, "", wanted, out);
    }

    /// The same for `stored_fields`.
    fn stored(&self, v: &Value, wanted: &[&Wanted], out: &mut Map<String, Value>) {
        values::stored(&self.mapping, v, wanted, out);
    }

    /// Shows where the query matched in a document, or in an object of it at `path`.
    fn highlighted(
        &self,
        hl: &Highlight,
        addr: DocAddress,
        v: &Value,
        path: &str,
    ) -> Result<Map<String, Value>> {
        if !self.mapping.analyzed {
            let whole = match path {
                "" => v.clone(),
                p => p.rsplit('.').fold(v.clone(), |v, k| json!({ k: v })),
            };
            return Ok(Marker::new(hl).run(&*self.query, self.idx, &whole));
        }
        let paper = Paper {
            index: &self.idx.name,
            searcher: self.searcher,
            fields: &self.idx.fields,
            mapping: &self.mapping,
            limit: self.most_marked(),
        };
        let queries: Vec<_> = self.marked.iter().map(|q| q.as_deref().unwrap_or(&*self.query)).collect();
        paper.show(hl, addr, (v, path), &queries)
    }

    /// How long a text may be that is highlighted.
    fn most_marked(&self) -> usize {
        let limit = setting(&self.idx.settings.read(), "highlight.max_analyzed_offset").map(fields::text);
        limit.and_then(|n| n.parse().ok()).unwrap_or(1_000_000)
    }

    /// For each `percolate`: which of its documents the query that is stored in a hit matches, and where.
    fn percolated(
        &self,
        hl: Option<&Highlight>,
        addr: DocAddress,
        (fields, marks): (&mut Map<String, Value>, &mut Map<String, Value>),
    ) -> Result<()> {
        let r = self.searcher.segment_reader(addr.segment_ord);
        for a in &self.percolates {
            let Some(v) = a.open(r)?.get(addr.doc_id)? else { continue };
            let ctx = a.ctx();
            let query = ctx.parse(&v)?;
            let found: Vec<usize> = a.found(&*query, false)?.into_iter().map(|x| x.0).collect();
            let (mut key, mut start) = ("_percolator_document_slot".to_string(), String::new());
            if self.percolates.len() > 1 {
                key = format!("{key}_{}", a.title());
                start = format!("{}_", a.title());
            }
            // Of two with the same name, the first one is shown.
            if found.is_empty() || fields.contains_key(&key) {
                continue;
            }
            let mut names: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            for (name, q) in ctx.names.take() {
                let l = a.found(&*ctx.whole(q), false)?;
                l.into_iter().for_each(|(n, _)| names.entry(n).or_default().push(name.clone()));
            }
            fields.insert(key.clone(), json!(found));
            for (n, l) in names.into_iter().filter(|x| found.contains(&x.0)) {
                fields.insert(format!("{key}_{n}_matched_queries"), json!(l));
            }
            let Some(hl) = hl else { continue };
            let own = hl.fields.iter().map(|(_, o)| o.query.as_ref().map(|q| ctx.parse(q)).transpose());
            let own = own.collect::<Result<Vec<_>>>()?;
            let queries: Vec<_> = own.iter().map(|q| q.as_deref().unwrap_or(&*query)).collect();
            let l = &a.loose;
            let paper = Paper {
                index: &self.idx.name,
                searcher: &l.searcher,
                fields: &l.fields,
                mapping: &l.mapping,
                limit: self.most_marked(),
            };
            for n in found {
                let Some(d) = l.number(n) else { continue };
                let of = if a.list { format!("{start}{n}_") } else { start.clone() };
                let m = paper.show(hl, DocAddress::new(0, d), (&l.sources[n], ""), &queries)?;
                marks.extend(m.into_iter().map(|(f, v)| (format!("{of}{f}"), v)));
            }
        }
        Ok(())
    }

    /// Runtime fields and `script_fields`.
    fn computed(&self, h: &Hit, wanted: &[Wanted], out: &mut Map<String, Value>) -> Result<Vec<String>> {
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
            let hosts = hosts.collect();
            let columns = self.columns.iter().map(|(_, t, _)| Col::open(r, t)).collect::<Result<_, _>>()?;
            let ignored = Col::open(r, &Target::Keyword(IGNORED.into()))?;
            e.insert(Opened { computed: cols, hosts, columns, ignored });
        }
        let Opened { computed, hosts, columns, ignored } = &open[&h.addr.segment_ord];
        for ((name, t, format), c) in self.columns.iter().zip(columns) {
            let l = shown_column(c, t, &self.mapping, format.as_ref(), h.addr.doc_id);
            // One way to show a field is enough: that of `fields`, or else the last.
            let shown = |w: &Wanted| w.from == Whence::Source && glob(&w.name, name);
            if !l.is_empty() && !(out.contains_key(name) && wanted.iter().any(shown)) {
                out.insert(name.clone(), Value::Array(l));
            }
        }
        if !wanted.is_empty() {
            for (name, v) in self.mapping.constants() {
                if wanted.iter().any(|w| w.from == Whence::Source && glob(&w.name, name)) {
                    out.insert(name.clone(), json!([v]));
                }
            }
        }
        for ((name, b), c) in self.computed.iter().zip(computed) {
            let mut l = Vec::new();
            c.each_number(&[h.addr.doc_id], |_, raw| {
                let mut asked = wanted.iter().rev().filter(|w| w.from != Whence::Stored);
                let f = asked.find(|w| glob(&w.name, name)).and_then(|w| w.format.as_ref());
                l.push(match (b.ty, f) {
                    (Type::Date, Some(Format { date: Ok(f), .. })) => json!(f.write(raw as i64, Zone::UTC)),
                    _ => docs::show(b, raw, c),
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
        let mut l = Vec::new();
        ignored.each(&[h.addr.doc_id], |_, ord| l.push(ignored.string(ord)));
        Ok(l)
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
        let mut o = json!({"_index": self.idx.name, "_id": id, "_nested": nested, "_score": h.score.map(fields::score_of)});
        self.prepare(std::slice::from_ref(h))?;
        if let Some(l) = self.names.show.show(self.names.of(h.addr)) {
            o["matched_queries"] = l;
        }
        if let (true, Some(r)) = (req.explain, &self.reasons) {
            o["_shard"] = json!(format!("[{}][{}]", self.idx.name, r.shard));
            o["_node"] = json!(r.node);
            o["_explanation"] = self.why(req, h)?.map_or(Value::Null, |w| w.json());
        }
        if req.source != SourceFilter::None && self.idx.keeps_source() {
            o["_source"] = req.source.within(path, &v);
        }
        let mut fields = Map::new();
        if !req.fields.is_empty() {
            let others: Vec<&Wanted> = req.fields.iter().filter(|w| w.from != Whence::Column).collect();
            values::fields_at(&self.mapping, &v, path, &others, &mut fields);
        }
        self.computed(h, &req.fields, &mut fields)?;
        if let Some(l) = fields.shift_remove(IGNORED_VALUES) {
            o["ignored_field_values"] = l;
        }
        let mut marks = match &req.highlight {
            Some(hl) => self.highlighted(hl, h.addr, &v, path)?,
            None => Map::new(),
        };
        self.percolated(req.highlight.as_ref(), h.addr, (&mut fields, &mut marks))?;
        if !fields.is_empty() {
            o["fields"] = Value::Object(fields);
        }
        if !marks.is_empty() {
            o["highlight"] = Value::Object(marks);
        }
        if !self.inner.is_empty() {
            let start = Level::open(r, names, Some(path))?.start(h.addr.doc_id).max(first);
            o["inner_hits"] = self.inner_hits(h, start, whole)?;
        }
        Ok(o)
    }

    /// The parent or the children of a hit that match.
    fn kin(&self, h: &Hit, i: &Objects<'_>, k: &Kin) -> Result<Value> {
        let r = self.searcher.segment_reader(h.addr.segment_ord);
        let (mut hits, mut max, mut total) = (vec![], None, 0);
        if let Some(value) = k.value_of(r, h.addr.doc_id)? {
            let main = Main {
                ranks: ranks(self.searcher)?,
                sort: i.sort.clone(),
                top: i.request.top(),
                track_scores: i.request.wants_scores(),
                ..Main::plain(h.index)
            };
            let mut f = self.idx.crew.search(self.searcher, &k.with(&value), &main)?;
            f.sort(&i.request);
            (total, max) = (f.count, f.best.filter(|_| i.request.size > 0));
            f.hits.truncate(i.request.top());
            f.hits.drain(..i.request.from.min(f.hits.len()));
            i.shown.prepare(&f.hits)?;
            for h in &f.hits {
                let s = render_hit(Some(&i.shown), &i.request, h, &mut Taken::default())?;
                hits.push(serde_json::from_str(&s)?);
            }
        }
        let total = json!({"value": total, "relation": "eq"});
        let hits: Value = Value::Array(hits);
        Ok(json!({"hits": {"total": total, "max_score": max.map(fields::score), "hits": hits}}))
    }

    /// The objects of `nested` fields, among those from `first` on, that made something match.
    fn inner_hits(&self, h: &Hit, first: DocId, whole: (DocId, &str, &Value)) -> Result<Value> {
        let r = self.searcher.segment_reader(h.addr.segment_ord);
        let mut out = Map::new();
        for i in &self.inner {
            let path = match &i.of {
                Inside::Objects(path) => path,
                Inside::Kin(k) => {
                    out.insert(i.name.clone(), self.kin(h, i, k)?);
                    continue;
                }
            };
            let level = Level::open(r, self.idx.fields.names, Some(path))?;
            let w = i.shown.query.weight(EnableScoring::enabled_from_searcher(self.searcher))?;
            let mut s = w.scorer(r, 1.0)?;
            let (mut docs, mut scores) = (vec![], vec![]);
            lazy::among(
                &mut *s,
                first,
                h.addr.doc_id,
                |d| level.contains(d),
                |d, s| {
                    docs.push(d);
                    scores.push(s.score());
                },
            );
            let sort =
                open_sort(&i.sort, At { index: h.index, segment: h.addr.segment_ord, rank: h.rank }, r)?;
            let (mut found, mut keys) = (vec![], vec![]);
            for (docs, scores) in docs.chunks(64).zip(scores.chunks(64)) {
                rank(&sort, docs, scores, &mut keys);
                found.extend(keys.iter().enumerate().map(|(i, k)| (*k, docs[i], bits(scores, i))));
            }
            found.sort_unstable();
            let max = scores.iter().copied().reduce(f32::max);
            let max = max.filter(|_| i.request.wants_scores() && i.request.size > 0);
            let mut hits = Vec::new();
            for (k, d, s) in found.iter().skip(i.request.from).take(i.request.size) {
                let (sort, score) = sort_values(&sort, *k);
                let score = score.or(i.request.track_scores.then(|| f32::from_bits(*s)));
                let addr = DocAddress::new(h.addr.segment_ord, *d);
                let h = Hit { index: h.index, rank: h.rank, addr, score, sort, group: None, extra: vec![] };
                let mut v = i.shown.object_hit(&i.request, &h, path, whole)?;
                if i.request.explicit_sort {
                    v["sort"] = i.request.shown_sort(&h, &i.shown.units);
                }
                hits.push(v);
            }
            let total = json!({"value": found.len(), "relation": "eq"});
            out.insert(
                i.name.clone(),
                json!({"hits": {"total": total, "max_score": max.map(fields::score), "hits": hits}}),
            );
        }
        Ok(Value::Object(out))
    }
}

/// A document as it is on disk, where nothing is one that is not kept.
pub fn source_of(s: &str) -> Result<Value> {
    Ok(if s.is_empty() { json!({}) } else { serde_json::from_str(s)? })
}

/// The fields of `docvalue_fields`.
fn columns_of(ctx: &Ctx<'_>, wanted: &[Wanted]) -> Result<Vec<(String, Target, Option<Format>)>> {
    let mut out = Vec::new();
    let m = ctx.mapping;
    for w in wanted.iter().filter(|w| w.from == Whence::Column) {
        let names = match w.name.contains('*') {
            true => m.list().into_iter().filter(|f| f.3 && glob(&w.name, &f.0)).map(|f| f.0).collect(),
            false => vec![w.name.clone()],
        };
        for name in names {
            let t = ctx.column(&name);
            let real = m.real(&name);
            match t {
                Target::Unmapped if m.type_name(real) == "binary" && !m.rules(real).columns => {}
                // The column of a range has nothing that could be shown.
                Target::Runtime(_) | Target::Unmapped | Target::Range(..) => continue,
                Target::Shape(_) if w.name.contains('*') => continue,
                Target::Shape(_) => {
                    let m = "scripts and term aggs are not supported by geo_shape or shape doc values";
                    return Err(EsError::bad("unsupported_operation_exception", m).into());
                }
                _ => {}
            }
            m.sorts(&name).map_err(|e| EsError::bad("illegal_argument_exception", e))?;
            out.push((name, m.exact(t), w.format.clone()));
        }
    }
    Ok(out)
}

/// The values a document has in a column, in order.
fn shown_column(c: &Col, t: &Target, m: &Mapping, format: Option<&Format>, d: DocId) -> Vec<Value> {
    let mut all = Vec::new();
    c.each_number(&[d], |_, raw| all.push(raw));
    // Texts are found in the order of the dictionary, and numbers in that of the document.
    if c.is_int() && !matches!(t, Target::Geo(_)) {
        all.sort_unstable_by_key(|raw| *raw as i64);
    }
    let mut out = Vec::new();
    for raw in all {
        out.push(match (t, format) {
            (Target::Date(_), Some(Format { date: Ok(f), .. })) => json!(f.write(raw as i64, Zone::UTC)),
            (Target::Date(p), _) => json!(m.rules(p).format().write(raw as i64, Zone::UTC)),
            (Target::Nanos(p), format) => {
                let own = || m.rules(p).format();
                let f = format.and_then(|f| f.date.as_ref().ok()).unwrap_or_else(own);
                json!(f.write_fine(Fine::of(raw as i64), Zone::UTC))
            }
            (Target::Long(_) | Target::Double(_), Some(Format { number: Ok(f), .. })) => {
                json!(f.write(c.as_f64(raw)))
            }
            (Target::Geo(_), _) => {
                let (lat, lon) = geo::unpack(raw as i64);
                json!(format!("{lat:?}, {lon:?}"))
            }
            (Target::Bool(_), _) => json!(raw),
            _ if c.is_text() => json!(c.string(raw)),
            _ if c.is_float() => json!(f64::from_bits(raw)),
            (Target::Double(_), _) => json!(c.as_f64(raw)),
            _ if c.is_int() => json!(raw as i64),
            _ => json!(raw),
        });
    }
    if !c.is_text() && !c.is_int() {
        out.sort_by(|a, b| match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a.total_cmp(&b),
            _ => Ordering::Equal,
        });
    }
    if let Target::Bool(_) = t {
        out.iter_mut().for_each(|v| *v = json!(*v == 1));
    }
    out
}

/// Fails if a field cannot be shown in the format that is asked for.
fn check_formats(ctx: &Ctx<'_>, wanted: &[Wanted]) -> Result<()> {
    let bad = |m: String| Err(EsError::bad("illegal_argument_exception", m).into());
    for w in wanted {
        let Some(f) = &w.format else { continue };
        for (name, ty) in ctx.mapping.fields.iter().filter(|(n, _)| glob(&w.name, n)) {
            let many = w.name.contains('*');
            match (ty, &f.date, &f.number) {
                (FieldType::Date | FieldType::Range(Span::Date), Err(m), _) => return bad(m.clone()),
                (FieldType::Long | FieldType::Double, _, Err(m)) if w.from == Whence::Column => {
                    return bad(m.clone())
                }
                (FieldType::Date | FieldType::Range(Span::Date), ..) => {}
                (FieldType::GeoPoint | FieldType::GeoShape, ..) if w.from == Whence::Source => {
                    if !many && !matches!(&*f.pattern, "wkt" | "geojson") {
                        let m =
                            format!("error fetching [{name}]: Unrecognized geometry format [{}].", f.pattern);
                        return bad(m);
                    }
                }
                (FieldType::Long | FieldType::Double, ..) if w.from == Whence::Column => {}
                _ if many => {}
                _ => return bad(format!("Field [{name}] does not support formats here")),
            }
        }
    }
    Ok(())
}

/// The nth object at a path, counting those in lists of lists.
fn object_at(v: &Value, path: &str, n: usize) -> Value {
    fn visit(v: &Value, path: &str, left: &mut usize) -> Option<Value> {
        match v {
            Value::Array(a) => a.iter().find_map(|v| visit(v, path, left)),
            Value::Object(_) if path.is_empty() && *left == 0 => Some(v.clone()),
            Value::Object(_) if path.is_empty() => {
                *left -= 1;
                None
            }
            Value::Object(o) => o.iter().find_map(|(k, v)| {
                let k = k.trim_end_matches('.');
                let after = |long: &str, short: &str| {
                    let rest = long.strip_prefix(short)?;
                    if rest.is_empty() {
                        return Some(String::new());
                    }
                    rest.strip_prefix('.').map(str::to_string)
                };
                match (after(path, k), after(k, path)) {
                    (Some(rest), _) => visit(v, &rest, left),
                    // A name with dots that goes on in such an object.
                    (_, Some(rest)) => visit(&json!({rest: v}), "", left),
                    _ => None,
                }
            }),
            _ => None,
        }
    }
    let mut left = n;
    visit(v, path, &mut left).unwrap_or(Value::Null)
}

/// Every match on this node: no window limit. Only versions before 0.12 ask for it.
pub fn all_hits(snap: &Snapshot, req: &Request, limit: usize) -> Result<Vec<Hit>> {
    let mut hits = Vec::new();
    let failure = Failure::new(req.hides());
    for p in &snap.here {
        let (q, sort) = {
            let m = p.idx.mapping.read();
            let ctx = ctx_of(&p.idx, &m, &p.searcher, req, &failure);
            let sort =
                req.sort.iter().map(|s| plan_sort(&ctx, s, p.idx.fields.names)).collect::<Result<_>>()?;
            (ctx.visible(ctx.parse(&req.query)?)?, sort)
        };
        let c = Main {
            index: p.at,
            ranks: p.data().ranks(&p.searcher)?,
            sort,
            top: limit + 1,
            after: None,
            edge: None,
            aggs: Arc::new(vec![]),
            min_score: None,
            post: None,
            collapse: None,
            halt: halt::own(),
            track_scores: false,
            taken: None,
        };
        let f = p.idx.crew.search(&p.searcher, &q, &c);
        halt::check()?;
        hits.extend(f?.hits);
        few(hits.len(), limit)?;
    }
    failure.check()?;
    Ok(hits)
}

fn few(n: usize, limit: usize) -> Result<()> {
    if n > limit {
        let m = format!("scroll is limited to {limit} documents, narrow the query or use search_after");
        return Err(EsError::bad("illegal_argument_exception", m).into());
    }
    Ok(())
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
                let f = Sieve { includes, excludes, hollow: excludes.iter().any(|e| e.contains('*')) };
                f.sift(v, path, includes.is_empty()).unwrap_or_else(|| json!({}))
            }
            _ => v.clone(),
        }
    }
}

/// Takes fields out of a document.
struct Sieve<'a> {
    includes: &'a [String],
    excludes: &'a [String],
    /// Whether an object that lost all its fields is left behind, as Elasticsearch does it when
    /// there is a wildcard in what is excluded. It never is in a list.
    hollow: bool,
}

impl Sieve<'_> {
    /// What is left of a value, unless that is nothing. What was empty before stays.
    fn sift(&self, v: &Value, path: &str, kept: bool) -> Option<Value> {
        match v {
            Value::Object(o) => {
                let (mut out, mut cut) = (Map::new(), false);
                for (k, v) in o {
                    let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                    if self.excludes.iter().any(|e| glob(e, &p)) {
                        cut = true;
                        continue;
                    }
                    let kept = kept || self.includes.iter().any(|i| glob(i, &p));
                    match (self.sift(v, &p, kept), v) {
                        (Some(v), _) => drop(out.insert(k.clone(), v)),
                        (None, Value::Object(_)) if self.hollow && kept => {
                            out.insert(k.clone(), json!({}));
                        }
                        (None, Value::Array(_)) if self.hollow && kept => {
                            drop(out.insert(k.clone(), json!([])))
                        }
                        _ => cut = true,
                    }
                }
                (!out.is_empty() || kept && !cut).then_some(Value::Object(out))
            }
            Value::Array(a) if a.iter().any(|v| v.is_object() || v.is_array()) => {
                let l: Vec<Value> = a.iter().filter_map(|v| self.sift(v, path, kept)).collect();
                (!l.is_empty()).then_some(Value::Array(l))
            }
            v => kept.then(|| v.clone()),
        }
    }
}

/// Visits all values of a document with their dotted path.
pub fn flat(v: &Value, path: &str, f: &mut impl FnMut(&str, &Value)) {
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

/// Shows what matched in an index of version 0.9 or older, which keeps less of what it did with texts.
struct Marker {
    fields: Vec<String>,
    pre: String,
    post: String,
    size: usize,
    count: usize,
}

impl Marker {
    fn new(h: &Highlight) -> Marker {
        let size = |n: i64, usual| usize::try_from(n).unwrap_or(usual);
        Marker {
            fields: h.fields.iter().map(|f| f.0.clone()).collect(),
            pre: h.all.pre.clone(),
            post: h.all.post.clone(),
            size: size(h.all.size, 100),
            count: size(h.all.count, 5),
        }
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
