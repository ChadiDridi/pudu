//! Matches documents whose children or parents match another query: `has_child` and `has_parent`. The others can
//! be in any segment. So all of them are looked for first, and what is left of them is what their field says about
//! who belongs together, see `relations`.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use rustc_hash::FxHashMap;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, Term, TERMINATED};

use super::numbers::Numbers;
use super::Q;
use crate::columns::Col;
use crate::halt::{self, Halt};
use crate::mapping::Target;
use crate::profile;
use crate::query::str_term;
use crate::scan::{Join, Listed};

/// Those who have the same value: how many of them match, and what they count.
#[derive(Clone, Copy, Default)]
struct Kin {
    count: u32,
    score: Score,
}

impl Kin {
    fn add(&mut self, o: Kin, how: Join) {
        self.score = match how {
            _ if self.count == 0 => o.score,
            Join::Max => self.score.max(o.score),
            Join::Min => self.score.min(o.score),
            Join::None => 1.0,
            Join::Avg | Join::Sum => self.score + o.score,
        };
        self.count += o.count;
    }
}

pub struct Joined {
    /// The field that says who belongs together, among the keywords.
    pub keywords: Field,
    pub column: String,
    /// What the others have to match. Finds nobody who may not be seen, or who is not of the right kind.
    pub others: Q,
    /// All documents that could be the parents or children of those.
    pub own: Q,
    pub how: Join,
    /// How many of the others there have to be.
    pub least: u32,
    pub most: u32,
    searcher: Searcher,
    /// What the others come down to, in the order of the values, when somebody has asked.
    found: Arc<Mutex<Option<Arc<Known>>>>,
}

/// The values that match.
struct Known {
    numbers: Numbers,
    /// What each of them counts. Those that do not match have none.
    scores: Vec<Score>,
    /// How many do.
    len: usize,
}

impl Joined {
    pub fn new(
        (keywords, column): (Field, String),
        others: Q,
        own: Q,
        (how, least, most): (Join, u32, u32),
        searcher: &Searcher,
    ) -> Joined {
        let (searcher, found) = (searcher.clone(), Arc::default());
        Joined { keywords, column, others, own, how, least, most, searcher, found }
    }

    /// The values that match, with what they count.
    fn known(&self) -> tantivy::Result<Arc<Known>> {
        let mut found = self.found.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(l) = &*found {
            return Ok(l.clone());
        }
        let scoring = match self.how {
            Join::None => EnableScoring::disabled_from_searcher(&self.searcher),
            _ => EnableScoring::enabled_from_searcher(&self.searcher),
        };
        let w = profile::weight(&*self.others, scoring)?;
        let cols = Numbers::open(&self.searcher, &self.column)?;
        let (mut ords, mut kin) = (Vec::new(), Vec::new());
        for (r, col) in self.searcher.segment_readers().iter().zip(&cols) {
            let mut own = Own::default();
            each(&*w, r, self.how != Join::None, |docs, scores| {
                col.each(docs, |i, ord| {
                    let new = Kin { count: 1, score: scores.get(i).copied().unwrap_or(1.0) };
                    own.add(ord, new, self.how, col);
                });
            })?;
            let (o, k): (Vec<u64>, Vec<Kin>) = own.list().into_iter().unzip();
            ords.push(o);
            kin.push(k);
        }
        let (numbers, at) = Numbers::new(&self.searcher, &self.column, &cols, &ords)?;
        let mut all = vec![Kin::default(); if at.iter().all(Vec::is_empty) { 0 } else { numbers.count() }];
        for (n, k) in at.iter().flatten().zip(kin.iter().flatten()) {
            all[*n as usize].add(*k, self.how);
        }
        let enough = |k: &Kin| k.count > 0 && (self.least..=self.most).contains(&k.count);
        let len = all.iter().filter(|k| enough(k)).count();
        let score = |k: Kin| match self.how {
            _ if !enough(&k) => Score::NAN,
            Join::Avg => k.score / k.count as f32,
            _ => k.score,
        };
        let l = Arc::new(Known { numbers, scores: all.into_iter().map(score).collect(), len });
        *found = Some(l.clone());
        Ok(l)
    }

    fn open(&self, r: &SegmentReader) -> tantivy::Result<Col> {
        Col::open(r, &Target::Keyword(self.column.clone()))
    }

    /// The value of a document, which it shares with its parent or children.
    pub fn value_of(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Option<String>> {
        let (col, mut out) = (self.open(r)?, None);
        col.each(&[d], |_, ord| out = Some(col.string(ord)));
        Ok(out)
    }
}

/// What was found in one segment, by its own numbers.
#[derive(Default)]
struct Own {
    few: FxHashMap<u64, Kin>,
    /// Instead of the others, if there are too many.
    many: Vec<Kin>,
}

impl Own {
    #[inline]
    fn add(&mut self, ord: u64, new: Kin, how: Join, col: &Col) {
        if !self.many.is_empty() {
            return self.many[ord as usize].add(new, how);
        }
        self.few.entry(ord).or_default().add(new, how);
        if let Col::S(_, c) = col {
            if self.few.len() > c.num_terms() / 8 {
                self.many = vec![Kin::default(); c.num_terms()];
                self.few.drain().for_each(|(ord, k)| self.many[ord as usize] = k);
            }
        }
    }

    /// In order.
    fn list(self) -> Vec<(u64, Kin)> {
        if !self.many.is_empty() {
            return (0..).zip(self.many).filter(|(_, k)| k.count > 0).collect();
        }
        let mut l: Vec<_> = self.few.into_iter().collect();
        l.sort_unstable_by_key(|x| x.0);
        l
    }
}

/// Goes through what a query finds in a segment, without what was deleted, some documents at a time.
pub fn each(
    w: &dyn Weight,
    r: &SegmentReader,
    scored: bool,
    mut f: impl FnMut(&[DocId], &[Score]),
) -> tantivy::Result<()> {
    let (halt, alive) = (halt::own(), r.alive_bitset());
    let mut s = w.scorer(r, 1.0)?;
    let (mut docs, mut scores) = (Vec::with_capacity(64), Vec::with_capacity(64));
    let mut d = s.doc();
    while d != TERMINATED && !halt.is_over() {
        while d != TERMINATED && docs.len() < 64 {
            if alive.is_none_or(|a| a.is_alive(d)) {
                docs.push(d);
                if scored {
                    scores.push(s.score());
                }
            }
            d = s.advance();
        }
        f(&docs, &scores);
        docs.clear();
        scores.clear();
    }
    Ok(())
}

impl Clone for Joined {
    fn clone(&self) -> Self {
        Joined {
            keywords: self.keywords,
            column: self.column.clone(),
            others: self.others.box_clone(),
            own: self.own.box_clone(),
            how: self.how,
            least: self.least,
            most: self.most,
            searcher: self.searcher.clone(),
            found: self.found.clone(),
        }
    }
}

impl fmt::Debug for Joined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LateParsingQuery {{joinField={}}}", self.column)
    }
}

impl Query for Joined {
    fn weight(&self, s: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let quiet = match s {
            EnableScoring::Enabled { searcher, .. } => EnableScoring::disabled_from_searcher(searcher),
            s => s,
        };
        let own = profile::weight(&*self.own, quiet)?;
        Ok(Box::new(JoinedWeight { known: self.known()?, own, q: self.clone(), halt: halt::own() }))
    }

    fn query_terms<'a>(&'a self, _: &mut dyn FnMut(&'a Term, bool)) {}
}

struct JoinedWeight {
    q: Joined,
    known: Arc<Known>,
    own: Box<dyn Weight>,
    halt: Arc<Halt>,
}

impl JoinedWeight {
    /// The documents of a few values, from the lists of documents that these have.
    fn by_value(&self, r: &SegmentReader, own: &mut dyn Scorer) -> tantivy::Result<Vec<(DocId, Score)>> {
        let words = r.inverted_index(self.q.keywords)?;
        let mut l: Vec<(DocId, Score)> = Vec::new();
        for (n, score) in self.known.scores.iter().enumerate().filter(|(_, s)| !s.is_nan()) {
            let Some(v) = self.known.numbers.name(n as u32) else { continue };
            let term = str_term(self.q.keywords, &self.q.column, &v);
            if let Some(mut p) = words.read_postings(&term, IndexRecordOption::Basic)? {
                let mut d = p.doc();
                while d != TERMINATED {
                    l.push((d, *score));
                    d = p.advance();
                }
            }
        }
        l.sort_unstable_by_key(|x| x.0);
        l.retain(|x| own.doc() == x.0 || own.doc() < x.0 && own.seek(x.0) == x.0);
        Ok(l)
    }
}

impl Weight for JoinedWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut own = self.own.scorer(r, 1.0)?;
        if self.known.len == 0 || own.doc() == TERMINATED {
            return Ok(Box::new(EmptyScorer));
        }
        if self.known.len < own.size_hint() as usize / 64 {
            return Ok(Box::new(Listed::new(self.by_value(r, &mut *own)?, boost)));
        }
        let segments = self.q.searcher.segment_readers();
        let Some(n) = segments.iter().position(|s| s.segment_id() == r.segment_id()) else {
            return Ok(Box::new(EmptyScorer));
        };
        let (numbers, scores) = (&self.known.numbers, &self.known.scores);
        let (here, col) = (numbers.here(n)?, self.q.open(r)?);
        let (mut out, mut docs) = (Vec::new(), Vec::with_capacity(64));
        let mut d = own.doc();
        while d != TERMINATED && !here.is_empty() && !self.halt.is_over() {
            while d != TERMINATED && docs.len() < 64 {
                docs.push(d);
                d = own.advance();
            }
            col.each(&docs, |i, ord| {
                let score = here.get(ord).map(|n| scores[n as usize]).filter(|s| !s.is_nan());
                out.extend(score.map(|s| (docs[i], s)));
            });
            docs.clear();
        }
        Ok(Box::new(Listed::new(out, boost)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("joined", 1.0))
    }
}
