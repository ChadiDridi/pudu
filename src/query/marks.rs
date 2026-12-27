//! Where in a text a query found something, to show it to the one who asked.

use std::collections::HashSet;
use std::sync::Arc;

use tantivy::query::{BooleanQuery, Occur, Query};
use tantivy::Term;

use super::{term_word, MultiTerm, Told};
use crate::analysis::{PAIRS, STARTS};
use crate::scan::{Nested, Rescore};
use crate::score::{
    gathered, near, places, AnyOf, At, Bool, Boosted, Combined, Constant, DisMax, Phrase, Span, Spans,
};

/// A word of a text.
#[derive(Clone, Debug, Default)]
pub struct Word {
    pub text: String,
    /// The place in the field, where each value of a list goes on after the one before.
    pub at: u32,
    /// Where it is in the text, in bytes.
    pub start: usize,
    pub end: usize,
}

/// The words of a text in their order, and where to find each of them.
#[derive(Default)]
pub struct Words {
    list: Vec<Word>,
    /// Their numbers, ordered by what the words are.
    sorted: Vec<u32>,
}

impl Words {
    pub fn new(list: Vec<Word>) -> Words {
        let mut sorted: Vec<u32> = (0..list.len() as u32).collect();
        sorted.sort_by(|a, b| list[*a as usize].text.cmp(&list[*b as usize].text));
        Words { list, sorted }
    }

    /// The numbers of the words that are like this, in order.
    fn like(&self, like: Like) -> Vec<usize> {
        let (Like::Is(s) | Like::Starts(s)) = like;
        let word = |i: &u32| &*self.list[*i as usize].text;
        let from = &self.sorted[self.sorted.partition_point(|i| word(i) < s)..];
        let mut out: Vec<_> =
            from[..from.partition_point(|i| like.fits(word(i)))].iter().map(|i| *i as usize).collect();
        if matches!(like, Like::Starts(_)) {
            out.sort_unstable();
        }
        out
    }

    /// The same for several.
    fn any(&self, likes: &[Like]) -> Vec<usize> {
        let mut out: Vec<_> = likes.iter().flat_map(|l| self.like(*l)).collect();
        if likes.len() > 1 {
            out.sort_unstable();
            out.dedup();
        }
        out
    }
}

impl std::ops::Deref for Words {
    type Target = [Word];

    fn deref(&self) -> &[Word] {
        &self.list
    }
}

/// Something that was found.
#[derive(Clone, Debug, PartialEq)]
pub struct Mark {
    pub start: usize,
    pub end: usize,
    /// The word, or the part of the query that found it if that is not about single words.
    pub what: Arc<str>,
    /// The first of its words, as there can be several in the same place.
    pub word: usize,
}

/// The texts of a field that are to be shown, cut into words.
pub struct Shown<'a> {
    pub path: &'a str,
    /// What the keys of these words start with in the dictionary.
    pub base: Vec<u8>,
    /// Whether what was looked for in other fields is shown as well.
    pub any: bool,
    /// Whether to look for words only: each gets a mark of its own, and it does not matter which parts of the
    /// query match.
    pub apart: bool,
    pub words: Words,
    /// Whether a part of the query matches the document.
    pub holds: &'a dyn Fn(&dyn Query) -> bool,
}

/// What a word has to be like.
#[derive(Clone, Copy, Debug)]
enum Like<'a> {
    Is(&'a str),
    Starts(&'a str),
}

impl Like<'_> {
    fn fits(self, w: &str) -> bool {
        match self {
            Like::Is(s) => w == s,
            Like::Starts(s) => w.starts_with(s),
        }
    }
}

/// Part of a list of spans with the slop that is left, and where it has to start and end.
type Way = (*const Span, u32, u32, u32);

/// What is asked of a field: something about its own words, or about what else is made of them.
#[derive(Clone, Copy, PartialEq)]
enum Of {
    Words,
    Starts,
    /// Several words as one.
    Runs,
}

/// The words that are written as one, where the last one can be only the start of one.
fn run(words: &str, of: Of) -> impl Iterator<Item = Like<'_>> {
    let last = words.matches(' ').count();
    let one = move |(i, w)| if of == Of::Starts && i == last { Like::Starts(w) } else { Like::Is(w) };
    words.split(' ').enumerate().map(one)
}

/// Whether a query asks for the objects of a `nested` field.
pub fn looks_into_objects(q: &dyn Query) -> bool {
    #[allow(clippy::borrowed_box)]
    let one = |q: &Box<dyn Query>| looks_into_objects(&**q);
    if let Some(q) = q.downcast_ref::<Boosted>() {
        one(&q.0)
    } else if let Some(q) = q.downcast_ref::<Constant>() {
        one(&q.0)
    } else if let Some(q) = q.downcast_ref::<Rescore>() {
        one(&q.inner)
    } else if let Some(b) = q.downcast_ref::<Bool>() {
        b.must.iter().chain(&b.filter).chain(&b.should).chain(&b.not).any(one)
    } else if let Some(q) = q.downcast_ref::<DisMax>() {
        q.list.iter().any(one)
    } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
        b.clauses().iter().any(|c| one(&c.1))
    } else {
        q.is::<Nested>()
    }
}

/// The parts of a list without those that are there twice, as one part finds a word once. `flatten` if lists
/// inside of it belong to it.
fn distinct(l: &[Box<dyn Query>], flatten: bool) -> Vec<Box<dyn Query>> {
    let mut known = HashSet::new();
    let mut l = gathered(l, flatten);
    l.retain(|q| {
        let mut q = q;
        while let Some(b) = q.downcast_ref::<Boosted>() {
            q = &b.0;
        }
        known.insert(format!("{q:?}"))
    });
    l
}

impl Shown<'_> {
    /// Adds what a query found. `held` says that the document is known to match it.
    pub fn find(&self, q: &dyn Query, held: bool, out: &mut Vec<Mark>) {
        self.look(q, held, true, out);
    }

    /// The same. `counts` is false where the score does not matter, so that only what has to match is asked.
    fn look(&self, q: &dyn Query, held: bool, counts: bool, out: &mut Vec<Mark>) {
        if let Some(q) = q.downcast_ref::<Boosted>() {
            self.look(&*q.0, held, counts, out);
        } else if let Some(q) = q.downcast_ref::<Constant>() {
            self.look(&*q.0, held, false, out);
        } else if let Some(q) = q.downcast_ref::<Rescore>() {
            self.find(&*q.inner, held, out);
        } else if let Some(q) = q.downcast_ref::<Nested>() {
            self.find(&*q.query, true, out);
        } else if let Some(b) = q.downcast_ref::<Bool>() {
            // For a list of which any will do, each part says itself whether there is something.
            let any = b.must.len() + b.filter.len() + b.not.len() == 0 && b.least < 2;
            if any || held || self.apart || (self.holds)(q) {
                distinct(&b.must, false).iter().for_each(|q| self.look(&**q, true, counts, out));
                b.filter.iter().for_each(|q| self.look(&**q, true, false, out));
                if counts || self.apart || b.least > 0 || b.must.len() + b.filter.len() == 0 {
                    let once = if b.least < 2 { distinct(&b.should, true) } else { Vec::new() };
                    let should = if b.least < 2 { &once } else { &b.should };
                    should.iter().for_each(|q| self.look(&**q, false, counts, out));
                }
            }
        } else if let Some(q) = q.downcast_ref::<DisMax>() {
            q.list.iter().for_each(|q| self.find(&**q, false, out));
        } else if let Some(b) = q.downcast_ref::<BooleanQuery>() {
            let l = b.clauses();
            if held || self.apart || l.iter().all(|c| c.0 == Occur::Should) || (self.holds)(q) {
                let wanted = l.iter().filter(|c| c.0 != Occur::MustNot);
                wanted.for_each(|(o, q)| self.find(&**q, *o == Occur::Must, out));
            }
        } else if let Some(a) = q.downcast_ref::<AnyOf>() {
            a.words.iter().for_each(|w| self.word(&a.place.path, &w.0, &(&*w.0).into(), out));
        } else if let Some(c) = q.downcast_ref::<Combined>() {
            for p in &c.parts {
                c.words.iter().for_each(|w| self.word(&p.place.path, w, &(&**w).into(), out));
            }
        } else if let Some(p) = q.downcast_ref::<Phrase>() {
            self.phrase(p, out);
        } else if let Some(s) = q.downcast_ref::<Spans>() {
            self.spans(s, out);
        } else if let Some(m) = q.downcast_ref::<MultiTerm>() {
            if self.any || m.base == self.base {
                let what = format!("{m:?}").into();
                self.mark(Like::Starts(&m.prefix), |w| (m.accept)(w), &what, out);
            }
        } else if let Some(t) = q.downcast_ref::<Told>() {
            if self.any || t.base == self.base {
                self.mark(Like::Starts(""), |w| (t.accept)(w), &format!("{t:?}").into(), out);
            }
        } else {
            // Those of Tantivy.
            let what = format!("{q:p}").into();
            q.query_terms(&mut |t: &Term, _| {
                let key = t.serialized_value_bytes();
                let own = key.strip_prefix(&self.base[..]).and_then(|w| std::str::from_utf8(w).ok());
                if let Some(word) = own.or_else(|| term_word(t).filter(|_| self.any)) {
                    self.mark(Like::Is(word), |_| true, &what, out);
                }
            });
        }
    }

    /// What a query for this field has to do with the one that is shown.
    fn of(&self, path: &str) -> Option<Of> {
        if path == self.path {
            return Some(Of::Words);
        }
        let part = path.rsplit_once('.').and_then(|(parent, part)| {
            let of = match part {
                STARTS => Of::Starts,
                PAIRS => Of::Runs,
                p if p.starts_with('_') && p.ends_with("gram") => Of::Runs,
                _ => return None,
            };
            (self.any || parent == self.path).then_some(of)
        });
        part.or(self.any.then_some(Of::Words))
    }

    fn mark(&self, like: Like, fits: impl Fn(&str) -> bool, what: &Arc<str>, out: &mut Vec<Mark>) {
        let found =
            self.words.like(like).into_iter().map(|i| (i, &self.words[i])).filter(|(_, w)| fits(&w.text));
        out.extend(found.map(|(word, w)| Mark { start: w.start, end: w.end, what: what.clone(), word }));
    }

    /// The mark of a word that was not found by a pattern.
    fn one(&self, word: usize, what: &Arc<str>) -> Mark {
        let w = &self.words[word];
        let what = if self.apart { (&*w.text).into() } else { what.clone() };
        Mark { start: w.start, end: w.end, what, word }
    }

    fn word(&self, path: &str, word: &str, what: &Arc<str>, out: &mut Vec<Mark>) {
        match self.of(path) {
            None => {}
            Some(Of::Words) => out.extend(self.words.like(Like::Is(word)).iter().map(|i| self.one(*i, what))),
            Some(Of::Starts) if !word.contains(' ') => self.mark(Like::Starts(word), |_| true, what, out),
            Some(of) => {
                let slots: Vec<_> = (0..).zip(run(word, of)).map(|(i, like)| (i, vec![like])).collect();
                self.places(&slots, 0, what, out);
            }
        }
    }

    fn phrase(&self, p: &Phrase, out: &mut Vec<Mark>) {
        let mut slots: Vec<(u32, Vec<Like>)> = Vec::new();
        let mut add = |at: u32, like| match slots.iter_mut().find(|s| s.0 == at) {
            Some(s) => s.1.push(like),
            None => slots.push((at, vec![like])),
        };
        for s in &p.slots {
            for (place, w) in &s.words {
                match self.of(&place.path) {
                    None => return,
                    Some(Of::Words) => add(s.at, Like::Is(w)),
                    Some(of) => (s.at..).zip(run(w, of)).for_each(|(at, like)| add(at, like)),
                }
            }
        }
        self.places(&slots, p.slop, &format!("{p:?}").into(), out);
    }

    /// Marks words that follow each other, all of them as one.
    fn places(&self, slots: &[(u32, Vec<Like>)], slop: u32, what: &Arc<str>, out: &mut Vec<Mark>) {
        let fits = |likes: &[Like], w: &Word| likes.iter().any(|l| l.fits(&w.text));
        if self.apart {
            let mut slots: Vec<_> = slots.iter().collect();
            slots.sort_by_key(|s| s.0);
            let lists =
                slots.iter().map(|s| self.words.any(&s.1).iter().map(|i| (self.words[*i].at, *i)).collect());
            let first =
                if slots.iter().any(|s| s.1.len() > 1) { 0 } else { slots.first().map_or(0, |s| s.0) };
            let gaps = slots.last().map_or(0, |s| s.0 + 1 - first) - slots.len() as u32;
            let mut words = close(lists.collect(), slop + gaps, slop == 0);
            words.sort_unstable();
            words.dedup();
            return out.extend(words.iter().map(|i| self.one(*i, what)));
        }
        let known = slots.iter().map(|(at, likes)| {
            let here = self.words.any(likes).into_iter().map(|i| self.words[i].at);
            (*at, likes.iter().map(|l| format!("{l:?}")).collect(), here.collect())
        });
        for places in places(known.collect(), slop) {
            let (mut start, mut end, mut word) = (usize::MAX, 0, usize::MAX);
            for (at, (_, likes)) in places.iter().zip(slots) {
                let from = self.words.partition_point(|w| w.at < *at);
                let mut here = self.words[from..].iter().take_while(|w| w.at == *at);
                let Some(i) = here.position(|w| fits(likes, w)) else { continue };
                let w = &self.words[from + i];
                (start, end, word) = (start.min(w.start), end.max(w.end), word.min(from + i));
            }
            if start < end {
                out.push(Mark { start, end, what: what.clone(), word });
            }
        }
    }

    /// Marks each word of phrases that are not of the same length everywhere, and phrases that end with a start
    /// as one.
    fn spans(&self, s: &Spans, out: &mut Vec<Mark>) {
        let Some(found) = self.at(&s.span) else { return };
        if let Span::Near(l, _) = &s.span {
            let last = l.last().and_then(|s| match s {
                Span::Word(p, w) if self.of(&p.path) == Some(Of::Starts) => Some(w),
                _ => None,
            });
            if let Some(last) = last.filter(|_| l.iter().all(|s| !matches!(s, Span::Near(..)))) {
                let what: Arc<str> = format!("{s:?}").into();
                let more = last.matches(' ').count() as u32;
                for (from, to, _) in found {
                    let word = self.words.partition_point(|w| w.at < from);
                    let l = self.words[word..].iter().take_while(|w| w.at < to + more);
                    if self.apart {
                        out.extend((word..).zip(l).map(|(i, _)| self.one(i, &what)));
                        continue;
                    }
                    let (start, end) = l.fold((usize::MAX, 0), |(a, b), w| (a.min(w.start), b.max(w.end)));
                    if start < end {
                        out.push(Mark { start, end, what: what.clone(), word });
                    }
                }
                return;
            }
        }
        let (mut words, mut dead) = (Vec::new(), HashSet::new());
        for (from, to, _) in found {
            self.taken(&s.span, from, to, &mut words, &mut dead);
        }
        words.sort_unstable();
        words.dedup();
        let what = format!("{s:?}").into();
        out.extend(words.iter().map(|i| self.one(*i, &what)));
    }

    /// The words that a span took from one place to another. False if it is not there. `dead` has the ways
    /// that led nowhere.
    fn taken(&self, s: &Span, from: u32, to: u32, out: &mut Vec<usize>, dead: &mut HashSet<Way>) -> bool {
        match s {
            Span::Word(..) => {
                let mut like = Vec::new();
                self.likes(s, &mut like);
                let first = self.words.partition_point(|w| w.at < from);
                let mut here =
                    self.words[first..].iter().take_while(|w| w.at == from).map(|w| like[0].fits(&w.text));
                match here.position(|fits| fits).filter(|_| to == from + 1) {
                    Some(i) => out.push(first + i),
                    None => return false,
                }
                true
            }
            Span::Or(l) => {
                // Each of them is to say what it takes.
                l.iter().filter(|s| self.taken(s, from, to, out, dead)).count() > 0
            }
            Span::Gap(n) => to == from + n,
            Span::Near(l, slop) => self.row(l, *slop, (from, to), out, dead),
        }
    }

    /// The same for spans that follow each other.
    fn row(
        &self,
        l: &[Span],
        slop: u32,
        (from, to): (u32, u32),
        out: &mut Vec<usize>,
        dead: &mut HashSet<Way>,
    ) -> bool {
        let Some((first, others)) = l.split_first() else { return from == to };
        if others.is_empty() {
            return self.taken(first, from, to, out, dead);
        }
        let way = (l.as_ptr(), slop, from, to);
        if dead.contains(&way) {
            return false;
        }
        let ends: Vec<u32> = match first {
            Span::Gap(n) => vec![from + n],
            s => self.at(s).into_iter().flatten().filter(|s| s.0 == from && s.1 <= to).map(|s| s.1).collect(),
        };
        // The first way through is enough.
        for end in ends {
            for skipped in 0..=slop.min(to.saturating_sub(end)) {
                let before = out.len();
                if self.taken(first, from, end, out, dead)
                    && self.row(others, slop - skipped, (end + skipped, to), out, dead)
                {
                    return true;
                }
                out.truncate(before);
            }
        }
        dead.insert(way);
        false
    }

    fn likes<'s>(&self, s: &'s Span, out: &mut Vec<Like<'s>>) {
        match s {
            Span::Word(p, w) => out.push(match self.of(&p.path) {
                Some(Of::Starts) => Like::Starts(w),
                _ => Like::Is(w),
            }),
            Span::Or(l) | Span::Near(l, _) => l.iter().for_each(|s| self.likes(s, out)),
            Span::Gap(_) => {}
        }
    }

    /// Where a span is. None if it is about another field.
    fn at(&self, s: &Span) -> Option<Vec<At>> {
        let mut out = Vec::new();
        match s {
            Span::Word(p, w) => {
                let of = self.of(&p.path)?;
                if of == Of::Words || !w.contains(' ') {
                    let mut like = Vec::new();
                    self.likes(s, &mut like);
                    let here = self.words.like(like[0]).into_iter().map(|i| self.words[i].at);
                    out.extend(here.map(|at| (at, at + 1, 0)));
                } else {
                    let first = run(w, of).next().map(|l| self.words.like(l)).unwrap_or_default();
                    let here = first.into_iter().map(|i| &self.words[i]).filter(|first| {
                        (first.at..).zip(run(w, of)).all(|(at, like)| {
                            let from = self.words.partition_point(|w| w.at < at);
                            self.words[from..].iter().take_while(|w| w.at == at).any(|w| like.fits(&w.text))
                        })
                    });
                    out.extend(here.map(|w| (w.at, w.at + 1, 0)));
                    out.dedup();
                }
            }
            Span::Or(l) => {
                for s in l {
                    out.extend(self.at(s)?);
                }
                out.sort_unstable();
            }
            Span::Near(l, slop) => {
                let mut lists = Vec::with_capacity(l.len());
                for s in l {
                    lists.push(match s {
                        Span::Gap(n) => Err(*n),
                        s => Ok(self.at(s)?),
                    });
                }
                near(&lists, *slop, &mut out);
            }
            Span::Gap(_) => {}
        }
        Some(out)
    }
}

/// The words of which each of the lists has one, with no more than `slop` places between them. The lists have
/// the place and the number of each word. Without `ordered` it does not matter which comes first.
fn close(lists: Vec<Vec<(u32, usize)>>, slop: u32, ordered: bool) -> Vec<usize> {
    let mut out = Vec::new();
    let mut now = vec![0; lists.len()];
    if lists.iter().any(|l| l.is_empty()) {
        return out;
    }
    loop {
        let next = if ordered {
            // Each goes on until it is behind the one before.
            for i in 1..lists.len() {
                let before = lists[i - 1][now[i - 1]].0;
                now[i] += lists[i][now[i]..].partition_point(|w| w.0 <= before);
                if now[i] == lists[i].len() {
                    return out;
                }
            }
            0
        } else {
            (0..lists.len()).min_by_key(|i| lists[*i][now[*i]].0).unwrap_or(0)
        };
        let places = || lists.iter().zip(&now).map(|(l, i)| l[*i]);
        let (from, to) = places().fold((u32::MAX, 0), |(a, b), w| (a.min(w.0), b.max(w.0 + 1)));
        if to - from <= slop + lists.len() as u32 {
            out.extend(places().map(|w| w.1));
        }
        now[next] += 1;
        if now[next] == lists[next].len() {
            return out;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::{Kind, Place, Slot};
    use tantivy::schema::Field;

    fn shown(text: &str) -> Vec<Word> {
        let (mut out, mut from) = (Vec::new(), 0);
        for (at, w) in (0..).zip(text.split(' ')) {
            out.push(Word { text: w.to_lowercase(), at, start: from, end: from + w.len() });
            from += w.len() + 1;
        }
        out
    }

    fn found(text: &str, q: &dyn Query) -> Vec<String> {
        let s = Shown {
            path: "t",
            base: vec![],
            any: false,
            apart: false,
            words: Words::new(shown(text)),
            holds: &|_| false,
        };
        let mut out = Vec::new();
        s.find(q, false, &mut out);
        out.iter().map(|m| text[m.start..m.end].to_string()).collect()
    }

    fn place(path: &str) -> Arc<Place> {
        let f = Field::from_field_id(0);
        Arc::new(Place { field: f, names: f, path: path.into(), kind: Kind::Whole })
    }

    fn phrase(path: &str, words: &[&str], slop: u32) -> Phrase {
        let place = place(path);
        let one = |(at, w): (u32, &&str)| Slot { at, words: vec![(place.clone(), w.to_string())] };
        Phrase { slots: (0..).zip(words).map(one).collect(), place, slop }
    }

    #[test]
    fn words_and_phrases() {
        let text = "The quick brown fox and a brown quick fox";
        assert_eq!(found(text, &AnyOf::one(&place("t"), "quick")), ["quick", "quick"]);
        assert!(found(text, &AnyOf::one(&place("other"), "quick")).is_empty());
        assert_eq!(found(text, &AnyOf::one(&place("t._index_prefix"), "br")), ["brown", "brown"]);
        assert_eq!(found(text, &AnyOf::one(&place("t._2gram"), "quick fox")), ["quick fox"]);
        assert_eq!(found(text, &phrase("t", &["quick", "brown"], 0)), ["quick brown"]);
        assert_eq!(found(text, &phrase("t", &["quick", "fox"], 1)), ["quick brown fox", "quick fox"]);
        assert_eq!(found(text, &phrase("t._2gram", &["quick brown", "brown fox"], 0)), ["quick brown fox"]);
        assert!(found(text, &phrase("t", &["fox", "quick"], 0)).is_empty());
    }

    #[test]
    fn only_what_holds() {
        let one = |w: &str| -> Box<dyn Query> { Box::new(AnyOf::one(&place("t"), w)) };
        let both = Bool { must: vec![one("quick"), one("cat")], ..Bool::default() };
        let q = Bool { must: vec![one("fox")], should: vec![Box::new(both)], ..Bool::default() };
        assert!(found("a quick fox", &q).is_empty());
        let s = Shown {
            path: "t",
            base: vec![],
            any: false,
            apart: false,
            words: Words::new(shown("a quick fox")),
            holds: &|_| false,
        };
        let mut out = Vec::new();
        s.find(&q, true, &mut out);
        assert_eq!(out.len(), 1);
        let not = Bool { must: vec![one("fox")], not: vec![one("quick")], ..Bool::default() };
        out.clear();
        s.find(&not, true, &mut out);
        assert_eq!((out[0].start, out.len()), (8, 1));
    }
}
