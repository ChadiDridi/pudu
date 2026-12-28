//! Any of some words.

use std::fmt;
use std::sync::Arc;

use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    BooleanQuery, EmptyScorer, EmptyWeight, EnableScoring, Explanation, Query, Scorer, TermQuery, Weight,
};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocId, DocSet, Score, Searcher, SeekDangerResult, SegmentReader, Term, TERMINATED};

use super::stats::{length, rounded, Counts, Judge, Place, Totals};
use super::Q;

/// Words of one field that count as if they were the same one.
#[derive(Clone)]
pub struct AnyOf {
    pub place: Arc<Place>,
    /// With how much each of them counts.
    pub words: Vec<(String, f32)>,
    /// In how many documents they are said to be, if that has to be the same as for others.
    pub docs: Option<u64>,
}

impl AnyOf {
    pub fn one(place: &Arc<Place>, word: &str) -> AnyOf {
        AnyOf { place: place.clone(), words: vec![(word.to_string(), 1.0)], docs: None }
    }
}

impl AnyOf {
    /// How often they are in a document.
    pub fn frequency(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<f32> {
        let (mut sum, freqs) = (0.0, self.place.has_freqs());
        for (w, much) in &self.words {
            let Some(mut p) = self.place.postings(r, w, detail(&self.place))? else { continue };
            if p.doc() == d || p.doc() < d && p.seek(d) == d {
                sum += if freqs { p.term_freq() as f32 * much } else { *much };
            }
        }
        Ok(sum)
    }
}

impl fmt::Debug for AnyOf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let word = |(w, boost): &(String, f32)| match boost {
            1.0 => format!("{}:{w}", self.place.path),
            b => format!("{}:{w}^{b:?}", self.place.path),
        };
        match &self.words[..] {
            [w] => f.write_str(&word(w)),
            l => write!(f, "Synonym({})", l.iter().map(word).collect::<Vec<_>>().join(" ")),
        }
    }
}

/// Without scores.
fn plain(terms: impl Iterator<Item = Term>, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
    let l = terms.map(|t| Box::new(TermQuery::new(t, IndexRecordOption::Basic)) as Q);
    BooleanQuery::union(l.collect()).weight(scoring)
}

/// How exactly postings have to be read.
fn detail(p: &Place) -> IndexRecordOption {
    if p.has_freqs() {
        IndexRecordOption::WithFreqs
    } else {
        IndexRecordOption::Basic
    }
}

impl Query for AnyOf {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, .. } = scoring else {
            return match &self.words[..] {
                [w] => TermQuery::new(self.place.term(&w.0), IndexRecordOption::Basic).weight(scoring),
                l => plain(l.iter().map(|w| self.place.term(&w.0)), scoring),
            };
        };
        let mut most = 0;
        for (w, _) in &self.words {
            most = most.max(self.place.docs(searcher, w)?);
        }
        if most == 0 {
            return Ok(Box::new(EmptyWeight));
        }
        let counts = Counts::new(&self.place, searcher, [self.docs.unwrap_or(most)])?;
        Ok(Box::new(AnyWeight { query: self.clone(), counts }))
    }

    fn query_terms<'a>(&'a self, _: &mut dyn FnMut(&'a Term, bool)) {}
}

struct AnyWeight {
    query: AnyOf,
    counts: Counts,
}

impl Weight for AnyWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let place = &self.query.place;
        let mut l = Vec::with_capacity(self.query.words.len());
        for (w, much) in &self.query.words {
            l.extend(place.postings(r, w, detail(place))?.map(|p| (p, *much)));
        }
        let judge = self.counts.judge(r, boost)?;
        let freqs = place.has_freqs();
        Ok(match l.len() {
            0 => Box::new(EmptyScorer),
            1 => {
                let (words, much) = l.remove(0);
                Box::new(One { words, much, freqs, judge })
            }
            _ => {
                let mut s = Several { list: l, doc: 0, freqs, judge };
                s.settle();
                Box::new(s)
            }
        })
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        explained(self, &self.query, r, d)
    }
}

/// What a document counts, for a query without parts.
pub fn explained(
    w: &dyn Weight,
    q: &dyn fmt::Debug,
    r: &SegmentReader,
    d: DocId,
) -> tantivy::Result<Explanation> {
    let mut s = w.scorer(r, 1.0)?;
    let there = s.seek_danger(d) == SeekDangerResult::Found;
    Ok(Explanation::new_with_string(format!("weight({q:?} in {d})"), if there { s.score() } else { 0.0 }))
}

struct One {
    words: SegmentPostings,
    much: f32,
    freqs: bool,
    judge: Judge,
}

impl DocSet for One {
    fn advance(&mut self) -> DocId {
        self.words.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.words.seek(target)
    }

    fn doc(&self) -> DocId {
        self.words.doc()
    }

    fn size_hint(&self) -> u32 {
        self.words.size_hint()
    }
}

impl Scorer for One {
    fn score(&mut self) -> Score {
        let n = if self.freqs { self.words.term_freq() as f32 } else { 1.0 };
        self.judge.score(self.words.doc(), n * self.much)
    }
}

struct Several {
    list: Vec<(SegmentPostings, f32)>,
    doc: DocId,
    freqs: bool,
    judge: Judge,
}

impl Several {
    fn settle(&mut self) -> DocId {
        self.doc = self.list.iter().map(|p| p.0.doc()).min().unwrap_or(TERMINATED);
        self.doc
    }
}

impl DocSet for Several {
    fn advance(&mut self) -> DocId {
        for (p, _) in &mut self.list {
            if p.doc() == self.doc && self.doc != TERMINATED {
                p.advance();
            }
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        for (p, _) in &mut self.list {
            if p.doc() < target {
                p.seek(target);
            }
        }
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.list.iter().map(|p| p.0.size_hint()).fold(0, u32::saturating_add)
    }
}

impl Scorer for Several {
    fn score(&mut self) -> Score {
        let here = self.list.iter().filter(|p| p.0.doc() == self.doc);
        let freq = here.map(|(p, much)| if self.freqs { p.term_freq() as f32 * much } else { *much }).sum();
        self.judge.score(self.doc, freq)
    }
}

/// One of the fields that are taken as a single one.
#[derive(Clone)]
pub struct Part {
    pub place: Arc<Place>,
    pub much: f32,
}

/// Words in any of some fields, as if these were one.
#[derive(Clone)]
pub struct Combined {
    pub parts: Vec<Part>,
    pub words: Vec<String>,
}

impl fmt::Debug for Combined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = |p: &Part| match p.much {
            1.0 => p.place.path.clone(),
            b => format!("{}^{b:?}", p.place.path),
        };
        let parts: Vec<_> = self.parts.iter().map(part).collect();
        write!(f, "CombinedFieldQuery(({})({}))", parts.join(" "), self.words.join(" "))
    }
}

impl Query for Combined {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let EnableScoring::Enabled { searcher, .. } = scoring else {
            return plain(self.all().map(|(p, w)| p.place.term(w)), scoring);
        };
        let (most, one) = self.known(searcher)?;
        if most == 0 {
            return Ok(Box::new(EmptyWeight));
        }
        let counts = Counts::of(&self.parts[0].place, one, [most]);
        Ok(Box::new(CombinedWeight { query: self.clone(), counts }))
    }
}

/// What there is to know about words in some fields and one document.
pub struct Told {
    pub totals: Totals,
    /// In how many documents they are.
    pub docs: u64,
    /// How often they are in this one, and how long it is.
    pub freq: f32,
    pub length: u32,
}

impl Combined {
    fn all(&self) -> impl Iterator<Item = (&Part, &String)> {
        self.parts.iter().flat_map(|p| self.words.iter().map(move |w| (p, w)))
    }

    /// In how many documents a word is, and what there is of the fields.
    fn known(&self, s: &Searcher) -> tantivy::Result<(u64, Totals)> {
        let mut most = 0;
        for (p, w) in self.all() {
            most = most.max(p.place.docs(s, w)?);
        }
        let (mut one, mut words) = (Totals::default(), 0i64);
        for p in &self.parts {
            let t = p.place.totals(s)?;
            one.docs = one.docs.max(t.docs);
            words = (words as f64 + f64::from(p.much) * t.words as f64) as i64;
        }
        one.words = words.max(0) as u64;
        Ok((most, one))
    }

    /// `None` if the document has none of the words.
    pub fn told(&self, s: &Searcher, r: &SegmentReader, d: DocId) -> tantivy::Result<Option<Told>> {
        let (docs, totals) = self.known(s)?;
        if docs == 0 {
            return Ok(None);
        }
        let counts = Counts::of(&self.parts[0].place, totals, [docs]);
        let w = CombinedWeight { query: self.clone(), counts };
        let Some(mut t) = w.open(r, 1.0)? else { return Ok(None) };
        if t.doc != d && (t.doc > d || t.seek(d) != d) {
            return Ok(None);
        }
        let (freq, length) = t.counted();
        Ok(Some(Told { totals, docs, freq, length }))
    }
}

struct CombinedWeight {
    query: Combined,
    counts: Counts,
}

impl Weight for CombinedWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(self.open(r, boost)?.map_or_else(|| Box::new(EmptyScorer) as _, |s| Box::new(s) as _))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        explained(self, &self.query, r, d)
    }
}

impl CombinedWeight {
    fn open(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Option<Together>> {
        let (mut list, mut parts) = (Vec::new(), Vec::new());
        for p in &self.query.parts {
            for w in &self.query.words {
                list.extend(
                    p.place.postings(r, w, detail(&p.place))?.map(|l| (l, p.much, p.place.has_freqs())),
                );
            }
            if p.place.text().is_some_and(|t| t.norms) {
                let names = Term::from_field_text(p.place.names, &p.place.path);
                let there =
                    r.inverted_index(p.place.names)?.read_postings(&names, IndexRecordOption::Basic)?;
                parts.extend(there.map(|t| (t, p.much)).map(|(t, much)| (t, much, self.judge_of(p, r))));
            }
        }
        let parts =
            parts.into_iter().map(|(t, much, j)| Ok((t, much, j?))).collect::<tantivy::Result<Vec<_>>>()?;
        if list.is_empty() {
            return Ok(None);
        }
        let mut s = Together { list, parts, doc: 0, judge: self.counts.judge(r, boost)? };
        s.settle();
        Ok(Some(s))
    }

    /// One that knows how long the texts of a part are.
    fn judge_of(&self, p: &Part, r: &SegmentReader) -> tantivy::Result<Judge> {
        Counts::with(&p.place, 1.0, 1.0).judge(r, 1.0)
    }
}

struct Together {
    /// The words, with how much each of them counts, and whether it does more often.
    list: Vec<(SegmentPostings, f32, bool)>,
    /// The documents that have each of the fields, and how long these are.
    parts: Vec<(SegmentPostings, f32, Judge)>,
    doc: DocId,
    judge: Judge,
}

impl Together {
    fn settle(&mut self) -> DocId {
        self.doc = self.list.iter().map(|p| p.0.doc()).min().unwrap_or(TERMINATED);
        self.doc
    }

    /// How often the words are in this document, and how long it is.
    fn counted(&mut self) -> (f32, u32) {
        let d = self.doc;
        let here = self.list.iter().filter(|p| p.0.doc() == d);
        let freq =
            here.map(|(p, much, freqs)| if *freqs { p.term_freq() as f32 * much } else { *much }).sum();
        let (mut all, mut found) = (0.0, false);
        for (there, much, judge) in &mut self.parts {
            if there.doc() < d {
                there.seek(d);
            }
            if there.doc() == d {
                all += *much * length(rounded(judge.length(d))) as f32;
                found = true;
            }
        }
        (freq, if found { (all + 0.5).floor() as u32 } else { 1 })
    }
}

impl DocSet for Together {
    fn advance(&mut self) -> DocId {
        for (p, ..) in &mut self.list {
            if p.doc() == self.doc && self.doc != TERMINATED {
                p.advance();
            }
        }
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        for (p, ..) in &mut self.list {
            if p.doc() < target {
                p.seek(target);
            }
        }
        self.settle()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.list.iter().map(|p| p.0.size_hint()).fold(0, u32::saturating_add)
    }
}

impl Scorer for Together {
    fn score(&mut self) -> Score {
        let (freq, length) = self.counted();
        self.judge.of(freq, length)
    }
}
