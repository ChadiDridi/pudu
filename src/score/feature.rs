//! Words that have a weight in each document, and what that counts. The functions, and how exactly a weight is kept,
//! follow FeatureField of Apache Lucene (Apache License 2.0).
//!
//! The place of such a word in its text is the weight, as nothing else is there to be known about where it is.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use tantivy::index::SegmentId;
use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{EmptyScorer, EnableScoring, Explanation, Query, Scorer, TermQuery, Weight};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, Term};

use super::words::explained;
use super::{Bool, Boosted, Nothing, Place, Q};

/// The word of a field that has just one weight.
pub const ONLY: &str = ".";

/// The upper half of a number, which is as exact as weights are.
pub fn packed(weight: f32) -> u32 {
    weight.to_bits() >> 15
}

pub fn unpacked(place: u32) -> f32 {
    f32::from_bits(place << 15)
}

/// How a weight counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Function {
    Linear,
    /// The number that is added to it.
    Log(f32),
    /// The weight that counts half. If nobody says so, one that is usual.
    Saturation(Option<f32>),
    /// The same, and how steep it is there.
    Sigmoid(f32, f32),
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Function::Linear => f.write_str("LinearFunction"),
            Function::Log(a) => write!(f, "LogFunction(scalingFactor={a:?})"),
            Function::Saturation(None) => f.write_str("SaturationFunction(pivot=null)"),
            Function::Saturation(Some(k)) => write!(f, "SaturationFunction(pivot={k:?})"),
            Function::Sigmoid(k, a) => write!(f, "SigmoidFunction(pivot={k:?}, a={a:?})"),
        }
    }
}

impl Function {
    /// What a weight counts, with how much all of it does.
    pub fn of(self, s: f32, much: f32) -> Score {
        match self {
            Function::Linear => much * s,
            Function::Log(a) => (f64::from(much) * f64::from(a + s).ln()) as f32,
            // Written so that more never counts less, however it is rounded.
            Function::Saturation(k) => {
                let k = k.unwrap_or(1.0);
                much * (1.0 - k / (s + k))
            }
            Function::Sigmoid(k, a) => {
                let (k, a) = (f64::from(k).powf(a.into()), f64::from(a));
                (f64::from(much) * (1.0 - k / (f64::from(s).powf(a) + k))) as f32
            }
        }
    }
}

/// One word, whose weight counts.
#[derive(Clone)]
pub struct Feature {
    pub place: Arc<Place>,
    pub word: String,
    pub function: Function,
}

impl Feature {
    /// What the field and the word are called: those with a single weight are all together in one field.
    pub fn names(&self) -> (&str, &str) {
        match &*self.word {
            ONLY => ("_feature", &self.place.path),
            w => (&self.place.path, w),
        }
    }

    /// The same with everything that depends on the other documents.
    pub fn settled(&self, s: &Searcher) -> tantivy::Result<Function> {
        Ok(match self.function {
            Function::Saturation(None) => Function::Saturation(Some(self.usual(s)?)),
            f => f,
        })
    }

    /// The weight that this word has on average.
    fn usual(&self, s: &Searcher) -> tantivy::Result<f32> {
        let (mut docs, mut all) = (0, 0);
        for r in s.segment_readers() {
            let (n, sum) = self.counted(r)?;
            docs += n;
            all += sum;
        }
        Ok(match docs {
            0 => 1.0,
            n => unpacked((all as f64 / n as f64) as f32 as u32),
        })
    }

    /// In how many documents it is, and the sum of the weights there.
    fn counted(&self, r: &SegmentReader) -> tantivy::Result<(u64, u64)> {
        type Counted = HashMap<(SegmentId, String), (u64, u64)>;
        /// What has been counted before. Segments do not change.
        static COUNTED: LazyLock<Mutex<Counted>> = LazyLock::new(Mutex::default);
        /// After that many it starts again from nothing.
        const MOST: usize = 8192;
        let key = (r.segment_id(), format!("{}\0{}", self.place.path, self.word));
        let known = || COUNTED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(t) = known().get(&key) {
            return Ok(*t);
        }
        let (mut docs, mut sum) = (0, 0);
        if let Some(words) = self.postings(r)? {
            let mut l = Weighed { words, places: vec![] };
            while l.words.doc() != tantivy::TERMINATED {
                docs += 1;
                sum += u64::from(l.place());
                l.words.advance();
            }
        }
        let mut all = known();
        if all.len() >= MOST {
            all.clear();
        }
        all.insert(key, (docs, sum));
        Ok((docs, sum))
    }

    fn postings(&self, r: &SegmentReader) -> tantivy::Result<Option<SegmentPostings>> {
        self.place.postings(r, &self.word, IndexRecordOption::WithFreqsAndPositions)
    }

    /// The weight in a document, or what is missing there.
    pub fn weight_in(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Result<f32, &'static str>> {
        let Some(words) = self.postings(r)? else { return Ok(Err("doesn't exist")) };
        let mut l = Weighed { words, places: vec![] };
        let there = l.words.doc() == d || l.words.doc() < d && l.words.seek(d) == d;
        Ok(if there { Ok(unpacked(l.place())) } else { Err("isn't set") })
    }
}

impl fmt::Debug for Feature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (field, word) = self.names();
        write!(f, "FeatureQuery(field={field}, feature={word}, function={})", self.function)
    }
}

impl Query for Feature {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        match scoring {
            EnableScoring::Enabled { searcher, .. } => {
                Ok(Box::new(FeatureWeight { function: self.settled(searcher)?, feature: self.clone() }))
            }
            _ => TermQuery::new(self.place.term(&self.word), IndexRecordOption::Basic).weight(scoring),
        }
    }

    fn query_terms<'a>(&'a self, _: &mut dyn FnMut(&'a Term, bool)) {}
}

struct FeatureWeight {
    feature: Feature,
    function: Function,
}

impl Weight for FeatureWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(match self.feature.postings(r)? {
            None => Box::new(EmptyScorer),
            Some(words) => {
                let l = Weighed { words, places: vec![] };
                Box::new(FeatureScorer { list: l, function: self.function, much: boost })
            }
        })
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        explained(self, &self.feature, r, d)
    }
}

/// The documents with a word, and its places there.
struct Weighed {
    words: SegmentPostings,
    places: Vec<u32>,
}

impl Weighed {
    fn place(&mut self) -> u32 {
        self.words.positions(&mut self.places);
        // Objects of a `nested` field may each bring one to the document around them.
        self.places.iter().copied().max().unwrap_or(0)
    }
}

struct FeatureScorer {
    list: Weighed,
    function: Function,
    much: f32,
}

impl DocSet for FeatureScorer {
    fn advance(&mut self) -> DocId {
        self.list.words.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.list.words.seek(target)
    }

    fn doc(&self) -> DocId {
        self.list.words.doc()
    }

    fn size_hint(&self) -> u32 {
        self.list.words.size_hint()
    }
}

impl Scorer for FeatureScorer {
    fn score(&mut self) -> Score {
        self.function.of(unpacked(self.list.place()), self.much)
    }
}

/// Which of the words of a query are not worth looking for: those that are much more often than others, and count
/// little.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pruning {
    /// How many times as often as the average word.
    pub often: f32,
    /// Which part of what the greatest one counts.
    pub little: f32,
    /// Only the ones that would be left out are looked for, to add what they count to what others did.
    pub only_pruned: bool,
}

/// Some words, each with how much it counts. The sum of that and their weights is the score.
#[derive(Clone)]
pub struct Weighted {
    pub place: Arc<Place>,
    pub words: Vec<(String, f32)>,
    pub pruning: Option<Pruning>,
}

impl fmt::Debug for Weighted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.all(self.words.iter()))
    }
}

impl Weighted {
    fn all<'w>(&self, words: impl Iterator<Item = &'w (String, f32)>) -> Q {
        let one = |(w, much): &(String, f32)| -> Q {
            let f = Feature { place: self.place.clone(), word: w.clone(), function: Function::Linear };
            Box::new(Boosted(Box::new(f), *much))
        };
        let should: Vec<Q> = words.map(one).collect();
        match should.len() {
            0 => Box::new(Nothing),
            _ => Box::new(Bool { should, least: 1, ..Bool::default() }),
        }
    }

    /// The query for the words that are worth it.
    pub fn settled(&self, s: &Searcher) -> tantivy::Result<Q> {
        let Some(p) = self.pruning else { return Ok(self.all(self.words.iter())) };
        let failed = |e: anyhow::Error| tantivy::TantivyError::InternalError(e.to_string());
        let (mut different, mut times) = (0, 0);
        for v in self.place.vocabulary(s).map_err(failed)? {
            different = different.max(v.words);
            times += v.times;
        }
        let most = self.words.iter().map(|w| w.1).fold(0.0, f32::max);
        let mut left = Vec::new();
        for w in &self.words {
            let docs = self.place.docs(s, &w.0)?;
            let often = (docs * different) as f64 > f64::from(p.often.floor()) * times as f64;
            let pruned = docs == 0 || often && w.1 <= p.little * most;
            if pruned == p.only_pruned {
                left.push(w);
            }
        }
        Ok(self.all(left.into_iter()))
    }
}

impl Query for Weighted {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        match scoring.searcher() {
            Some(s) => self.settled(s)?.weight(scoring),
            None => self.all(self.words.iter()).weight(scoring),
        }
    }

    fn query_terms<'a>(&'a self, _: &mut dyn FnMut(&'a Term, bool)) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weights_are_kept_in_half_the_bits() {
        for (w, kept) in [(1.0, 1.0), (0.1, 0.099_853_516), (12.7, 12.687_5), (123_456.0, 123_392.0)] {
            assert_eq!(unpacked(packed(w)), kept);
        }
        assert_eq!(packed(f32::MAX), 65_279);
        assert!(packed(f32::MIN_POSITIVE) > 0);
    }

    #[test]
    fn what_a_weight_counts() {
        let all = [
            (Function::Linear, 8.0),
            (Function::Log(4.0), 2.484_906_7),
            (Function::Saturation(Some(3.195_312_5)), 0.714_584_8),
            (Function::Sigmoid(7.0, 0.6), 0.520_019),
        ];
        for (f, want) in all {
            assert_eq!(f.of(8.0, 1.0), want, "{f}");
        }
    }
}
