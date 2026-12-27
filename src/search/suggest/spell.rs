//! `term`: words of an index that are written almost like a given one.
//!
//! The steps are those of `DirectSpellChecker` in Lucene 9.12, and the distances those of its spell checkers.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap};

use anyhow::Result;
use serde_json::{Map, Value};

use super::{int, is_plain, malformed, real, wrong, Asked, Choice, Common, Entry, Source, MOST_WORDS};
use crate::fields::text;

/// When something is suggested for a word.
#[derive(Clone, Copy, PartialEq)]
pub enum When {
    Missing,
    Popular,
    Always,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Distance {
    /// The one that comes with looking for the words.
    Internal,
    Swaps,
    Plain,
    Winkler,
    Pairs,
}

/// How similar words are looked for.
#[derive(Clone)]
pub struct Spelling {
    pub when: When,
    /// Whether the words in most documents come first.
    pub by_docs: bool,
    accuracy: f32,
    distance: Distance,
    edits: u8,
    /// How many times as many words are looked at as are given back.
    looks: usize,
    /// In how many documents a word may be to have suggestions, and an option has to be. Below 1 it is a share.
    most: f32,
    pub least: f32,
    prefix: usize,
    shortest: usize,
}

impl Default for Spelling {
    fn default() -> Spelling {
        Spelling {
            when: When::Missing,
            by_docs: false,
            accuracy: 0.5,
            distance: Distance::Internal,
            edits: 2,
            looks: 5,
            most: 0.01,
            least: 0.0,
            prefix: 1,
            shortest: 4,
        }
    }
}

/// A word that could have been meant.
#[derive(Clone, Debug)]
pub struct Similar {
    pub word: String,
    pub score: f32,
    pub docs: u64,
}

fn unknown<T>(of: &str, v: &str) -> Result<T> {
    wrong(format!("No enum constant org.elasticsearch.search.suggest.{of}.{}", v.to_uppercase()))
}

impl Spelling {
    pub fn parse(o: &Map<String, Value>, c: &mut Common) -> Result<Spelling> {
        let mut s = Spelling::default();
        for (k, v) in o {
            if !is_plain(v) {
                return malformed(format!("suggester[term] parsing failed on [{k}]"));
            }
            if k == "suggest_mode" {
                let v = text(v);
                s.when = match When::named(&v) {
                    Some(w) => w,
                    None => return unknown("term.TermSuggestionBuilder.SuggestMode", &v),
                };
            } else if !c.take(k, v)? && !s.take(k, v)? {
                return malformed(format!("suggester[term] doesn't support field [{k}]"));
            }
        }
        Ok(s)
    }

    /// Whether it is one of the options that generators of phrases have as well.
    pub fn take(&mut self, k: &str, v: &Value) -> Result<bool> {
        let from = |least: i64, m: &str| match int(v)? {
            n if n >= least => Ok(n as usize),
            _ => wrong(m),
        };
        let share = |name: &str| match real(v)? as f32 {
            n if n < 0.0 => wrong(format!("{name} must be positive")),
            n if n > 1.0 && n.fract() != 0.0 => {
                wrong(format!("if {name} is greater than 1, it must not be a fraction"))
            }
            n => Ok(n),
        };
        match k {
            "accuracy" => match real(v)? as f32 {
                n if (0.0..=1.0).contains(&n) => self.accuracy = n,
                _ => return wrong("accuracy must be between 0 and 1"),
            },
            "sort" => match text(v).to_lowercase().as_str() {
                "score" => self.by_docs = false,
                "frequency" => self.by_docs = true,
                v => return unknown("SortBy", v),
            },
            "string_distance" => {
                self.distance = match text(v).to_lowercase().as_str() {
                    "internal" => Distance::Internal,
                    "damerau_levenshtein" => Distance::Swaps,
                    "levenshtein" => Distance::Plain,
                    "jaro_winkler" => Distance::Winkler,
                    "ngram" => Distance::Pairs,
                    _ => return wrong(format!("Illegal distance option {}", text(v))),
                }
            }
            "max_edits" => match int(v)? {
                n @ 1..=2 => self.edits = n as u8,
                _ => return wrong("maxEdits must be between 1 and 2"),
            },
            "max_inspections" => self.looks = from(0, "maxInspections must be positive")?,
            "max_term_freq" => self.most = share("maxTermFreq")?,
            "min_doc_freq" => self.least = share("minDocFreq")?,
            "prefix_length" => self.prefix = from(0, "prefixLength must be positive")?,
            "min_word_length" => self.shortest = from(1, "minWordLength must be greater or equal to 1")?,
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// What there is for each word of a text.
    pub fn entries(&self, from: &Source<'_, '_>, a: &Asked, empty: bool) -> Result<Vec<Entry>> {
        let Some(words) = from.analyzer.all(std::slice::from_ref(&a.text), MOST_WORDS) else {
            return wrong(format!("The text of a suggestion has more than {MOST_WORDS} words"));
        };
        let mut out = Vec::with_capacity(words.len());
        for w in words {
            let l = if empty { vec![] } else { self.similar(from, &w.text, a.each)? };
            let one =
                |s: Similar| Choice { text: s.word, score: s.score, docs: s.docs, marked: None, found: None };
            let options = l.into_iter().map(one).collect();
            out.push(Entry { text: w.text, offset: w.start, length: w.end - w.start, options, least: 0.0 });
        }
        Ok(out)
    }

    /// Up to `n` words that are like another one, the best first.
    pub fn similar(&self, from: &Source<'_, '_>, word: &str, n: usize) -> Result<Vec<Similar>> {
        let Some(place) = &from.place else { return Ok(vec![]) };
        let s = from.ctx.searcher;
        let length = word.chars().count();
        if length < self.shortest {
            return Ok(vec![]);
        }
        let mut docs = place.docs(s, word)?;
        if self.when == When::Missing && docs > 0 {
            return Ok(vec![]);
        }
        let all: u64 = s.segment_readers().iter().map(|r| u64::from(r.max_doc())).sum();
        let most = if self.most >= 1.0 { self.most } else { (self.most * all as f32).ceil() };
        if docs as f64 > f64::from(most) {
            return Ok(vec![]);
        }
        if self.when != When::Popular {
            docs = 0;
        }
        if self.least >= 1.0 {
            docs = docs.max(self.least as u64);
        } else if self.least > 0.0 {
            docs = docs.max(((self.least * all as f32) as u64).saturating_sub(1));
        }
        let looks = n.saturating_mul(self.looks);
        if looks == 0 {
            return Ok(vec![]);
        }
        let mut found = BTreeMap::new();
        for edits in 1..=self.edits {
            if edits > 1 && found.len() >= looks {
                break;
            }
            let near = from.ctx.near(place, word, edits, true, self.prefix.max(usize::from(edits) - 1))?;
            for s in self.best(from, word, near, (docs, looks))? {
                found.entry(s.word.clone()).or_insert(s);
            }
        }
        let mut l: Vec<Similar> = found.into_values().collect();
        l.sort_by(|a, b| {
            let (score, docs) = (b.score.total_cmp(&a.score), b.docs.cmp(&a.docs));
            if self.by_docs { docs.then(score) } else { score.then(docs) }.then_with(|| a.word.cmp(&b.word))
        });
        l.truncate(n);
        Ok(l)
    }

    /// Of words with some mistakes, up to `looks` that are the most alike and in more than so many documents.
    fn best(
        &self,
        from: &Source<'_, '_>,
        word: &str,
        near: BTreeMap<String, u8>,
        (docs, looks): (u64, usize),
    ) -> Result<Vec<Similar>> {
        let Some(place) = &from.place else { return Ok(vec![]) };
        let length = word.chars().count();
        let mut best: BinaryHeap<Worst> = BinaryHeap::new();
        for (w, edits) in near {
            let mut score = match edits {
                0 => 1.0,
                n => 1.0 - f32::from(n) / w.chars().count().min(length) as f32,
            };
            if best.len() >= looks && best.peek().is_some_and(|b| score <= b.0.score) || w == word {
                continue;
            }
            let there = place.docs(from.ctx.searcher, &w)?;
            if there <= docs {
                continue;
            }
            if self.distance != Distance::Internal {
                score = self.distance.of(word, &w);
            }
            if score < self.accuracy {
                continue;
            }
            best.push(Worst(Similar { word: w, score, docs: there }));
            if best.len() > looks {
                best.pop();
            }
        }
        Ok(best.into_iter().map(|w| w.0).collect())
    }
}

/// Puts the word that is the least alike first.
struct Worst(Similar);

impl Ord for Worst {
    fn cmp(&self, o: &Worst) -> Ordering {
        o.0.score.total_cmp(&self.0.score).then_with(|| self.0.word.cmp(&o.0.word))
    }
}

impl PartialOrd for Worst {
    fn partial_cmp(&self, o: &Worst) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl PartialEq for Worst {
    fn eq(&self, o: &Worst) -> bool {
        self.cmp(o).is_eq()
    }
}

impl Eq for Worst {}

impl When {
    pub fn named(s: &str) -> Option<When> {
        Some(match s.to_lowercase().as_str() {
            "missing" => When::Missing,
            "popular" => When::Popular,
            "always" => When::Always,
            _ => return None,
        })
    }
}

impl Distance {
    /// How much alike two words are, up to 1.
    fn of(self, a: &str, b: &str) -> f32 {
        let units = |s: &str| s.encode_utf16().map(u32::from).collect::<Vec<u32>>();
        match self {
            Distance::Internal | Distance::Swaps => {
                let (a, b): (Vec<u32>, Vec<u32>) =
                    (a.chars().map(u32::from).collect(), b.chars().map(u32::from).collect());
                1.0 - edits(&a, &b, true) as f32 / a.len().min(b.len()) as f32
            }
            Distance::Plain => {
                let (a, b) = (units(a), units(b));
                1.0 - edits(&a, &b, false) as f32 / a.len().max(b.len()) as f32
            }
            Distance::Winkler => winkler(&units(a), &units(b)),
            Distance::Pairs => pairs(&units(a), &units(b)),
        }
    }
}

/// How many letters have to be changed, added or left out, or with `swaps` be put in another order.
fn edits(a: &[u32], b: &[u32], swaps: bool) -> usize {
    let mut rows = vec![(0..=b.len()).collect::<Vec<usize>>()];
    for i in 1..=a.len() {
        let mut row = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            row[j] = (rows[i - 1][j] + 1).min(row[j - 1] + 1).min(rows[i - 1][j - 1] + cost);
            if swaps && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                row[j] = row[j].min(rows[i - 2][j - 2] + cost);
            }
        }
        rows.push(row);
    }
    rows[a.len()][b.len()]
}

/// The distance of Jaro and Winkler.
fn winkler(a: &[u32], b: &[u32]) -> f32 {
    let (long, short) = if a.len() > b.len() { (a, b) } else { (b, a) };
    let range = (long.len() / 2).saturating_sub(1);
    let (mut places, mut taken) = (vec![None; short.len()], vec![false; long.len()]);
    for (i, c) in short.iter().enumerate() {
        let near = i.saturating_sub(range)..(i + range + 1).min(long.len());
        if let Some(x) = near.into_iter().find(|x| !taken[*x] && long[*x] == *c) {
            (places[i], taken[x]) = (Some(x), true);
        }
    }
    let same = places.iter().flatten().count();
    if same == 0 {
        return 0.0;
    }
    let one = short.iter().zip(&places).filter(|x| x.1.is_some()).map(|x| x.0);
    let two = long.iter().zip(&taken).filter(|x| *x.1).map(|x| x.0);
    let moved = one.zip(two).filter(|x| x.0 != x.1).count() / 2;
    let start = a.iter().zip(b).take_while(|x| x.0 == x.1).count();
    let m = same as f32;
    let j = (m / a.len() as f32 + m / b.len() as f32 + (same - moved) as f32 / m) / 3.0;
    if j < 0.7 {
        return j;
    }
    j + (1.0 / long.len() as f32).min(0.1) * start as f32 * (1.0 - j)
}

/// How many pairs of letters are the same.
fn pairs(a: &[u32], b: &[u32]) -> f32 {
    let longest = a.len().max(b.len()) as f32;
    if a.is_empty() || b.is_empty() {
        return if a.len() == b.len() { 1.0 } else { 0.0 };
    }
    if a.len() < 2 || b.len() < 2 {
        return a.iter().zip(b).filter(|x| x.0 == x.1).count() as f32 / longest;
    }
    // Nothing stands before the first letter, which is no match by itself.
    let pair = |l: &[u32], i: usize| [if i == 0 { 0 } else { l[i - 1] }, l[i]];
    let mut last: Vec<f32> = (0..=a.len()).map(|i| i as f32).collect();
    for j in 0..b.len() {
        let two = pair(b, j);
        let mut row = vec![(j + 1) as f32; a.len() + 1];
        for i in 0..a.len() {
            let (one, mut cost, mut of) = (pair(a, i), 0, 2);
            for (x, y) in one.iter().zip(&two) {
                if x != y {
                    cost += 1;
                } else if *x == 0 {
                    of -= 1;
                }
            }
            let change = cost as f32 / of as f32;
            row[i + 1] = (row[i] + 1.0).min(last[i + 1] + 1.0).min(last[i] + change);
        }
        last = row;
    }
    1.0 - last[a.len()] / longest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances() {
        let same = |d: Distance, a: &str, b: &str, n: f32| {
            let x = d.of(a, b);
            assert!((x - n).abs() < 1e-4, "{a} {b}: {x} {n}");
        };
        // From the tests of Lucene.
        same(Distance::Winkler, "al", "al", 1.0);
        same(Distance::Winkler, "martha", "marhta", 0.9611);
        same(Distance::Winkler, "jones", "johnson", 0.8323);
        same(Distance::Winkler, "dwayne", "duane", 0.84);
        same(Distance::Winkler, "dixon", "dicksonx", 0.8133);
        same(Distance::Winkler, "fvie", "ten", 0.0);
        same(Distance::Pairs, "al", "al", 1.0);
        same(Distance::Pairs, "a", "a", 1.0);
        same(Distance::Pairs, "university", "univearsitty", 0.7917);
        same(Distance::Pairs, "natural", "contrary", 0.25);
        same(Distance::Plain, "martha", "marhta", 0.6666);
        same(Distance::Plain, "jones", "johnson", 0.4285);
        same(Distance::Swaps, "martha", "marhta", 0.8333);
    }
}
