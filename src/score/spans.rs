//! Stretches of a text that are made of other ones: words, words near each other, and what is around them.
//!
//! The rules for which stretches there are, and in which order they are looked at, are those of the span
//! queries of Apache Lucene. A stretch that goes on needlessly, or one that is left out because another part had
//! already gone past it, counts in the score.

use std::fmt;
use std::sync::Arc;

use tantivy::postings::{Postings, SegmentPostings};
use tantivy::schema::IndexRecordOption::WithFreqsAndPositions;
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED};

use super::heap::Heap;
use super::phrase::together;
use super::stats::Place;

/// From which place on something is, the first place after it, and how many places are between its parts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Hit<T = ()> {
    pub from: i64,
    pub to: i64,
    pub width: i64,
    /// The words that it took, for those who want to know.
    pub took: T,
}

pub trait Took: Clone + Default {
    /// Whether it matters which comes first of those with the same place.
    const ORDERED: bool;

    fn add(&mut self, other: &Self);

    /// It is one that has others in it.
    fn join(&mut self);
}

impl Took for () {
    const ORDERED: bool = false;

    fn add(&mut self, _: &()) {}

    fn join(&mut self) {}
}

/// The numbers of the words that something took, and whether it is made of others.
#[derive(Clone, Debug, Default)]
pub struct Taken {
    pub words: Vec<usize>,
    pub joined: bool,
}

impl Took for Taken {
    const ORDERED: bool = true;

    fn add(&mut self, other: &Self) {
        self.words.extend(&other.words);
    }

    fn join(&mut self) {
        self.joined = true;
    }
}

/// What stretches there are. `W` is a word, or where it is.
#[derive(Clone)]
pub enum Tree<W> {
    Word(W),
    Or(Vec<Tree<W>>),
    /// One after the other, with at most that many places between them.
    Near(Vec<Tree<W>>, i64),
    /// The same in any order.
    Around(Vec<Tree<W>>, i64),
    /// So many places with any words, in a list of what follows each other.
    Gap(i64),
    /// Those that end before a place.
    First(Box<Tree<W>>, i64),
    /// The first without the second, which may not be so many places before and after it either.
    Not(Box<[Tree<W>; 2]>, i64, i64),
    /// The first where the second is in it.
    Containing(Box<[Tree<W>; 2]>),
    /// The second where it is in the first.
    Within(Box<[Tree<W>; 2]>),
}

/// The words of a query and the fields that they are looked for in.
pub type Span = Tree<(Arc<Place>, String)>;

/// All of the lists, in the order in which Lucene's `SpanOrQuery` has them.
fn in_turn<T: Took>(lists: Vec<Vec<Hit<T>>>) -> Vec<Hit<T>> {
    let (mut heap, mut open) = (Heap::default(), vec![true; lists.len()]);
    (0..lists.len()).for_each(|i| heap.push(i, |_, _| false));
    while let Some(i) = heap.first().filter(|i| open[*i]) {
        open[i] = false;
        heap.settle(|a, b| open[a] && !open[b]);
    }
    let order = heap.backwards();
    let mut lists: Vec<_> = lists.into_iter().map(|l| l.into_iter().peekable()).collect();
    let mut places: Vec<_> = lists.iter_mut().map(|l| l.peek().map(|h| (h.from, h.to))).collect();
    let before = |places: &[Option<(i64, i64)>], a: usize, b: usize| match (places[a], places[b]) {
        (Some(a), Some(b)) => a < b,
        (a, b) => a.is_some() && b.is_none(),
    };
    let (mut heap, mut out) = (Heap::default(), Vec::new());
    order.into_iter().for_each(|i| heap.push(i, |a, b| before(&places, a, b)));
    while let Some((i, h)) = heap.first().and_then(|i| Some((i, lists[i].next()?))) {
        out.push(h);
        places[i] = lists[i].peek().map(|h| (h.from, h.to));
        heap.settle(|a, b| before(&places, a, b));
    }
    out
}

impl<W> Tree<W> {
    /// The same with something else for each word. None if a word that has to be there is not.
    pub fn open<V, E>(&self, f: &mut impl FnMut(&W) -> Result<Option<V>, E>) -> Result<Option<Tree<V>>, E> {
        let all = |l: &[Tree<W>], f: &mut _| -> Result<Option<Vec<Tree<V>>>, E> {
            let mut out = Vec::with_capacity(l.len());
            for t in l {
                let Some(t) = t.open(f)? else { return Ok(None) };
                out.push(t);
            }
            Ok(Some(out))
        };
        let both = |l: &[Tree<W>; 2], f: &mut _| -> Result<Option<Box<[Tree<V>; 2]>>, E> {
            let (Some(a), Some(b)) = (l[0].open(f)?, l[1].open(f)?) else { return Ok(None) };
            Ok(Some(Box::new([a, b])))
        };
        Ok(match self {
            Tree::Word(w) => f(w)?.map(Tree::Word),
            Tree::Or(l) => {
                let mut out = Vec::with_capacity(l.len());
                for t in l {
                    out.extend(t.open(f)?);
                }
                (!out.is_empty()).then_some(Tree::Or(out))
            }
            Tree::Near(l, slop) => all(l, f)?.map(|l| Tree::Near(l, *slop)),
            Tree::Around(l, slop) => all(l, f)?.map(|l| Tree::Around(l, *slop)),
            Tree::Gap(n) => Some(Tree::Gap(*n)),
            Tree::First(t, end) => t.open(f)?.map(|t| Tree::First(Box::new(t), *end)),
            Tree::Not(l, before, after) => match (l[0].open(f)?, l[1].open(f)?) {
                (Some(a), Some(b)) => Some(Tree::Not(Box::new([a, b]), *before, *after)),
                (a, _) => a,
            },
            Tree::Containing(l) => both(l, f)?.map(Tree::Containing),
            Tree::Within(l) => both(l, f)?.map(Tree::Within),
        })
    }

    /// The words that count: not those that must not be there.
    pub fn words<'a>(&'a self, out: &mut Vec<&'a W>) {
        match self {
            Tree::Word(w) => out.push(w),
            Tree::Or(l) | Tree::Near(l, _) | Tree::Around(l, _) => l.iter().for_each(|t| t.words(out)),
            Tree::Gap(_) => {}
            Tree::First(t, _) => t.words(out),
            Tree::Not(l, ..) => l[0].words(out),
            Tree::Containing(l) | Tree::Within(l) => l.iter().for_each(|t| t.words(out)),
        }
    }

    /// Where it is, given where the words are.
    pub fn hits<T: Took>(&mut self, at: &mut impl FnMut(&mut W) -> Vec<Hit<T>>) -> Vec<Hit<T>> {
        match self {
            Tree::Word(w) => at(w),
            Tree::Or(l) => {
                if T::ORDERED {
                    return in_turn(l.iter_mut().map(|t| t.hits(at)).filter(|l| !l.is_empty()).collect());
                }
                let mut out: Vec<Hit<T>> = l.iter_mut().flat_map(|t| t.hits(at)).collect();
                if l.len() > 1 {
                    out.sort_by_key(|h| (h.from, h.to));
                }
                out
            }
            Tree::Near(l, slop) => {
                let mut lists = Vec::with_capacity(l.len());
                for t in l {
                    lists.push(match t {
                        Tree::Gap(n) => Err(*n),
                        t => Ok(t.hits(at)),
                    });
                    if lists.last().is_some_and(|l| l.as_ref().is_ok_and(Vec::is_empty)) {
                        return vec![];
                    }
                }
                near(&lists, *slop)
            }
            Tree::Around(l, slop) => {
                let mut lists = Vec::with_capacity(l.len());
                for t in l {
                    lists.push(t.hits(at));
                    if lists.last().is_some_and(Vec::is_empty) {
                        return vec![];
                    }
                }
                around(&lists, *slop)
            }
            Tree::Gap(_) => vec![],
            Tree::First(t, end) => {
                let mut l = t.hits(at);
                l.truncate(l.iter().position(|h| h.from >= *end).unwrap_or(l.len()));
                l.retain(|h| h.to <= *end);
                l
            }
            Tree::Not(l, before, after) => {
                let mut out = l[0].hits(at);
                if out.is_empty() {
                    return out;
                }
                let not = l[1].hits::<T>(at);
                let mut i = 0;
                out.retain(|h| {
                    while not.get(i).is_some_and(|n| n.to <= h.from - *before) {
                        i += 1;
                    }
                    not.get(i).is_none_or(|n| n.from - *after >= h.to)
                });
                out
            }
            Tree::Containing(l) => {
                let (big, little) = (l[0].hits(at), l[1].hits(at));
                let (mut out, mut i) = (Vec::new(), 0);
                for mut b in big {
                    while little.get(i).is_some_and(|l| l.from < b.from) {
                        i += 1;
                    }
                    let Some(l) = little.get(i) else { break };
                    if b.to >= l.to {
                        b.took.add(&l.took);
                        out.push(b);
                    }
                }
                out
            }
            Tree::Within(l) => {
                let (big, little) = (l[0].hits(at), l[1].hits(at));
                let (mut out, mut i) = (Vec::new(), 0);
                for mut l in little {
                    while big.get(i).is_some_and(|b| b.to < l.to) {
                        i += 1;
                    }
                    let Some(b) = big.get(i) else { break };
                    if b.from <= l.from {
                        l.took.add(&b.took);
                        out.push(l);
                    }
                }
                out
            }
        }
    }
}

/// Each goes on only as far as it has to, to be behind the one before. An error is so many places with any
/// words.
fn near<T: Took>(lists: &[Result<Vec<Hit<T>>, i64>], slop: i64) -> Vec<Hit<T>> {
    /// After that many places with any words nothing starts.
    const FURTHEST: i64 = 1 << 20;
    let mut out = Vec::new();
    let Some((first, others)) = lists.split_first() else { return out };
    let starts: &mut dyn Iterator<Item = Hit<T>> = match first {
        Ok(l) => &mut l.iter().cloned(),
        // Wherever there is a place before the others.
        &Err(gap) => {
            let last = others.iter().flatten().flatten().map(|h| h.from).max().unwrap_or(0);
            &mut (0..=(last - gap).min(FURTHEST)).map(move |from| Hit {
                from,
                to: from + gap,
                ..Hit::default()
            })
        }
    };
    let mut at = vec![0; others.len()];
    'next: for mut h in starts {
        let (from, mut to, mut width) = (h.from, h.to, 0);
        for (l, i) in others.iter().zip(&mut at) {
            match l {
                Err(gap) => to += gap,
                Ok(l) => {
                    while l.get(*i).is_some_and(|h| h.from < to) {
                        *i += 1;
                    }
                    let Some(h) = l.get(*i) else { break 'next };
                    width += h.from - to;
                    to = h.to;
                }
            }
        }
        if width <= slop {
            for (l, i) in others.iter().zip(&at) {
                if let Ok(l) = l {
                    h.took.add(&l[*i].took);
                }
            }
            out.push(Hit { from, to, width, took: h.took });
        }
    }
    out
}

/// The one that is first goes on, until there are no more of it. Lists that are at the same place take turns in
/// the order that a heap gives them.
fn around<T: Took>(lists: &[Vec<Hit<T>>], slop: i64) -> Vec<Hit<T>> {
    let mut out = Vec::new();
    let mut at = vec![0; lists.len()];
    let now = |at: &[usize], l: usize| &lists[l][at[l]];
    let before = |at: &[usize], a: usize, b: usize| {
        let (a, b) = (now(at, a), now(at, b));
        (a.from, a.to) < (b.from, b.to)
    };
    let mut heap = Heap::default();
    let (mut covered, mut last) = (0, i64::MIN);
    for l in 0..lists.len() {
        let h = now(&at, l);
        covered += h.to - h.from;
        last = last.max(h.to);
        heap.push(l, |a, b| before(&at, a, b));
    }
    while let Some(l) = heap.first() {
        let h = now(&at, l);
        if last - h.from - covered <= slop {
            let mut took = T::default();
            (0..lists.len()).for_each(|l| took.add(&now(&at, l).took));
            out.push(Hit { from: h.from, to: last, width: last - h.from, took });
        }
        covered -= h.to - h.from;
        at[l] += 1;
        let Some(h) = lists[l].get(at[l]) else { break };
        covered += h.to - h.from;
        last = last.max(h.to);
        heap.settle(|a, b| before(&at, a, b));
    }
    out
}

impl Span {
    /// How it is written in a message or as the name of what was found.
    pub fn show(&self, field: &str) -> String {
        let list = |l: &[Span]| l.iter().map(|s| s.show(field)).collect::<Vec<_>>().join(", ");
        match self {
            Tree::Word((p, w)) if p.path == field => format!("{field}:{w}"),
            Tree::Word((p, w)) => format!("mask({}:{w}) as {field}", p.path),
            Tree::Or(l) => format!("spanOr([{}])", list(l)),
            Tree::Near(l, slop) => format!("spanNear([{}], {slop}, true)", list(l)),
            Tree::Around(l, slop) => format!("spanNear([{}], {slop}, false)", list(l)),
            Tree::Gap(n) => format!("SpanGap({field}:{n})"),
            Tree::First(s, end) => format!("spanFirst({}, {end})", s.show(field)),
            Tree::Not(l, before, after) => format!("spanNot({}, {before}, {after})", list(&l[..])),
            Tree::Containing(l) => format!("SpanContaining({})", list(&l[..])),
            Tree::Within(l) => format!("SpanWithin({})", list(&l[..])),
        }
    }
}

/// Stretches of the text of one field.
#[derive(Clone)]
pub struct Spans {
    /// The field that says how much they count.
    pub place: Arc<Place>,
    pub span: Span,
}

impl Spans {
    /// The words in it, each of them once.
    pub fn words(&self) -> Vec<(&Arc<Place>, &str)> {
        let mut l = Vec::new();
        self.span.words(&mut l);
        l.sort_by(|a, b| (&a.0.path, &a.1).cmp(&(&b.0.path, &b.1)));
        l.dedup_by(|a, b| a.0.path == b.0.path && a.1 == b.1);
        l.into_iter().map(|w| (&w.0, &*w.1)).collect()
    }
}

impl fmt::Debug for Spans {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.span.show(&self.place.path))
    }
}

/// The same in a segment.
pub type Spot = Tree<SegmentPostings>;

impl Spot {
    pub fn of(s: &Span, r: &SegmentReader) -> tantivy::Result<Option<Spot>> {
        s.open(&mut |(p, w): &(Arc<Place>, String)| p.postings(r, w, WithFreqsAndPositions))
    }

    /// The first document from `target` on that has the words which have to be there.
    pub fn seek(&mut self, target: DocId) -> DocId {
        match self {
            Tree::Word(p) if p.doc() < target => p.seek(target),
            Tree::Word(p) => p.doc(),
            Tree::Or(l) => l.iter_mut().map(|s| s.seek(target)).min().unwrap_or(TERMINATED),
            Tree::Near(l, _) | Tree::Around(l, _) => together(target, l.len(), |i, t| l[i].seek(t)),
            Tree::Gap(_) => target,
            Tree::First(s, _) => s.seek(target),
            Tree::Not(l, ..) => l[0].seek(target),
            Tree::Containing(l) | Tree::Within(l) => together(target, 2, |i, t| l[i].seek(t)),
        }
    }

    /// About how many documents there are.
    pub fn size(&self) -> u32 {
        match self {
            Tree::Word(p) => p.size_hint(),
            Tree::Or(l) => l.iter().map(Spot::size).fold(0, u32::saturating_add),
            Tree::Near(l, _) | Tree::Around(l, _) => l.iter().map(Spot::size).min().unwrap_or(0),
            Tree::Gap(_) => u32::MAX,
            Tree::First(s, _) => s.size(),
            Tree::Not(l, ..) => l[0].size(),
            Tree::Containing(l) | Tree::Within(l) => l[0].size().min(l[1].size()),
        }
    }

    /// Where it is in a document. That may not be before the last one that was asked for.
    pub fn at(&mut self, d: DocId) -> Vec<Hit> {
        self.hits(&mut |p: &mut SegmentPostings| {
            // Words that do not have to be there were not looked for yet.
            if p.doc() < d {
                p.seek(d);
            }
            let mut places = Vec::new();
            if p.doc() == d {
                p.positions(&mut places);
            }
            places
                .into_iter()
                .map(|p| Hit { from: p.into(), to: i64::from(p) + 1, ..Hit::default() })
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::Tree::*;
    use super::*;

    /// Where something is in the text "a b a c b".
    fn hits(mut t: Tree<char>) -> Vec<(i64, i64)> {
        let mut at = |w: &mut char| {
            let l = "abacb".chars().zip(0..).filter(|(c, _)| c == w);
            l.map(|(_, i)| Hit::<()> { from: i, to: i + 1, ..Hit::default() }).collect()
        };
        t.hits(&mut at).iter().map(|h| (h.from, h.to)).collect()
    }

    #[test]
    fn stretches() {
        let ab = |slop| Near(vec![Word('a'), Word('b')], slop);
        let two = |a, b| Box::new([a, b]);
        assert_eq!(hits(ab(0)), [(0, 2)]);
        assert_eq!(hits(ab(1)), [(0, 2), (2, 5)]);
        assert_eq!(hits(Around(vec![Word('b'), Word('a')], 0)), [(0, 2), (1, 3)]);
        assert_eq!(hits(Around(vec![Word('b'), Word('a')], 1)), [(0, 2), (1, 3), (2, 5)]);
        assert_eq!(hits(Near(vec![Word('a'), Gap(1), Word('b')], 0)), [(2, 5)]);
        assert_eq!(hits(Near(vec![Gap(3), Word('b')], 0)), [(1, 5)]);
        assert_eq!(hits(Or(vec![Word('c'), ab(0)])), [(0, 2), (3, 4)]);
        assert_eq!(hits(First(Box::new(Word('b')), 2)), [(1, 2)]);
        assert_eq!(hits(Not(two(Word('a'), Word('c')), 0, 0)), [(0, 1), (2, 3)]);
        assert_eq!(hits(Not(two(Word('a'), Word('c')), 0, 1)), [(0, 1)]);
        assert_eq!(hits(Not(two(Word('b'), Word('c')), 1, 0)), [(1, 2)]);
        assert_eq!(hits(Containing(two(ab(1), Word('c')))), [(2, 5)]);
        assert_eq!(hits(Within(two(ab(1), Word('c')))), [(3, 4)]);
        for t in [Near(vec![], 1), ab(-1), Near(vec![Word('a'), Word('x')], 9), Or(vec![]), Gap(1)] {
            assert_eq!(hits(t), []);
        }
    }

    #[test]
    fn words_that_are_not_there() {
        let mut f = |w: &char| Ok::<_, ()>((*w != 'x').then_some(*w));
        let t = Or(vec![Near(vec![Word('a'), Word('x')], 0), Word('b')]);
        assert!(matches!(&t.open(&mut f).unwrap().unwrap(), Or(l) if l.len() == 1));
        let t = Not(Box::new([Word('a'), Word('x')]), 0, 0);
        assert!(matches!(t.open(&mut f).unwrap(), Some(Word('a'))));
        assert!(Near(vec![Word('a'), Word('x')], 0).open(&mut f).unwrap().is_none());
    }
}
