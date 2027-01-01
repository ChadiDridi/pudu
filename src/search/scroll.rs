//! Scrolls: everything that a search finds, page by page, in indices as they were when it began.
//!
//! Hits are found many at a time and wait here until they are shown. Then the search runs again, for those that come
//! after the last one.

use std::borrow::Cow;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tantivy::query::{EnableScoring, Query};
use tantivy::{DocAddress, DocId, DocSet, Searcher, TERMINATED};

use super::partial::{self, Broken};
use super::{
    check_slices, doc_base, most, run_some, showing, texts, Fruit, Hit, Main, Request, Response, Shards,
};
use super::{Snapshot, SortBy, SortVal, Suggested, Total, MAX_WINDOW};
use crate::docs::Failure;
use crate::error::EsError;
use crate::halt;
use crate::lazy;
use crate::shards::read::Far;

/// The fewest and the most hits that are found at once.
const CHUNK: (usize, usize) = (10_000, 50_000);

/// The key of a search body with an [`Edge`]. It is only for Pudu itself.
pub const EDGE: &str = "pudu_after";

/// The last hit that was found before.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Edge {
    pub sort: Vec<SortVal>,
    pub index: usize,
    pub rank: u32,
    pub doc: DocId,
}

impl Edge {
    fn of(h: &Hit) -> Edge {
        Edge { sort: h.sort.clone(), index: h.index, rank: h.rank, doc: h.addr.doc_id }
    }

    /// As text it has to stay exactly what it is, which JSON does not promise for numbers.
    fn text(&self) -> Result<String> {
        Ok(STANDARD_NO_PAD.encode(postcard::to_stdvec(self)?))
    }

    pub fn parse(v: &Value) -> Result<Edge> {
        let b = v.as_str().and_then(|s| STANDARD_NO_PAD.decode(s).ok());
        let e = b.and_then(|b| postcard::from_bytes(&b).ok());
        e.ok_or_else(|| EsError::parsing(format!("[{EDGE}] is only for Pudu itself")).into())
    }
}

pub struct Scroll {
    snap: Arc<Snapshot>,
    /// What each page shows.
    req: Request,
    body: String,
    /// The search for more hits.
    more: Map<String, Value>,
    size: usize,
    total: u64,
    best: Option<f32>,
    left: VecDeque<Hit>,
    last: Option<Edge>,
    /// Every page has them.
    suggest: Suggested,
    /// The indices that could not do what was asked.
    broken: Broken,
    /// Whether nothing comes after the last hit.
    done: bool,
}

/// What only the first page has.
const ONCE: [&str; 5] = ["aggs", "aggregations", "timeout", "suggest", "profile"];
/// What only matters when hits are shown.
const SHOWN: [&str; 9] = [
    "highlight",
    "_source",
    "fields",
    "docvalue_fields",
    "stored_fields",
    "script_fields",
    "version",
    "seq_no_primary_term",
    "explain",
];

impl Scroll {
    /// Begins one, and gives its first page. The snapshot has to be kept as long as it is used.
    pub fn new(snap: Arc<Snapshot>, body: &Value) -> Result<(Scroll, Response)> {
        let mut o = body.as_object().cloned().unwrap_or_default();
        // A page with less than there is, because the time was over, would look like the last one.
        o.shift_remove("timeout");
        let req = Request::parse(&Value::Object(o.clone()))?;
        let size = req.size;
        check_slices(&snap, &req)?;
        for p in &snap.here {
            let most = most(&p.idx, "max_result_window", MAX_WINDOW);
            if size > most {
                let m = format!("Batch size is too large, size must be less than or equal to: [{most}] but was [{size}]. Scroll batch sizes cost as much memory as result windows so they are controlled by the [index.max_result_window] index level setting.");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        for k in o.get_mut("knn").into_iter().flat_map(|k| match k {
            Value::Array(l) => l.iter_mut().collect(),
            k => vec![k],
        }) {
            if let Some(k) = k.as_object_mut() {
                k.entry("k").or_insert(json!(size));
            }
        }
        // One more than the page has, so that it is known what comes after it.
        let find = CHUNK.0.max(size + 1);
        o.insert("size".into(), json!(find));
        let first = Value::Object(o.clone());
        let asked = Request::parse_at(&first, req.now)?;
        let ((r, left), broken) =
            partial::run(&snap, (&asked, &first), |req, body| run_some(&snap, req, body, size))?;
        // The other pages do without the same indices.
        if let Cow::Owned(Value::Object(b)) = broken.body(&first) {
            o = b;
        }
        let r = r.without(&snap, broken.clone())?.measured(&snap, &asked)?;
        complete(&r.shards)?;
        ONCE.iter().for_each(|k| drop(o.shift_remove(*k)));
        let body = Value::Object(o.clone());
        let req = Request::parse_at(&body, req.now)?;
        SHOWN.iter().for_each(|k| drop(o.shift_remove(*k)));
        let last = left.last().map(Edge::of);
        let done = r.hits.len() + left.len() < find || last.is_none();
        let (total, best, left) = (r.total, r.max_score, left.into());
        let s = Scroll {
            snap,
            req,
            body: body.to_string(),
            more: o,
            size,
            total,
            best,
            left,
            last,
            suggest: r.suggest.clone(),
            broken,
            done,
        };
        Ok((s, r))
    }

    /// The next page. If it fails, it can be asked for again.
    pub fn turn(&mut self) -> Result<Response> {
        let t0 = Instant::now();
        if self.left.len() < self.size && !self.done {
            self.find()?;
        }
        let page: Vec<Hit> = self.left.iter().take(self.size).cloned().collect();
        let failure = Failure::new(self.req.hides());
        let shown = showing(&self.snap, &self.req, &page, &failure)?;
        let mut visit = self.snap.far.as_ref().map(Far::visit);
        let (hits, taken) = texts(&self.snap, &self.req, &self.body, &mut visit, &shown, &page)?;
        failure.check()?;
        let shards = Shards::new(&self.snap, visit.as_ref())?.without(&self.snap, self.broken.clone())?;
        complete(&shards)?;
        self.left.drain(..page.len());
        Ok(Response {
            took: t0.elapsed().as_millis(),
            total: self.total,
            late: false,
            shards,
            show: Total::default(),
            max_score: self.best,
            hits,
            places: vec![],
            aggs: None,
            suggest: self.suggest.clone(),
            typed: false,
            clusters: None,
            taken,
            profile: None,
        })
    }

    fn find(&mut self) -> Result<()> {
        let Some(last) = &self.last else { return Ok(()) };
        let n = match self.req.in_order() {
            // Going on where it stopped costs next to nothing.
            true => self.size.max((5 * self.size).min(CHUNK.0)),
            // Every time, all that match are looked at. With more of them, this happens less often.
            false => (self.total / 50).clamp(CHUNK.0 as u64, CHUNK.1 as u64).max(self.size as u64) as usize,
        };
        let mut o = self.more.clone();
        o.insert("size".into(), json!(n));
        o.insert(EDGE.into(), json!(last.text()?));
        let b = Value::Object(o);
        let (r, l) = run_some(&self.snap, &Request::parse_at(&b, self.req.now)?, &b, 0)?;
        complete(&r.shards)?;
        self.done = l.len() < n;
        self.last = l.last().map(Edge::of).or(self.last.take());
        self.left.extend(l);
        Ok(())
    }
}

/// Nobody would see that something is missing in the middle of many pages.
fn complete(s: &Shards) -> Result<()> {
    s.lost().map_or(Ok(()), |e| Err(e.clone().into()))
}

impl Request {
    /// Whether hits come in the order of the documents, so that a search can go on where it stopped.
    pub(super) fn in_order(&self) -> bool {
        let [s] = &self.sort[..] else { return false };
        let plain = self.knn.is_empty() && self.boosts.is_empty() && self.collapse.is_none();
        let first = match s.by {
            SortBy::Doc => !s.desc,
            SortBy::Score => s.desc && alike(&self.query),
            _ => false,
        };
        first && plain && self.rescore.is_empty() && self.aggs.is_empty() && self.globals.is_empty()
    }
}

/// Whether all matches of a query have the same score.
fn alike(q: &Value) -> bool {
    match q.as_object().and_then(|o| o.iter().next()) {
        Some((k, _)) if k == "match_all" || k == "constant_score" => true,
        Some((k, Value::Object(o))) if k == "bool" => {
            !o.is_empty() && o.keys().all(|k| matches!(k.as_str(), "filter" | "must_not" | "boost" | "_name"))
        }
        _ => false,
    }
}

/// The next hits of a place, for a request with [`Request::in_order`].
pub(super) fn ahead(m: &Main, q: &dyn Query, s: &Searcher) -> Result<Fruit> {
    let mut out = Fruit::default();
    let Some((index, seg, doc)) = m.edge.filter(|e| e.0 <= m.index) else { return Ok(out) };
    let by_score = m.sort.iter().any(|p| p.sort.by == SortBy::Score);
    let scored = by_score || m.track_scores || m.min_score.is_some();
    let w = match scored {
        true => q.weight(EnableScoring::enabled_from_searcher(s))?,
        false => q.weight(EnableScoring::disabled_from_searcher(s))?,
    };
    let ranked =
        (0..).zip(s.segment_readers()).map(|(n, r)| (m.ranks.get(n as usize).copied().unwrap_or(n), n, r));
    for (rank, segment, r) in ranked.map(|x| (x.0, x)).collect::<BTreeMap<_, _>>().into_values() {
        let from = match (m.index, rank).cmp(&(index, seg)) {
            _ if out.hits.len() >= m.top => break,
            std::cmp::Ordering::Less => continue,
            std::cmp::Ordering::Equal => doc + 1,
            std::cmp::Ordering::Greater => 0,
        };
        let mut l = w.scorer(r, 1.0)?;
        let mut d = lazy::go(&mut *l, from);
        let post = match (&m.post, d) {
            (Some(f), d) if d != TERMINATED => Some(f.open(r)?),
            _ => None,
        };
        let mut n = 0u32;
        while d != TERMINATED && out.hits.len() < m.top {
            n += 1;
            if n % 4096 == 0 {
                halt::check()?;
            }
            if !r.is_deleted(d) && post.as_ref().is_none_or(|p| p.contains(d)) {
                let score = if scored { l.score() } else { 0.0 };
                if m.min_score.is_none_or(|least| score >= least) {
                    let by = match by_score {
                        true => SortVal::F(f64::from(score)),
                        false => SortVal::I(doc_base(m.index, rank) | i64::from(d)),
                    };
                    out.hits.push(Hit {
                        index: m.index,
                        rank,
                        addr: DocAddress::new(segment, d),
                        score: (by_score || m.track_scores).then_some(score),
                        sort: vec![by],
                        group: None,
                        extra: vec![],
                    });
                }
            }
            d = l.advance();
        }
    }
    Ok(out)
}
