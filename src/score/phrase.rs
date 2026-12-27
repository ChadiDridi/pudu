//! Words that have to be at certain places.

use std::fmt;
use std::sync::Arc;

use tantivy::postings::{Postings, SegmentPostings};
use tantivy::query::{
    EmptyScorer, EmptyWeight, EnableScoring, Explanation, PhraseQuery, Query, Scorer, Weight,
};
use tantivy::schema::IndexRecordOption::WithFreqsAndPositions;
use tantivy::{DocId, DocSet, Score, Searcher, SeekDangerResult, SegmentReader, TERMINATED};

use super::stats::{Counts, Judge, Place};
use super::words::explained;

/// One place of a phrase, with the words that can be there.
#[derive(Clone)]
pub struct Slot {
    pub at: u32,
    pub words: Vec<(Arc<Place>, String)>,
}

/// Words that follow each other. With a slop they may be elsewhere, by so many places all together.
#[derive(Clone)]
pub struct Phrase {
    pub place: Arc<Place>,
    pub slots: Vec<Slot>,
    pub slop: u32,
}

impl fmt::Debug for Phrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (mut l, mut at) = (Vec::new(), 0);
        for s in &self.slots {
            for _ in at..s.at {
                l.push("?".to_string());
            }
            at = s.at + 1;
            let words: Vec<&str> = s.words.iter().map(|w| &*w.1).collect();
            l.push(if words.len() == 1 { words[0].into() } else { format!("({})", words.join(" ")) });
        }
        write!(f, "{}:\"{}\"", self.place.path, l.join(" "))?;
        if self.slop > 0 {
            write!(f, "~{}", self.slop)
        } else {
            Ok(())
        }
    }
}

impl Query for Phrase {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let counts = match scoring {
            EnableScoring::Enabled { searcher, .. } => {
                match counts(&self.place, searcher, self.slots.iter().flat_map(|s| &s.words))? {
                    Some(c) => Some(c),
                    None => return Ok(Box::new(EmptyWeight)),
                }
            }
            _ if self.slop == 0 && self.slots.len() > 1 && self.slots.iter().all(|s| s.words.len() == 1) => {
                let one = |s: &Slot| (s.at as usize, s.words[0].0.term(&s.words[0].1));
                return PhraseQuery::new_with_offset(self.slots.iter().map(one).collect()).weight(scoring);
            }
            _ => None,
        };
        Ok(Box::new(PhraseWeight { shape: Shape::Slots(self.clone()), counts }))
    }
}

/// What words count together, or none if no document has any of them.
fn counts<'a>(
    place: &Arc<Place>,
    s: &Searcher,
    words: impl Iterator<Item = &'a (Arc<Place>, String)>,
) -> tantivy::Result<Option<Counts>> {
    let mut docs = Vec::new();
    for (p, w) in words {
        match p.docs(s, w)? {
            0 => {}
            n => docs.push(n),
        }
    }
    if docs.is_empty() {
        Ok(None)
    } else {
        Counts::new(place, s, docs).map(Some)
    }
}

/// Words, or phrases, or any of some.
#[derive(Clone)]
pub enum Span {
    Word(Arc<Place>, String),
    Or(Vec<Span>),
    /// One after the other, with at most that many places between them.
    Near(Vec<Span>, u32),
    /// So many places with any words.
    Gap(u32),
}

/// Phrases that are not of the same length everywhere.
#[derive(Clone)]
pub struct Spans {
    pub place: Arc<Place>,
    pub span: Span,
}

impl Span {
    fn show(&self, place: &Place) -> String {
        let list = |l: &[Span]| l.iter().map(|s| s.show(place)).collect::<Vec<_>>().join(", ");
        match self {
            Span::Word(p, w) if p.path == place.path => format!("{}:{w}", p.path),
            Span::Word(p, w) => format!("mask({}:{w}) as {}", p.path, place.path),
            Span::Or(l) => format!("spanOr([{}])", list(l)),
            Span::Near(l, slop) => format!("spanNear([{}], {slop}, true)", list(l)),
            Span::Gap(n) => format!("SpanGap({}:{n})", place.path),
        }
    }

    fn words(&self, out: &mut Vec<(Arc<Place>, String)>) {
        match self {
            Span::Word(p, w) => {
                if !out.iter().any(|(q, v)| q.path == p.path && v == w) {
                    out.push((p.clone(), w.clone()));
                }
            }
            Span::Or(l) | Span::Near(l, _) => l.iter().for_each(|s| s.words(out)),
            Span::Gap(_) => {}
        }
    }
}

impl fmt::Debug for Spans {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.span.show(&self.place))
    }
}

impl Query for Spans {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let mut words = Vec::new();
        self.span.words(&mut words);
        let counts = match scoring {
            EnableScoring::Enabled { searcher, .. } => match counts(&self.place, searcher, words.iter())? {
                Some(c) => Some(c),
                None => return Ok(Box::new(EmptyWeight)),
            },
            _ => None,
        };
        Ok(Box::new(PhraseWeight { shape: Shape::Spans(self.clone()), counts }))
    }
}

enum Shape {
    Slots(Phrase),
    Spans(Spans),
}

struct PhraseWeight {
    shape: Shape,
    /// Without these it only matters whether there is a match.
    counts: Option<Counts>,
}

impl Weight for PhraseWeight {
    fn scorer(&self, r: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let judge = self.counts.as_ref().map(|c| c.judge(r, boost)).transpose()?;
        let found = match &self.shape {
            Shape::Slots(p) => {
                let mut slots = Vec::with_capacity(p.slots.len());
                for s in &p.slots {
                    let mut words = Vec::with_capacity(s.words.len());
                    for (place, w) in &s.words {
                        words.extend(place.postings(r, w, WithFreqsAndPositions)?);
                    }
                    if words.is_empty() {
                        return Ok(Box::new(EmptyScorer));
                    }
                    slots.push(OpenSlot { at: s.at.into(), words, places: vec![] });
                }
                let mut order: Vec<usize> = (0..slots.len()).collect();
                order.sort_by_key(|i| slots[*i].words.iter().map(|w| u64::from(w.size_hint())).sum::<u64>());
                let sloppy = (p.slop > 0).then(|| Sloppy::new(p));
                Found::Slots { slots, order, sloppy }
            }
            Shape::Spans(s) => match Spot::open(&s.span, r)? {
                Some(s) => Found::Spans(s),
                None => return Ok(Box::new(EmptyScorer)),
            },
        };
        let mut s = PhraseScorer { found, judge, doc: 0, freq: 0.0, spare: vec![] };
        s.settle(0);
        Ok(Box::new(s))
    }

    fn explain(&self, r: &SegmentReader, d: DocId) -> tantivy::Result<Explanation> {
        match &self.shape {
            Shape::Slots(p) => explained(self, p, r, d),
            Shape::Spans(s) => explained(self, s, r, d),
        }
    }
}

struct OpenSlot {
    at: i64,
    words: Vec<SegmentPostings>,
    /// Where any of them is in a document.
    places: Vec<u32>,
}

impl OpenSlot {
    fn seek(&mut self, target: DocId) -> DocId {
        let mut first = TERMINATED;
        for w in &mut self.words {
            let d = if w.doc() < target { w.seek(target) } else { w.doc() };
            first = first.min(d);
        }
        first
    }

    fn read(&mut self, d: DocId) {
        self.places.clear();
        let mut n = 0;
        for w in self.words.iter_mut().filter(|w| w.doc() == d) {
            w.append_positions_with_offset(0, &mut self.places);
            n += 1;
        }
        if n > 1 {
            self.places.sort_unstable();
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum Found {
    Slots {
        slots: Vec<OpenSlot>,
        /// The slots, those with rare words first.
        order: Vec<usize>,
        sloppy: Option<Sloppy>,
    },
    Spans(Spot),
}

struct PhraseScorer {
    found: Found,
    judge: Option<Judge>,
    doc: DocId,
    /// How often the phrase is in this document. Zero if that was not looked at, or it is not there.
    freq: f32,
    spare: Vec<At>,
}

impl PhraseScorer {
    /// Goes to the first match from there on.
    fn settle(&mut self, mut target: DocId) -> DocId {
        loop {
            target = match &mut self.found {
                Found::Slots { slots, order, .. } => {
                    together(target, order.len(), |i, t| slots[order[i]].seek(t))
                }
                Found::Spans(s) => s.seek(target),
            };
            self.doc = target;
            self.freq = 0.0;
            if target == TERMINATED || self.matches() {
                return target;
            }
            target += 1;
        }
    }

    /// Whether the words are where they have to be, in a document that has all of them.
    fn matches(&mut self) -> bool {
        let once = self.judge.is_none();
        self.freq = match &mut self.found {
            Found::Slots { slots, sloppy, .. } => {
                slots.iter_mut().for_each(|s| s.read(self.doc));
                match sloppy {
                    Some(s) => s.count(slots, once),
                    None => exact(slots, once),
                }
            }
            Found::Spans(s) => {
                self.spare.clear();
                s.spans(self.doc, &mut self.spare);
                self.spare.iter().map(|s| 1.0 / (1.0 + s.2 as f32)).sum()
            }
        };
        self.freq > 0.0
    }
}

/// The first document from `target` on where all of them are.
fn together(mut target: DocId, n: usize, mut seek: impl FnMut(usize, DocId) -> DocId) -> DocId {
    'next: loop {
        for i in 0..n {
            let d = seek(i, target);
            if d == TERMINATED {
                return d;
            }
            if d > target {
                target = d;
                continue 'next;
            }
        }
        return target;
    }
}

impl DocSet for PhraseScorer {
    fn advance(&mut self) -> DocId {
        match self.doc {
            TERMINATED => TERMINATED,
            d => self.settle(d + 1),
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        if self.doc >= target && self.freq > 0.0 {
            return self.doc;
        }
        self.settle(target.max(self.doc))
    }

    fn seek_danger(&mut self, target: DocId) -> SeekDangerResult {
        if self.doc == target && self.freq > 0.0 {
            return SeekDangerResult::Found;
        }
        self.freq = 0.0;
        let first = match &mut self.found {
            Found::Slots { slots, order, .. } => {
                let mut at = order.iter().map(|i| slots[*i].seek(target));
                at.find(|d| *d != target).unwrap_or(target)
            }
            Found::Spans(s) => s.seek(target),
        };
        self.doc = first;
        match first == target && target != TERMINATED {
            true if self.matches() => SeekDangerResult::Found,
            true => SeekDangerResult::SeekLowerBound(target + 1),
            false => SeekDangerResult::SeekLowerBound(first),
        }
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        match &self.found {
            Found::Slots { slots, order, .. } => {
                slots[order[0]].words.iter().map(|w| w.size_hint()).fold(0, u32::saturating_add) / 4
            }
            Found::Spans(s) => s.size() / 4,
        }
    }

    /// Reading where words are takes longer than seeing whether they are there.
    fn cost(&self) -> u64 {
        u64::from(self.size_hint()) * 16
    }
}

impl Scorer for PhraseScorer {
    fn score(&mut self) -> Score {
        self.judge.as_ref().map_or(1.0, |j| j.score(self.doc, self.freq))
    }
}

/// Where a phrase is, as the places of the words that each slot took. For each slot there is where it is in
/// the phrase, the words that will do, and where those are in the text.
pub fn places(slots: Vec<(u32, Vec<String>, Vec<u32>)>, slop: u32) -> Vec<Vec<u32>> {
    let mut out = Vec::new();
    let one =
        |s: &(u32, Vec<String>, _)| Pointer { offset: s.0.into(), words: s.1.clone(), ..Pointer::default() };
    let mut sloppy = Sloppy::with(slop, slots.iter().map(one).collect());
    let open = |s: (u32, _, Vec<u32>)| OpenSlot { at: s.0.into(), words: vec![], places: s.2 };
    let open: Vec<OpenSlot> = slots.into_iter().map(open).collect();
    if open.iter().any(|s| s.places.is_empty()) {
        return out;
    }
    if slop == 0 || open.len() < 2 {
        let mut starts: Vec<i64> = open[0].places.iter().map(|p| i64::from(*p) - open[0].at).collect();
        starts.dedup();
        for start in starts {
            let word = |s: &OpenSlot| s.places.binary_search(&u32::try_from(start + s.at).ok()?).ok();
            if open.iter().all(|s| word(s).is_some()) {
                out.push(open.iter().map(|s| (start + s.at) as u32).collect());
            }
        }
        return out;
    }
    if !sloppy.begin(&open) {
        return out;
    }
    while let (Some(_), more) = sloppy.find(&open) {
        let at = |i| if i == sloppy.lead.0 { sloppy.lead.1 } else { sloppy.word(i) };
        out.push((0..open.len()).map(|i| at(i) as u32).collect());
        if !more {
            break;
        }
    }
    out
}

/// How often the words of all slots follow each other.
fn exact(slots: &[OpenSlot], once: bool) -> f32 {
    let Some((first, others)) = slots.split_first() else { return 0.0 };
    let mut at = vec![0; others.len()];
    let mut n = 0;
    'next: for p in &first.places {
        let start = i64::from(*p) - first.at;
        for (s, i) in others.iter().zip(&mut at) {
            while s.places.get(*i).is_some_and(|q| i64::from(*q) < start + s.at) {
                *i += 1;
            }
            match s.places.get(*i) {
                None => break 'next,
                Some(q) if i64::from(*q) != start + s.at => continue 'next,
                _ => {}
            }
        }
        n += 1;
        if once {
            break;
        }
    }
    n as f32
}

/// What `SloppyPhraseMatcher` of Lucene knows about a slot.
#[derive(Default)]
struct Pointer {
    /// The place of the current word less that of the slot.
    position: i64,
    offset: i64,
    /// The next one of its places.
    next: usize,
    /// Slots with the same words are in a group: they must not take the same word of a text.
    group: Option<usize>,
    index: usize,
    words: Vec<String>,
}

/// Counts phrases whose words are not all in place, like `SloppyPhraseMatcher` of Lucene does.
struct Sloppy {
    slop: i64,
    slots: Vec<Pointer>,
    queue: Vec<usize>,
    end: i64,
    /// Found out with the first document.
    groups: Option<Vec<Vec<usize>>>,
    several: bool,
    /// The slot with the first word of the last match, and where that word is.
    lead: (usize, i64),
}

impl Sloppy {
    fn new(p: &Phrase) -> Sloppy {
        let one = |s: &Slot| Pointer {
            offset: s.at.into(),
            words: s.words.iter().map(|(p, w)| format!("{}\0{w}", p.path)).collect(),
            ..Pointer::default()
        };
        Sloppy::with(p.slop, p.slots.iter().map(one).collect())
    }

    fn with(slop: u32, slots: Vec<Pointer>) -> Sloppy {
        Sloppy { slop: slop.into(), slots, queue: vec![], end: 0, groups: None, several: false, lead: (0, 0) }
    }

    /// The sum of what each match counts.
    fn count(&mut self, open: &[OpenSlot], once: bool) -> f32 {
        let mut sum = 0.0;
        if !self.begin(open) {
            return sum;
        }
        while let (Some(length), more) = self.find(open) {
            sum += 1.0 / (1.0 + length as f32);
            if once || !more {
                break;
            }
        }
        sum
    }

    fn step(&mut self, open: &[OpenSlot], i: usize) -> bool {
        let p = &mut self.slots[i];
        let Some(at) = open[i].places.get(p.next) else { return false };
        p.position = i64::from(*at) - p.offset;
        p.next += 1;
        true
    }

    fn advance(&mut self, open: &[OpenSlot], i: usize) -> bool {
        if !self.step(open, i) {
            return false;
        }
        self.end = self.end.max(self.slots[i].position);
        true
    }

    fn begin(&mut self, open: &[OpenSlot]) -> bool {
        self.end = i64::from(i32::MIN);
        for i in 0..self.slots.len() {
            self.slots[i].next = 0;
            self.step(open, i);
        }
        if self.groups.is_none() {
            let groups = self.group();
            self.groups = Some(groups);
        }
        if !self.part(open) {
            return false;
        }
        self.queue = (0..self.slots.len()).collect();
        self.end = self.slots.iter().map(|p| p.position).fold(self.end, i64::max);
        true
    }

    /// Takes the first one out of the queue.
    fn pop(&mut self) -> usize {
        let key = |i: &usize| (self.slots[*i].position, self.slots[*i].offset, *i);
        let n = (0..self.queue.len()).min_by_key(|n| key(&self.queue[*n])).expect("there are at least two");
        self.queue.swap_remove(n)
    }

    fn top(&self) -> i64 {
        self.queue.iter().map(|i| self.slots[*i].position).min().unwrap_or(i64::MAX)
    }

    /// The length of the next match, and whether there may be more.
    fn find(&mut self, open: &[OpenSlot]) -> (Option<i64>, bool) {
        let mut p = self.pop();
        let mut length = self.end - self.slots[p].position;
        let mut next = self.top();
        self.lead = (p, self.word(p));
        while self.advance(open, p) {
            if !self.resolve(open, p) {
                break;
            }
            let position = self.slots[p].position;
            if position > next {
                self.queue.push(p);
                if length <= self.slop {
                    return (Some(length), true);
                }
                p = self.pop();
                next = self.top();
                length = self.end - self.slots[p].position;
            } else {
                length = length.min(self.end - position);
            }
            self.lead = (p, self.word(p));
        }
        ((length <= self.slop).then_some(length), false)
    }

    /// Goes on with one of two that are at the same word, until there are none.
    fn resolve(&mut self, open: &[OpenSlot], mut p: usize) -> bool {
        if self.slots[p].group.is_none() {
            return true;
        }
        while let Some(q) = self.collision(p) {
            p = self.lesser(p, q);
            if !self.advance(open, p) {
                return false;
            }
        }
        true
    }

    fn word(&self, i: usize) -> i64 {
        self.slots[i].position + self.slots[i].offset
    }

    fn collision(&self, p: usize) -> Option<usize> {
        let group = &self.groups.as_ref()?[self.slots[p].group?];
        group.iter().copied().find(|q| *q != p && self.word(*q) == self.word(p))
    }

    fn lesser(&self, p: usize, q: usize) -> usize {
        let key = |i: usize| (self.slots[i].position, self.slots[i].offset);
        if key(p) < key(q) {
            p
        } else {
            q
        }
    }

    /// Sees to it that at the start no two slots are at the same word.
    fn part(&mut self, open: &[OpenSlot]) -> bool {
        let groups = self.groups.take().unwrap_or_default();
        let several = self.several;
        let ok = self.part_groups(open, &groups, several);
        self.groups = Some(groups);
        ok
    }

    fn part_groups(&mut self, open: &[OpenSlot], groups: &[Vec<usize>], several: bool) -> bool {
        for g in groups {
            if !several {
                for (j, p) in g.iter().enumerate().skip(1) {
                    for _ in 0..j {
                        if !self.step(open, *p) {
                            return false;
                        }
                    }
                }
                continue;
            }
            let mut i = 0;
            while i < g.len() {
                let p = g[i];
                let mut again = false;
                while let Some(q) = g.iter().copied().find(|q| *q != p && self.word(*q) == self.word(p)) {
                    let l = self.lesser(p, q);
                    if !self.advance(open, l) {
                        return false;
                    }
                    if self.slots[l].index < i {
                        again = true;
                        break;
                    }
                }
                i += usize::from(!again);
            }
        }
        true
    }

    /// Which slots have the same words.
    fn group(&mut self) -> Vec<Vec<usize>> {
        let (mut seen, mut twice): (Vec<&str>, Vec<&str>) = (vec![], vec![]);
        for w in self.slots.iter().flat_map(|p| &p.words) {
            match seen.contains(&w.as_str()) {
                true if !twice.contains(&w.as_str()) => twice.push(w),
                true => {}
                false => seen.push(w),
            }
        }
        let repeats = |p: &Pointer| p.words.iter().any(|w| twice.contains(&w.as_str()));
        let l: Vec<usize> = (0..self.slots.len()).filter(|i| repeats(&self.slots[*i])).collect();
        self.several = l.iter().any(|i| self.slots[*i].words.len() > 1);
        let mut groups: Vec<Vec<usize>> = Vec::new();
        if self.several {
            // Those that have a word in common, also by way of others.
            let mut sets: Vec<Vec<&str>> = Vec::new();
            for i in &l {
                let own = self.slots[*i].words.iter().map(String::as_str).filter(|w| twice.contains(w));
                let mut set: Vec<&str> = own.collect();
                while let Some(n) = sets.iter().position(|s| s.iter().any(|w| set.contains(w))) {
                    set.extend(sets.remove(n));
                }
                sets.push(set);
            }
            for s in &sets {
                let has = |i: &usize| self.slots[*i].words.iter().any(|w| s.contains(&w.as_str()));
                groups.push(l.iter().copied().filter(has).collect());
            }
        } else {
            for (n, p) in l.iter().enumerate() {
                if groups.iter().any(|g| g.contains(p)) {
                    continue;
                }
                let same = |q: &usize| {
                    !groups.iter().any(|g| g.contains(q))
                        && self.slots[*q].offset != self.slots[*p].offset
                        && self.word(*q) == self.word(*p)
                };
                let mut g: Vec<usize> = l[n + 1..].iter().copied().filter(same).collect();
                if !g.is_empty() {
                    g.insert(0, *p);
                    groups.push(g);
                }
            }
        }
        for (n, g) in groups.iter_mut().enumerate() {
            g.sort_by_key(|i| self.slots[*i].offset);
            for (index, i) in g.iter().enumerate() {
                (self.slots[*i].group, self.slots[*i].index) = (Some(n), index);
            }
        }
        groups
    }
}

/// From which place on a [`Span`] is, the first place after it, and how many places are between its parts.
pub type At = (u32, u32, u32);

/// A [`Span`] in a segment.
#[allow(clippy::large_enum_variant)]
enum Spot {
    Word(SegmentPostings),
    Or(Vec<Spot>),
    Near(Vec<Spot>, u32, DocId),
    Gap(u32),
}

impl Spot {
    fn open(s: &Span, r: &SegmentReader) -> tantivy::Result<Option<Spot>> {
        Ok(match s {
            Span::Word(p, w) => p.postings(r, w, WithFreqsAndPositions)?.map(Spot::Word),
            Span::Or(l) => {
                let mut out = Vec::new();
                for s in l {
                    out.extend(Spot::open(s, r)?);
                }
                (!out.is_empty()).then_some(Spot::Or(out))
            }
            Span::Near(l, slop) => {
                let mut out = Vec::new();
                for s in l {
                    let Some(s) = Spot::open(s, r)? else { return Ok(None) };
                    out.push(s);
                }
                let mut s = Spot::Near(out, *slop, 0);
                s.seek(0);
                Some(s)
            }
            Span::Gap(n) => Some(Spot::Gap(*n)),
        })
    }

    fn doc(&self) -> DocId {
        match self {
            Spot::Word(p) => p.doc(),
            Spot::Or(l) => l.iter().map(Spot::doc).min().unwrap_or(TERMINATED),
            Spot::Near(_, _, d) => *d,
            Spot::Gap(_) => 0,
        }
    }

    fn seek(&mut self, target: DocId) -> DocId {
        match self {
            Spot::Word(p) => {
                if p.doc() < target {
                    p.seek(target)
                } else {
                    p.doc()
                }
            }
            Spot::Or(l) => l.iter_mut().map(|s| s.seek(target)).min().unwrap_or(TERMINATED),
            Spot::Near(l, _, d) => {
                *d = together(target.max(*d), l.len(), |i, t| l[i].seek(t));
                *d
            }
            Spot::Gap(_) => target,
        }
    }

    fn size(&self) -> u32 {
        match self {
            Spot::Word(p) => p.size_hint(),
            Spot::Or(l) => l.iter().map(Spot::size).fold(0, u32::saturating_add),
            Spot::Near(l, ..) => l.iter().map(Spot::size).min().unwrap_or(0),
            Spot::Gap(_) => u32::MAX,
        }
    }

    /// Where it is in a document.
    fn spans(&mut self, d: DocId, out: &mut Vec<At>) {
        if self.doc() != d && !matches!(self, Spot::Gap(_)) {
            return;
        }
        match self {
            Spot::Word(p) => {
                let mut places = Vec::new();
                p.positions(&mut places);
                out.extend(places.into_iter().map(|p| (p, p + 1, 0)));
            }
            Spot::Or(l) => {
                let from = out.len();
                l.iter_mut().for_each(|s| s.spans(d, out));
                out[from..].sort_unstable();
            }
            Spot::Near(l, slop, _) => {
                let lists: Vec<Result<Vec<At>, u32>> = l
                    .iter_mut()
                    .map(|s| match s {
                        Spot::Gap(n) => Err(*n),
                        s => {
                            let mut list = Vec::new();
                            s.spans(d, &mut list);
                            Ok(list)
                        }
                    })
                    .collect();
                near(&lists, *slop, out);
            }
            Spot::Gap(_) => {}
        }
    }
}

/// What `NearSpansOrdered` of Lucene finds: each goes on only as far as it has to.
pub fn near(lists: &[Result<Vec<At>, u32>], slop: u32, out: &mut Vec<At>) {
    let Some((first, others)) = lists.split_first() else { return };
    // A place at the start that can have any word is wherever there is one before the others.
    let any: Vec<At>;
    let first = match first {
        Ok(l) => l,
        Err(gap) => {
            let last = others.iter().flatten().flatten().map(|s| s.0).max().unwrap_or(0);
            any = (0..last).map(|p| (p, p + gap, 0)).collect();
            &any
        }
    };
    let mut at = vec![0; others.len()];
    'next: for (start, mut end, _) in first {
        let mut width = 0;
        for (l, i) in others.iter().zip(&mut at) {
            match l {
                Err(gap) => end += gap,
                Ok(l) => {
                    while l.get(*i).is_some_and(|s| s.0 < end) {
                        *i += 1;
                    }
                    let Some(s) = l.get(*i) else { break 'next };
                    width += s.0 - end;
                    end = s.1;
                }
            }
        }
        if width <= slop {
            out.push((*start, end, width));
        }
    }
}
