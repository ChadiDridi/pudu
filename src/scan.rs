//! Queries that Tantivy does not have: those that look at the values of each document, change
//! the score of another query, or follow the objects of `nested` fields to their document.

use std::sync::Arc;

use send_wrapper::SendWrapper;
use tantivy::postings::BlockSegmentPostings;
use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{BitSet, DocId, DocSet, Score, SeekDangerResult, SegmentReader, Term, TERMINATED};

use crate::halt::{self, Halt};
use crate::mapping::{child_of, CHILD};
use crate::query::why::Why;

/// After how many documents to look whether somebody still waits.
const TURNS: u32 = 8;

/// Gives the score of a document, or `None` if it does not match.
pub type Check = Box<dyn FnMut(DocId) -> Option<Score>>;
pub type Open = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<Check> + Send + Sync>;

/// Matches documents by calling a function for each. See [`Rescore`] for how to call it only for
/// those that other parts of a conjunction match.
#[derive(Clone)]
pub struct Scan {
    pub name: &'static str,
    pub open: Open,
}

impl std::fmt::Debug for Scan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Scan({})", self.name)
    }
}

impl Query for Scan {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(ScanWeight { scan: self.clone(), halt: halt::own() }))
    }
}

struct ScanWeight {
    scan: Scan,
    halt: Arc<Halt>,
}

impl Weight for ScanWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let check = SendWrapper::new((self.scan.open)(r)?);
        let halt = self.halt.clone();
        let mut s = Scanner { check, doc: 0, missed: false, max: r.max_doc(), score: 0.0, boost, halt };
        s.find(0);
        Ok(Box::new(s))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new(self.scan.name, 1.0))
    }
}

struct Scanner {
    /// A segment is searched by one thread from start to end.
    check: SendWrapper<Check>,
    doc: DocId,
    /// Whether `doc` was only looked at, and is not one of those that were asked for.
    missed: bool,
    max: DocId,
    score: Score,
    boost: Score,
    halt: Arc<Halt>,
}

impl Scanner {
    /// Ends early if nobody waits any longer. Collectors take nothing after that, so it does not matter that
    /// others may see a document that this would have kept out.
    fn find(&mut self, from: DocId) -> DocId {
        self.missed = false;
        for d in from..self.max {
            if d % TURNS == 0 && self.halt.is_over() {
                break;
            }
            if let Some(s) = (self.check)(d) {
                (self.doc, self.score) = (d, s);
                return d;
            }
        }
        self.doc = TERMINATED;
        TERMINATED
    }
}

impl DocSet for Scanner {
    fn advance(&mut self) -> DocId {
        match self.doc {
            TERMINATED => TERMINATED,
            d => self.find(d + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        match self.missed {
            true => self.find(target.max(self.doc + 1)),
            false if self.doc >= target => self.doc,
            false => self.find(target),
        }
    }

    /// Looks at this document only, and not for the next one.
    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if self.doc >= target && target != TERMINATED {
            return match self.doc {
                // Some ask twice.
                d if d == target && !self.missed => SeekDangerResult::Found,
                d => SeekDangerResult::SeekLowerBound(d + u32::from(self.missed)),
            };
        }
        (self.doc, self.missed) = (target, false);
        if target >= self.max || target.is_multiple_of(TURNS) && self.halt.is_over() {
            self.doc = TERMINATED;
            return SeekDangerResult::SeekLowerBound(TERMINATED);
        }
        match (self.check)(target) {
            Some(s) => {
                self.score = s;
                SeekDangerResult::Found
            }
            None => {
                self.missed = true;
                SeekDangerResult::SeekLowerBound(target + 1)
            }
        }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.max
    }

    /// Always the last to be asked.
    fn cost(&self) -> u64 {
        u64::from(self.max) * 100
    }
}

impl Scorer for Scanner {
    fn score(&mut self) -> Score {
        self.score * self.boost
    }
}

/// Gives a new score to a document that has one, or refuses it.
pub type Judge = Box<dyn FnMut(DocId, Score) -> Option<Score>>;
pub type OpenJudge = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<Judge> + Send + Sync>;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Picks {
    /// Every document of the query stays.
    All,
    /// The judge refuses some because of their score.
    ByScore,
    /// The judge refuses some, whatever their score.
    ByDoc,
}

/// The documents of a query with other scores, or only some of them.
pub struct Rescore {
    pub inner: Box<dyn Query>,
    pub judge: OpenJudge,
    pub picks: Picks,
    /// Whether a boost is for the scores that the judge gets, instead of for the ones it gives.
    pub under: bool,
    /// How that is explained. It is only made where somebody will read it.
    pub told: Option<Arc<Judged>>,
}

/// What a function adds to the reasons why a document counts what it does: a text, and parts of its own, given the
/// score of the query inside.
pub type Tells =
    Box<dyn Fn(&SegmentReader, DocId, Score) -> tantivy::Result<(String, Vec<Why>)> + Send + Sync>;

pub struct Judged {
    /// How the query is written, before and after the one inside.
    pub around: (String, String),
    pub tells: Tells,
    /// Lower scores do not count.
    pub min: Option<f64>,
}

impl Clone for Rescore {
    fn clone(&self) -> Self {
        Rescore { inner: self.inner.box_clone(), judge: self.judge.clone(), told: self.told.clone(), ..*self }
    }
}

impl std::fmt::Debug for Rescore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.told {
            Some(t) => write!(f, "{}{:?}{}", t.around.0, self.inner, t.around.1),
            None => write!(f, "Rescore({:?})", self.inner),
        }
    }
}

impl Query for Rescore {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let scores = match (scoring, self.picks) {
            (EnableScoring::Disabled { searcher_opt: Some(s), .. }, Picks::ByScore) => {
                EnableScoring::enabled_from_searcher(s)
            }
            (s, _) => s,
        };
        let on = matches!(scores, EnableScoring::Enabled { .. });
        Ok(Box::new(RescoreWeight {
            inner: self.inner.weight(scores)?,
            judge: self.judge.clone(),
            picks: self.picks,
            under: self.under,
            on,
            halt: halt::own(),
        }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct RescoreWeight {
    inner: Box<dyn Weight>,
    judge: OpenJudge,
    picks: Picks,
    under: bool,
    on: bool,
    halt: Arc<Halt>,
}

impl Weight for RescoreWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let (under, boost) = if self.under { (boost, 1.0) } else { (1.0, boost) };
        let inner = self.inner.scorer(r, under)?;
        if !self.on && self.picks == Picks::All {
            return Ok(inner);
        }
        let judge = SendWrapper::new((self.judge)(r)?);
        let halt = self.halt.clone();
        let mut s =
            Rescorer { inner, judge, picks: self.picks, on: self.on, boost, score: None, halt, refused: 0 };
        s.settle();
        Ok(Box::new(s))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(r, d)
    }
}

struct Rescorer {
    inner: Box<dyn Scorer>,
    judge: SendWrapper<Judge>,
    picks: Picks,
    on: bool,
    boost: Score,
    score: Option<Score>,
    halt: Arc<Halt>,
    refused: u32,
}

impl Rescorer {
    /// Goes on until a document is accepted.
    fn settle(&mut self) -> DocId {
        loop {
            let d = self.inner.doc();
            self.score = None;
            if d == TERMINATED || self.picks == Picks::All {
                return d;
            }
            let s = if self.on { self.inner.score() } else { 0.0 };
            self.score = (self.judge)(d, s);
            if self.score.is_some() {
                return d;
            }
            self.refused += 1;
            if self.refused.is_multiple_of(TURNS) && self.halt.is_over() {
                self.inner.seek(TERMINATED);
            } else {
                self.inner.advance();
            }
        }
    }
}

impl DocSet for Rescorer {
    fn advance(&mut self) -> DocId {
        self.inner.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.inner.doc() >= target {
            return self.inner.doc();
        }
        self.inner.seek(target);
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }
}

impl Scorer for Rescorer {
    fn score(&mut self) -> Score {
        let s = match self.score {
            Some(s) => s,
            None => {
                let (d, s) = (self.inner.doc(), self.inner.score());
                let s = (self.judge)(d, s).unwrap_or(0.0);
                self.score = Some(s);
                s
            }
        };
        s * self.boost
    }
}

/// A list of documents with their scores.
pub struct Listed {
    docs: Vec<(DocId, Score)>,
    at: usize,
    boost: Score,
}

impl Listed {
    pub fn new(docs: Vec<(DocId, Score)>, boost: Score) -> Listed {
        Listed { docs, at: 0, boost }
    }
}

impl DocSet for Listed {
    fn advance(&mut self) -> DocId {
        self.at = (self.at + 1).min(self.docs.len());
        self.doc()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.at += self.docs[self.at..].partition_point(|d| d.0 < target);
        self.doc()
    }

    fn doc(&self) -> DocId {
        self.docs.get(self.at).map_or(TERMINATED, |d| d.0)
    }

    fn size_hint(&self) -> u32 {
        self.docs.len() as u32
    }
}

impl Scorer for Listed {
    fn score(&mut self) -> Score {
        self.docs.get(self.at).map_or(0.0, |d| d.1) * self.boost
    }
}

/// Documents found before, by segment. For the results of a vector search.
#[derive(Clone, Default)]
pub struct Found(pub Arc<Vec<InSegment>>);

pub type InSegment = (tantivy::index::SegmentId, Vec<(DocId, Score)>);

impl std::fmt::Debug for Found {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "KnnVectorQuery[{}]", self.0.iter().map(|s| s.1.len()).sum::<usize>())
    }
}

impl Query for Found {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for Found {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let l = self.0.iter().find(|(s, _)| *s == r.segment_id()).map(|(_, l)| l.clone());
        Ok(Box::new(Listed::new(l.unwrap_or_default(), boost)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("found before", 1.0))
    }
}

/// All documents a query matches in a segment, also deleted ones.
pub fn bitset(w: &dyn Weight, r: &SegmentReader) -> tantivy::Result<BitSet> {
    let mut b = BitSet::with_max_value(r.max_doc());
    w.for_each_no_score(r, &mut |docs| {
        docs.iter().for_each(|&d| {
            b.insert(d);
        })
    })?;
    Ok(b)
}

/// The documents with a certain field name: how the objects of `nested` fields are marked.
fn marked(r: &SegmentReader, names: Field, name: &str) -> tantivy::Result<BitSet> {
    let mut b = BitSet::with_max_value(r.max_doc());
    let inv = r.inverted_index(names)?;
    if let Some(info) = inv.get_term_info(&Term::from_field_text(names, name))? {
        let mut p: BlockSegmentPostings =
            inv.read_block_postings_from_terminfo(&info, IndexRecordOption::Basic)?;
        while !p.docs().is_empty() {
            for &d in p.docs() {
                b.insert(d);
            }
            p.advance();
        }
    }
    Ok(b)
}

/// The documents at one level: the objects of a `nested` field, or whole documents.
pub enum Level {
    Root(BitSet),
    Child(BitSet),
}

impl Level {
    pub fn open(r: &SegmentReader, names: Field, path: Option<&str>) -> tantivy::Result<Level> {
        Ok(match path {
            Some(p) => Level::Child(marked(r, names, &child_of(p))?),
            None => Level::Root(marked(r, names, CHILD)?),
        })
    }

    pub fn contains(&self, d: DocId) -> bool {
        match self {
            Level::Root(children) => !children.contains(d),
            Level::Child(b) => b.contains(d),
        }
    }

    /// The document of this level that `d` belongs to: it comes after what is in it.
    pub fn around(&self, d: DocId, max: DocId) -> Option<DocId> {
        (d..max).find(|d| self.contains(*d))
    }

    /// Where the objects of `d` start.
    pub fn start(&self, d: DocId) -> DocId {
        (0..d).rev().find(|d| self.contains(*d)).map_or(0, |d| d + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Join {
    Avg,
    Sum,
    Max,
    Min,
    None,
}

/// Documents with an object in a `nested` field that matches a query.
pub struct Nested {
    pub names: Field,
    pub path: String,
    /// The `nested` field this is in, `None` for a whole document.
    pub around: Option<String>,
    pub query: Box<dyn Query>,
    pub join: Join,
}

impl Clone for Nested {
    fn clone(&self) -> Self {
        Nested {
            path: self.path.clone(),
            around: self.around.clone(),
            query: self.query.box_clone(),
            ..*self
        }
    }
}

impl std::fmt::Debug for Nested {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Nested({}, {:?})", self.path, self.query)
    }
}

impl Query for Nested {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let on = matches!(scoring, EnableScoring::Enabled { .. }) && self.join != Join::None;
        Ok(Box::new(NestedWeight { q: self.clone(), inner: self.query.weight(scoring)?, on }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.query.query_terms(visitor);
    }
}

struct NestedWeight {
    q: Nested,
    inner: Box<dyn Weight>,
    on: bool,
}

impl Weight for NestedWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let q = &self.q;
        let child = Level::open(r, q.names, Some(&q.path))?;
        let parent = Level::open(r, q.names, q.around.as_deref())?;
        let mut s = self.inner.scorer(r, boost)?;
        let mut out: Vec<(DocId, Score, u32)> = Vec::new();
        let mut d = s.doc();
        // The parent of the last object, which most often is that of the next one too.
        let mut at = None;
        while d != TERMINATED {
            if child.contains(d) {
                if at.is_none_or(|p| p < d) {
                    at = parent.around(d, r.max_doc());
                }
                let Some(p) = at else { break };
                let x = if self.on { s.score() } else { 1.0 };
                match out.last_mut() {
                    Some(l) if l.0 == p => {
                        l.2 += 1;
                        l.1 = match q.join {
                            Join::Max => l.1.max(x),
                            Join::Min => l.1.min(x),
                            _ => l.1 + x,
                        };
                    }
                    _ => out.push((p, x, 1)),
                }
            }
            d = s.advance();
        }
        let score = |(d, s, n): (DocId, Score, u32)| match q.join {
            Join::Avg => (d, s / n as f32),
            Join::None => (d, 0.0),
            _ => (d, s),
        };
        Ok(Box::new(Listed::new(out.into_iter().map(score).collect(), 1.0)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("nested", 1.0))
    }
}
