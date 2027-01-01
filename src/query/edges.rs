//! Ranges of dates down to the nanosecond. The column with the milliseconds says which documents are between both
//! ends, and the nanoseconds only matter in the first and in the last of these milliseconds.

use tantivy::query::{EnableScoring, Explanation, Query, Scorer, Weight};
use tantivy::{DocId, DocSet, Score, SeekDangerResult, SegmentReader, Term, TERMINATED};

use crate::columns::Exact;
use crate::dates::Fine;

/// What `inner` finds by the milliseconds, without the documents that only have times before `from` or after `to`.
#[derive(Debug)]
pub struct Edges {
    pub inner: Box<dyn Query>,
    pub path: String,
    pub from: Option<Fine>,
    pub to: Option<Fine>,
}

impl Clone for Edges {
    fn clone(&self) -> Edges {
        Edges { inner: self.inner.box_clone(), path: self.path.clone(), from: self.from, to: self.to }
    }
}

impl Query for Edges {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let inner = self.inner.weight(scoring)?;
        Ok(Box::new(EdgesWeight { inner, path: self.path.clone(), from: self.from, to: self.to }))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.inner.query_terms(visitor);
    }
}

struct EdgesWeight {
    inner: Box<dyn Weight>,
    path: String,
    from: Option<Fine>,
    to: Option<Fine>,
}

impl Weight for EdgesWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let inner = self.inner.scorer(r, boost)?;
        let (from, to) = (self.from.unwrap_or(Fine::of(i64::MIN)), self.to.unwrap_or(Fine::of(i64::MAX)));
        // Nothing to look at if all times of the segment are between the two.
        let col = Exact::open(r, &self.path)?;
        let Some(col) = col.filter(|c| from.ms >= c.ms.min_value() || to.ms <= c.ms.max_value()) else {
            return Ok(inner);
        };
        let mut s = Between { inner, col, from, to };
        if s.inner.doc() != TERMINATED && !s.fits(s.inner.doc()) {
            s.advance();
        }
        Ok(Box::new(s))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        self.inner.explain(r, d)
    }
}

struct Between {
    inner: Box<dyn Scorer>,
    col: Exact,
    from: Fine,
    to: Fine,
}

impl Between {
    fn fits(&self, d: DocId) -> bool {
        self.col.any(d, |ms, rest| {
            let t = || Fine { ms, rest: rest() };
            (ms > self.from.ms || ms == self.from.ms && t() >= self.from)
                && (ms < self.to.ms || ms == self.to.ms && t() <= self.to)
        })
    }
}

impl DocSet for Between {
    fn advance(&mut self) -> DocId {
        loop {
            let d = self.inner.advance();
            if d == TERMINATED || self.fits(d) {
                return d;
            }
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        let d = self.inner.seek(target);
        if d == TERMINATED || self.fits(d) {
            d
        } else {
            self.advance()
        }
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        match self.inner.seek_danger(target) {
            SeekDangerResult::Found if !self.fits(target) => SeekDangerResult::SeekLowerBound(target + 1),
            r => r,
        }
    }

    fn doc(&self) -> DocId {
        self.inner.doc()
    }

    fn size_hint(&self) -> u32 {
        self.inner.size_hint()
    }

    fn cost(&self) -> u64 {
        self.inner.cost()
    }
}

impl Scorer for Between {
    fn score(&mut self) -> Score {
        self.inner.score()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tantivy::query::EnableScoring;

    use super::*;
    use crate::config::Config;
    use crate::storage::{Check, Engine, Op};

    /// Jumping to a document finds the same ones as going through all of them.
    #[test]
    fn jumps() {
        let d = std::env::temp_dir().join(format!("pudu-edges-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        let i = e.create("i", &json!({"mappings": {"properties": {"t": {"type": "date_nanos"}}}})).unwrap();
        let time = |ns: usize| format!("2024-01-01T00:00:00.{ns:09}Z");
        // Each third one is in the first or in the last millisecond, and half of those are too early or too late.
        let fits = |n: usize| !matches!(n % 12, 0 | 9);
        let ns = |n: usize| match n % 12 {
            0 => 1_000_499,
            3 => 1_000_500,
            6 => 9_000_500,
            9 => 9_000_501,
            m => 2_000_000 + m,
        };
        let op = |n: usize| Op::Index {
            id: Some(n.to_string()),
            source: json!({"t": time(ns(n))}).to_string(),
            create: false,
            check: Check::default(),
            routing: None,
        };
        i.apply((0..100).map(op).collect()).unwrap();
        i.refresh().unwrap();
        let s = i.snapshot();
        let q = json!({"range": {"t": {"gte": time(1_000_500), "lte": time(9_000_500)}}});
        let (q, _) = crate::search::query_for(&i, &s, &q).unwrap();
        let w = q.weight(EnableScoring::disabled_from_searcher(&s)).unwrap();
        for r in s.segment_readers() {
            let mut all = vec![];
            let mut x = w.scorer(r, 1.0).unwrap();
            while x.doc() != TERMINATED {
                all.push(x.doc());
                x.advance();
            }
            assert_eq!(all, (0..100).filter(|n| fits(*n as usize)).collect::<Vec<DocId>>());
            for to in 1..=100 {
                let mut x = w.scorer(r, 1.0).unwrap();
                let next = all.iter().copied().find(|d| *d >= to).unwrap_or(TERMINATED);
                assert_eq!((x.seek(to), x.doc()), (next, next), "to {to}");
                let mut x = w.scorer(r, 1.0).unwrap();
                let found = x.seek_danger(to) == SeekDangerResult::Found;
                assert_eq!(found, next == to, "to {to}");
            }
        }
        drop((w, s, i, e));
        let _ = std::fs::remove_dir_all(d);
    }
}
