//! Queries made of others.

use std::collections::hash_map::{Entry, HashMap};
use std::fmt;

use tantivy::query::{
    AllQuery, BooleanWeight, EmptyScorer, EmptyWeight, EnableScoring, Explanation, Occur, Query, Scorer,
    SumCombiner, Weight,
};
use tantivy::schema::Field;
use tantivy::{
    DocId, DocSet, Score, SeekDangerResult, SegmentReader, Term, COLLECT_BLOCK_BUFFER_LEN, TERMINATED,
};

use super::words::{explained, AnyOf};
use super::Q;
use crate::lazy::{self, go, waits, Late, Slow};
use crate::profile;

type Weights = Vec<Box<dyn Weight>>;

fn copies(l: &[Q]) -> Vec<Q> {
    l.iter().map(|q| q.box_clone()).collect()
}

fn weights(l: &[Q], scoring: EnableScoring<'_>) -> tantivy::Result<Weights> {
    l.iter().map(|q| profile::weight(&**q, scoring)).collect()
}

/// The same without scores.
fn silent(scoring: EnableScoring<'_>) -> EnableScoring<'_> {
    match scoring {
        EnableScoring::Enabled { searcher, .. } => EnableScoring::disabled_from_searcher(searcher),
        s => s,
    }
}

/// All documents.
#[derive(Clone)]
pub struct Every;

impl fmt::Debug for Every {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("*:*")
    }
}

impl Query for Every {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        AllQuery.weight(scoring)
    }
}

/// No document.
#[derive(Clone)]
pub struct Nothing;

impl fmt::Debug for Nothing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MatchNoDocsQuery(\"\")")
    }
}

impl Query for Nothing {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(EmptyWeight))
    }
}

/// A query that counts more or less.
pub struct Boosted(pub Q, pub f32);

impl Clone for Boosted {
    fn clone(&self) -> Self {
        Boosted(self.0.box_clone(), self.1)
    }
}

impl fmt::Debug for Boosted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({:?})^{:?}", self.0, self.1)
    }
}

impl Query for Boosted {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(BoostedWeight(profile::same(&*self.0, scoring)?, self.1)))
    }

    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.0.query_terms(visitor);
    }
}

/// Unlike the one of Tantivy it is there without scores too. A query can leave out documents that do not count
/// enough, and how many these are is to be the same whether anyone looks at the scores or not.
struct BoostedWeight(Box<dyn Weight>, f32);

impl Weight for BoostedWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        self.0.scorer(r, boost * self.1)
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        explained(self, &"Boost", r, d)
    }
}

/// The documents of a query, where each counts the same.
pub struct Constant(pub Q);

impl Clone for Constant {
    fn clone(&self) -> Self {
        Constant(self.0.box_clone())
    }
}

impl fmt::Debug for Constant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ConstantScore({:?})", self.0)
    }
}

impl Query for Constant {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let inner = profile::weight(&*self.0, silent(scoring))?;
        Ok(match scoring {
            EnableScoring::Enabled { .. } => Box::new(ConstantWeight(inner)),
            _ => inner,
        })
    }
}

struct ConstantWeight(Box<dyn Weight>);

impl Weight for ConstantWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(Same { of: self.0.scorer(r, 1.0)?, score: boost }))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        explained(self, &"ConstantScore", r, d)
    }
}

/// The documents of another one, which all count the same.
pub struct Same {
    pub of: Box<dyn Scorer>,
    score: Score,
}

impl DocSet for Same {
    fn advance(&mut self) -> DocId {
        self.of.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.of.seek(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.of.seek_danger(target)
    }

    fn fill_buffer(&mut self, buffer: &mut [DocId; COLLECT_BLOCK_BUFFER_LEN]) -> usize {
        self.of.fill_buffer(buffer)
    }

    fn doc(&self) -> DocId {
        self.of.doc()
    }

    fn size_hint(&self) -> u32 {
        self.of.size_hint()
    }

    fn cost(&self) -> u64 {
        self.of.cost()
    }
}

impl Scorer for Same {
    fn score(&mut self) -> Score {
        self.score
    }
}

/// What has to match, and what may.
#[derive(Default)]
pub struct Bool {
    pub must: Vec<Q>,
    pub filter: Vec<Q>,
    pub should: Vec<Q>,
    pub not: Vec<Q>,
    /// How many of `should` have to. If there is nothing else, one of them does.
    pub least: usize,
    /// Whether the parts are only what one word or pattern stands for, so that nobody can ask for a number of them.
    pub whole: bool,
}

impl Clone for Bool {
    fn clone(&self) -> Self {
        Bool {
            must: copies(&self.must),
            filter: copies(&self.filter),
            should: copies(&self.should),
            not: copies(&self.not),
            least: self.least,
            whole: self.whole,
        }
    }
}

impl fmt::Debug for Bool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut l = Vec::new();
        for (sign, part) in [("+", &self.must), ("-", &self.not), ("", &self.should), ("#", &self.filter)] {
            for q in part {
                let inner = q.downcast_ref::<Bool>().is_some();
                l.push(if inner { format!("{sign}({q:?})") } else { format!("{sign}{q:?}") });
            }
        }
        match self.least {
            0 => f.write_str(&l.join(" ")),
            n => write!(f, "({})~{n}", l.join(" ")),
        }
    }
}

impl Bool {
    /// The part of a list that has just one, and that one counts.
    pub fn only(&self) -> Option<&Q> {
        if self.filter.len() + self.not.len() > 0 || self.least > self.should.len() {
            return None;
        }
        match (&self.must[..], &self.should[..]) {
            ([q], []) | ([], [q]) => Some(q),
            _ => None,
        }
    }

    fn needed(&self) -> usize {
        self.least.max(usize::from(self.must.is_empty() && self.filter.is_empty()))
    }
}

/// The parts of a list as Lucene counts them: lists inside of it belong to it, and the same word twice is one
/// that counts more.
pub fn gathered(l: &[Q], flatten: bool) -> Vec<Q> {
    fn inside<'q>(l: &'q [Q], flatten: bool, out: &mut Vec<(&'q Q, f64)>) {
        for q in l {
            let nested = match (q.downcast_ref::<Bool>(), q.downcast_ref::<DisMax>()) {
                (Some(b), _) if b.least < 2 && b.must.len() + b.filter.len() + b.not.len() == 0 => {
                    Some(&b.should)
                }
                (_, Some(d)) if d.tie == 1.0 => Some(&d.list),
                _ => None,
            };
            if let Some(l) = nested.filter(|_| flatten) {
                inside(l, flatten, out);
                continue;
            }
            let (mut q, mut boost) = (q, 1.0);
            loop {
                if let Some(b) = q.downcast_ref::<Boosted>() {
                    (q, boost) = (&b.0, boost * f64::from(b.1));
                } else if let Some(only) = q.downcast_ref::<Bool>().and_then(Bool::only) {
                    q = only;
                } else {
                    break;
                }
            }
            out.push((q, boost));
        }
    }
    let mut all = Vec::new();
    inside(l, flatten, &mut all);
    let mut words: HashMap<(Field, &str, &str), usize> = HashMap::new();
    let mut out: Vec<(&Q, f64)> = Vec::with_capacity(all.len());
    for (q, boost) in all {
        // One that counts nothing is only looked for, which is something else.
        let word = q.downcast_ref::<AnyOf>().filter(|_| boost != 0.0).map(|a| (a, &a.words[..]));
        if let Some((a, [(w, 1.0)])) = word {
            match words.entry((a.place.field, &a.place.path, w)) {
                Entry::Occupied(at) => {
                    out[*at.get()].1 += boost;
                    continue;
                }
                Entry::Vacant(at) => _ = at.insert(out.len()),
            }
        }
        out.push((q, boost));
    }
    let one = |(q, boost): (&Q, f64)| -> Q {
        if boost == 1.0 {
            q.box_clone()
        } else {
            Box::new(Boosted(q.box_clone(), boost as f32))
        }
    };
    out.into_iter().map(one).collect()
}

impl Query for Bool {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let needed = self.needed();
        if needed > self.should.len() {
            return Ok(Box::new(EmptyWeight));
        }
        let quiet = silent(scoring);
        let late = lazy::slow(self);
        if !scoring.is_scoring_enabled() && !late {
            let mut l = Vec::new();
            for q in self.must.iter().chain(&self.filter) {
                l.push((Occur::Must, profile::weight(&**q, quiet)?));
            }
            // Those that do not have to match make no difference.
            for q in self.should.iter().filter(|_| needed > 0) {
                l.push((Occur::Should, profile::weight(&**q, quiet)?));
            }
            for q in &self.not {
                l.push((Occur::MustNot, profile::weight(&**q, quiet)?));
            }
            let none = Box::new(SumCombiner::default);
            return Ok(Box::new(BooleanWeight::with_minimum_number_should_match(l, needed, false, none)));
        }
        Ok(Box::new(BoolWeight {
            must: weights(&gathered(&self.must, false), scoring)?,
            filter: weights(&self.filter, quiet)?,
            should: match needed {
                0 | 1 => weights(&gathered(&self.should, true), scoring)?,
                _ => weights(&self.should, scoring)?,
            },
            not: weights(&self.not, quiet)?,
            needed,
            on: scoring.is_scoring_enabled(),
        }))
    }
}

struct BoolWeight {
    must: Weights,
    filter: Weights,
    should: Weights,
    not: Weights,
    needed: usize,
    /// Whether anyone looks at the scores.
    on: bool,
}

/// Those of a list that match anything in a segment.
fn scorers(l: &Weights, r: &SegmentReader, boost: Score) -> tantivy::Result<Vec<Box<dyn Scorer>>> {
    let mut out = Vec::with_capacity(l.len());
    for w in l {
        let s = w.scorer(r, boost)?;
        if waits(&*s) || s.doc() != TERMINATED {
            out.push(s);
        }
    }
    Ok(out)
}

impl Weight for BoolWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let must = scorers(&self.must, r, boost)?;
        if must.len() < self.must.len() {
            return Ok(Box::new(EmptyScorer));
        }
        let filter = scorers(&self.filter, r, boost)?;
        let mut should = scorers(&self.should, r, boost)?;
        if filter.len() < self.filter.len() || should.len() < self.needed {
            return Ok(Box::new(EmptyScorer));
        }
        let mut all: Vec<_> = must.into_iter().map(|s| (s, true)).collect();
        all.extend(filter.into_iter().map(|s| (s, false)));
        let maybe: Option<Box<dyn Scorer>> = match should.len() {
            0 => None,
            1 => should.pop(),
            n if n == self.needed => Some(both(should.into_iter().map(|s| (s, true)).collect())),
            _ => Some(Union::boxed(should, self.needed.max(1), None, self.on)),
        };
        let mut s = match (all.is_empty(), maybe) {
            (true, maybe) => maybe.unwrap_or_else(|| Box::new(EmptyScorer)),
            (_, None) => both(all),
            (_, Some(m)) if self.needed > 0 => both(vec![(both(all), true), (m, true)]),
            (_, Some(m)) => Box::new(Maybe { must: both(all), maybe: m, last: None }),
        };
        let not = scorers(&self.not, r, 1.0)?;
        if !not.is_empty() {
            s = without(s, not);
        }
        Ok(s)
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        let mut out = explained(self, &"sum", r, d)?;
        for w in self.must.iter().chain(&self.should) {
            out.add_detail(w.explain(r, d)?);
        }
        Ok(out)
    }
}

/// Documents that all of some queries match, and whether these count.
struct Both {
    /// The one that has the fewest is the first.
    list: Vec<(Box<dyn Scorer>, bool)>,
}

fn both(mut list: Vec<(Box<dyn Scorer>, bool)>) -> Box<dyn Scorer> {
    if let [(_, true)] = list[..] {
        return list.remove(0).0;
    }
    list.sort_by_key(|s| s.0.cost());
    let late = waits(&*list[0].0);
    let mut b = Both { list };
    if late {
        return Late::new(b);
    }
    b.settle(0);
    Box::new(b)
}

impl Both {
    fn settle(&mut self, mut target: DocId) -> DocId {
        let (first, others) = self.list.split_first_mut().expect("there is at least one");
        'next: loop {
            target = go(&mut *first.0, target);
            if target == TERMINATED {
                return target;
            }
            for (s, _) in others.iter_mut() {
                // Some only look at this one document, and do not know the next one that they match.
                if let SeekDangerResult::SeekLowerBound(d) = s.seek_danger(target) {
                    if d == TERMINATED {
                        return first.0.seek(TERMINATED);
                    }
                    target = d;
                    continue 'next;
                }
            }
            return target;
        }
    }
}

impl Slow for Both {
    fn find(&mut self, from: DocId) -> DocId {
        self.settle(from)
    }

    fn look(&mut self, d: DocId) -> Result<(), DocId> {
        for (s, _) in &mut self.list {
            if let SeekDangerResult::SeekLowerBound(next) = s.seek_danger(d) {
                return Err(next);
            }
        }
        Ok(())
    }

    fn score(&mut self) -> Score {
        Scorer::score(self)
    }

    fn size_hint(&self) -> u32 {
        DocSet::size_hint(self)
    }

    fn cost(&self) -> u64 {
        DocSet::cost(self)
    }
}

impl DocSet for Both {
    fn advance(&mut self) -> DocId {
        match self.doc() {
            TERMINATED => TERMINATED,
            d => self.settle(d + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc() >= target {
            return self.doc();
        }
        self.settle(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        match self.look(target) {
            Ok(()) => SeekDangerResult::Found,
            Err(next) => SeekDangerResult::SeekLowerBound(next),
        }
    }

    fn doc(&self) -> DocId {
        self.list[0].0.doc()
    }

    fn size_hint(&self) -> u32 {
        self.list.iter().map(|s| s.0.size_hint()).min().unwrap_or(0)
    }

    fn cost(&self) -> u64 {
        self.list.iter().map(|s| s.0.cost()).min().unwrap_or(0)
    }
}

impl Scorer for Both {
    fn score(&mut self) -> Score {
        // `sum` of nothing is -0.0, which comes after 0.0 in the order of scores.
        self.list.iter_mut().filter(|s| s.1).map(|s| f64::from(s.0.score())).fold(0.0, |a, b| a + b) as f32
    }
}

/// A query, and another one that only makes its documents count more.
pub struct Maybe {
    pub must: Box<dyn Scorer>,
    maybe: Box<dyn Scorer>,
    /// The last document that the other was asked about, and what it gave.
    last: Option<(DocId, Score)>,
}

impl DocSet for Maybe {
    fn advance(&mut self) -> DocId {
        self.must.advance()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        self.must.seek(target)
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        self.must.seek_danger(target)
    }

    fn doc(&self) -> DocId {
        self.must.doc()
    }

    fn size_hint(&self) -> u32 {
        self.must.size_hint()
    }

    fn cost(&self) -> u64 {
        self.must.cost()
    }
}

impl Scorer for Maybe {
    fn score(&mut self) -> Score {
        let (d, s) = (self.must.doc(), self.must.score());
        match self.last {
            Some((x, more)) if x == d => s + more,
            _ => {
                let there = self.maybe.seek_danger(d) == SeekDangerResult::Found;
                let more = if there { self.maybe.score() } else { 0.0 };
                self.last = Some((d, more));
                s + more
            }
        }
    }
}

/// The documents of a query that others do not match.
struct Without {
    from: Box<dyn Scorer>,
    not: Vec<Box<dyn Scorer>>,
    /// Whether the first one is slow, and is not to be asked about what is left out.
    slow: bool,
}

fn without(from: Box<dyn Scorer>, mut not: Vec<Box<dyn Scorer>>) -> Box<dyn Scorer> {
    not.sort_by_key(|s| s.cost());
    let slow = waits(&*from);
    let late = slow || not.iter().any(|n| waits(&**n));
    let mut w = Without { from, not, slow };
    if late {
        return Late::new(w);
    }
    w.settle();
    Box::new(w)
}

impl Without {
    fn settle(&mut self) -> DocId {
        let mut d = self.from.doc();
        while d != TERMINATED {
            if !self.leaves_out(d) {
                break;
            }
            d = self.from.advance();
        }
        d
    }

    fn leaves_out(&mut self, d: DocId) -> bool {
        self.not.iter_mut().any(|s| s.seek_danger(d) == SeekDangerResult::Found)
    }
}

impl Slow for Without {
    fn find(&mut self, from: DocId) -> DocId {
        if !self.slow {
            go(&mut *self.from, from);
            return self.settle();
        }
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
        if self.slow && self.leaves_out(d) {
            return Err(d + 1);
        }
        match self.from.seek_danger(d) {
            SeekDangerResult::SeekLowerBound(next) => Err(next),
            SeekDangerResult::Found if !self.slow && self.leaves_out(d) => Err(d + 1),
            SeekDangerResult::Found => Ok(()),
        }
    }

    fn score(&mut self) -> Score {
        self.from.score()
    }

    fn size_hint(&self) -> u32 {
        self.from.size_hint()
    }

    fn cost(&self) -> u64 {
        self.from.cost()
    }
}

impl DocSet for Without {
    fn advance(&mut self) -> DocId {
        self.from.advance();
        self.settle()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.from.doc() < target {
            self.from.seek(target);
            self.settle();
        }
        self.from.doc()
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        match self.look(target) {
            Ok(()) => SeekDangerResult::Found,
            Err(next) => SeekDangerResult::SeekLowerBound(next),
        }
    }

    fn doc(&self) -> DocId {
        self.from.doc()
    }

    fn size_hint(&self) -> u32 {
        self.from.size_hint()
    }

    fn cost(&self) -> u64 {
        self.from.cost()
    }
}

impl Scorer for Without {
    fn score(&mut self) -> Score {
        self.from.score()
    }
}

/// The best of some queries, and a part of what the others give.
pub struct DisMax {
    pub list: Vec<Q>,
    pub tie: f32,
}

impl Clone for DisMax {
    fn clone(&self) -> Self {
        DisMax { list: copies(&self.list), tie: self.tie }
    }
}

impl fmt::Debug for DisMax {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let one = |q: &Q| match q.downcast_ref::<Bool>().is_some() {
            true => format!("({q:?})"),
            false => format!("{q:?}"),
        };
        write!(f, "({})", self.list.iter().map(one).collect::<Vec<_>>().join(" | "))?;
        if self.tie != 0.0 {
            write!(f, "~{:?}", self.tie)
        } else {
            Ok(())
        }
    }
}

impl Query for DisMax {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        if let [q] = &self.list[..] {
            return profile::weight(&**q, scoring);
        }
        if !scoring.is_scoring_enabled() || self.tie == 1.0 {
            return Bool { should: copies(&self.list), ..Bool::default() }.weight(scoring);
        }
        Ok(Box::new(DisMaxWeight { list: weights(&self.list, scoring)?, tie: self.tie }))
    }
}

struct DisMaxWeight {
    list: Weights,
    tie: f32,
}

impl Weight for DisMaxWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let mut l = scorers(&self.list, r, boost)?;
        Ok(match l.len() {
            0 => Box::new(EmptyScorer),
            1 => l.remove(0),
            _ => Union::boxed(l, 1, Some(self.tie), true),
        })
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        let mut out = explained(self, &"max", r, d)?;
        for w in &self.list {
            out.add_detail(w.explain(r, d)?);
        }
        Ok(out)
    }
}

/// How many documents are looked at together.
const WINDOW: usize = 2048;
/// The same after a jump, as it most likely is not the last one. After that they are more and more.
const FIRST: usize = 1;

/// Documents that at least some of the queries match. It goes through the queries one after the other, for some
/// documents at a time.
struct Union {
    list: Vec<Box<dyn Scorer>>,
    least: usize,
    /// How much those count that are not the best. All are added up without that.
    tie: Option<f32>,
    /// The first document of the window and how many there are.
    base: DocId,
    size: usize,
    /// Those that match.
    marks: [u64; WINDOW / 64],
    sums: Vec<f64>,
    best: Vec<f32>,
    counts: Vec<u32>,
    doc: DocId,
    hint: u32,
    cost: u64,
    on: bool,
}

impl Union {
    /// `on` is whether anyone looks at the scores.
    fn boxed(mut list: Vec<Box<dyn Scorer>>, least: usize, tie: Option<f32>, on: bool) -> Box<dyn Scorer> {
        if list.iter().any(|s| waits(&**s)) {
            list.sort_by_key(|s| s.cost());
            return Late::new(Union { on, ..Union::new(list, least, tie) });
        }
        let mut u = Union::new(list, least, tie);
        u.fill();
        Box::new(u)
    }

    fn new(list: Vec<Box<dyn Scorer>>, least: usize, tie: Option<f32>) -> Union {
        let hint = list.iter().map(|s| s.size_hint()).fold(0, u32::saturating_add);
        let cost = list.iter().map(|s| s.cost()).fold(0, u64::saturating_add);
        Union {
            list,
            least,
            tie,
            base: 0,
            size: FIRST,
            marks: [0; WINDOW / 64],
            sums: vec![0.0; WINDOW],
            best: vec![0.0; if tie.is_some() { WINDOW } else { 0 }],
            counts: vec![0; if least > 1 { WINDOW } else { 0 }],
            doc: 0,
            hint,
            cost,
            on: true,
        }
    }

    /// Goes on with the documents after the window.
    fn fill(&mut self) -> DocId {
        loop {
            self.list.retain(|s| s.doc() != TERMINATED);
            let first = self.list.iter().map(|s| s.doc()).min();
            let Some(first) = first.filter(|_| self.list.len() >= self.least) else {
                self.list.clear();
                self.doc = TERMINATED;
                return TERMINATED;
            };
            self.base = first;
            self.sums[..self.size].fill(0.0);
            self.best.iter_mut().take(self.size).for_each(|x| *x = 0.0);
            self.counts.iter_mut().take(self.size).for_each(|x| *x = 0);
            self.marks.fill(0);
            let end = first + self.size as u32;
            for n in 0..self.list.len() {
                let mut d = self.list[n].doc();
                while d < end {
                    let x = self.list[n].score();
                    self.add((d - first) as usize, x);
                    d = self.list[n].advance();
                }
            }
            if self.next(0) {
                return self.doc;
            }
        }
    }

    /// Counts one of the queries for a document in the window.
    #[inline]
    fn add(&mut self, i: usize, x: Score) {
        if self.tie.is_none() {
            self.sums[i] += f64::from(x);
        } else if x >= self.best[i] {
            self.sums[i] += f64::from(self.best[i]);
            self.best[i] = x;
        } else {
            self.sums[i] += f64::from(x);
        }
        if self.least > 1 {
            self.counts[i] += 1;
            if self.counts[i] as usize == self.least {
                self.marks[i / 64] |= 1 << (i % 64);
            }
        } else {
            self.marks[i / 64] |= 1 << (i % 64);
        }
    }

    /// Goes to the first document in the window from there on.
    fn next(&mut self, from: usize) -> bool {
        if from >= self.size {
            return false;
        }
        let mut word = self.marks[from / 64] & (u64::MAX << (from % 64));
        let mut n = from / 64;
        while word == 0 {
            n += 1;
            if n * 64 >= self.size {
                return false;
            }
            word = self.marks[n];
        }
        self.doc = self.base + (n * 64) as u32 + word.trailing_zeros();
        true
    }
}

impl Slow for Union {
    /// Asks all of them about each document, because none may look any further than to the one that is found.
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
        (self.base, self.doc) = (d, d);
        self.sums[0] = 0.0;
        self.best.iter_mut().take(1).for_each(|x| *x = 0.0);
        self.counts.iter_mut().take(1).for_each(|x| *x = 0);
        self.marks[0] = 0;
        let mut after = TERMINATED;
        for n in 0..self.list.len() {
            match self.list[n].seek_danger(d) {
                SeekDangerResult::Found => {
                    let x = self.list[n].score();
                    self.add(0, x);
                    after = d + 1;
                    // The slow ones come last.
                    if !self.on && self.marks[0] != 0 {
                        break;
                    }
                }
                SeekDangerResult::SeekLowerBound(next) => after = after.min(next),
            }
        }
        if self.marks[0] == 0 {
            return Err(after);
        }
        Ok(())
    }

    fn score(&mut self) -> Score {
        Scorer::score(self)
    }

    fn size_hint(&self) -> u32 {
        self.hint
    }

    fn cost(&self) -> u64 {
        self.cost
    }
}

impl DocSet for Union {
    fn advance(&mut self) -> DocId {
        if self.doc == TERMINATED || self.next((self.doc - self.base) as usize + 1) {
            return self.doc;
        }
        self.size = (self.size * 2).min(WINDOW);
        self.fill()
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target || self.next((target - self.base) as usize) {
            return self.doc;
        }
        if (target - self.base) as usize >= self.size {
            for s in &mut self.list {
                if s.doc() < target {
                    s.seek(target);
                }
            }
            self.size = FIRST;
        }
        self.fill()
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.hint
    }

    fn cost(&self) -> u64 {
        self.cost
    }
}

impl Scorer for Union {
    fn score(&mut self) -> Score {
        if self.doc == TERMINATED {
            return 0.0;
        }
        let i = (self.doc - self.base) as usize;
        match self.tie {
            None => self.sums[i] as f32,
            Some(tie) => (f64::from(self.best[i]) + self.sums[i] * f64::from(tie)) as f32,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{Check, Scan};
    use std::sync::Arc;
    use tantivy::collector::{Count, DocSetCollector, TopDocs};
    use tantivy::query::{BooleanQuery, TermQuery};
    use tantivy::schema::{IndexRecordOption, Schema, INDEXED};
    use tantivy::{Index, TantivyDocument, Term};

    type Matches = Box<dyn Fn(u32) -> bool>;

    /// A query, and whether it matches a document.
    type Made = (Q, Matches);

    struct Random(u64);

    impl Random {
        fn next(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (self.0 >> 33) as usize % n
        }

        fn list(&mut self, f: Field, depth: usize, most: usize) -> (Vec<Q>, Vec<Matches>) {
            (0..self.next(most + 1)).map(|_| self.query(f, depth + 1)).unzip()
        }

        fn query(&mut self, f: Field, depth: usize) -> Made {
            let by = [2, 3, 5, 7, 50, 700][self.next(6)];
            let of = self.next(by as usize) as u32;
            let one = move |d: u32| d % by == of;
            match self.next(if depth > 3 { 3 } else { 9 }) {
                0 => {
                    let open = move |_: &SegmentReader| -> tantivy::Result<Check> {
                        Ok(Box::new(move |d| one(d).then_some(1.0)))
                    };
                    (Box::new(Scan { name: "test", open: Arc::new(open) }), Box::new(one))
                }
                1 => {
                    let t = Term::from_field_u64(f, u64::from(by * 1000 + of));
                    (Box::new(TermQuery::new(t, IndexRecordOption::Basic)), Box::new(one))
                }
                2 if self.next(4) == 0 => (Box::new(Nothing), Box::new(|_| false)),
                2 => (Box::new(Every), Box::new(|_| true)),
                3 => {
                    let (q, is) = self.query(f, depth + 1);
                    (Box::new(Constant(q)), is)
                }
                4 => {
                    let (list, l) = self.list(f, depth, 4);
                    (Box::new(DisMax { list, tie: 0.5 }), Box::new(move |d| l.iter().any(|is| is(d))))
                }
                5 => {
                    // What Tantivy itself makes of them.
                    let l: Vec<_> =
                        (0..1 + self.next(3)).map(|_| (self.next(3), self.query(f, depth + 1))).collect();
                    let how = |n| [Occur::Must, Occur::Should, Occur::MustNot][n];
                    let (all, tests): (Vec<_>, Vec<_>) =
                        l.into_iter().map(|(n, (q, is))| ((how(n), q), (n, is))).unzip();
                    let least = !tests.iter().any(|t| t.0 == 0);
                    let is = move |d| {
                        let has = |n| tests.iter().any(|t| t.0 == n && t.1(d));
                        tests.iter().all(|t| t.0 != 0 || t.1(d)) && !has(2) && (!least || has(1))
                    };
                    (Box::new(BooleanQuery::new(all)), Box::new(is))
                }
                6 => {
                    // A list of one, which those around it may take for the one itself.
                    let (q, is) = self.query(f, depth + 1);
                    let (least, has_to, much) = (self.next(3), self.next(2) == 0, self.next(3) as f32);
                    let (must, should) = if has_to { (vec![q], vec![]) } else { (vec![], vec![q]) };
                    let never = least > should.len();
                    let q = Bool { must, should, least, ..Bool::default() };
                    (Box::new(Boosted(Box::new(q), much)), Box::new(move |d| !never && is(d)))
                }
                _ => {
                    let (must, a) = self.list(f, depth, 2);
                    let (filter, b) = self.list(f, depth, 2);
                    let (should, c) = self.list(f, depth, 4);
                    let (not, n) = self.list(f, depth, 2);
                    let least = self.next(3);
                    let alone = must.is_empty() && filter.is_empty();
                    let q = Bool { must, filter, should, not, least, whole: false };
                    let least = if alone { least.max(1) } else { least };
                    let is = move |d| {
                        a.iter().chain(&b).all(|is| is(d))
                            && c.iter().filter(|is| is(d)).count() >= least
                            && !n.iter().any(|is| is(d))
                    };
                    (Box::new(q), Box::new(is))
                }
            }
        }
    }

    /// Whatever is put together finds the same as looking at each document, in any way of going through them.
    #[test]
    fn whatever_is_combined() {
        const DOCS: u32 = 5000;
        let mut schema = Schema::builder();
        let f = schema.add_u64_field("f", INDEXED);
        let index = Index::create_in_ram(schema.build());
        let mut w = index.writer_with_num_threads(1, 20_000_000).unwrap();
        for d in 0..DOCS {
            let mut doc = TantivyDocument::new();
            for by in [2, 3, 5, 7, 50, 700] {
                doc.add_u64(f, u64::from(by * 1000 + d % by));
            }
            w.add_document(doc).unwrap();
        }
        w.commit().unwrap();
        let s = index.reader().unwrap().searcher();
        assert_eq!(s.segment_readers().len(), 1);
        let r = s.segment_reader(0);
        let mut random = Random(1);
        for n in 0..1500 {
            let (q, is) = random.query(f, 0);
            let right: Vec<u32> = (0..DOCS).filter(|d| is(*d)).collect();
            assert_eq!(s.search(&q, &Count).unwrap(), right.len(), "{n}: {q:?}");
            let mut all: Vec<u32> =
                s.search(&q, &DocSetCollector).unwrap().iter().map(|a| a.doc_id).collect();
            all.sort_unstable();
            assert_eq!(all, right, "{n}: {q:?}");
            let best = s.search(&q, &TopDocs::with_limit(DOCS as usize).order_by_score()).unwrap();
            assert_eq!(best.len(), right.len(), "{n}: {q:?}");
            for scoring in
                [EnableScoring::enabled_from_searcher(&s), EnableScoring::disabled_from_searcher(&s)]
            {
                let mut l = q.weight(scoring).unwrap().scorer(r, 1.0).unwrap();
                // Steps, jumps, and looks at one document.
                let (mut at, mut valid) = (0, true);
                let from = |d: u32| {
                    right[right.partition_point(|x| *x < d)..].first().copied().unwrap_or(TERMINATED)
                };
                while at < DOCS {
                    if valid {
                        assert_eq!(l.doc(), from(at), "{n}: {q:?}");
                        at = l.doc();
                        if at == TERMINATED {
                            break;
                        }
                    }
                    let far = if random.next(9) == 0 { 2500 } else { 9 };
                    let target = at + 1 + random.next(far) as u32;
                    let how = random.next(3);
                    if how == 0 && valid {
                        assert_eq!(l.advance(), from(at + 1), "{n}: {q:?}");
                        at += 1;
                    } else if how == 1 && valid {
                        assert_eq!(l.seek(target), from(target), "{n}: {q:?}");
                        at = target;
                    } else {
                        let next = from(target);
                        valid = match l.seek_danger(target) {
                            SeekDangerResult::Found => next == target,
                            SeekDangerResult::SeekLowerBound(d) => {
                                assert!(
                                    next != target && d > target.min(TERMINATED - 1) && d <= next,
                                    "{n}: {q:?}"
                                );
                                false
                            }
                        };
                        assert_eq!(valid, next == target, "{n}: {q:?}");
                        at = target;
                    }
                }
            }
        }
    }
}
