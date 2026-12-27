//! The shortest stretches of a text that have something in them.
//!
//! None of what is found has another one in it. How they are looked for is described in "Efficient optimally lazy
//! algorithms for minimal-interval semantics" by Boldi and Vigna. The sources, and the order in which their
//! intervals are looked at, are those of the intervals of Apache Lucene.

use std::fmt;
use std::sync::Arc;

use tantivy::postings::{Postings, SegmentPostings};
use tantivy::schema::IndexRecordOption::WithFreqsAndPositions;
use tantivy::{DocId, DocSet, SegmentReader, TERMINATED};

use super::heap::Heap;
use super::spans::{Hit, Took};
use super::stats::Place;

/// The place after which there is nothing.
const END: i64 = i32::MAX as i64;

/// So many combinations of parts there may be, and so many parts in all of them together.
const MOST_WAYS: usize = 1024;
const MOST_PARTS: usize = 1 << 16;

/// Says of an interval whether it is wanted, given the first and last place and how many are between its parts.
#[derive(Clone)]
pub struct Test(pub Arc<dyn Fn(i64, i64, i64) -> bool + Send + Sync>);

impl PartialEq for Test {
    fn eq(&self, other: &Test) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// How an interval has to be to another one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Beside {
    Containing,
    ContainedBy,
    Overlapping,
    NotContaining,
    NotContainedBy,
    NotOverlapping,
}

impl Beside {
    pub fn is_not(self) -> bool {
        matches!(self, Beside::NotContaining | Beside::NotContainedBy | Beside::NotOverlapping)
    }
}

/// Says of a word whether it is one of them.
pub type Accept = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// What words have to be like. Two of these are the same if they are written in the same way.
#[derive(Clone)]
pub struct Alike {
    pub how: Arc<str>,
    pub start: String,
    /// Says whether a word that starts like this is one. None if only the words that were found are known.
    pub accept: Option<Accept>,
}

impl PartialEq for Alike {
    fn eq(&self, other: &Alike) -> bool {
        self.how == other.how
    }
}

/// Those of which one is enough. They are the same as others in another order.
#[derive(Clone)]
pub struct Ways(Vec<Source>);

impl PartialEq for Ways {
    fn eq(&self, other: &Ways) -> bool {
        self.0.len() == other.0.len() && self.0.iter().all(|s| other.0.contains(s))
    }
}

/// Where intervals come from. Words are the numbers of those in a list.
#[derive(Clone, PartialEq)]
pub enum Source {
    /// Nowhere.
    Nothing,
    Word(u32),
    /// Any of the words that are like something.
    Like(Alike, Vec<u32>),
    Or(Ways),
    /// One right after the other.
    Block(Vec<Source>),
    Ordered(Vec<Source>),
    Unordered(Vec<Source>),
    /// So many that follow each other.
    Repeat(Box<Source>, usize),
    /// With so many places before and after it.
    Extend(Box<Source>, i64, i64),
    /// Those with at most so many places between their parts.
    Gaps(Box<Source>, i64),
    Test(Box<Source>, Test),
    /// The place before each, or the one after it.
    Edge(Box<Source>, bool),
    /// The first, if it is like that to one of the second.
    Beside(Box<[Source; 2]>, Beside),
    /// Not to be taken apart by what it is in.
    Kept(Box<Source>),
}

/// More than can be looked for.
#[derive(Debug)]
pub struct TooMany;

/// Those that are the same one after the other, as one.
fn runs(l: Vec<Source>) -> Vec<Source> {
    let mut out: Vec<(Source, usize)> = Vec::new();
    for s in l {
        match out.last_mut() {
            Some((t, n)) if *t == s => *n += 1,
            _ => out.push((s, 1)),
        }
    }
    out.into_iter().map(|(s, n)| Source::repeat(s, n)).collect()
}

/// All that are the same as one.
fn counted(l: Vec<Source>) -> Vec<Source> {
    let mut out: Vec<(Source, usize)> = Vec::new();
    for s in l {
        match out.iter_mut().find(|(t, _)| *t == s) {
            Some((_, n)) => *n += 1,
            None => out.push((s, 1)),
        }
    }
    out.into_iter().map(|(s, n)| Source::repeat(s, n)).collect()
}

fn one_or(mut l: Vec<Source>, f: impl FnOnce(Vec<Source>) -> Source) -> Source {
    if l.len() == 1 {
        l.remove(0)
    } else {
        f(l)
    }
}

impl Source {
    pub fn or(l: Vec<Source>) -> Source {
        let mut out = Vec::with_capacity(l.len());
        for s in l {
            let parts = match s {
                Source::Or(l) => l.0,
                s => vec![s],
            };
            for s in parts {
                if !out.contains(&s) {
                    out.push(s);
                }
            }
        }
        one_or(out, |l| Source::Or(Ways(l)))
    }

    pub fn ordered(l: Vec<Source>) -> Source {
        one_or(l, |l| one_or(runs(l), Source::Ordered))
    }

    pub fn unordered(l: Vec<Source>) -> Source {
        one_or(l, |l| one_or(counted(l), Source::Unordered))
    }

    pub fn block(l: Vec<Source>) -> Result<Source, TooMany> {
        let open = |s| match s {
            Source::Block(l) => l,
            s => vec![s],
        };
        match l.len() {
            1 => Ok(one_or(l, Source::Block)),
            _ => Ok(Source::or(each_way(&l, |l| Source::Block(l.into_iter().flat_map(open).collect()))?)),
        }
    }

    fn repeat(s: Source, n: usize) -> Source {
        if n == 1 {
            s
        } else {
            Source::Repeat(Box::new(s), n)
        }
    }

    pub fn extend(self, before: i64, after: i64) -> Source {
        Source::Extend(Box::new(self), before, after)
    }

    pub fn gaps(self, most: i64) -> Result<Source, TooMany> {
        Ok(Source::or(self.apart()?.into_iter().map(|s| Source::Gaps(Box::new(s), most)).collect()))
    }

    pub fn beside(self, other: Source, how: Beside) -> Result<Source, TooMany> {
        // What counts is whether one of the intervals has a certain length, so each kind is looked at alone.
        let one = |a, b| Source::Beside(Box::new([a, b]), how);
        Ok(match how {
            Beside::Overlapping | Beside::NotOverlapping => one(self, other),
            Beside::ContainedBy | Beside::NotContainedBy => {
                Source::or(split(&other)?.into_iter().map(|o| one(self.clone(), o)).collect())
            }
            Beside::Containing | Beside::NotContaining => {
                Source::or(split(&self)?.into_iter().map(|s| one(s, other.clone())).collect())
            }
        })
    }

    pub fn before(self, other: Source) -> Result<Source, TooMany> {
        self.beside(Source::Edge(Box::new(other), true).extend(END, 0), Beside::ContainedBy)
    }

    pub fn after(self, other: Source) -> Result<Source, TooMany> {
        self.beside(Source::Edge(Box::new(other), false).extend(0, END), Beside::ContainedBy)
    }

    /// How long one is at least. Too much for Java is less than nothing there.
    pub fn least(&self) -> i64 {
        match self {
            Source::Nothing => 0,
            Source::Word(_) | Source::Like(..) | Source::Edge(..) => 1,
            Source::Or(l) => l.0.iter().map(Source::least).min().unwrap_or(END),
            Source::Block(l) | Source::Ordered(l) | Source::Unordered(l) => {
                i64::from(l.iter().fold(0i32, |a, s| a.wrapping_add(s.least() as i32)))
            }
            Source::Repeat(s, _) | Source::Gaps(s, _) | Source::Test(s, _) | Source::Kept(s) => s.least(),
            Source::Extend(s, before, after) => match (before + s.least() + after) as i32 {
                n if n < 0 => END,
                n => n.into(),
            },
            Source::Beside(l, _) => l[0].least(),
        }
    }

    /// The same as several without a choice in them, where that is possible.
    fn apart(&self) -> Result<Vec<Source>, TooMany> {
        Ok(match self {
            Source::Nothing => vec![],
            Source::Or(l) => l.0.clone(),
            Source::Ordered(l) => each_way(l, Source::Ordered)?,
            Source::Unordered(l) => each_way(l, Source::Unordered)?,
            Source::Extend(s, a, b) => s.apart()?.into_iter().map(|s| s.extend(*a, *b)).collect(),
            Source::Beside(l, Beside::Overlapping) => each_way(&l[..], |mut l| {
                let b = l.pop().expect("there are two");
                Source::Beside(Box::new([l.remove(0), b]), Beside::Overlapping)
            })?,
            Source::Kept(s) => match s.apart()? {
                l if l.len() == 1 => vec![self.clone()],
                l => l.into_iter().map(|s| Source::Kept(Box::new(s))).collect(),
            },
            s => vec![s.clone()],
        })
    }

    /// Whether it is as many places long as its parts are together, however far those are from each other.
    fn is_repeat(&self) -> bool {
        match self {
            Source::Kept(s) => s.is_repeat(),
            s => matches!(s, Source::Repeat(..)),
        }
    }

    /// Goes through all words and patterns that were asked for, not those that must not be there.
    pub fn each<'a>(&'a self, f: &mut impl FnMut(&'a Source)) {
        match self {
            Source::Nothing => {}
            Source::Word(_) | Source::Like(..) => f(self),
            Source::Or(Ways(l)) | Source::Block(l) | Source::Ordered(l) | Source::Unordered(l) => {
                l.iter().for_each(|s| s.each(f));
            }
            Source::Repeat(s, _)
            | Source::Extend(s, ..)
            | Source::Gaps(s, _)
            | Source::Test(s, _)
            | Source::Edge(s, _)
            | Source::Kept(s) => s.each(f),
            Source::Beside(l, how) if how.is_not() => l[0].each(f),
            Source::Beside(l, _) => l.iter().for_each(|s| s.each(f)),
        }
    }

    /// The first document that can have one, where `docs` has the next one of each word.
    fn next(&self, docs: &[DocId]) -> DocId {
        let all = |l: &[Source]| l.iter().map(|s| s.next(docs)).max().unwrap_or(TERMINATED);
        match self {
            Source::Nothing => TERMINATED,
            Source::Word(w) => docs[*w as usize],
            Source::Like(_, l) => l.iter().map(|w| docs[*w as usize]).min().unwrap_or(TERMINATED),
            Source::Or(l) => l.0.iter().map(|s| s.next(docs)).min().unwrap_or(TERMINATED),
            Source::Block(l) | Source::Ordered(l) | Source::Unordered(l) => all(l),
            Source::Repeat(s, _)
            | Source::Extend(s, ..)
            | Source::Gaps(s, _)
            | Source::Test(s, _)
            | Source::Edge(s, _)
            | Source::Kept(s) => s.next(docs),
            Source::Beside(l, how) if how.is_not() => l[0].next(docs),
            Source::Beside(l, _) => all(&l[..]),
        }
    }

    /// The intervals of a text, given where each of the words is.
    pub fn find<T: Took>(&self, at: &mut impl FnMut(u32) -> Vec<Hit<T>>) -> Vec<Hit<T>> {
        // If one of them is not there, there is nothing.
        let mut all = |l: &[Source], f: fn(&mut [Cursor<T>]) -> Vec<Hit<T>>| {
            let mut lists = Vec::with_capacity(l.len());
            for s in l {
                lists.push(s.find(at));
                if lists.last().is_some_and(Vec::is_empty) {
                    return vec![];
                }
            }
            let one = |(l, s): (_, &Source)| Cursor { list: l, at: 0, repeats: s.is_repeat() };
            f(&mut lists.iter().map(|l| &l[..]).zip(l).map(one).collect::<Vec<_>>())
        };
        match self {
            Source::Nothing => vec![],
            Source::Word(w) => at(*w),
            Source::Like(_, l) if T::ORDERED => in_turn(l.iter().map(|w| at(*w)).collect()),
            Source::Like(_, l) => {
                let mut out: Vec<Hit<T>> = l.iter().flat_map(|w| at(*w)).collect();
                if l.len() > 1 {
                    out.sort_by_key(|h| h.from);
                }
                out.dedup_by_key(|h| h.from);
                out
            }
            Source::Or(l) => {
                let lists: Vec<_> = l.0.iter().map(|s| s.find(at)).filter(|l| !l.is_empty()).collect();
                any(&lists)
            }
            Source::Block(l) => all(l, block),
            Source::Ordered(l) => all(l, ordered),
            Source::Unordered(l) => all(l, unordered),
            Source::Repeat(s, n) => repeated(&s.find(at), *n),
            Source::Extend(s, before, after) => {
                let mut l = s.find(at);
                for h in &mut l {
                    h.from = (h.from - before).max(0);
                    h.to = (h.to + after).min(END);
                }
                l
            }
            Source::Gaps(s, most) => {
                let mut l = s.find(at);
                l.retain(|h| h.width <= *most);
                l
            }
            Source::Test(s, test) => {
                let mut l = s.find(at);
                l.retain(|h| (test.0)(h.from, h.to - 1, h.width));
                l
            }
            Source::Edge(s, before) => {
                let mut l = s.find(at);
                for h in &mut l {
                    h.from = if *before { (h.from - 1).max(0) } else { h.to };
                    (h.to, h.width) = (h.from + 1, 0);
                }
                l
            }
            Source::Beside(l, how) => {
                let a = l[0].find(at);
                if a.is_empty() {
                    return a;
                }
                beside(a, &l[1].find(at), *how)
            }
            Source::Kept(s) => s.find(at),
        }
    }
}

/// Each way to take one of the choices of each part.
fn each_way(l: &[Source], f: impl Fn(Vec<Source>) -> Source) -> Result<Vec<Source>, TooMany> {
    let mut ways: Vec<Vec<Source>> = vec![vec![]];
    for s in l {
        let parts = split(s)?;
        if ways.len() * parts.len() > MOST_WAYS || ways.len() * parts.len() * l.len() > MOST_PARTS {
            return Err(TooMany);
        }
        ways = match &parts[..] {
            [s] => {
                ways.iter_mut().for_each(|w| w.push(s.clone()));
                ways
            }
            l => l
                .iter()
                .flat_map(|s| ways.iter().map(|w| [&w[..], std::slice::from_ref(s)].concat()))
                .collect(),
        };
    }
    Ok(ways.into_iter().map(f).collect())
}

/// The choices of a source. Those of a single place are the same if they are there, so they stay together.
fn split(s: &Source) -> Result<Vec<Source>, TooMany> {
    let (short, long): (Vec<_>, Vec<_>) = s.apart()?.into_iter().partition(|s| s.least() == 1);
    let mut out = Vec::with_capacity(long.len() + 1);
    if !short.is_empty() {
        out.push(Source::or(short));
    }
    out.extend(long);
    Ok(out)
}

/// Goes through intervals. Before the first one all places are -1, after the last one they are the end.
struct Cursor<'a, T> {
    list: &'a [Hit<T>],
    /// How many were looked at.
    at: usize,
    repeats: bool,
}

impl<'a, T> Cursor<'a, T> {
    fn new(list: &'a Vec<Hit<T>>) -> Cursor<'a, T> {
        Cursor { list, at: 0, repeats: false }
    }

    /// Whether there is another one.
    fn advance(&mut self) -> bool {
        self.at = (self.at + 1).min(self.list.len() + 1);
        self.at <= self.list.len()
    }

    fn now(&self) -> Option<&'a Hit<T>> {
        self.list.get(self.at.wrapping_sub(1))
    }

    fn start(&self) -> i64 {
        self.now().map_or(if self.at == 0 { -1 } else { END }, |h| h.from)
    }

    /// The last place of it.
    fn end(&self) -> i64 {
        self.now().map_or(if self.at == 0 { -1 } else { END }, |h| h.to - 1)
    }

    /// How many places it takes.
    fn width(&self) -> i64 {
        let between = self.now().filter(|_| self.repeats).map_or(0, |h| h.width);
        self.end() - self.start() + 1 - between
    }
}

/// What all of them took, and how many places are between them.
fn together<T: Took>(l: &[Cursor<T>], from: i64, last: i64) -> Hit<T> {
    let mut h = Hit { from, to: last + 1, width: last - from + 1, took: T::default() };
    for c in l {
        h.width -= c.width();
        if let Some(n) = c.now() {
            h.took.add(&n.took);
        }
    }
    h.took.join();
    h
}

/// Those of all of them. Which comes first of those in the same place is as in Lucene's
/// `DisjunctionMatchesIterator`, whose heap takes all of these to be before each other.
fn in_turn<T: Took>(lists: Vec<Vec<Hit<T>>>) -> Vec<Hit<T>> {
    let mut lists: Vec<_> = lists.into_iter().map(|l| l.into_iter().peekable()).collect();
    let mut places: Vec<_> = lists.iter_mut().map(|l| l.peek().map(|h| (h.from, h.to))).collect();
    let (mut heap, mut out) = (Heap::default(), Vec::new());
    for i in (0..lists.len()).filter(|i| places[*i].is_some()) {
        heap.push(i, |a, b| places[a] <= places[b]);
    }
    while let Some(i) = heap.first() {
        out.extend(lists[i].next());
        places[i] = lists[i].peek().map(|h| (h.from, h.to));
        if places[i].is_none() {
            heap.pop(|a, b| places[a] <= places[b]);
        }
        heap.settle(|a, b| places[a] <= places[b]);
    }
    out
}

/// Those of all of them, without the ones that have another one in them. This is done for a single list as well.
fn any<T: Took>(lists: &[Vec<Hit<T>>]) -> Vec<Hit<T>> {
    let before = |c: &[Cursor<T>], a: usize, b: usize| {
        let (a, b) = (&c[a], &c[b]);
        a.end() < b.end() || (a.end() == b.end() && a.start() >= b.start())
    };
    let mut c: Vec<_> = lists.iter().map(Cursor::new).collect();
    let (mut heap, mut out) = (Heap::default(), Vec::new());
    for i in 0..c.len() {
        c[i].advance();
        heap.push(i, |a, b| before(&c, a, b));
    }
    while let Some(h) = heap.first().and_then(|i| c[i].now()) {
        out.push(h.clone());
        // Others that have this one in them are too long.
        while let Some(i) = heap.first().filter(|i| c[*i].start() <= h.from && c[*i].end() >= h.to - 1) {
            heap.pop(|a, b| before(&c, a, b));
            if c[i].advance() {
                heap.push(i, |a, b| before(&c, a, b));
            }
        }
    }
    out
}

fn block<T: Took>(c: &mut [Cursor<T>]) -> Vec<Hit<T>> {
    let mut out = Vec::new();
    while c[0].advance() {
        let mut i = 1;
        while i < c.len() {
            while c[i].start() <= c[i - 1].end() {
                if !c[i].advance() {
                    return out;
                }
            }
            if c[i].start() == c[i - 1].end() + 1 {
                i += 1;
            } else {
                if !c[0].advance() {
                    return out;
                }
                i = 1;
            }
        }
        out.push(Hit { width: 0, ..together(c, c[0].start(), c[c.len() - 1].end()) });
    }
    out
}

fn ordered<T: Took>(c: &mut [Cursor<T>]) -> Vec<Hit<T>> {
    let mut out = Vec::new();
    let mut i = 1;
    c[0].advance();
    loop {
        let (mut found, mut least) = (None, i64::MAX);
        // Finds one, and then goes on with its start as long as the rest can stay where it is.
        'shorter: loop {
            loop {
                if c[i - 1].end() >= least || c[i - 1].start() == END {
                    break 'shorter;
                }
                if i == c.len() || (found.is_some() && c[i].start() > c[i - 1].end()) {
                    break;
                }
                loop {
                    if c[i].end() >= least || !c[i].advance() {
                        break 'shorter;
                    }
                    if c[i].start() > c[i - 1].end() {
                        break;
                    }
                }
                i += 1;
            }
            found = Some(together(c, c[0].start(), c[c.len() - 1].end()));
            least = c[c.len() - 1].start();
            i = 1;
            if !c[0].advance() {
                break;
            }
        }
        match found {
            Some(h) => out.push(h),
            None => return out,
        }
    }
}

fn unordered<T: Took>(c: &mut [Cursor<T>]) -> Vec<Hit<T>> {
    let before = |c: &[Cursor<T>], a: usize, b: usize| {
        let (a, b) = (&c[a], &c[b]);
        a.start() < b.start() || (a.start() == b.start() && a.end() >= b.end())
    };
    let (mut heap, mut out) = (Heap::default(), Vec::new());
    let (mut start, mut far) = (-1, -1);
    for i in 0..c.len() {
        c[i].advance();
        heap.push(i, |a, b| before(c, a, b));
        far = far.max(c[i].end());
    }
    // The one that is first goes on. False if there are no more of it.
    let step = |c: &mut [Cursor<T>], heap: &mut Heap, far: &mut i64| {
        let Some(i) = heap.pop(|a, b| before(c, a, b)) else { return false };
        let more = c[i].advance();
        if more {
            heap.push(i, |a, b| before(c, a, b));
            *far = c[i].end().max(*far);
        }
        more
    };
    loop {
        while heap.size() == c.len() && heap.first().is_some_and(|i| c[i].start() == start) {
            step(c, &mut heap, &mut far);
        }
        if heap.size() < c.len() {
            return out;
        }
        let mut found;
        loop {
            let first = heap.first().expect("there is at least one");
            start = c[first].start();
            let end = far;
            found = together(c, start, end);
            if c[first].end() == end || !step(c, &mut heap, &mut far) || end != far {
                break;
            }
        }
        out.push(found);
    }
}

fn repeated<T: Took>(l: &[Hit<T>], n: usize) -> Vec<Hit<T>> {
    let one = |l: &[Hit<T>]| {
        let mut h = Hit { from: l[0].from, to: l[l.len() - 1].to, width: 0, took: T::default() };
        l.iter().for_each(|p| h.took.add(&p.took));
        h.took.join();
        // Longer ones count less in Lucene, by how much longer they are than one place.
        h.width = h.to - h.from - l.iter().map(|p| 2 - (p.to - p.from)).sum::<i64>();
        h
    };
    l.windows(n).map(one).collect()
}

/// Those of the first that are like this to one of the others. Each of these is only gone past if it is over.
fn beside<T: Took>(a: Vec<Hit<T>>, b: &Vec<Hit<T>>, how: Beside) -> Vec<Hit<T>> {
    let mut b = Cursor::new(b);
    let mut out = Vec::new();
    b.advance();
    for mut h in a {
        let (start, end) = (h.from, h.to - 1);
        let past = |b: &Cursor<T>| match how {
            Beside::Containing | Beside::NotContaining => b.start() < start && b.end() < end,
            Beside::ContainedBy | Beside::NotContainedBy => b.end() < end,
            Beside::Overlapping | Beside::NotOverlapping => b.end() < start,
        };
        while b.now().is_some() && past(&b) {
            b.advance();
        }
        let Some(o) = b.now() else {
            if how.is_not() {
                out.push(h);
                continue;
            }
            break;
        };
        let is = match how {
            Beside::Containing => start <= b.start() && end >= b.end(),
            Beside::ContainedBy | Beside::NotContainedBy => b.start() <= start,
            Beside::Overlapping | Beside::NotOverlapping | Beside::NotContaining => b.start() <= end,
        };
        if is != how.is_not() {
            if how == Beside::Containing {
                h.took.add(&o.took);
            }
            if is {
                h.took.join();
            }
            out.push(h);
        }
    }
    out
}

/// Intervals of the text of one field.
#[derive(Clone)]
pub struct Intervals {
    pub path: String,
    pub words: Vec<(Arc<Place>, String)>,
    pub source: Source,
}

impl fmt::Debug for Intervals {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let words: Vec<&str> = self.words.iter().map(|w| &*w.1).collect();
        write!(f, "intervals({}:{})", self.path, words.join(" "))
    }
}

/// The same in a segment.
pub struct Reading {
    source: Source,
    least: i64,
    /// None for words that are not in this segment.
    words: Vec<Option<SegmentPostings>>,
    docs: Vec<DocId>,
    /// Where the words are in the document that was asked for last.
    places: Vec<Option<Vec<Hit>>>,
}

impl Reading {
    pub fn of(i: &Intervals, r: &SegmentReader) -> tantivy::Result<Reading> {
        let mut words = Vec::with_capacity(i.words.len());
        for (p, w) in &i.words {
            words.push(p.postings(r, w, WithFreqsAndPositions)?);
        }
        let docs = vec![0; words.len()];
        let places = vec![None; words.len()];
        Ok(Reading { source: i.source.clone(), least: i.source.least(), words, docs, places })
    }

    /// The first document from `target` on that has the words which have to be there.
    pub fn seek(&mut self, mut target: DocId) -> DocId {
        loop {
            for (w, d) in self.words.iter_mut().zip(&mut self.docs) {
                *d = match w {
                    None => TERMINATED,
                    Some(w) if w.doc() < target => w.seek(target),
                    Some(w) => w.doc(),
                };
            }
            match self.source.next(&self.docs) {
                d if d == target || d == TERMINATED => return d,
                d => target = d,
            }
        }
    }

    pub fn size(&self) -> u32 {
        self.words.iter().flatten().map(|w| w.size_hint()).fold(0, u32::saturating_add)
    }

    /// How often there is one in the document that was found last. Longer ones count less.
    pub fn freq(&mut self, d: DocId) -> f32 {
        let (words, places) = (&mut self.words, &mut self.places);
        places.iter_mut().for_each(|p| *p = None);
        let mut at = |w: u32| {
            let read = || {
                let mut out = Vec::new();
                if let Some(w) = words[w as usize].as_mut().filter(|w| w.doc() == d) {
                    w.positions(&mut out);
                }
                let one = |p: u32| Hit { from: p.into(), to: i64::from(p) + 1, ..Hit::default() };
                out.into_iter().map(one).collect::<Vec<Hit>>()
            };
            places[w as usize].get_or_insert_with(read).clone()
        };
        let add = |sum: f32, h: &Hit| {
            let more = ((h.to - h.from - self.least + 1) as i32).max(1);
            (f64::from(sum) + 1.0 / f64::from(more)) as f32
        };
        self.source.find(&mut at).iter().fold(0.0, add)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where something is in the text "a b a c b", with the words by their number.
    fn find(s: &Source) -> Vec<(i64, i64)> {
        let mut at = |w: u32| {
            let l = [0, 1, 0, 2, 1].into_iter().zip(0..).filter(|(c, _)| *c == w);
            l.map(|(_, i)| Hit::<()> { from: i, to: i + 1, ..Hit::default() }).collect()
        };
        s.find(&mut at).iter().map(|h| (h.from, h.to)).collect()
    }

    #[test]
    fn shortest_ones() {
        let (a, b, c) = (Source::Word(0), Source::Word(1), Source::Word(2));
        let ab = || vec![a.clone(), b.clone()];
        assert_eq!(find(&Source::block(ab()).unwrap()), [(0, 2)]);
        assert_eq!(find(&Source::ordered(ab())), [(0, 2), (2, 5)]);
        assert_eq!(find(&Source::ordered(vec![b.clone(), a.clone()])), [(1, 3)]);
        assert_eq!(find(&Source::unordered(ab())), [(0, 2), (1, 3), (2, 5)]);
        assert_eq!(find(&Source::unordered(ab()).gaps(0).unwrap()), [(0, 2), (1, 3)]);
        assert_eq!(find(&Source::ordered(vec![a.clone(), a.clone()])), [(0, 3)]);
        assert_eq!(find(&Source::or(vec![c.clone(), Source::ordered(ab())])), [(0, 2), (3, 4)]);
        assert_eq!(find(&Source::or(vec![Source::ordered(ab()), a.clone()])), [(0, 1), (2, 3)]);
        let beside = |s: Source, o: &Source, how| find(&s.beside(o.clone(), how).unwrap());
        assert_eq!(beside(Source::ordered(ab()), &c, Beside::Containing), [(2, 5)]);
        assert_eq!(beside(Source::ordered(ab()), &c, Beside::NotContaining), [(0, 2)]);
        assert_eq!(beside(c.clone(), &Source::ordered(ab()), Beside::ContainedBy), [(3, 4)]);
        assert_eq!(beside(b.clone(), &Source::ordered(ab()), Beside::NotContainedBy), []);
        assert_eq!(beside(Source::ordered(ab()), &c, Beside::Overlapping), [(2, 5)]);
        assert_eq!(beside(Source::ordered(ab()), &c, Beside::NotOverlapping), [(0, 2)]);
        assert_eq!(find(&a.clone().before(c.clone()).unwrap()), [(0, 1), (2, 3)]);
        assert_eq!(find(&b.clone().after(c.clone()).unwrap()), [(4, 5)]);
        assert_eq!(find(&Source::ordered(vec![a.clone(), Source::Word(9)])), []);
        assert_eq!(find(&Source::Nothing), []);
    }

    #[test]
    fn too_many_ways() {
        // A choice in what is asked to have few gaps is asked once for each combination.
        let or = |n: u32| {
            let word = |i| Source::block(vec![Source::Word(n * 8 + i); 1 + i as usize]).unwrap();
            Source::or((0..8).map(word).collect())
        };
        assert!(Source::ordered((0..2).map(or).collect()).gaps(1).is_ok());
        assert!(Source::ordered((0..9).map(or).collect()).gaps(1).is_err());
    }
}
