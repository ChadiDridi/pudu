//! Matches what has enough of several queries, where each document says how many are enough: `terms_set`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fmt;
use std::sync::Arc;

use send_wrapper::SendWrapper;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term, TERMINATED};

use super::Q;
use crate::halt::{self, Halt};

/// How many a document has to have. `None` if it does not match whatever it has.
pub type Least = Box<dyn FnMut(DocId) -> Option<i64>>;
pub type OpenLeast = Arc<dyn Fn(&SegmentReader) -> tantivy::Result<Least> + Send + Sync>;

pub struct Covering {
    pub list: Vec<Q>,
    pub least: OpenLeast,
}

impl Clone for Covering {
    fn clone(&self) -> Self {
        Covering { list: self.list.iter().map(|q| q.box_clone()).collect(), least: self.least.clone() }
    }
}

impl fmt::Debug for Covering {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CoveringQuery({:?})", self.list)
    }
}

impl Query for Covering {
    fn weight(&self, s: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let list = self.list.iter().map(|q| q.weight(s)).collect::<tantivy::Result<_>>()?;
        Ok(Box::new(CoveringWeight { list, least: self.least.clone(), halt: halt::own() }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.list.iter().for_each(|q| q.query_terms(visitor));
    }
}

struct CoveringWeight {
    list: Vec<Box<dyn Weight>>,
    least: OpenLeast,
    halt: Arc<Halt>,
}

impl Weight for CoveringWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let list = self.list.iter().map(|w| w.scorer(r, boost)).collect::<tantivy::Result<Vec<_>>>()?;
        if list.iter().all(|s| s.doc() == TERMINATED) {
            return Ok(Box::new(EmptyScorer));
        }
        let next = (0..list.len()).map(|i| Reverse((list[i].doc(), i))).collect();
        let (least, halt) = (SendWrapper::new((self.least)(r)?), self.halt.clone());
        let mut s = CoveringScorer { list, next, at: vec![], doc: 0, least, halt, refused: 0 };
        s.find();
        Ok(Box::new(s))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("terms_set", 0.0))
    }
}

struct CoveringScorer {
    list: Vec<Box<dyn Scorer>>,
    /// Where each of the others is.
    next: BinaryHeap<Reverse<(DocId, usize)>>,
    /// Those that match `doc`.
    at: Vec<usize>,
    doc: DocId,
    least: SendWrapper<Least>,
    halt: Arc<Halt>,
    refused: u32,
}

impl CoveringScorer {
    /// Goes to the next document that has enough.
    fn find(&mut self) -> DocId {
        while let Some(Reverse((d, _))) = self.next.peek().copied().filter(|x| x.0 .0 != TERMINATED) {
            while let Some(Reverse((x, i))) = self.next.peek().copied().filter(|x| x.0 .0 == d) {
                self.next.pop();
                debug_assert_eq!(x, d);
                self.at.push(i);
            }
            let least = (self.least)(d).map(|n| n.max(1));
            if least.is_some_and(|n| self.at.len() as i64 >= n) {
                self.doc = d;
                return d;
            }
            self.refused += 1;
            if self.refused % 4096 == 0 && self.halt.is_over() {
                break;
            }
            self.leave(d + 1);
        }
        self.at.clear();
        self.doc = TERMINATED;
        TERMINATED
    }

    /// Lets all go on to a document or behind it.
    fn leave(&mut self, to: DocId) {
        for i in self.at.drain(..) {
            self.next.push(Reverse((self.list[i].seek(to), i)));
        }
        while let Some(Reverse((_, i))) = self.next.peek().copied().filter(|x| x.0 .0 < to) {
            self.next.pop();
            self.next.push(Reverse((self.list[i].seek(to), i)));
        }
    }
}

impl DocSet for CoveringScorer {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED {
            return TERMINATED;
        }
        self.leave(self.doc + 1);
        self.find()
    }

    fn seek(&mut self, to: DocId) -> DocId {
        if to <= self.doc {
            return self.doc;
        }
        self.leave(to);
        self.find()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.list.iter().map(|s| s.size_hint()).max().unwrap_or(0)
    }
}

impl Scorer for CoveringScorer {
    fn score(&mut self) -> Score {
        let sum: f64 = self.at.iter().map(|i| f64::from(self.list[*i].score())).sum();
        sum as Score
    }
}
