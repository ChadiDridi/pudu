//! Numbers for the values of a column that mean the same in all segments of an index. In a segment each value has a
//! number of its own, which says nothing about others.
//!
//! For a few values these are looked up in each segment. If there are many, all values get a number, in their order.
//! Finding these takes a moment, so they are kept while the segments stay the same and somebody asks for them.

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use rustc_hash::FxHashMap;
use tantivy::columnar::StrColumn;
use tantivy::index::SegmentId;
use tantivy::Searcher;

use crate::columns::Col;
use crate::halt;
use crate::mapping::Target;

/// If one in so many values is asked for, all of them get a number.
const MANY: usize = 32;
/// How much memory all that are kept may take together.
const MOST: usize = 64 << 20;
/// How long they are kept if nobody asks.
const KEPT: Duration = Duration::from_secs(300);

/// The numbers of all values.
struct All {
    /// For each segment those of its values, which get bigger as the values do. `None` if they are the same.
    parts: Vec<Option<Vec<u32>>>,
    len: usize,
}

struct Entry {
    segments: Vec<SegmentId>,
    column: String,
    all: Arc<All>,
    used: Instant,
}

static ENTRIES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

impl All {
    fn bytes(&self) -> usize {
        self.parts.iter().flatten().map(|p| 4 * p.len()).sum()
    }

    fn new(words: &[Option<StrColumn>]) -> tantivy::Result<Option<All>> {
        let mut used = words.iter().flatten().filter(|c| c.num_terms() > 0);
        if let (Some(one), None) = (used.next(), used.next()) {
            let len = one.num_terms();
            return Ok(Some(All { parts: vec![None; words.len()], len }));
        }
        let halt = halt::own();
        let sizes = words.iter().map(|c| c.as_ref().map_or(0, |c| c.num_terms()));
        let mut parts: Vec<Vec<u32>> = sizes.map(Vec::with_capacity).collect();
        let mut streams = Vec::new();
        for c in words {
            streams.push(c.as_ref().map(|c| c.dictionary().stream()).transpose()?);
        }
        // Where each segment is.
        let mut next: BinaryHeap<Reverse<(Vec<u8>, usize)>> = BinaryHeap::new();
        for (i, s) in streams.iter_mut().enumerate() {
            if let Some(s) = s {
                if s.advance() {
                    next.push(Reverse((s.key().to_vec(), i)));
                }
            }
        }
        let (mut len, mut last) = (0u32, Vec::new());
        while let Some(mut top) = next.peek_mut() {
            let (word, i) = &mut top.0;
            if len == 0 || *word != last {
                last.clear();
                last.extend_from_slice(word);
                len += 1;
                if len.is_multiple_of(4096) && halt.is_over() {
                    return Ok(None);
                }
            }
            parts[*i].push(len - 1);
            let s = streams[*i].as_mut().expect("it was here before");
            if s.advance() {
                word.clear();
                word.extend_from_slice(s.key());
            } else {
                std::collections::binary_heap::PeekMut::pop(top);
            }
        }
        Ok(Some(All { parts: parts.into_iter().map(Some).collect(), len: len as usize }))
    }

    /// Those that are kept, or new ones if there is a reason to make them.
    fn get(
        s: &Searcher,
        column: &str,
        words: &[Option<StrColumn>],
        make: bool,
    ) -> tantivy::Result<Option<Arc<All>>> {
        let segments: Vec<SegmentId> = s.segment_readers().iter().map(|r| r.segment_id()).collect();
        let entries = || ENTRIES.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = entries().iter_mut().find(|e| e.column == column && e.segments == segments) {
            e.used = Instant::now();
            return Ok(Some(e.all.clone()));
        }
        if !make {
            return Ok(None);
        }
        let Some(all) = All::new(words)?.map(Arc::new) else { return Ok(None) };
        let mut l = entries();
        // What the same index had before some of its segments changed is of no use any more.
        l.retain(|e| e.column != column || !e.segments.iter().any(|s| segments.contains(s)));
        l.push(Entry { segments, column: column.into(), all: all.clone(), used: Instant::now() });
        l.sort_by_key(|e| Reverse(e.used));
        let mut sum = 0;
        l.retain(|e| {
            sum += e.all.bytes();
            sum <= MOST
        });
        Ok(Some(all))
    }
}

/// Forgets those that nobody has asked for in a while.
pub fn tidy() {
    ENTRIES.lock().unwrap_or_else(PoisonError::into_inner).retain(|e| e.used.elapsed() < KEPT);
}

pub struct Numbers {
    /// The values of each segment.
    words: Vec<Option<StrColumn>>,
    which: Which,
}

enum Which {
    All(Arc<All>),
    /// Only these have one, which is their place.
    Some(Vec<String>),
}

/// The numbers of the values in one segment.
pub enum Here<'a> {
    Same,
    All(&'a [u32]),
    Some(FxHashMap<u64, u32>),
}

impl Here<'_> {
    #[inline]
    pub fn get(&self, ord: u64) -> Option<u32> {
        match self {
            Here::Same => Some(ord as u32),
            Here::All(l) => l.get(ord as usize).copied(),
            Here::Some(l) => l.get(&ord).copied(),
        }
    }

    /// Whether none of the values is here.
    pub fn is_empty(&self) -> bool {
        matches!(self, Here::Some(l) if l.is_empty())
    }
}

impl Numbers {
    pub fn open(s: &Searcher, column: &str) -> tantivy::Result<Vec<Col>> {
        s.segment_readers().iter().map(|r| Col::open(r, &Target::Keyword(column.to_string()))).collect()
    }

    /// Gives a number to each of some values. For each segment there is a list of them, in their order, and the
    /// numbers are in the same places.
    pub fn new(
        s: &Searcher,
        column: &str,
        cols: &[Col],
        wanted: &[Vec<u64>],
    ) -> tantivy::Result<(Numbers, Vec<Vec<u32>>)> {
        let own = |c: &Col| if let Col::S(_, c) = c { Some(c.clone()) } else { None };
        let words: Vec<Option<StrColumn>> = cols.iter().map(own).collect();
        let there: usize = words.iter().flatten().map(|c| c.num_terms()).sum();
        let many = wanted.iter().map(Vec::len).sum::<usize>() > there / MANY;
        if let Some(all) = All::get(s, column, &words, many)? {
            let of = |(l, p): (&Vec<u64>, &Option<Vec<u32>>)| -> Vec<u32> {
                l.iter().map(|o| p.as_ref().map_or(*o as u32, |p| p[*o as usize])).collect()
            };
            let out = wanted.iter().zip(&all.parts).map(of).collect();
            return Ok((Numbers { words, which: Which::All(all) }, out));
        }
        let mut names = Vec::new();
        for (l, c) in wanted.iter().zip(cols) {
            names.push(if l.is_empty() { vec![] } else { c.strings(l)? });
        }
        let mut l: Vec<String> = names.iter().flatten().cloned().collect();
        l.sort_unstable();
        l.dedup();
        let at = |n: String| l.binary_search(&n).unwrap_or_default() as u32;
        let out = names.into_iter().map(|n| n.into_iter().map(at).collect()).collect();
        Ok((Numbers { words, which: Which::Some(l) }, out))
    }

    /// All numbers are smaller.
    pub fn count(&self) -> usize {
        match &self.which {
            Which::All(a) => a.len,
            Which::Some(l) => l.len(),
        }
    }

    pub fn here(&self, segment: usize) -> tantivy::Result<Here<'_>> {
        let l = match &self.which {
            Which::All(a) => {
                return Ok(match &a.parts[segment] {
                    Some(l) => Here::All(l),
                    None => Here::Same,
                })
            }
            Which::Some(l) => l,
        };
        let mut out = FxHashMap::default();
        let Some(c) = &self.words[segment] else { return Ok(Here::Some(out)) };
        // Each one that is looked up costs a block of the dictionary.
        if l.len() < c.num_terms() / 128 {
            for (i, v) in l.iter().enumerate() {
                out.extend(c.dictionary().term_ord(v.as_bytes())?.map(|ord| (ord, i as u32)));
            }
            return Ok(Here::Some(out));
        }
        let (mut words, mut at) = (c.dictionary().stream()?, 0);
        while at < l.len() && words.advance() {
            while at < l.len() && l[at].as_bytes() < words.key() {
                at += 1;
            }
            if at < l.len() && l[at].as_bytes() == words.key() {
                out.insert(words.term_ord(), at as u32);
            }
        }
        Ok(Here::Some(out))
    }

    /// The value with a number.
    pub fn name(&self, n: u32) -> Option<String> {
        let all = match &self.which {
            Which::All(a) => a,
            Which::Some(l) => return l.get(n as usize).cloned(),
        };
        all.parts.iter().zip(&self.words).find_map(|(p, c)| {
            let ord = match p {
                Some(p) => p.binary_search(&n).ok()? as u64,
                None => u64::from(n),
            };
            let c = c.as_ref().filter(|c| ord < c.num_terms() as u64)?;
            let mut name = String::new();
            c.ord_to_str(ord, &mut name).ok()?.then_some(name)
        })
    }
}
