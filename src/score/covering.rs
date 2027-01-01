//! Matches what has enough of several queries, where each document says how many are enough: `terms_set`.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fmt;
use std::sync::Arc;

use send_wrapper::SendWrapper;
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, Score, SegmentReader, Term, TERMINATED};

use super::Q;
use crate::halt::{self, Halt};
use crate::lazy::{go, Late, Slow, MUCH};
use crate::profile;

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
        let list = self.list.iter().map(|q| profile::weight(&**q, s)).collect::<tantivy::Result<_>>()?;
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
        Ok(Late::new(CoveringScorer { list, next, at: vec![], least, halt, refused: 0 }))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("terms_set", 0.0))
    }
}

struct CoveringScorer {
    list: Vec<Box<dyn Scorer>>,
    /// Where each of the others is.
    next: BinaryHeap<Reverse<(DocId, usize)>>,
    /// Those that match the document that was looked at.
    at: Vec<usize>,
    least: SendWrapper<Least>,
    halt: Arc<Halt>,
    refused: u32,
}

impl CoveringScorer {
    /// Lets all go on to a document or behind it, and says where the first one is.
    fn go(&mut self, to: DocId) -> DocId {
        for i in self.at.drain(..) {
            self.next.push(Reverse((go(&mut *self.list[i], to), i)));
        }
        while let Some(Reverse((d, i))) = self.next.peek().copied() {
            if d >= to {
                return d;
            }
            self.next.pop();
            self.next.push(Reverse((go(&mut *self.list[i], to), i)));
        }
        TERMINATED
    }
}

impl Slow for CoveringScorer {
    fn find(&mut self, from: DocId) -> DocId {
        let mut d = from;
        while d != TERMINATED {
            match self.look(d) {
                Ok(()) => break,
                Err(next) => d = next,
            }
        }
        d
    }

    fn look(&mut self, d: DocId) -> Result<(), DocId> {
        let first = self.go(d);
        if first != d {
            return Err(first);
        }
        while let Some(Reverse((_, i))) = self.next.peek().copied().filter(|x| x.0 .0 == d) {
            self.next.pop();
            self.at.push(i);
        }
        let least = (self.least)(d).map(|n| n.max(1));
        if least.is_some_and(|n| self.at.len() as i64 >= n) {
            return Ok(());
        }
        self.refused += 1;
        Err(if self.refused.is_multiple_of(4096) && self.halt.is_over() { TERMINATED } else { d + 1 })
    }

    fn score(&mut self) -> Score {
        let sum: f64 = self.at.iter().map(|i| f64::from(self.list[*i].score())).sum();
        sum as Score
    }

    fn size_hint(&self) -> u32 {
        self.list.iter().map(|s| s.size_hint()).max().unwrap_or(0)
    }

    fn cost(&self) -> u64 {
        self.list.iter().map(|s| s.cost()).fold(MUCH, u64::saturating_add)
    }
}
