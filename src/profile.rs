//! `profile`: how long the parts of a search take. What it finds does not depend on that. The queries stay as they are,
//! and only what runs them gets a clock.
//!
//! The answer looks like that of Elasticsearch: what its clocks tell apart has the same names here, also where nothing
//! in this server does such a thing, which then takes no time.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::Instant;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{
    AllScorer, BooleanQuery, BooleanWeight, EmptyScorer, EnableScoring, Explanation, Occur, Query, Scorer,
    SumCombiner, Weight,
};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, COLLECT_BLOCK_BUFFER_LEN};

use crate::lazy::waits;
use crate::query::why;

/// How long something took, and how often it was done.
#[derive(Default)]
pub struct Spent {
    nanos: AtomicU64,
    times: AtomicU64,
}

fn nanos(since: Instant) -> u64 {
    since.elapsed().as_nanos() as u64
}

impl Spent {
    pub fn add(&self, since: Instant, times: u64) {
        self.put(nanos(since), times);
    }

    pub fn put(&self, nanos: u64, times: u64) {
        self.nanos.fetch_add(nanos, Relaxed);
        self.times.fetch_add(times, Relaxed);
    }

    pub fn nanos(&self) -> u64 {
        self.nanos.load(Relaxed)
    }

    pub fn times(&self) -> u64 {
        self.times.load(Relaxed)
    }
}

/// How long all of it took, and each of it by its name.
pub fn breakdown<'a>(l: impl Iterator<Item = (&'a str, Option<&'a Spent>)>) -> (u64, Value) {
    let (mut all, mut out) = (0, Map::new());
    for (name, s) in l {
        let (n, times) = s.map_or((0, 0), |s| (s.nanos(), s.times()));
        all += n;
        out.insert(name.into(), json!(n));
        out.insert(format!("{name}_count"), json!(times));
    }
    (all, Value::Object(out))
}

/// What is told apart in a query.
#[derive(Clone, Copy)]
enum Step {
    /// Goes to the next document.
    Next,
    /// Goes to a document, or to the next one behind it.
    Advance,
    Score,
    /// Begins with a segment.
    Scorer,
    /// Learns what it has to know of all segments.
    Weight,
    /// Counts without looking at the documents.
    Count,
}

const STEPS: [&str; 6] = ["next_doc", "advance", "score", "build_scorer", "create_weight", "count_weight"];

/// What only Elasticsearch does.
const OTHERS: [&str; 4] = ["match", "shallow_advance", "compute_max_score", "set_min_competitive_score"];

/// A query, and what it took.
#[derive(Default)]
pub struct Part {
    kind: String,
    text: String,
    spent: [Spent; STEPS.len()],
    parts: Mutex<Vec<Arc<Part>>>,
}

impl Part {
    pub fn new(kind: impl Into<String>, text: String) -> Arc<Part> {
        Arc::new(Part { kind: kind.into(), text, ..Part::default() })
    }

    fn of(&self, s: Step) -> &Spent {
        &self.spent[s as usize]
    }

    fn list(&self) -> Vec<Value> {
        self.parts.lock().iter().map(|p| p.json()).collect()
    }

    fn json(&self) -> Value {
        let own = STEPS.iter().zip(&self.spent).map(|(n, s)| (*n, Some(s)));
        let (all, steps) = breakdown(own.chain(OTHERS.iter().map(|n| (*n, None))));
        let mut out = json!({
            "type": self.kind,
            "description": self.text,
            "time_in_nanos": all,
            "breakdown": steps,
        });
        let parts = self.list();
        if !parts.is_empty() {
            out["children"] = json!(parts);
        }
        out
    }
}

thread_local! {
    /// The query whose weight is made, so that those inside of it know where they belong.
    static AROUND: RefCell<Option<Arc<Part>>> = const { RefCell::new(None) };
}

/// Does something for a part. All weights that are made by then belong to it.
fn within<T>(p: &Arc<Part>, f: impl FnOnce() -> T) -> T {
    around(Some(p.clone()), f)
}

fn around<T>(p: Option<Arc<Part>>, f: impl FnOnce() -> T) -> T {
    struct Back(Option<Arc<Part>>);
    impl Drop for Back {
        fn drop(&mut self) {
            AROUND.set(self.0.take());
        }
    }
    let _back = Back(AROUND.replace(p));
    f()
}

/// Does something that is not measured on its own, such as asking many stored queries.
pub fn silent<T>(f: impl FnOnce() -> T) -> T {
    around(None, f)
}

/// Does something for a query whose own weight is made later. All weights that are made by then get clocks, which the
/// query has to [`take`].
pub fn apart<T>(f: impl FnOnce() -> T) -> (T, Vec<Arc<Part>>) {
    let root = Arc::default();
    let out = within(&root, f);
    let parts = std::mem::take(&mut *root.parts.lock());
    (out, parts)
}

/// Says that some clocks belong to the query whose weight is made.
pub fn take(l: &[Arc<Part>]) {
    AROUND.with_borrow(|p| p.iter().for_each(|p| p.parts.lock().extend_from_slice(l)));
}

/// The weight of a query that is a part of another one, with a clock if the other has one.
pub fn weight(q: &dyn Query, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
    match AROUND.with_borrow(Clone::clone) {
        None => q.weight(scoring),
        Some(around) => timed(q, scoring, &around, false),
    }
}

/// The weight of a query that does all that another one does, which has the clock.
pub fn same(q: &dyn Query, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
    match (q.downcast_ref::<BooleanQuery>(), AROUND.with_borrow(Clone::clone)) {
        (Some(b), Some(part)) => boolean(b, scoring, &part),
        _ => q.weight(scoring),
    }
}

/// `bare` if Tantivy itself is asking, which does not count the scores of queries that match everything.
fn timed(
    q: &dyn Query,
    scoring: EnableScoring<'_>,
    around: &Arc<Part>,
    bare: bool,
) -> tantivy::Result<Box<dyn Weight>> {
    let (kind, text) = why::named(q);
    let part = Part::new(kind, text);
    around.parts.lock().push(part.clone());
    let t = Instant::now();
    let of = within(&part, || same(q, scoring))?;
    part.of(Step::Weight).add(t, 1);
    Ok(Box::new(TimedWeight { of, part, bare }))
}

/// Tantivy makes the weights of the parts itself. This does the same with clocks.
fn boolean(
    b: &BooleanQuery,
    scoring: EnableScoring<'_>,
    part: &Arc<Part>,
) -> tantivy::Result<Box<dyn Weight>> {
    let one = |(o, q): &(Occur, Box<dyn Query>)| Ok((*o, timed(&**q, scoring, part, true)?));
    let l = b.clauses().iter().map(one).collect::<tantivy::Result<Vec<_>>>()?;
    let (least, on) = (b.get_minimum_number_should_match(), scoring.is_scoring_enabled());
    Ok(Box::new(BooleanWeight::with_minimum_number_should_match(
        l,
        least,
        on,
        Box::new(SumCombiner::default),
    )))
}

struct TimedWeight {
    of: Box<dyn Weight>,
    part: Arc<Part>,
    bare: bool,
}

impl Weight for TimedWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let t = Instant::now();
        let of = self.of.scorer(r, boost)?;
        self.part.of(Step::Scorer).add(t, 1);
        if self.bare && (of.is::<AllScorer>() || of.is::<EmptyScorer>()) {
            return Ok(of);
        }
        let new = Cell::new(waits(&*of));
        Ok(Box::new(Timed { of, part: self.part.clone(), own: Cell::default(), new }))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        self.of.explain(r, d)
    }

    fn count(&self, r: &SegmentReader) -> tantivy::Result<u32> {
        let t = Instant::now();
        let n = self.of.count(r)?;
        self.part.of(Step::Count).add(t, 1);
        Ok(n)
    }
}

/// What a scorer does, with a clock. It counts on its own, and adds that to the part in the end.
pub struct Timed {
    pub of: Box<dyn Scorer>,
    part: Arc<Part>,
    /// How long, and how often, for the first of the [`STEPS`].
    own: Cell<[(u64, u64); 3]>,
    /// Whether it has yet to look for its first document.
    new: Cell<bool>,
}

impl Timed {
    fn add(&self, s: Step, since: Instant, times: u64) {
        let mut own = self.own.get();
        let (n, all) = &mut own[s as usize];
        (*n, *all) = (*n + nanos(since), *all + times);
        self.own.set(own);
        self.new.set(false);
    }
}

impl Drop for Timed {
    fn drop(&mut self) {
        for (s, (nanos, times)) in self.part.spent.iter().zip(self.own.get()) {
            s.put(nanos, times);
        }
    }
}

impl DocSet for Timed {
    fn advance(&mut self) -> DocId {
        let t = Instant::now();
        let d = self.of.advance();
        self.add(Step::Next, t, 1);
        d
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let t = Instant::now();
        let d = self.of.seek(target);
        self.add(Step::Advance, t, 1);
        d
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        let t = Instant::now();
        let d = self.of.seek_danger(target);
        self.add(Step::Advance, t, 1);
        d
    }

    fn fill_buffer(&mut self, buffer: &mut [DocId; COLLECT_BLOCK_BUFFER_LEN]) -> usize {
        let t = Instant::now();
        let n = self.of.fill_buffer(buffer);
        self.add(Step::Next, t, n as u64);
        n
    }

    fn count(&mut self, alive: &AliveBitSet) -> u32 {
        let t = Instant::now();
        let n = self.of.count(alive);
        self.add(Step::Next, t, n.into());
        n
    }

    fn count_including_deleted(&mut self) -> u32 {
        let t = Instant::now();
        let n = self.of.count_including_deleted();
        self.add(Step::Next, t, n.into());
        n
    }

    fn doc(&self) -> DocId {
        if !self.new.get() {
            return self.of.doc();
        }
        let t = Instant::now();
        let d = self.of.doc();
        self.add(Step::Next, t, 1);
        d
    }

    fn size_hint(&self) -> u32 {
        self.of.size_hint()
    }

    fn cost(&self) -> u64 {
        self.of.cost()
    }
}

impl Scorer for Timed {
    fn score(&mut self) -> Score {
        let t = Instant::now();
        let s = self.of.score();
        self.add(Step::Score, t, 1);
        s
    }
}

/// What a search takes in one place.
pub struct Gauge {
    begin: Instant,
    /// It has the queries as its parts.
    root: Arc<Part>,
    /// How long it took to find out what the queries mean.
    ready: Cell<u64>,
    pub taken: Arc<Collected>,
}

/// What it takes to collect what the queries find.
#[derive(Default)]
pub struct Collected {
    /// The best hits, or how many there are.
    pub hits: Spent,
    pub aggs: Spent,
}

impl Gauge {
    pub fn begin() -> Gauge {
        Gauge { begin: Instant::now(), root: Arc::default(), ready: Cell::default(), taken: Arc::default() }
    }

    /// Nothing but searching comes after this.
    pub fn ready(&self) {
        self.ready.set(nanos(self.begin));
    }

    /// What a search in this place took. `hits` says what collected them, and `aggs` what the aggregations are called.
    fn search(&self, hits: &str, aggs: &[&str]) -> Value {
        let (n, more) = (self.taken.hits.nanos(), self.taken.aggs.nanos());
        let why = if hits == COUNTS { "search_count" } else { "search_top_hits" };
        let mut l = vec![json!({"name": hits, "reason": why, "time_in_nanos": n})];
        if !aggs.is_empty() {
            let name = format!("AggregatorCollector: [{}]", aggs.join(", "));
            l.push(json!({"name": name, "reason": "aggregation", "time_in_nanos": more}));
        }
        json!({
            "query": self.root.list(),
            "rewrite_time": self.ready.get(),
            "collector": [{
                "name": "QueryPhaseCollector",
                "reason": "search_query_phase",
                "time_in_nanos": n + more,
                "children": l,
            }],
        })
    }

    /// The same as a sheet.
    pub fn sheet(&self, hits: &str, aggs: &[&str], told: Vec<Value>) -> Sheet {
        Sheet { searches: vec![self.search(hits, aggs)], aggs: told, ..Sheet::default() }
    }

    /// The same for the closest vectors: in which field, how many of them, and how many were compared.
    pub fn nearest(&self, (field, k): (&str, usize), compared: u64) -> Sheet {
        let all = nanos(self.begin).saturating_sub(self.ready.get());
        let filters: u64 = self.root.parts.lock().iter().flat_map(|p| &p.spent).map(Spent::nanos).sum();
        let part = Part::new("KnnFloatVectorQuery", format!("KnnFloatVectorQuery:{field}[{k}]"));
        // What is not the filter is the comparing.
        part.of(Step::Score).put(all.saturating_sub(filters), compared);
        std::mem::swap(&mut *part.parts.lock(), &mut *self.root.parts.lock());
        let best = json!({
            "name": "SimpleTopScoreDocCollector",
            "reason": "search_top_hits",
            "time_in_nanos": self.taken.hits.nanos(),
        });
        let knn = json!({
            "vector_operations_count": compared,
            "query": [part.json()],
            "rewrite_time": self.ready.get(),
            "collector": [best],
        });
        Sheet { knn: vec![knn], ..Sheet::default() }
    }
}

/// What collects if there are no hits to show.
pub const COUNTS: &str = "PartialHitCountCollector";

/// The weight of a query of a search.
pub fn weigh(
    g: Option<&Gauge>,
    q: &dyn Query,
    scoring: EnableScoring<'_>,
) -> tantivy::Result<Box<dyn Weight>> {
    during(g, || weight(q, scoring))
}

/// Does something for a search. All weights that are made by then belong to it.
pub fn during<T>(g: Option<&Gauge>, f: impl FnOnce() -> T) -> T {
    match g {
        Some(g) => within(&g.root, f),
        None => f(),
    }
}

/// What is told apart when hits are shown.
#[derive(Clone, Copy)]
pub enum Phase {
    /// Reads what is stored, with the source.
    Stored,
    /// How a hit counts.
    Explain,
    /// `docvalue_fields`.
    Columns,
    /// `fields`.
    Fields,
    Source,
    Version,
    Highlight,
    InnerHits,
    /// Which of the queries with a name match.
    Names,
    /// `_seq_no` and `_primary_term`.
    Number,
    /// `_routing`, and what else is there in every hit.
    Metadata,
}

const PHASES: [&str; 11] = [
    "",
    "ExplainPhase",
    "FetchDocValuesPhase",
    "FetchFieldsPhase",
    "FetchSourcePhase",
    "FetchVersionPhase",
    "HighlightPhase",
    "InnerHitsPhase",
    "MatchedQueriesPhase",
    "SeqNoPrimaryTermPhase",
    "StoredFieldsPhase",
];

/// What the hits of a place take that are shown.
#[derive(Default)]
pub struct Fetched {
    all: Spent,
    phases: [Spent; PHASES.len()],
    segments: Mutex<BTreeSet<u32>>,
}

/// A clock for one hit, if there has to be one. Between two phases it goes on.
pub struct Lap<'a>(Option<(&'a Fetched, Instant, Instant)>);

impl<'a> Lap<'a> {
    pub fn new(of: Option<&'a Fetched>, segment: u32) -> Lap<'a> {
        Lap(of.map(|f| {
            f.segments.lock().insert(segment);
            let t = Instant::now();
            (f, t, t)
        }))
    }

    /// All since the last call was for this, if there was something to do.
    pub fn done(&mut self, p: Phase, was: bool) {
        if let Some((f, _, last)) = &mut self.0 {
            if was {
                f.phases[p as usize].add(*last, 1);
            }
            *last = Instant::now();
        }
    }
}

impl Drop for Lap<'_> {
    fn drop(&mut self) {
        if let Some((f, begin, _)) = &self.0 {
            f.all.add(*begin, 1);
        }
    }
}

impl Fetched {
    /// What was done for all hits at once.
    pub fn before(&self, p: Phase, since: Instant) {
        self.phases[p as usize].add(since, 0);
        self.all.add(since, 0);
    }

    /// `None` if nothing was shown.
    pub fn sheet(&self) -> Option<Sheet> {
        if self.all.times() == 0 {
            return None;
        }
        let segments = Spent::default();
        segments.put(0, self.segments.lock().len() as u64);
        let none = Spent::default();
        let own =
            [("load_stored_fields", &self.phases[0]), ("load_source", &none), ("next_reader", &segments)];
        let (_, steps) = breakdown(own.into_iter().map(|(n, s)| (n, Some(s))));
        let parts = PHASES.iter().zip(&self.phases).skip(1).filter(|(_, s)| s.times() > 0);
        let parts = parts.map(|(name, s)| {
            let (all, steps) =
                breakdown([("process", Some(s)), ("next_reader", Some(&segments))].into_iter());
            json!({"type": name, "description": "", "time_in_nanos": all, "breakdown": steps})
        });
        let fetch = json!({
            "type": "fetch",
            "description": "",
            "time_in_nanos": self.all.nanos(),
            "breakdown": steps,
            "debug": {"stored_fields": ["_id", "_routing", "_source"]},
            "children": parts.collect::<Vec<_>>(),
        });
        Some(Sheet { fetch: Some(fetch), ..Sheet::default() })
    }
}

/// All that was measured in one place.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Sheet {
    /// Where it was measured.
    pub node: String,
    /// Which part of its index it is.
    pub shard: usize,
    knn: Vec<Value>,
    searches: Vec<Value>,
    aggs: Vec<Value>,
    fetch: Option<Value>,
}

impl Sheet {
    fn add(&mut self, o: Sheet) {
        (self.node, self.shard) = (o.node, o.shard);
        self.knn.extend(o.knn);
        self.searches.extend(o.searches);
        self.aggs.extend(o.aggs);
        match (&mut self.fetch, o.fetch) {
            (Some(a), Some(b)) => sum(a, b),
            (a, b) => *a = a.take().or(b),
        }
    }
}

/// Adds numbers to those with the same names, and parts to those of the same type.
fn sum(a: &mut Value, b: Value) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                match a.get_mut(&k) {
                    Some(x) => sum(x, v),
                    None => _ = a.insert(k, v),
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for v in b {
                let same = |x: &&mut Value| x.get("type").is_some() && x.get("type") == v.get("type");
                match a.iter_mut().find(same) {
                    Some(x) => sum(x, v),
                    None if v.is_object() => a.push(v),
                    None => {}
                }
            }
        }
        (a @ Value::Number(_), Value::Number(b)) => {
            *a = json!(a.as_u64().unwrap_or(0).saturating_add(b.as_u64().unwrap_or(0)));
        }
        _ => {}
    }
}

/// What was measured, by the numbers of the places.
#[derive(Default)]
pub struct Sheets(Mutex<BTreeMap<usize, Sheet>>);

/// The same on its way from one node to another.
pub type Packed = Vec<(usize, String)>;

impl Sheets {
    pub fn add(&self, at: usize, s: Sheet) {
        self.0.lock().entry(at).or_default().add(s);
    }

    /// Forgets all of it, because the search begins anew.
    pub fn clear(&self) {
        self.0.lock().clear();
    }

    pub fn pack(&self) -> Packed {
        let one = |(at, s): (&usize, &Sheet)| Some((*at, serde_json::to_string(s).ok()?));
        self.0.lock().iter().filter_map(one).collect()
    }

    pub fn unpack(&self, l: Packed) {
        for (at, s) in l {
            if let Ok(s) = serde_json::from_str(&s) {
                self.add(at, s);
            }
        }
    }

    /// The answer. `index` says what the index of a place is called.
    pub fn json(&self, index: impl Fn(usize) -> Option<String>) -> Value {
        let mut out = Vec::new();
        for (at, s) in &*self.0.lock() {
            let Some(name) = index(*at) else { continue };
            let (cluster, own) = name.split_once(':').unwrap_or(("(local)", &name));
            let mut o = json!({
                "id": format!("[{}][{name}][{}]", s.node, s.shard),
                "node_id": s.node,
                "shard_id": s.shard,
                "index": own,
                "cluster": cluster,
            });
            if !s.knn.is_empty() {
                o["dfs"] = json!({"knn": s.knn});
            }
            o["searches"] = json!(s.searches);
            o["aggregations"] = json!(s.aggs);
            if let Some(f) = &s.fetch {
                o["fetch"] = f.clone();
            }
            out.push(o);
        }
        json!({ "shards": out })
    }
}

#[cfg(test)]
mod tests {
    use tantivy::query::{AllQuery, EmptyQuery, TermQuery};
    use tantivy::schema::IndexRecordOption;
    use tantivy::Term;

    use super::*;
    use crate::score::Boosted;

    #[test]
    fn scores_stay_as_they_are() {
        let mut fields = tantivy::schema::Schema::builder();
        let f = fields.add_text_field("t", tantivy::schema::TEXT);
        let index = tantivy::Index::create_in_ram(fields.build());
        let mut w = index.writer_with_num_threads(1, 15_000_000).unwrap();
        for t in ["red", "red red fox", "fox", "dog"] {
            w.add_document(tantivy::doc!(f => t)).unwrap();
        }
        w.commit().unwrap();
        let s = index.reader().unwrap().searcher();
        let word = |w: &str| -> Box<dyn Query> {
            Box::new(TermQuery::new(Term::from_field_text(f, w), IndexRecordOption::WithFreqs))
        };
        let all = || -> Box<dyn Query> { Box::new(AllQuery) };
        let none = || -> Box<dyn Query> { Box::new(EmptyQuery) };
        use Occur::*;
        for l in [
            vec![(Must, all()), (Should, word("red"))],
            vec![(Must, all()), (Must, word("red"))],
            vec![(Should, all()), (Should, word("red")), (Should, word("fox"))],
            vec![(Must, all()), (MustNot, word("red"))],
            vec![(Should, none()), (Should, word("fox"))],
            vec![(Must, word("red")), (Must, word("fox"))],
        ] {
            let q = BooleanQuery::new(l);
            let found = |g: Option<&Gauge>| {
                let w = weigh(g, &q, EnableScoring::enabled_from_searcher(&s)).unwrap();
                let mut out = vec![];
                w.for_each(s.segment_reader(0), &mut |d, score| out.push((d, score))).unwrap();
                out
            };
            let g = Gauge::begin();
            assert_eq!(found(Some(&g)), found(None), "{q:?}");
            let parts = g.root.list();
            assert_eq!(parts[0]["children"].as_array().unwrap().len(), q.clauses().len());

            // What counts more or less than usual has the parts of the query in it.
            let g = Gauge::begin();
            weigh(Some(&g), &Boosted(Box::new(q.clone()), 2.0), EnableScoring::enabled_from_searcher(&s))
                .unwrap();
            assert_eq!(g.root.list()[0]["children"].as_array().unwrap().len(), q.clauses().len());
        }
    }

    #[test]
    fn sheets_of_one_place_are_put_together() {
        let fetch = |n: u64, kind: &str| {
            let part = json!({"type": kind, "time_in_nanos": n, "breakdown": {"process_count": 1}});
            Some(json!({"type": "fetch", "time_in_nanos": n, "debug": {"l": ["a"]}, "children": [part]}))
        };
        let all = Sheets::default();
        let sheet = |fetch| Sheet { node: "x".into(), shard: 2, fetch, ..Sheet::default() };
        all.add(3, Sheet { searches: vec![json!(1)], ..sheet(fetch(5, "a")) });
        let there = Sheets::default();
        there.add(3, Sheet { searches: vec![json!(2)], ..sheet(fetch(7, "a")) });
        there.add(4, sheet(fetch(1, "b")));
        all.unpack(there.pack());
        all.add(3, sheet(fetch(1, "b")));
        all.unpack(vec![(3, "from some other version".into())]);
        let v = all.json(|at| (at == 3).then(|| "far:i".to_string()));
        let l = v["shards"].as_array().unwrap();
        assert_eq!(l.len(), 1);
        assert_eq!(l[0]["id"], "[x][far:i][2]");
        assert_eq!((&l[0]["index"], &l[0]["cluster"]), (&json!("i"), &json!("far")));
        assert_eq!(l[0]["searches"], json!([1, 2]));
        assert!(l[0].get("dfs").is_none());
        let part =
            |kind, n, times| json!({"type": kind, "time_in_nanos": n, "breakdown": {"process_count": times}});
        let parts = json!([part("a", 12, 2), part("b", 1, 1)]);
        let want = json!({"type": "fetch", "time_in_nanos": 13, "debug": {"l": ["a"]}, "children": parts});
        assert_eq!(l[0]["fetch"], want);
        all.clear();
        assert_eq!(all.json(|_| Some("i".into())), json!({"shards": []}));
    }
}
