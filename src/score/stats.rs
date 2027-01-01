//! What there is to know about all words of a field, and what a word in a document counts because of it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use tantivy::columnar::{Cardinality, Column, DynamicColumn};
use tantivy::index::SegmentId;
use tantivy::postings::{SegmentPostings, TermInfo};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, InvertedIndexReader, Score, Searcher, SegmentReader, Term};

use crate::analysis::{Similarity, TextField};
use crate::storage::{LENGTH, MORE};

/// Where words are.
pub struct Place {
    /// The field of the index that has them, and the one with the names of what a document has.
    pub field: Field,
    pub names: Field,
    pub path: String,
    pub kind: Kind,
    /// Whether the documents are in no index, but only looked at by `percolate`. As in Elasticsearch, what a word
    /// counts there is what Lucene gives if nobody says anything else.
    pub alone: bool,
}

pub enum Kind {
    /// Texts. Those that are made of the texts of another field are not among the names.
    Text(Arc<TextField>, bool),
    /// Each value is one word.
    Whole,
    /// `true` and `false`.
    Truth,
}

impl std::fmt::Debug for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.path)
    }
}

/// How many documents have a field, and how many words are in it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Totals {
    pub docs: u64,
    pub words: u64,
}

/// What has been counted before. Segments do not change.
static COUNTED: LazyLock<Mutex<HashMap<(SegmentId, String), Totals>>> = LazyLock::new(Mutex::default);

/// After that many it starts again from nothing.
const MOST: usize = 8192;

impl Place {
    pub fn term(&self, word: &str) -> Term {
        let mut t = Term::from_field_json_path(self.field, &self.path, true);
        match self.kind {
            Kind::Truth => t.append_type_and_fast_value(word == "T"),
            _ => t.append_type_and_str(word),
        }
        t
    }

    pub fn text(&self) -> Option<&Arc<TextField>> {
        match &self.kind {
            Kind::Text(t, _) => Some(t),
            _ => None,
        }
    }

    pub fn similarity(&self) -> Similarity {
        self.text().filter(|_| !self.alone).map_or_else(Similarity::default, |t| t.similarity)
    }

    /// What everything counts more than in Lucene, where that comes from the similarity.
    pub fn more(&self, k1: f32) -> f32 {
        if self.alone {
            1.0
        } else {
            1.0 + k1
        }
    }

    /// Whether the number of times that a word is in a text counts.
    pub fn has_freqs(&self) -> bool {
        self.text().is_some_and(|t| t.freqs)
    }

    fn lengths(&self, r: &SegmentReader, of: char) -> tantivy::Result<Option<Column<i64>>> {
        r.fast_fields().column_opt::<i64>(&format!("n.{of}{}", self.path))
    }

    /// How many words the field has in a document that has it.
    pub fn length(self: &Arc<Self>, r: &SegmentReader, d: DocId) -> tantivy::Result<u32> {
        Ok(Counts::with(self, 1.0, 1.0).judge(r, 1.0)?.length(d))
    }

    /// In how many documents a word is.
    pub fn docs(&self, s: &Searcher, word: &str) -> tantivy::Result<u64> {
        s.doc_freq(&self.term(word))
    }

    pub fn postings(
        &self,
        r: &SegmentReader,
        word: &str,
        how: IndexRecordOption,
    ) -> tantivy::Result<Option<SegmentPostings>> {
        Ok(r.inverted_index(self.field)?.read_postings(&self.term(word), how)?)
    }

    pub fn totals(&self, s: &Searcher) -> tantivy::Result<Totals> {
        let mut all = Totals::default();
        for r in s.segment_readers() {
            let t = self.counted(r)?;
            all.docs += t.docs;
            all.words += t.words;
        }
        Ok(all)
    }

    fn counted(&self, r: &SegmentReader) -> tantivy::Result<Totals> {
        if self.alone {
            return self.counted_here(r);
        }
        let key = (r.segment_id(), format!("{}.{}", self.field.field_id(), self.path));
        let known = || COUNTED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(t) = known().get(&key) {
            return Ok(*t);
        }
        let t = self.count(r)?;
        let mut all = known();
        if all.len() >= MOST {
            all.clear();
        }
        all.insert(key, t);
        Ok(t)
    }

    /// The same for documents that are in no index. Many queries are asked about them, and then they are gone.
    fn counted_here(&self, r: &SegmentReader) -> tantivy::Result<Totals> {
        type Known = (Option<SegmentId>, Vec<(Field, String, Totals)>);
        thread_local!(static LAST: RefCell<Known> = const { RefCell::new((None, Vec::new())) });
        LAST.with_borrow_mut(|(of, known)| {
            if *of != Some(r.segment_id()) {
                known.clear();
                *of = Some(r.segment_id());
            }
            if let Some((.., t)) = known.iter().find(|(f, p, _)| *f == self.field && *p == self.path) {
                return Ok(*t);
            }
            let t = self.count(r)?;
            known.push((self.field, self.path.clone(), t));
            Ok(t)
        })
    }

    fn count(&self, r: &SegmentReader) -> tantivy::Result<Totals> {
        let Kind::Text(_, named) = &self.kind else {
            return self.count_values(r);
        };
        let mut t = Totals::default();
        // Those about which nothing is said have one word.
        let mut plain = match named {
            true => u64::from(
                r.inverted_index(self.names)?.doc_freq(&Term::from_field_text(self.names, &self.path))?,
            ),
            false => 0,
        };
        let (length, more) = (self.lengths(r, LENGTH)?, self.lengths(r, MORE)?);
        let mut add = |n: i64| {
            plain = plain.saturating_sub(1);
            t.docs += u64::from(n > 0);
            t.words += n.max(0) as u64;
        };
        match (&length, &more) {
            (None, None) => {}
            (Some(c), None) | (None, Some(c)) => c.values.iter().for_each(&mut add),
            (Some(a), Some(b)) => {
                for d in 0..r.max_doc() {
                    if let (Some(n), None) | (None, Some(n)) = (a.first(d), b.first(d)) {
                        add(n);
                    } else if let (Some(n), Some(m)) = (a.first(d), b.first(d)) {
                        add(n + m);
                    }
                }
            }
        }
        t.docs += plain;
        t.words += plain;
        Ok(t)
    }

    /// The same where each different value of a document is a word.
    fn count_values(&self, r: &SegmentReader) -> tantivy::Result<Totals> {
        fn count<T: PartialOrd + Copy + std::fmt::Debug + Send + Sync + Default + 'static>(
            c: &Column<T>,
            max: DocId,
            raw: impl Fn(T) -> u64,
        ) -> Totals {
            match c.get_cardinality() {
                Cardinality::Full => Totals { docs: max.into(), words: max.into() },
                Cardinality::Optional => {
                    Totals { docs: c.values.num_vals().into(), words: c.values.num_vals().into() }
                }
                Cardinality::Multivalued => {
                    let (mut t, mut l) = (Totals::default(), Vec::new());
                    for d in 0..max {
                        l.clear();
                        l.extend(c.values_for_doc(d).map(&raw));
                        l.sort_unstable();
                        l.dedup();
                        t.docs += u64::from(!l.is_empty());
                        t.words += l.len() as u64;
                    }
                    t
                }
            }
        }
        for h in r.fast_fields().dynamic_column_handles(&format!("k.{}", self.path))? {
            match (h.open()?, &self.kind) {
                (DynamicColumn::Bool(c), Kind::Truth) => return Ok(count(&c, r.max_doc(), u64::from)),
                (DynamicColumn::Str(c), Kind::Whole) => return Ok(count(c.ords(), r.max_doc(), |v| v)),
                _ => {}
            }
        }
        Ok(Totals::default())
    }
}

/// The words of a field: how many different ones there are, how many of them each document has, all of those together,
/// and how often there is any of them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vocabulary {
    pub words: u64,
    pub pairs: u64,
    pub times: u64,
}

/// What has been counted before, which can take a moment.
static WORDS: LazyLock<Mutex<HashMap<(SegmentId, String), Vocabulary>>> = LazyLock::new(Mutex::default);

impl Place {
    /// How often a word is in all documents.
    pub fn times(&self, s: &Searcher, word: &str) -> tantivy::Result<u64> {
        if !self.has_freqs() {
            return self.docs(s, word);
        }
        let mut n = 0;
        for r in s.segment_readers() {
            let index = r.inverted_index(self.field)?;
            if let Some(info) = index.get_term_info(&self.term(word))? {
                n += sum(&index, &info)?;
            }
        }
        Ok(n)
    }

    /// The words in each segment.
    pub fn vocabulary(&self, s: &Searcher) -> anyhow::Result<Vec<Vocabulary>> {
        s.segment_readers().iter().map(|r| self.words_in(r)).collect()
    }

    fn words_in(&self, r: &SegmentReader) -> anyhow::Result<Vocabulary> {
        let key = (r.segment_id(), format!("{}.{}", self.field.field_id(), self.path));
        let known = || WORDS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(v) = known().get(&key) {
            return Ok(*v);
        }
        let (mut v, freqs) = (Vocabulary::default(), self.has_freqs());
        let start = self.term("").serialized_value_bytes().to_vec();
        let index = r.inverted_index(self.field)?;
        let mut l = index.terms().range().ge(&start).into_stream()?;
        while l.advance() && l.key().starts_with(&start) {
            let docs = u64::from(l.value().doc_freq);
            v.words += 1;
            v.pairs += docs;
            v.times += if freqs { sum(&index, l.value())? } else { docs };
            if v.words % 1024 == 0 {
                crate::halt::check()?;
            }
        }
        if self.alone {
            return Ok(v);
        }
        let mut all = known();
        if all.len() >= MOST {
            all.clear();
        }
        all.insert(key, v);
        Ok(v)
    }
}

/// How often a word is in all documents of a segment.
fn sum(index: &InvertedIndexReader, info: &TermInfo) -> std::io::Result<u64> {
    let mut l = index.read_block_postings_from_terminfo(info, IndexRecordOption::WithFreqs)?;
    let mut n = 0;
    while !l.docs().is_empty() {
        n += l.freqs().iter().map(|f| u64::from(*f)).sum::<u64>();
        l.advance();
    }
    Ok(n)
}

/// How rare a word is.
pub fn rarity(docs: u64, all: u64) -> f32 {
    let (docs, all) = (docs as f64, all as f64);
    (1.0 + (all - docs + 0.5) / (docs + 0.5)).ln() as f32
}

/// The length of a text that is kept in one byte: 4 bits of it, and how many follow.
pub fn rounded(n: u32) -> u8 {
    const EXACT: u32 = 24;
    if n < EXACT {
        return n as u8;
    }
    let n = n - EXACT;
    let bits = 32 - n.leading_zeros();
    let short = if bits < 4 { n } else { ((n >> (bits - 4)) & 7) | ((bits - 3) << 3) };
    (EXACT + short) as u8
}

/// What such a byte stands for.
pub fn length(b: u8) -> u32 {
    let Some(b) = u32::from(b).checked_sub(24) else { return b.into() };
    let (bits, shift) = (b & 7, (b >> 3) as i32 - 1);
    24 + if shift < 0 { bits } else { ((bits | 8) as u64).checked_shl(shift as u32).unwrap_or(0) as u32 }
}

/// What words of a field count.
#[derive(Clone)]
pub struct Counts {
    place: Arc<Place>,
    /// All about how often a word is and how rare, `None` if only its presence counts.
    weight: Option<f32>,
    k1: f32,
    /// For each length that a text can have.
    lengths: Arc<[f32; 256]>,
}

/// The same in one segment, for one part of a query.
pub struct Judge {
    weight: f32,
    present: bool,
    lengths: Arc<[f32; 256]>,
    length: Option<Column<i64>>,
}

impl Counts {
    /// `docs` is in how many documents each of the words is.
    pub fn new(
        place: &Arc<Place>,
        s: &Searcher,
        docs: impl IntoIterator<Item = u64>,
    ) -> tantivy::Result<Counts> {
        Ok(Counts::of(place, place.totals(s)?, docs))
    }

    pub fn of(place: &Arc<Place>, t: Totals, docs: impl IntoIterator<Item = u64>) -> Counts {
        let weight = docs.into_iter().map(|n| f64::from(rarity(n, t.docs))).sum::<f64>() as f32;
        let average = (t.words as f64 / t.docs as f64) as f32;
        Counts::with(place, weight, average)
    }

    pub fn with(place: &Arc<Place>, weight: f32, average: f32) -> Counts {
        let mut lengths = [0.0; 256];
        let (weight, k1) = match place.similarity() {
            Similarity::Boolean => (None, 0.0),
            Similarity::Bm25 { k1, b, .. } => {
                for (i, x) in lengths.iter_mut().enumerate() {
                    *x = 1.0 / (k1 * ((1.0 - b) + b * length(i as u8) as f32 / average));
                }
                (Some(weight), k1)
            }
        };
        Counts { place: place.clone(), weight, k1, lengths: Arc::new(lengths) }
    }

    pub fn judge(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Judge> {
        let norms = self.weight.is_some() && self.place.text().is_some_and(|t| t.norms);
        Ok(Judge {
            weight: self.weight.map_or(boost, |w| boost * self.place.more(self.k1) * w),
            present: self.weight.is_none(),
            lengths: self.lengths.clone(),
            length: if norms { self.place.lengths(r, LENGTH)? } else { None },
        })
    }
}

impl Judge {
    /// The length of the field in a document that has it.
    pub fn length(&self, d: DocId) -> u32 {
        self.length.as_ref().and_then(|c| c.first(d)).unwrap_or(1) as u32
    }

    /// What it counts that words are so often in a document.
    pub fn score(&self, d: DocId, freq: f32) -> Score {
        self.of(freq, self.length(d))
    }

    /// The same for a text of a certain length.
    pub fn of(&self, freq: f32, length: u32) -> Score {
        if self.present {
            return self.weight;
        }
        self.weight - self.weight / (1.0 + freq * self.lengths[usize::from(rounded(length))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_are_rounded_like_in_lucene() {
        for n in 0..40 {
            assert_eq!(length(rounded(n)), n, "{n}");
        }
        for (n, m) in
            [(41, 40), (42, 42), (100, 96), (1000, 984), (1_000_000, 983_064), (u32::MAX >> 1, 2_013_265_944)]
        {
            assert_eq!(length(rounded(n)), m, "{n}");
        }
        for b in 0..=255 {
            assert_eq!(rounded(length(b)), b);
        }
    }
}
