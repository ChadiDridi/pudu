//! Matches documents whose children or parents match another query: `has_child` and `has_parent`. The others can
//! be in any segment. So all of them are looked for first, and what is left of them is what their field says about
//! who belongs together, see `relations`.

use std::collections::hash_map::Entry;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use rustc_hash::FxHashMap;
use tantivy::columnar::StrColumn;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, Term, TERMINATED};

use super::Q;
use crate::columns::Col;
use crate::halt::{self, Halt};
use crate::mapping::Target;
use crate::query::str_term;
use crate::scan::{Join, Listed};

/// Those who have the same value: how many of them match, and what they count.
#[derive(Clone, Copy)]
struct Kin {
    count: u32,
    score: Score,
}

impl Kin {
    fn add(&mut self, o: Kin, how: Join) {
        self.count += o.count;
        self.score = match how {
            Join::Max => self.score.max(o.score),
            Join::Min => self.score.min(o.score),
            Join::None => 1.0,
            Join::Avg | Join::Sum => self.score + o.score,
        };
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

type Known = Vec<(String, Score)>;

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
        let w = self.others.weight(scoring)?;
        let mut all: FxHashMap<String, Kin> = FxHashMap::default();
        for r in self.searcher.segment_readers() {
            let col = self.open(r)?;
            let mut own: FxHashMap<u64, Kin> = FxHashMap::default();
            each(&*w, r, self.how != Join::None, |docs, scores| {
                col.each(docs, |i, ord| {
                    let new = Kin { count: 1, score: scores.get(i).copied().unwrap_or(1.0) };
                    own.entry(ord).and_modify(|k| k.add(new, self.how)).or_insert(new);
                });
            })?;
            let mut own: Vec<(u64, Kin)> = own.into_iter().collect();
            own.sort_unstable_by_key(|x| x.0);
            let names = col.strings(&own.iter().map(|x| x.0).collect::<Vec<_>>())?;
            for (name, (_, k)) in names.into_iter().zip(own) {
                match all.entry(name) {
                    Entry::Occupied(mut e) => e.get_mut().add(k, self.how),
                    Entry::Vacant(e) => drop(e.insert(k)),
                }
            }
        }
        let enough = all.into_iter().filter(|(_, k)| (self.least..=self.most).contains(&k.count));
        let mut l: Known = enough
            .map(|(name, k)| (name, if self.how == Join::Avg { k.score / k.count as f32 } else { k.score }))
            .collect();
        l.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let l = Arc::new(l);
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

/// The numbers that some values have in a segment, which are in order. Those that are not there are left out.
pub fn numbers<T>(
    c: &StrColumn,
    values: &[T],
    name: impl Fn(&T) -> &str,
) -> std::io::Result<Vec<(u64, usize)>> {
    let mut out = Vec::new();
    // Each one that is looked up costs a block of the dictionary.
    if values.len() < c.num_terms() / 128 {
        for (i, v) in values.iter().enumerate() {
            out.extend(c.dictionary().term_ord(name(v).as_bytes())?.map(|ord| (ord, i)));
        }
        return Ok(out);
    }
    let (mut words, mut at) = (c.dictionary().stream()?, 0);
    while at < values.len() && words.advance() {
        while at < values.len() && name(&values[at]).as_bytes() < words.key() {
            at += 1;
        }
        if at < values.len() && name(&values[at]).as_bytes() == words.key() {
            out.push((words.term_ord(), at));
        }
    }
    Ok(out)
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
        let own = self.own.weight(match s {
            EnableScoring::Enabled { searcher, .. } => EnableScoring::disabled_from_searcher(searcher),
            s => s,
        })?;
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
        for (v, score) in self.known.iter() {
            let term = str_term(self.q.keywords, &self.q.column, v);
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
        if self.known.is_empty() || own.doc() == TERMINATED {
            return Ok(Box::new(EmptyScorer));
        }
        if self.known.len() < own.size_hint() as usize / 64 {
            return Ok(Box::new(Listed::new(self.by_value(r, &mut *own)?, boost)));
        }
        let col = self.q.open(r)?;
        let Col::S(_, c) = &col else { return Ok(Box::new(EmptyScorer)) };
        let ords: FxHashMap<u64, Score> =
            numbers(c, &self.known, |k| &k.0)?.into_iter().map(|(ord, i)| (ord, self.known[i].1)).collect();
        let (mut out, mut docs) = (Vec::new(), Vec::with_capacity(64));
        let mut d = own.doc();
        while d != TERMINATED && !ords.is_empty() && !self.halt.is_over() {
            while d != TERMINATED && docs.len() < 64 {
                docs.push(d);
                d = own.advance();
            }
            col.each(&docs, |i, ord| out.extend(ords.get(&ord).map(|s| (docs[i], *s))));
            docs.clear();
        }
        Ok(Box::new(Listed::new(out, boost)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("joined", 1.0))
    }
}
