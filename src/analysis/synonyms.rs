//! Words that stand for others. Follows the two filters for it in Apache Lucene.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use anyhow::{bail, Context, Result};

use super::filters::Filter;
use super::{Token, Words, END};

const TYPE: &str = "SYNONYM";

/// What stands for some words that follow each other.
#[derive(Default, Debug)]
struct Entry {
    others: Vec<Vec<String>>,
    /// Whether the words themselves stay.
    keep: bool,
}

#[derive(Default, Debug)]
pub struct Synonyms {
    entries: HashMap<Vec<String>, Entry>,
    /// The beginnings of those of several words.
    starts: HashSet<Vec<String>>,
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
        let mut s = Synonyms::default();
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
                    s.group(&std::mem::take(&mut set), style.expand);
                    last = id;
                }
                let (Some(a), Some(b)) = (line.find('\''), line.rfind('\'')) else { bail!(at()) };
                set.push(words(&line.get(a + 1..b).unwrap_or_default().replace("''", "'")).with_context(at)?);
            }
            s.group(&set, style.expand);
        } else {
            for (i, line) in rules.iter().flat_map(|r| r.lines()).enumerate() {
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let at = || format!("Invalid synonym rule at line {}", i + 1);
                match &split(line, "=>")[..] {
                    [_] => s.group(&all(split(line, ",")).with_context(at)?, style.expand),
                    [from, to] => {
                        let from = all(split(from, ",")).with_context(at)?;
                        let to = all(split(to, ",")).with_context(at)?;
                        for f in from.iter().flatten() {
                            to.iter().flatten().for_each(|t| s.add(f, t, false));
                        }
                    }
                    [] => {}
                    _ => bail!("{}: more than one explicit mapping specified on the same line", at()),
                }
            }
        }
        Ok(s)
    }

    /// Words that all mean the same.
    fn group(&mut self, l: &[Option<Vec<String>>], expand: bool) {
        if !expand {
            if let Some(Some(first)) = l.first() {
                l.iter().flatten().for_each(|w| self.add(w, first, false));
            }
            return;
        }
        for (i, a) in l.iter().enumerate() {
            for (j, b) in l.iter().enumerate() {
                if let (true, Some(a), Some(b)) = (i != j, a, b) {
                    self.add(a, b, true);
                }
            }
        }
    }

    fn add(&mut self, from: &[String], to: &[String], keep: bool) {
        for n in 1..from.len() {
            self.starts.insert(from[..n].to_vec());
        }
        let e = self.entries.entry(from.to_vec()).or_default();
        e.keep |= keep;
        if !e.others.iter().any(|o| o == to) {
            e.others.push(to.to_vec());
        }
    }

    /// The longest entry that fits the words `at` gives, and of how many it is.
    fn longest(&self, mut at: impl FnMut(usize) -> Option<String>) -> Option<(usize, &Entry)> {
        let (mut words, mut found) = (Vec::new(), None);
        loop {
            words.push(at(words.len())?);
            if let Some(e) = self.entries.get(&words) {
                found = Some((words.len(), e));
            }
            if !self.starts.contains(&words) {
                return found;
            }
            if let (Some(f), None) = (found, at(words.len())) {
                return Some(f);
            }
        }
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

/// The text of the word that is `i` words ahead.
fn peek(l: &mut Words, ahead: &mut VecDeque<Token>, i: usize) -> Option<String> {
    while ahead.len() <= i {
        if ahead.back().is_some_and(|t| t.kind == END) {
            return None;
        }
        ahead.push_back(l.next()?);
    }
    Some(&ahead[i]).filter(|t| t.kind != END).map(|t| t.text.clone())
}

impl Iterator for Graph<'_> {
    type Item = Token;

    fn next(&mut self) -> Option<Token> {
        if self.out.is_empty() {
            let (l, ahead) = (&mut self.l, &mut self.ahead);
            let s = self.s.clone();
            if let Some((n, e)) = s.longest(|i| peek(l, ahead, i)) {
                self.replace(n, e);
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
    fn replace(&mut self, n: usize, e: &Entry) {
        let was: Vec<Token> = self.ahead.drain(..n).collect();
        let (start, end) = (was[0].start, was[n - 1].end);
        let word = |text: &String| Token {
            text: text.clone(),
            start,
            end,
            inc: 1,
            len: 1,
            kind: TYPE,
            keyword: false,
        };
        let mut paths: Vec<Vec<Token>> = e.others.iter().map(|o| o.iter().map(word).collect()).collect();
        if e.keep {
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

    fn word(&mut self, i: usize) -> Option<String> {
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
        self.slots[i].token.as_ref().map(|t| t.text.clone())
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
            match s.longest(|i| self.word(i)) {
                Some((n, e)) => {
                    self.skip = n;
                    let end = self.slots[n - 1].end;
                    for o in &e.others {
                        let single = o.len() == 1;
                        for (i, w) in o.iter().enumerate() {
                            let len = if single && e.keep { n as u32 } else { 1 };
                            self.slot(i).others.push_back((w.clone(), single.then_some(end), len));
                        }
                    }
                    for s in self.slots.iter_mut().take(n) {
                        s.keep |= e.keep;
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
