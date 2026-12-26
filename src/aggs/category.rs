//! Texts that say the same about different things, for `categorize_text`.
//!
//! A category is a list of words that all of its texts have in common, in their order. A text belongs to
//! the category it shares most with, if that is enough of both; the category then loses the words
//! that the text does not have. Words with digits first are left out from the start, because they are
//! what differs: numbers, dates, addresses.

use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};

use super::run::{merge, Partial};
use crate::halt;

/// Words beyond these are not looked at.
const LONGEST: usize = 100;
/// Categories that one place may hold. Texts that fit none after that are not counted.
const MOST: usize = 10_000;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Category {
    pub words: Vec<String>,
    pub count: u64,
    /// The length of the longest text.
    pub longest: usize,
    pub subs: Vec<Partial>,
}

/// The words of the first line that has any.
pub fn words(text: &str) -> Vec<&str> {
    let line = text.lines().find(|l| l.chars().any(char::is_alphabetic)).unwrap_or_default();
    let inside =
        |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '$' | '%' | ':' | '/' | '@' | '\\');
    line.split(|c| !inside(c))
        .map(|w| w.trim_matches(['.', '-', ':', '\\', '%']).trim_end_matches('/'))
        .filter(|w| w.chars().any(char::is_alphabetic) && !w.starts_with(|c: char| c.is_ascii_digit()))
        .filter(|w| !number(w) && !of_a_date(w))
        .take(LONGEST)
        .collect()
}

/// `deadbeef01`, or an identifier with groups of such digits.
fn number(w: &str) -> bool {
    let digits = w.chars().filter(char::is_ascii_digit).count();
    let hex = w.strip_prefix("0x").unwrap_or(w).chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    hex && (digits > 0 || w.len() >= 16)
}

fn of_a_date(w: &str) -> bool {
    const NAMES: [&str; 38] = [
        "january",
        "february",
        "march",
        "april",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
        "jan",
        "feb",
        "mar",
        "apr",
        "jun",
        "jul",
        "aug",
        "sep",
        "oct",
        "nov",
        "dec",
        "monday",
        "tuesday",
        "wednesday",
        "thursday",
        "friday",
        "saturday",
        "sunday",
        "mon",
        "tue",
        "wed",
        "thu",
        "fri",
        "sat",
        "sun",
        "gmt",
        "utc",
    ];
    // `may` is a word far more often than a month.
    w.len() <= 9 && NAMES.contains(&w.to_ascii_lowercase().as_str())
}

/// Words of letters say more than names with other characters in them.
fn weight(w: &str) -> u32 {
    if w.chars().all(char::is_alphabetic) {
        3
    } else {
        2
    }
}

/// Finds categories, for words that are given as numbers.
#[derive(Default)]
struct Finder {
    list: Vec<Vec<u32>>,
    /// What the words of each category weigh.
    sums: Vec<u32>,
    /// The categories that have a word.
    with: FxHashMap<u32, Vec<u32>>,
    /// Where the same words were put before.
    known: FxHashMap<Vec<u32>, usize>,
    /// How much the text at hand can have in common with each category, and with which ones it has anything.
    shared: Vec<u32>,
    some: Vec<u32>,
}

impl Finder {
    /// The category for some words. It is a new one if it has the number of those there were.
    fn find(&mut self, l: &[u32], threshold: f64, weight: impl Fn(u32) -> u32) -> Option<usize> {
        if let Some(n) = self.known.get(l) {
            return Some(*n);
        }
        let own = l.iter().map(|w| weight(*w)).sum::<u32>();
        self.shared.resize(self.list.len(), 0);
        for w in l {
            for n in self.with.get(w).into_iter().flatten() {
                let s = &mut self.shared[*n as usize];
                if *s == 0 {
                    self.some.push(*n);
                }
                *s += weight(*w);
            }
        }
        // Finding out how much it really is takes far longer. So only for those that may have enough, the
        // most promising ones first.
        let mut may: Vec<(f64, usize)> = Vec::new();
        for n in self.some.drain(..) {
            let n = n as usize;
            let (all, shared) = (self.sums[n], std::mem::take(&mut self.shared[n]));
            let most = f64::from(shared.min(own).min(all)) / f64::from(own.max(all));
            if most >= threshold {
                may.push((most, n));
            }
        }
        may.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut found: Option<(f64, usize, Vec<u32>)> = None;
        for (most, n) in may {
            if found.as_ref().is_some_and(|f| f.0 > most) {
                break;
            }
            let c = common(&self.list[n], l);
            let part = c.iter().map(|w| weight(*w)).sum::<u32>();
            let part = f64::from(part) / f64::from(own.max(self.sums[n]));
            // Of equal ones the older one.
            if part >= threshold && found.as_ref().is_none_or(|f| part > f.0 || part == f.0 && n < f.1) {
                found = Some((part, n, c));
            }
        }
        let n = match found {
            Some((_, n, c)) => {
                // A category without words would take everything.
                if !c.is_empty() && c.len() < self.list[n].len() {
                    for w in &self.list[n] {
                        if !c.contains(w) {
                            self.with.entry(*w).and_modify(|l| l.retain(|x| *x as usize != n));
                        }
                    }
                    self.sums[n] = c.iter().map(|w| weight(*w)).sum();
                    self.list[n] = c;
                }
                n
            }
            None if self.list.len() >= MOST => return None,
            None => {
                let n = self.list.len();
                for (i, w) in l.iter().enumerate() {
                    if !l[..i].contains(w) {
                        self.with.entry(*w).or_default().push(n as u32);
                    }
                }
                self.list.push(l.to_vec());
                self.sums.push(own);
                n
            }
        };
        if self.known.len() < MOST * 10 {
            self.known.insert(l.to_vec(), n);
        }
        Some(n)
    }
}

/// The longest list of words that both have in the same order.
fn common(a: &[u32], b: &[u32]) -> Vec<u32> {
    let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (x, y) = (&a[start..], &b[start..]);
    let mut out = a[..start].to_vec();
    if x.is_empty() || y.is_empty() {
        return out;
    }
    let wide = y.len() + 1;
    let mut len = vec![0u16; (x.len() + 1) * wide];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            len[i * wide + j] = match x[i] == y[j] {
                true => len[(i + 1) * wide + j + 1] + 1,
                false => len[(i + 1) * wide + j].max(len[i * wide + j + 1]),
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i] == y[j] {
            out.push(x[i]);
            (i, j) = (i + 1, j + 1);
        } else if len[(i + 1) * wide + j] >= len[i * wide + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// Numbers for words.
#[derive(Default)]
struct Names {
    of: FxHashMap<String, u32>,
    list: Vec<(String, u32)>,
}

impl Names {
    fn id(&mut self, w: &str) -> u32 {
        if let Some(n) = self.of.get(w) {
            return *n;
        }
        let n = self.list.len() as u32;
        self.of.insert(w.into(), n);
        self.list.push((w.into(), weight(w)));
        n
    }

    fn ids<'a>(&mut self, l: impl IntoIterator<Item = &'a str>) -> Vec<u32> {
        l.into_iter().map(|w| self.id(w)).collect()
    }
}

/// The categories in several buckets of a segment.
#[derive(Default)]
pub struct Sorter {
    names: Names,
    of: Vec<(Finder, Vec<usize>)>,
}

impl Sorter {
    /// The category of a text in a bucket, `None` if it has no words.
    pub fn add(&mut self, bucket: u32, text: &str, threshold: f64) -> Option<usize> {
        let l = self.names.ids(words(text));
        if l.is_empty() {
            return None;
        }
        if self.of.len() <= bucket as usize {
            self.of.resize_with(bucket as usize + 1, Default::default);
        }
        let (finder, longest) = &mut self.of[bucket as usize];
        let names = &self.names.list;
        let n = finder.find(&l, threshold, |w| names[w as usize].1)?;
        longest.resize(finder.list.len(), 0);
        longest[n] = longest[n].max(text.chars().count());
        Some(n)
    }

    /// The words of a category, and the length of its longest text.
    pub fn category(&self, bucket: u32, n: usize) -> Category {
        let (finder, longest) = &self.of[bucket as usize];
        let words = finder.list[n].iter().map(|w| self.names.list[*w as usize].0.clone()).collect();
        Category { words, longest: longest[n], ..Default::default() }
    }
}

/// Puts the categories that several segments found together. The largest are the ones that others
/// are compared with, whoever found them.
pub fn together(mut l: Vec<Category>, threshold: f64) -> Vec<Category> {
    l.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.words.cmp(&b.words)));
    let (mut names, mut finder) = (Names::default(), Finder::default());
    let mut out: Vec<Category> = Vec::new();
    let halt = halt::own();
    for c in l {
        // Whoever calls this finds out as well.
        if halt.is_gone() {
            break;
        }
        let ids = names.ids(c.words.iter().map(String::as_str));
        let Some(n) = finder.find(&ids, threshold, |w| names.list[w as usize].1) else { continue };
        if n == out.len() {
            out.push(Category::default());
        }
        let to = &mut out[n];
        to.count += c.count;
        to.longest = to.longest.max(c.longest);
        merge(&mut to.subs, c.subs);
    }
    for (c, l) in out.iter_mut().zip(&finder.list) {
        c.words = l.iter().map(|w| names.list[*w as usize].0.clone()).collect();
    }
    out.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.words.cmp(&b.words)));
    out
}

impl Category {
    /// An expression for the texts in it.
    pub fn regex(&self) -> String {
        let l: Vec<String> = self.words.iter().map(|w| regex::escape(w)).collect();
        format!(".*?{}.*?", l.join(".+?"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_differs_is_left_out() {
        let l = words("\n2024-12-01T10:00:00Z  Dec 3 [worker-7] User 'ann' logged in from 10.0.0.1:80, id=9f86d081884c7d65.");
        assert_eq!(l, ["worker-7", "User", "ann", "logged", "in", "from", "id"]);
        assert_eq!(words("GET /api/v1/users/ took 3ms"), ["GET", "/api/v1/users", "took"]);
        assert_eq!(words("123 456"), [""; 0]);
        assert_eq!(words("face the facade"), ["face", "the", "facade"]);
    }

    fn sorted(l: &[&str]) -> Vec<(String, u64)> {
        let mut s = Sorter::default();
        let mut count: Vec<u64> = vec![];
        for t in l {
            if let Some(n) = s.add(0, t, 0.7) {
                count.resize(count.len().max(n + 1), 0);
                count[n] += 1;
            }
        }
        let l = count.iter().enumerate().map(|(n, c)| Category { count: *c, ..s.category(0, n) }).collect();
        together(l, 0.7).into_iter().map(|c| (c.words.join(" "), c.count)).collect()
    }

    #[test]
    fn same_messages() {
        let l = sorted(&[
            "Node alpha started and joined the cluster",
            "Node beta started and joined the cluster",
            "Connection to db1.example.org was refused after 3 tries",
            "Node gamma started and joined the cluster",
            "Connection to db2.example.org was refused after 7 tries",
            "",
            "Shutting down",
        ]);
        let of = |s: &str, n| (s.to_string(), n);
        assert_eq!(
            l,
            [
                of("Node started and joined the cluster", 3),
                of("Connection to was refused after tries", 2),
                of("Shutting down", 1)
            ]
        );
        let c = Category { words: vec!["a.b".into(), "c".into()], ..Default::default() };
        assert_eq!(c.regex(), r".*?a\.b.+?c.*?");
    }

    /// Texts that have next to nothing in common, which is the most work there can be.
    #[test]
    fn many_different_ones() {
        let (mut s, mut x) = (Sorter::default(), 7u64);
        let start = std::time::Instant::now();
        let mut one = || {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            format!("w{}x", (x >> 40) % 40)
        };
        let n = (0..20_000)
            .filter(|_| s.add(0, &(0..9).map(|_| one()).collect::<Vec<_>>().join(" "), 0.7).is_some());
        assert!(n.count() > 5000);
        assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    }

    #[test]
    fn longest_common_list() {
        assert_eq!(common(&[1, 2, 3, 4, 5], &[1, 3, 9, 4]), [1, 3, 4]);
        assert_eq!(common(&[1, 2], &[]), [0u32; 0]);
        assert_eq!(common(&[7, 1, 2], &[1, 2, 7]), [1, 2]);
    }
}
