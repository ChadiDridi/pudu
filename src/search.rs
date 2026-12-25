//! Running a search body over a set of indices.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::StrColumn;
use tantivy::query::{AllQuery, Query};
use tantivy::{DocAddress, DocId, Score, Searcher, SegmentOrdinal, SegmentReader};

use crate::aggs::{self, Partial, Plan, Run};
use crate::columns::{self, Col};
use crate::dates;
use crate::dates::Zone;
use crate::error::EsError;
use crate::mapping::Target;
use crate::query::{term_word, Ctx};
use crate::storage::{analyzer, glob, stored, Idx};

/// Same default as `index.max_result_window`.
pub const MAX_WINDOW: usize = 10_000;
const MAX_SORT: usize = 3;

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
}

#[derive(Clone, Debug)]
struct Sort {
    by: SortBy,
    desc: bool,
    missing_first: bool,
}

#[derive(Clone, Debug)]
enum SortVal {
    Null,
    I(i64),
    F(f64),
    S(String),
}

impl SortVal {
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

    fn json(&self) -> Value {
        match self {
            SortVal::Null => Value::Null,
            SortVal::I(i) => json!(i),
            SortVal::F(f) => json!(f),
            SortVal::S(s) => json!(s),
        }
    }
}

struct Hit {
    index: usize,
    addr: DocAddress,
    score: Option<f32>,
    sort: Vec<SortVal>,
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
    fields: Vec<String>,
    min_score: Option<f32>,
    /// Show `_version`, and `_seq_no` with `_primary_term`.
    version: bool,
    seq_no: bool,
    now: i64,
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
                    | "fields" | "docvalue_fields" | "min_score" | "pit"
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
            sort.push(Sort { by: SortBy::Score, desc: true, missing_first: false });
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
                Some(
                    a.iter()
                        .map(|v| match v {
                            Value::Null => SortVal::Null,
                            Value::Number(n) => {
                                n.as_i64().map_or_else(|| SortVal::F(n.as_f64().unwrap_or(0.0)), SortVal::I)
                            }
                            Value::String(s) => SortVal::S(s.clone()),
                            v => SortVal::S(v.to_string()),
                        })
                        .collect(),
                )
            }
            _ => None,
        };
        let names = |k: &str| {
            o.get(k)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|f| f.as_str().or_else(|| f.get("field")?.as_str()).map(str::to_string))
                .collect::<Vec<_>>()
        };
        let (globals, aggs) = match o.get("aggs").or_else(|| o.get("aggregations")) {
            Some(a) if !a.is_null() => aggs::parse(a, now)?.into_iter().partition(aggs::Agg::is_global),
            _ => (vec![], vec![]),
        };
        Ok(Request {
            query: o
                .get("query")
                .filter(|q| !q.is_null())
                .cloned()
                .unwrap_or_else(|| json!({"match_all": {}})),
            from,
            size,
            sort,
            explicit_sort,
            after,
            aggs,
            globals,
            source: SourceFilter::parse(o.get("_source")),
            highlight: o.get("highlight").and_then(Highlight::parse),
            fields: [names("fields"), names("docvalue_fields")].concat(),
            min_score: o.get("min_score").and_then(Value::as_f64).map(|s| s as f32),
            version: o.get("version") == Some(&json!(true)),
            seq_no: o.get("seq_no_primary_term") == Some(&json!(true)),
            now,
        })
    }
}

fn parse_sort(v: Option<&Value>) -> Result<Vec<Sort>> {
    let list = match v {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Array(a)) => a.clone(),
        Some(v) => vec![v.clone()],
    };
    let mut out = Vec::new();
    let mut add = |name: &str, order: Option<&str>, missing: Option<&str>| {
        let by = match name {
            "_score" => SortBy::Score,
            "_doc" | "_shard_doc" => SortBy::Doc,
            f => SortBy::Field(f.to_string()),
        };
        let desc = order.map_or(by == SortBy::Score, |o| o.eq_ignore_ascii_case("desc"));
        out.push(Sort { by, desc, missing_first: missing == Some("_first") });
    };
    for s in &list {
        match s {
            Value::String(s) => match s.split_once(':') {
                Some((f, o)) => add(f, Some(o), None),
                None => add(s, None, None),
            },
            Value::Object(o) => {
                for (f, d) in o {
                    let get = |k: &str| d.get(k).and_then(Value::as_str);
                    add(f, d.as_str().or_else(|| get("order")), get("missing"));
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
type RankKey = [u64; MAX_SORT];

const LAST: u64 = u64::MAX;

fn rank_i(v: i64) -> u64 {
    tantivy::i64_to_u64(v)
}

fn rank_f(v: f64) -> u64 {
    tantivy::f64_to_u64(v)
}

struct SortColumn {
    by: SortBy,
    col: Col,
    desc: bool,
    missing: u64,
    /// Added to the document number for [`SortBy::Doc`].
    base: i64,
}

impl SortColumn {
    /// Strings use odd ranks, which leaves room for a `search_after` value that is not in
    /// the dictionary of this segment.
    fn rank(&self, raw: u64) -> u64 {
        let r = match &self.col {
            Col::S(..) => raw * 2 + 1,
            Col::I(_) => rank_i(raw as i64),
            Col::F(_) => rank_f(f64::from_bits(raw)),
            _ => raw,
        };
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
            (_, SortBy::Score, _) => rank_f(f(v)),
            (_, SortBy::Doc, _) => rank_i(f(v) as i64),
            (SortVal::S(s), _, Col::S(_, c)) => return self.rank_str(s, c),
            (SortVal::I(i), _, Col::I(_)) => rank_i(*i),
            (_, _, Col::F(_)) => rank_f(f(v)),
            (_, _, Col::I(_)) => rank_i(f(v) as i64),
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
        if self.by != SortBy::Score && self.by != SortBy::Doc && rank == self.missing {
            return SortVal::Null;
        }
        let r = if self.desc { !rank } else { rank };
        match (&self.by, &self.col) {
            (SortBy::Score, _) | (_, Col::F(_)) => SortVal::F(tantivy::u64_to_f64(r)),
            (SortBy::Doc, _) | (_, Col::I(_)) => SortVal::I(tantivy::u64_to_i64(r)),
            (_, Col::S(..)) => SortVal::S(self.col.string(r / 2)),
            (_, Col::B(_)) => SortVal::I(r as i64),
            _ => SortVal::I(r as i64),
        }
    }
}

struct Main {
    index: usize,
    sort: Vec<(Sort, Target)>,
    top: usize,
    after: Option<Vec<SortVal>>,
    aggs: Arc<Vec<Plan>>,
    min_score: Option<f32>,
}

struct SegMain {
    index: usize,
    segment: u32,
    count: u64,
    top: usize,
    sort: Vec<SortColumn>,
    after: Option<RankKey>,
    heap: BinaryHeap<(RankKey, DocId)>,
    aggs: Run,
    min_score: Option<f32>,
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
    (a.index, a.addr).cmp(&(b.index, b.addr))
}

fn doc_base(index: usize, segment: u32) -> i64 {
    ((index as i64) << 48) | (i64::from(segment) << 32)
}

impl Collector for Main {
    type Fruit = Fruit;
    type Child = SegMain;

    fn for_segment(&self, segment: SegmentOrdinal, r: &SegmentReader) -> tantivy::Result<SegMain> {
        let mut sort = Vec::new();
        for (s, t) in &self.sort {
            sort.push(SortColumn {
                by: s.by.clone(),
                col: Col::open(r, t)?,
                desc: s.desc,
                missing: if s.missing_first { 0 } else { LAST },
                base: doc_base(self.index, segment),
            });
        }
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
            index: self.index,
            segment,
            count: 0,
            top: self.top,
            sort,
            after,
            heap: BinaryHeap::new(),
            aggs: Run::open(self.aggs.clone(), r)?,
            min_score: self.min_score,
            docs: Vec::with_capacity(64),
            scores: Vec::with_capacity(64),
            keys: vec![],
        })
    }

    fn requires_scoring(&self) -> bool {
        self.min_score.is_some() || (self.top > 0 && self.sort.iter().any(|(s, _)| s.by == SortBy::Score))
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
        self.count += docs.len() as u64;
        if !self.aggs.is_empty() {
            self.aggs.collect(docs);
        }
        if self.top == 0 {
            return;
        }
        let keys = &mut self.keys;
        keys.clear();
        keys.resize(docs.len(), [0; MAX_SORT]);
        for (n, c) in self.sort.iter().enumerate() {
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
                SortBy::Field(_) => {
                    keys.iter_mut().for_each(|k| k[n] = c.missing);
                    let mut set = [false; 64];
                    c.col.each(docs, |i, raw| {
                        let r = c.rank(raw);
                        // Of several values, the one that sorts best counts.
                        if !set[i] || r < keys[i][n] {
                            keys[i][n] = r;
                        }
                        set[i] = true;
                    });
                }
            }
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
        let hits = std::mem::take(&mut self.heap)
            .into_sorted_vec()
            .into_iter()
            .map(|(k, d)| {
                let sort: Vec<SortVal> = self.sort.iter().zip(k).map(|(c, r)| c.value(r)).collect();
                let score = self.sort.iter().position(|c| c.by == SortBy::Score).map(|i| match sort[i] {
                    SortVal::F(f) => f as f32,
                    _ => 0.0,
                });
                Hit { index: self.index, addr: DocAddress::new(self.segment, d), score, sort }
            })
            .collect();
        Ok(Fruit { count: self.count, hits, aggs: self.aggs.finish()? })
    }
}

pub struct Response {
    took: u128,
    pub total: u64,
    shards: usize,
    max_score: Option<f32>,
    /// Rendered hits: `_source` is copied as stored, without parsing it.
    pub hits: Vec<String>,
    pub aggs: Option<Value>,
}

impl Response {
    /// `extra` is put first: `"_scroll_id":"x",` for instance.
    pub fn to_json(&self, extra: &str) -> String {
        let n = self.shards;
        let max = self.max_score.map_or("null".into(), |s| json!(s).to_string());
        let mut s = format!(
            "{{{extra}\"took\":{},\"timed_out\":false,\"_shards\":{{\"total\":{n},\"successful\":{n},\"skipped\":0,\"failed\":0}},\"hits\":{{\"total\":{{\"value\":{},\"relation\":\"eq\"}},\"max_score\":{max},\"hits\":[{}]}}",
            self.took, self.total, self.hits.join(",")
        );
        if let Some(a) = &self.aggs {
            let _ = write!(s, ",\"aggregations\":{a}");
        }
        s.push('}');
        s
    }
}

fn build(idx: &Idx, q: &Value, now: i64) -> Result<Box<dyn Query>> {
    let m = idx.mapping.read();
    Ctx { fields: idx.fields, mapping: &m, now, zone: Zone::UTC }.parse(q)
}

pub fn count(snap: &Snapshot, q: &Value) -> Result<u64> {
    let now = dates::now_ms();
    let mut n = 0;
    for (idx, s) in snap {
        n += build(idx, q, now)?.count(s)? as u64;
    }
    Ok(n)
}

pub fn query_for(idx: &Idx, q: &Value) -> Result<Box<dyn Query>> {
    build(idx, q, dates::now_ms())
}

pub fn run(snap: &Snapshot, req: &Request) -> Result<Response> {
    let t0 = Instant::now();
    let mut out = Fruit::default();
    let mut globals = Vec::new();
    let mut queries = Vec::new();
    let mut date_fields = std::collections::HashSet::new();
    let top = req.from + req.size;
    for (n, (idx, s)) in snap.iter().enumerate() {
        let main = {
            let m = idx.mapping.read();
            let ctx = Ctx { fields: idx.fields, mapping: &m, now: req.now, zone: Zone::UTC };
            queries.push(ctx.parse(&req.query)?);
            let mut sort = Vec::new();
            for s in &req.sort {
                let t = match &s.by {
                    SortBy::Field(f) => m.resolve(f),
                    _ => Target::Unmapped,
                };
                if let Target::Text(p) = &t {
                    let msg = format!("Fielddata is disabled on [{p}]. Text fields cannot be sorted on, use a keyword field such as [{p}.keyword]");
                    return Err(EsError::bad("illegal_argument_exception", msg).into());
                }
                sort.push((s.clone(), t));
            }
            date_fields.extend(
                m.fields
                    .iter()
                    .filter(|(_, t)| **t == crate::mapping::FieldType::Date)
                    .map(|(f, _)| f.clone()),
            );
            Main {
                index: n,
                sort,
                top: if req.size == 0 { 0 } else { top },
                after: req.after.clone(),
                aggs: Arc::new(aggs::plan(&req.aggs, &ctx, s)?),
                min_score: req.min_score,
            }
        };
        if !req.globals.is_empty() {
            let plans = {
                let m = idx.mapping.read();
                aggs::plan(
                    &req.globals,
                    &Ctx { fields: idx.fields, mapping: &m, now: req.now, zone: Zone::UTC },
                    s,
                )?
            };
            let all =
                Main { index: n, sort: vec![], top: 0, after: None, aggs: Arc::new(plans), min_score: None };
            aggs::merge(&mut globals, s.search(&AllQuery, &all)?.aggs);
        }
        let q = &queries[n];
        if req.size == 0 && req.aggs.is_empty() && req.min_score.is_none() {
            out.count += q.count(s)? as u64;
            continue;
        }
        let f = s.search(q, &main)?;
        out.count += f.count;
        out.hits.extend(f.hits);
        aggs::merge(&mut out.aggs, f.aggs);
    }
    out.hits.sort_by(|a, b| compare(&req.sort, a, b));
    let max_score = out.hits.iter().filter_map(|h| h.score).reduce(f32::max);
    let mut hits = Vec::new();
    for h in out.hits.iter().skip(req.from).take(req.size) {
        hits.push(render_hit(snap, req, &queries, h)?);
    }
    let mut aggs = None;
    for (defs, parts) in [(&req.aggs, out.aggs), (&req.globals, globals)] {
        if !defs.is_empty() {
            let v = aggs::finish(defs, parts, &|f| date_fields.contains(f), req.now)?;
            aggs.get_or_insert_with(Map::new).extend(v);
        }
    }
    let aggs = aggs.map(Value::Object);
    Ok(Response {
        took: t0.elapsed().as_millis(),
        total: out.count,
        shards: snap.len(),
        max_score,
        hits,
        aggs,
    })
}

fn render_hit(snap: &Snapshot, req: &Request, queries: &[Box<dyn Query>], h: &Hit) -> Result<String> {
    let (idx, s) = &snap[h.index];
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
    let parsed: Option<Value> =
        if req.highlight.is_some() || !req.fields.is_empty() || req.source.needs_parsing() {
            Some(serde_json::from_str(&src)?)
        } else {
            None
        };
    match (&req.source, &parsed) {
        (SourceFilter::None, _) => {}
        (f, Some(v)) if f.needs_parsing() => {
            let _ = write!(o, ",\"_source\":{}", f.apply(v));
        }
        _ => {
            let _ = write!(o, ",\"_source\":{src}");
        }
    }
    if let Some(v) = &parsed {
        let mut f = Map::new();
        for name in &req.fields {
            flat(v, "", &mut |p, x| {
                if glob(name, p) {
                    f.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().push(x.clone());
                }
            });
        }
        if !f.is_empty() {
            let _ = write!(o, ",\"fields\":{}", Value::Object(f));
        }
        if let Some(hl) = &req.highlight {
            let m = hl.run(&*queries[h.index], idx, v);
            if !m.is_empty() {
                let _ = write!(o, ",\"highlight\":{}", Value::Object(m));
            }
        }
    }
    if req.explicit_sort {
        let _ = write!(o, ",\"sort\":{}", Value::Array(h.sort.iter().map(SortVal::json).collect()));
    }
    o.push('}');
    Ok(o)
}

/// Every match in the requested order, for the scroll API: no window limit.
pub fn all_matches(snap: &Snapshot, req: &Request, limit: usize) -> Result<Vec<(usize, DocAddress)>> {
    let mut hits = Vec::new();
    for (n, (idx, s)) in snap.iter().enumerate() {
        let m = idx.mapping.read();
        let q = Ctx { fields: idx.fields, mapping: &m, now: req.now, zone: Zone::UTC }.parse(&req.query)?;
        let sort: Vec<_> = req
            .sort
            .iter()
            .map(|s| (s.clone(), if let SortBy::Field(f) = &s.by { m.resolve(f) } else { Target::Unmapped }))
            .collect();
        drop(m);
        let c = Main { index: n, sort, top: limit + 1, after: None, aggs: Arc::new(vec![]), min_score: None };
        hits.extend(s.search(&q, &c)?.hits);
        if hits.len() > limit {
            let m = format!("scroll is limited to {limit} documents, narrow the query or use search_after");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
    }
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
        match self {
            SourceFilter::Some { includes, excludes } => {
                prune(v, "", includes, excludes, includes.is_empty()).unwrap_or_else(|| json!({}))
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
