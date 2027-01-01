//! Words that stand for others. Follows the two filters for it in Apache Lucene.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use super::filters::Filter;
use super::{Token, Words, END};

const TYPE: &str = "SYNONYM";

/// Between what stands for the same words, in `Place::others`.
const NEXT: u32 = u32::MAX;

/// How many words all of them can have together that stand for others. Every word of a rule stands for every other one,
/// so there could be far more of them than in the rules.
const MOST: usize = 20_000_000;

/// Where some words lead to that follow each other.
#[derive(Default)]
struct Place {
    /// What stands for these words, one after the other.
    others: Vec<u32>,
    /// Whether the words themselves stay.
    keep: bool,
    /// Whether they are the beginning of more.
    more: bool,
}

/// The words have numbers, and the rules are a tree: it starts at the first place, and every word leads to another one.
pub struct Synonyms {
    numbers: HashMap<Arc<str>, u32>,
    words: Vec<Arc<str>>,
    next: HashMap<(u32, u32), u32>,
    places: Vec<Place>,
    /// How many words there are in all `others`.
    size: usize,
}

/// How rules are written.
pub struct Style {
    pub wordnet: bool,
    pub expand: bool,
    /// Rules that are wrong are left out.
    pub lenient: bool,
}

impl Synonyms {
    /// `cut` is what happens to a text before it gets to the filter.
    pub fn parse(rules: &[String], style: &Style, cut: &dyn Fn(&str) -> Vec<Token>) -> Result<Synonyms> {
        let mut s = Synonyms {
            numbers: HashMap::new(),
            words: vec![],
            next: HashMap::new(),
            places: vec![Place::default()],
            size: 0,
        };
        let words = |text: &str| -> Result<Option<Vec<String>>> {
            match terms(text.trim(), cut) {
                Ok(w) => Ok(Some(w)),
                Err(_) if style.lenient => Ok(None),
                Err(e) => Err(e),
            }
        };
        let all = |l: Vec<String>| l.iter().map(|t| words(&unescape(t))).collect::<Result<Vec<_>>>();
        if style.wordnet {
            let (mut set, mut last) = (Vec::new(), "");
            for (i, line) in rules.iter().enumerate() {
                let at = || format!("Invalid synonym rule at line {}", i + 1);
                let id = line.get(2..11).with_context(at)?;
                if id != last {
                    s.group(&std::mem::take(&mut set), style.expand)?;
                    last = id;
                }
                let (Some(a), Some(b)) = (line.find('\''), line.rfind('\'')) else { bail!(at()) };
                set.push(words(&line.get(a + 1..b).unwrap_or_default().replace("''", "'")).with_context(at)?);
            }
            s.group(&set, style.expand)?;
        } else {
            for (i, line) in rules.iter().flat_map(|r| r.lines()).enumerate() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let at = || format!("Invalid synonym rule at line {}", i + 1);
                match &split(line, "=>")[..] {
                    [_] => s.group(&all(split(line, ",")).with_context(at)?, style.expand)?,
                    [from, to] => {
                        let from = all(split(from, ",")).with_context(at)?;
                        let to = all(split(to, ",")).with_context(at)?;
                        let (from, to) = (s.numbered(&from), s.numbered(&to));
                        for f in &from {
                            s.add(f, to.iter(), false)?;
                        }
                    }
                    [] => {}
                    _ => bail!("{}: more than one explicit mapping specified on the same line", at()),
                }
            }
        }
        s.tidy();
        Ok(s)
    }

    /// The numbers of words, and new ones for those that have none yet.
    fn numbered(&mut self, l: &[Option<Vec<String>>]) -> Vec<Vec<u32>> {
        let mut number = |w: &String| {
            if let Some(n) = self.numbers.get(w.as_str()) {
                return *n;
            }
            let (w, n): (Arc<str>, _) = (w.as_str().into(), self.words.len() as u32);
            self.words.push(w.clone());
            self.numbers.insert(w, n);
            n
        };
        l.iter().flatten().map(|l| l.iter().map(&mut number).collect()).collect()
    }

    /// Words that all mean the same.
    fn group(&mut self, l: &[Option<Vec<String>>], expand: bool) -> Result<()> {
        // All of them become the first one, if that is a word.
        let first = l.first().is_some_and(Option::is_some);
        let l = self.numbered(l);
        for (i, a) in l.iter().enumerate() {
            if expand {
                let others = l.iter().enumerate().filter(|(j, _)| *j != i).map(|x| x.1);
                self.add(a, others, true)?;
            } else if first {
                self.add(a, l[..1].iter(), false)?;
            }
        }
        Ok(())
    }

    fn add<'a>(
        &mut self,
        from: &[u32],
        to: impl Iterator<Item = &'a Vec<u32>> + Clone,
        keep: bool,
    ) -> Result<()> {
        let size: usize = to.clone().map(|t| t.len() + 1).sum();
        if size == 0 {
            return Ok(());
        }
        self.size += size;
        if self.size > MOST {
            bail!("the synonyms have too many words that stand for each other, more than [{MOST}]");
        }
        let mut at = 0;
        for w in from {
            at = *self.next.entry((at, *w)).or_insert_with(|| {
                self.places[at as usize].more = true;
                self.places.push(Place::default());
                self.places.len() as u32 - 1
            });
        }
        let p = &mut self.places[at as usize];
        p.keep |= keep;
        for t in to {
            if !p.others.is_empty() {
                p.others.push(NEXT);
            }
            p.others.extend(t);
        }
        Ok(())
    }

    /// Leaves out what several rules say, and the memory that is not needed.
    fn tidy(&mut self) {
        for p in &mut self.places {
            let mut seen = HashSet::new();
            let l: Vec<&[u32]> = p.others.split(|w| *w == NEXT).filter(|o| seen.insert(*o)).collect();
            p.others = l.join(&NEXT).into_boxed_slice().into_vec();
        }
        self.places.shrink_to_fit();
        self.words.shrink_to_fit();
        self.next.shrink_to_fit();
        self.numbers.shrink_to_fit();
    }

    fn number(&self, word: &str) -> Option<u32> {
        self.numbers.get(word).copied()
    }

    /// What stands for the words of a place. Each of them are some words that follow each other.
    fn others<'a>(&'a self, p: &'a Place) -> impl Iterator<Item = Vec<&'a str>> {
        let text = |w: &u32| &*self.words[*w as usize];
        p.others.split(|w| *w == NEXT).map(move |o| o.iter().map(text).collect())
    }

    /// The place of the longest rule that fits the words `at` gives the numbers of, and how many these are.
    fn longest(&self, mut at: impl FnMut(usize) -> Option<u32>) -> Option<(usize, &Place)> {
        let (mut n, mut here, mut found) = (0, 0, None);
        while let Some(next) = at(n).and_then(|w| self.next.get(&(here, w))) {
            (n, here) = (n + 1, *next);
            let p = &self.places[here as usize];
            if !p.others.is_empty() {
                found = Some((n, p));
            }
            if !p.more {
                break;
            }
        }
        found
    }
}

fn terms(text: &str, cut: &dyn Fn(&str) -> Vec<Token>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for t in cut(text).into_iter().filter(|t| t.kind != END) {
        if t.text.is_empty() {
            bail!("term: {text} analyzed to a zero-length token");
        }
        if t.inc != 1 {
            bail!(
                "term: {text} analyzed to a token ({}) with position increment != 1 (got: {})",
                t.text,
                t.inc
            );
        }
        out.push(t.text);
    }
    if out.is_empty() {
        bail!("term: {text} was completely eliminated by analyzer");
    }
    Ok(out)
}

/// The parts of a rule that are not empty. What follows a backslash separates nothing.
fn split(s: &str, by: &str) -> Vec<String> {
    let (mut out, mut part, mut rest) = (Vec::new(), String::new(), s);
    while let Some(c) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix(by) {
            out.push(std::mem::take(&mut part));
            rest = r;
            continue;
        }
        part.push(c);
        rest = &rest[c.len_utf8()..];
        if c == '\\' {
            if let Some(next) = rest.chars().next() {
                part.push(next);
                rest = &rest[next.len_utf8()..];
            }
        }
    }
    out.push(part);
    out.retain(|p| !p.is_empty());
    out
}

fn unescape(s: &str) -> String {
    let (mut out, mut l) = (String::new(), s.chars());
    while let Some(c) = l.next() {
        out.push(if c == '\\' { l.next().unwrap_or(c) } else { c });
    }
    out
}

/// A word that is still to be given: from one node of the graph to another.
struct Edge {
    token: Token,
    from: u32,
    to: u32,
}

/// All ways through the words that come out are right, whatever their number.
pub fn graph(s: Arc<Synonyms>) -> Filter {
    Arc::new(move |l| {
        Box::new(Graph { s: s.clone(), l, ahead: VecDeque::new(), out: VecDeque::new(), at: -1, next: 0 })
    })
}

struct Graph<'a> {
    s: Arc<Synonyms>,
    l: Words<'a>,
    /// Words that were read to see if they belong to a rule. The last can be the end.
    ahead: VecDeque<Token>,
    out: VecDeque<Edge>,
    /// The nodes that the last word came from, and where the next one starts.
    at: i64,
    next: u32,
}

/// The word that is `i` words ahead.
fn peek<'a>(l: &mut Words, ahead: &'a mut VecDeque<Token>, i: usize) -> Option<&'a str> {
    while ahead.len() <= i {
        if ahead.back().is_some_and(|t| t.kind == END) {
            return None;
        }
        ahead.push_back(l.next()?);
    }
    Some(&ahead[i]).filter(|t| t.kind != END).map(|t| &*t.text)
}

impl Iterator for Graph<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if self.out.is_empty() {
            let (l, ahead) = (&mut self.l, &mut self.ahead);
            let s = self.s.clone();
            if let Some((n, p)) = s.longest(|i| s.number(peek(l, ahead, i)?)) {
                self.replace(n, &s, p);
            }
        }
        if let Some(e) = self.out.pop_front() {
            let inc = (i64::from(e.from) - self.at) as u32;
            self.at = e.from.into();
            return Some(Token { inc, len: e.to - e.from, ..e.token });
        }
        let t = self.ahead.pop_front().or_else(|| self.l.next())?;
        if t.kind != END {
            self.at += i64::from(t.inc);
            self.next = (self.at + i64::from(t.len)) as u32;
        }
        Some(t)
    }
}

impl Graph<'_> {
    fn replace(&mut self, n: usize, s: &Synonyms, p: &Place) {
        let was: Vec<Token> = self.ahead.drain(..n).collect();
        let (start, end) = (was[0].start, was[n - 1].end);
        let word = |text: &str| Token {
            text: text.to_string(),
            start,
            end,
            inc: 1,
            len: 1,
            kind: TYPE,
            keyword: false,
        };
        let mut paths: Vec<Vec<Token>> = s.others(p).map(|o| o.into_iter().map(word).collect()).collect();
        if p.keep {
            paths.push(was);
        }
        let from = self.next;
        let to = from + 1 + paths.iter().map(|p| p.len() as u32 - 1).sum::<u32>();
        let mut node = from;
        let mut rest = Vec::new();
        for mut p in paths {
            let more = p.split_off(1);
            let first = p.remove(0);
            if more.is_empty() {
                self.out.push_back(Edge { token: first, from, to });
                continue;
            }
            self.out.push_back(Edge { token: first, from, to: node + 1 });
            let last = more.len() - 1;
            for (i, token) in more.into_iter().enumerate() {
                node += 1;
                rest.push(Edge { token, from: node, to: if i == last { to } else { node + 1 } });
            }
        }
        self.out.extend(rest);
        self.next = to;
    }
}

/// One place of a text: the word that was there, and those that go there as well.
#[derive(Default)]
struct Slot {
    token: Option<Token>,
    start: usize,
    end: usize,
    keep: bool,
    matched: bool,
    /// Each with where it ends, if that is not where the word of the place does, and over how many
    /// places it reaches.
    others: VecDeque<(String, Option<usize>, u32)>,
    /// Whether something was given for this place.
    given: bool,
}

/// The older way, in which the words of several alternatives lie one over the other.
pub fn flat(s: Arc<Synonyms>) -> Filter {
    Arc::new(move |l| {
        Box::new(Flat { s: s.clone(), l, slots: VecDeque::new(), read: 0, skip: 0, end: None, last: (0, 0) })
    })
}

struct Flat<'a> {
    s: Arc<Synonyms>,
    l: Words<'a>,
    slots: VecDeque<Slot>,
    /// How many slots have got the word of their place.
    read: usize,
    /// How many are to be given before the next look for a rule.
    skip: usize,
    end: Option<Token>,
    last: (usize, usize),
}

impl Flat<'_> {
    fn slot(&mut self, i: usize) -> &mut Slot {
        while self.slots.len() <= i {
            self.slots.push_back(Slot::default());
        }
        &mut self.slots[i]
    }

    fn word(&mut self, i: usize) -> Option<&str> {
        while self.read <= i {
            if self.end.is_some() {
                return None;
            }
            let t = self.l.next()?;
            if t.kind == END {
                self.end = Some(t);
                return None;
            }
            self.last = (t.start, t.end);
            let at = self.read;
            let s = self.slot(at);
            (s.start, s.end) = (t.start, t.end);
            s.token = Some(t);
            self.read += 1;
        }
        self.slots[i].token.as_ref().map(|t| &*t.text)
    }

    /// The next one of the others at the first place.
    fn other(&mut self) -> Option<Token> {
        let s = self.slots.front_mut()?;
        let (text, end, len) = s.others.pop_front()?;
        let inc = u32::from(!std::mem::replace(&mut s.given, true));
        Some(Token { text, start: s.start, end: end.unwrap_or(s.end), inc, len, kind: TYPE, keyword: false })
    }

    fn done(&mut self) {
        self.slots.pop_front();
        self.skip = self.skip.saturating_sub(1);
        self.read = self.read.saturating_sub(1);
    }
}

impl Iterator for Flat<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        loop {
            while self.skip > 0 {
                let s = self.slots.front_mut()?;
                let own = s.token.take().filter(|_| s.keep || !s.matched);
                let t = match own {
                    Some(t) => {
                        s.given = true;
                        Some(t)
                    }
                    None => self.other(),
                };
                if self.slots.front().is_none_or(|s| s.others.is_empty()) {
                    self.done();
                }
                if t.is_some() {
                    return t;
                }
            }
            if self.end.is_some() && self.read == 0 {
                if let Some(mut t) = self.other() {
                    (t.start, t.end) = self.last;
                    if self.slots.front().is_some_and(|s| s.others.is_empty()) {
                        self.slots.pop_front();
                    }
                    return Some(t);
                }
                return self.end.take().inspect(|_| self.l = Box::new(std::iter::empty()));
            }
            let s = self.s.clone();
            match s.longest(|i| s.number(self.word(i)?)) {
                Some((n, p)) => {
                    self.skip = n;
                    let end = self.slots[n - 1].end;
                    for o in s.others(p) {
                        let single = o.len() == 1;
                        for (i, w) in o.into_iter().enumerate() {
                            let len = if single && p.keep { n as u32 } else { 1 };
                            self.slot(i).others.push_back((w.to_string(), single.then_some(end), len));
                        }
                    }
                    for s in self.slots.iter_mut().take(n) {
                        s.keep |= p.keep;
                        s.matched = true;
                    }
                }
                None if self.read > 0 => self.skip = 1,
                None if self.end.is_some() => {}
                None => return None,
            }
        }
    }
}

/// Makes a graph of words flat, so that each word starts and ends at a place that the index knows.
pub fn flatten() -> Filter {
    Arc::new(|l| Box::new(Flattened { l: Some(l), out: VecDeque::new() }))
}

struct Flattened<'a> {
    l: Option<Words<'a>>,
    out: VecDeque<Token>,
}

impl Iterator for Flattened<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if let Some(l) = self.l.take() {
            self.out = flattened(l).into();
        }
        self.out.pop_front()
    }
}

/// A place between words as they come in.
#[derive(Default, Clone)]
struct In {
    known: bool,
    tokens: Vec<Token>,
    /// The nearest place that a word from here leads to.
    nearest: usize,
    /// The place it becomes.
    out: Option<usize>,
}

/// A place between words as they go out.
#[derive(Default, Clone)]
struct Out {
    from: Vec<usize>,
    start: Option<usize>,
    end: Option<usize>,
}

fn grow<T: Default + Clone>(l: &mut Vec<T>, i: usize) -> &mut T {
    if i >= l.len() {
        l.resize(i + 1, T::default());
    }
    &mut l[i]
}

/// Finds the place for one that no word leads to.
fn hole(ins: &mut Vec<In>, outs: &mut Vec<Out>, at: usize, start: usize, inc: usize) -> usize {
    let place = match at.checked_sub(inc) {
        Some(before) => match grow(ins, before).clone() {
            b if b.known && !b.tokens.is_empty() && b.nearest < at => {
                ins[b.nearest].out.map_or(outs.len(), |o| o + 1)
            }
            _ => outs.len() - 1,
        },
        None => outs.len(),
    };
    let src = grow(ins, at);
    (src.known, src.out) = (true, Some(place));
    let o = grow(outs, place);
    o.start = Some(o.start.map_or(start, |s| s.max(start)));
    o.from.push(at);
    place
}

fn flattened(l: Words) -> Vec<Token> {
    let first = In { known: true, out: Some(0), ..In::default() };
    let mut ins = vec![first];
    let mut outs = vec![Out { from: vec![0], start: Some(0), end: None }];
    let (mut at, mut last) = (-1i64, None);
    for t in l {
        if t.kind == END {
            last = Some(t);
            break;
        }
        let inc = t.inc as usize;
        at += inc as i64;
        let from = at.max(0) as usize;
        let to = from + t.len.max(1) as usize;
        grow(&mut ins, to);
        let place = match ins[from].out.filter(|_| ins[from].known) {
            None => hole(&mut ins, &mut outs, from, t.start, inc),
            Some(o) => {
                let before = (inc > 1).then(|| from.checked_sub(inc)).flatten();
                let apart = before.is_some_and(|b| {
                    let near = ins[b].out.is_none_or(|p| o as i64 - p as i64 <= 1);
                    near && (ins[b].tokens.is_empty() || ins[b].nearest != from)
                });
                if apart {
                    outs[o].from.retain(|n| *n != from);
                    ins[from].out = None;
                    let end = outs[o].end;
                    let o = hole(&mut ins, &mut outs, from, t.start, inc);
                    outs[o].end = end;
                    o
                } else {
                    outs[o].start = Some(outs[o].start.map_or(t.start, |s| s.max(t.start)));
                    o
                }
            }
        };
        let (end, src) = (t.end, &mut ins[from]);
        src.nearest = if src.tokens.is_empty() { to } else { src.nearest.min(to) };
        src.tokens.push(t);
        let next = place + 1;
        let was = ins[to].out;
        ins[to].known = true;
        if was.is_none_or(|w| next > w) {
            if let Some(w) = was {
                outs[w].from.retain(|n| *n != to);
            }
            grow(&mut outs, next).from.push(to);
            ins[to].out = Some(next);
        }
        let o = &mut outs[ins[to].out.unwrap_or(next)];
        o.end = Some(o.end.map_or(end, |e| e.min(end)));
    }
    let (mut result, mut place, mut start) = (Vec::new(), -1i64, 0);
    for (i, o) in outs.iter().enumerate() {
        for from in &o.from {
            for t in std::mem::take(&mut ins[*from].tokens) {
                let to = ins[from + t.len.max(1) as usize].out.unwrap_or(i + 1);
                start = o.start.unwrap_or(0).max(start);
                let end = outs[to].end.unwrap_or(t.end).max(start);
                let inc = (i as i64 - place) as u32;
                place = i as i64;
                result.push(Token { inc, len: (to - i.min(to)).max(1) as u32, start, end, ..t });
            }
        }
    }
    result.extend(last);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cut(s: &str) -> Vec<Token> {
        let word = |w: &str| Token { text: w.into(), inc: 1, len: 1, ..Token::default() };
        s.split_whitespace().map(|w| Token { kind: "word", ..word(w) }).collect()
    }

    fn parse(rules: &[&str], expand: bool) -> Result<Synonyms> {
        let l: Vec<String> = rules.iter().map(|r| r.to_string()).collect();
        Synonyms::parse(&l, &Style { wordnet: false, expand, lenient: true }, &cut)
    }

    /// What stands for the beginning of a text, how many words it is for, and whether they stay.
    fn of(s: &Synonyms, text: &str) -> Option<(usize, String, bool)> {
        let l: Vec<&str> = text.split(' ').collect();
        let (n, p) = s.longest(|i| s.number(l.get(i)?))?;
        Some((n, s.others(p).map(|o| o.join(" ")).collect::<Vec<_>>().join("|"), p.keep))
    }

    #[test]
    fn rules_as_a_tree() {
        let s = parse(&["a b c, x", "a, y", "a => z z", "x, a b c, y", "q, q", "a b d => a"], true).unwrap();
        let want = |n, l: &str, keep| Some((n, l.to_string(), keep));
        assert_eq!(of(&s, "a b c d"), want(3, "x|y", true));
        // The longest one that is complete.
        assert_eq!(of(&s, "a b x"), want(1, "y|z z", true));
        assert_eq!(of(&s, "a b d"), want(3, "a", false));
        assert_eq!(of(&s, "x"), want(1, "a b c|y", true));
        assert_eq!(of(&s, "q"), want(1, "q", true));
        assert_eq!((of(&s, "b c"), of(&s, "z z"), of(&s, "new")), (None, None, None));
        let s = parse(&["a, b b, c"], false).unwrap();
        assert_eq!(of(&s, "a"), want(1, "a", false));
        assert_eq!(of(&s, "b b"), want(2, "a", false));
        // There is nothing that they could become.
        assert!(of(&parse(&[" , a, b"], false).unwrap(), "a").is_none());
        assert_eq!(of(&parse(&[" , a, b"], true).unwrap(), "a"), want(1, "b", true));
        assert!(of(&parse(&[], true).unwrap(), "a").is_none());
    }

    /// Nobody can keep the server busy with a few long rules.
    #[test]
    fn many_words_in_a_rule() {
        let list = |n: usize| (0..n).map(|i| format!("w{i}")).collect::<Vec<_>>().join(", ");
        let s = parse(&[&list(1500)], true).unwrap();
        assert_eq!(of(&s, "w7").unwrap().1.split('|').count(), 1499);
        let e = parse(&[&list(50_000)], true).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("too many words that stand for each other"), "{e}");
        assert!(parse(&[&list(50_000)], false).is_ok());
        let long = "a ".repeat(200_000);
        let s = parse(&[&format!("b, {long}")], true).unwrap();
        assert_eq!(of(&s, long.trim()).map(|x| x.0), Some(200_000));
        let many: Vec<String> = (0..20_000).map(|i| format!("same, w{i}, same")).collect();
        let s = parse(&many.iter().map(|s| &**s).collect::<Vec<_>>(), true).unwrap();
        assert_eq!(of(&s, "same").unwrap().1.split('|').count(), 20_001);
    }
}
