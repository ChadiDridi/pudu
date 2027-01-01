//! Queries that look at one document after the other, such as scripts. They are slow, and can fail for documents that
//! nobody wants. So they wait until others that have to match too say where to look.

use std::cell::{Cell, RefCell};
use std::sync::Arc;

use tantivy::query::{BooleanQuery, EnableScoring, Query, Scorer, Weight};
use tantivy::schema::Field;
use tantivy::{BitSet, DocId, DocSet, Score, Searcher, SeekDangerResult, SegmentReader, TERMINATED};

use crate::profile::{self, Timed};
use crate::query::percolate::Percolate;
use crate::query::why::{About, Said};
use crate::scan::{Level, Nested, Picks, Rescore, Scan};
use crate::score::covering::Covering;
use crate::score::{Bool, Boosted, Constant, DisMax, Maybe, Same};

/// What such a query costs at least. More than any that finds its documents in a list.
pub const MUCH: u64 = 1 << 40;

/// Something that is slow to find its next document.
pub trait Slow: Send + 'static {
    /// Goes to the first document that is not before `from`, which is behind all that were found or looked at.
    fn find(&mut self, from: DocId) -> DocId;
    /// Looks at one document only, which is behind all that were found or looked at. `Err` has one that no match
    /// comes before.
    fn look(&mut self, d: DocId) -> Result<(), DocId>;
    /// What the document counts that was found.
    fn score(&mut self) -> Score;
    fn size_hint(&self) -> u32;
    fn cost(&self) -> u64;
}

/// Such a thing. Nothing happens until somebody asks for a document.
pub struct Late {
    inner: RefCell<Box<dyn Slow>>,
    at: Cell<At>,
}

#[derive(Clone, Copy)]
enum At {
    New,
    /// It matches this one, or there is no other.
    Found(DocId),
    /// It does not match the first, and none before the second.
    Missed(DocId, DocId),
}

impl Late {
    pub fn new(inner: impl Slow) -> Box<Late> {
        Box::new(Late { inner: RefCell::new(Box::new(inner)), at: Cell::new(At::New) })
    }

    /// Whether nothing was asked so far.
    pub fn waits(&self) -> bool {
        matches!(self.at.get(), At::New)
    }

    fn find(&mut self, from: DocId) -> DocId {
        let d = if from == TERMINATED { from } else { self.inner.get_mut().find(from) };
        self.at.set(At::Found(d));
        d
    }
}

impl DocSet for Late {
    fn advance(&mut self) -> DocId {
        match self.doc() {
            TERMINATED => TERMINATED,
            d => self.find(d + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        match self.at.get() {
            At::Found(d) if d >= target => d,
            At::Missed(_, next) => self.find(target.max(next)),
            _ => self.find(target),
        }
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        match self.at.get() {
            _ if target == TERMINATED => return SeekDangerResult::SeekLowerBound(TERMINATED),
            At::Found(d) if d == target => return SeekDangerResult::Found,
            At::Found(d) if d > target => return SeekDangerResult::SeekLowerBound(d),
            At::Missed(_, next) if next > target => return SeekDangerResult::SeekLowerBound(next),
            _ => {}
        }
        match self.inner.get_mut().look(target) {
            Ok(()) => {
                self.at.set(At::Found(target));
                SeekDangerResult::Found
            }
            Err(next) => {
                let next = next.max(target + 1);
                self.at.set(At::Missed(target, next));
                SeekDangerResult::SeekLowerBound(next)
            }
        }
    }

    fn doc(&self) -> DocId {
        match self.at.get() {
            At::New => {
                let d = self.inner.borrow_mut().find(0);
                self.at.set(At::Found(d));
                d
            }
            At::Found(d) | At::Missed(d, _) => d,
        }
    }

    fn size_hint(&self) -> u32 {
        self.inner.borrow().size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.borrow().cost()
    }
}

impl Scorer for Late {
    fn score(&mut self) -> Score {
        match self.doc() {
            TERMINATED => 0.0,
            _ => self.inner.get_mut().score(),
        }
    }
}

/// Lets a scorer go to a document or the next one it matches, whether it was there already or not.
pub fn go(s: &mut dyn Scorer, to: DocId) -> DocId {
    if waits(s) || s.doc() < to {
        s.seek(to)
    } else {
        s.doc()
    }
}

/// Whether a scorer was not asked for anything yet, and would have to look for its first document.
pub fn waits(s: &dyn Scorer) -> bool {
    s.downcast_ref::<Late>().is_some_and(Late::waits)
        || s.downcast_ref::<Same>().is_some_and(|s| waits(&*s.of))
        || s.downcast_ref::<Maybe>().is_some_and(|s| waits(&*s.must))
        || s.downcast_ref::<Timed>().is_some_and(|s| waits(&*s.of))
}

/// Whether there is a query in this one that looks at each document on its own.
pub fn slow(q: &dyn Query) -> bool {
    let any = |l: &[Box<dyn Query>]| l.iter().any(|q| slow(&**q));
    if let Some(b) = q.downcast_ref::<Bool>() {
        [&b.must, &b.filter, &b.should, &b.not].into_iter().any(|l| any(l))
    } else if let Some(d) = q.downcast_ref::<DisMax>() {
        any(&d.list)
    } else if let Some(b) = q.downcast_ref::<Boosted>() {
        slow(&*b.0)
    } else if let Some(c) = q.downcast_ref::<Constant>() {
        slow(&*c.0)
    } else if let Some(n) = q.downcast_ref::<Nested>() {
        slow(&*n.query)
    } else if let Some(r) = q.downcast_ref::<Rescore>() {
        r.picks != Picks::All || slow(&*r.inner)
    } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
        b.clauses().iter().any(|c| slow(&*c.1))
    } else if let Some(s) = q.downcast_ref::<Said>() {
        slow(&*s.query)
    } else if let Some(a) = q.downcast_ref::<About>() {
        slow(&*a.only)
    } else {
        q.is::<Scan>() || q.is::<Covering>() || q.is::<Percolate>()
    }
}

/// Goes through what a scorer matches in a part of a segment, and looks at no other document.
pub fn among(
    s: &mut dyn Scorer,
    from: DocId,
    to: DocId,
    wanted: impl Fn(DocId) -> bool,
    mut each: impl FnMut(DocId, &mut dyn Scorer),
) {
    let mut d = from;
    while d < to {
        if !wanted(d) {
            d += 1;
            continue;
        }
        match s.seek_danger(d) {
            SeekDangerResult::Found => {
                each(d, s);
                d += 1;
            }
            SeekDangerResult::SeekLowerBound(next) => d = next.max(d + 1),
        }
    }
}

/// A query that others are filtered with.
#[derive(Clone)]
pub struct Sift {
    weight: Option<Arc<dyn Weight>>,
    slow: bool,
    /// Only the objects of a `nested` field.
    level: Option<(Field, String)>,
}

impl Sift {
    pub fn new(q: &dyn Query, s: &Searcher) -> tantivy::Result<Sift> {
        let weight = profile::weight(q, EnableScoring::disabled_from_searcher(s))?;
        Ok(Sift { weight: Some(weight.into()), slow: slow(q), level: None })
    }

    /// The objects at a path, and of these only what `of` matches.
    pub fn objects(names: Field, path: String, of: Option<Sift>) -> Sift {
        let (weight, slow) = of.map_or((None, false), |f| (f.weight, f.slow));
        Sift { weight, slow, level: Some((names, path)) }
    }

    pub fn open(&self, r: &SegmentReader) -> tantivy::Result<Sifted> {
        let level = self.level.as_ref().map(|(n, p)| Level::open(r, *n, Some(p))).transpose()?;
        let which = match &self.weight {
            None => Which::All,
            Some(w) if self.slow => Which::Asked(Box::new(RefCell::new(Asked {
                scorer: w.scorer(r, 1.0)?,
                weight: w.clone(),
                reader: r.clone(),
                next: 0,
                known: BitSet::with_max_value(r.max_doc()),
                yes: BitSet::with_max_value(r.max_doc()),
            }))),
            Some(w) => Which::Set(crate::scan::bitset(&**w, r)?),
        };
        Ok(Sifted { which, level })
    }
}

/// The documents of one segment that a filter lets through.
pub struct Sifted {
    which: Which,
    level: Option<Level>,
}

enum Which {
    All,
    Set(BitSet),
    Asked(Box<RefCell<Asked>>),
}

/// A slow filter, and what it said so far.
struct Asked {
    scorer: Box<dyn Scorer>,
    weight: Arc<dyn Weight>,
    reader: SegmentReader,
    /// It can only be asked about this document and those after it.
    next: DocId,
    known: BitSet,
    yes: BitSet,
}

impl Asked {
    fn contains(&mut self, d: DocId) -> bool {
        if d >= self.reader.max_doc() {
            return false;
        }
        if self.known.contains(d) {
            return self.yes.contains(d);
        }
        if d < self.next {
            match self.weight.scorer(&self.reader, 1.0) {
                Ok(s) => self.scorer = s,
                Err(_) => return false,
            }
        }
        self.next = d + 1;
        self.known.insert(d);
        let found = self.scorer.seek_danger(d) == SeekDangerResult::Found;
        if found {
            self.yes.insert(d);
        }
        found
    }
}

impl Sifted {
    pub fn contains(&self, d: DocId) -> bool {
        self.level.as_ref().is_none_or(|l| l.contains(d))
            && match &self.which {
                Which::All => true,
                Which::Set(s) => s.contains(d),
                Which::Asked(a) => a.borrow_mut().contains(d),
            }
    }
}
