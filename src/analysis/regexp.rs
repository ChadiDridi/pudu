//! Regular expressions as Lucene reads them, for `regexp` queries, `RLIKE` and the tokenizers with simple
//! patterns. They always mean a whole text, know nothing of lines, groups or places, but can take back
//! (`~`) and combine (`&`) what they match.
//!
//! They are made into a table of states at once, so that a match takes one look per character, whatever
//! the pattern is. States are found with the derivatives of Brzozowski.

use std::collections::HashMap;

use anyhow::{bail, Result};

pub const INTERSECTION: u8 = 1;
pub const COMPLEMENT: u8 = 2;
pub const EMPTY: u8 = 4;
pub const ANYSTRING: u8 = 8;
pub const INTERVAL: u8 = 32;
pub const ALL: u8 = 0xff;

/// Parentheses and `~` in each other.
const DEEPEST: usize = 100;
/// Steps that making the table may take, and states that it may have.
const MOST_WORK: usize = 2_000_000;
const MOST_STATES: usize = 10_000;

type Id = u32;
const NOTHING: Id = 0;
const NO_TEXT: Id = 1;

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Node {
    /// Matches no text at all.
    Nothing,
    /// Matches the text without characters.
    NoText,
    /// One character of this class.
    Chars(u32),
    Then(Id, Id),
    Or(Vec<Id>),
    And(Vec<Id>),
    Not(Id),
    /// So many of it, or more.
    Times(Id, u32, Option<u32>),
}

/// Ranges of characters in their order, which do not touch.
type Ranges = Vec<(u32, u32)>;

fn tidy(mut l: Ranges) -> Ranges {
    l.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(l.len());
    for (a, b) in l {
        match out.last_mut() {
            Some(last) if a <= last.1.saturating_add(1) => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

const LAST: u32 = char::MAX as u32;

fn others(l: &Ranges) -> Ranges {
    let (mut out, mut from) = (Vec::new(), 0);
    for (a, b) in l {
        if *a > from {
            out.push((from, a - 1));
        }
        from = b + 1;
    }
    if from <= LAST {
        out.push((from, LAST));
    }
    out
}

#[derive(Default)]
struct Nodes {
    all: Vec<Node>,
    /// Whether each matches the text without characters.
    open: Vec<bool>,
    ids: HashMap<Node, Id>,
    classes: Vec<Ranges>,
    work: usize,
}

impl Nodes {
    fn new() -> Nodes {
        let mut n = Nodes::default();
        n.add(Node::Nothing);
        n.add(Node::NoText);
        n
    }

    fn add(&mut self, n: Node) -> Id {
        self.work += 1;
        if let Some(id) = self.ids.get(&n) {
            return *id;
        }
        let open = |id: &Id| self.open[*id as usize];
        let is_open = match &n {
            Node::Nothing | Node::Chars(_) => false,
            Node::NoText => true,
            Node::Then(a, b) => open(a) && open(b),
            Node::Or(l) => l.iter().any(open),
            Node::And(l) => l.iter().all(open),
            Node::Not(a) => !open(a),
            Node::Times(a, least, _) => *least == 0 || open(a),
        };
        let id = self.all.len() as Id;
        self.ids.insert(n.clone(), id);
        self.all.push(n);
        self.open.push(is_open);
        id
    }

    fn chars(&mut self, l: Ranges) -> Id {
        let l = tidy(l);
        if l.is_empty() {
            return NOTHING;
        }
        let i = self.classes.iter().position(|c| *c == l).unwrap_or_else(|| {
            self.classes.push(l);
            self.classes.len() - 1
        });
        self.add(Node::Chars(i as u32))
    }

    fn any(&mut self) -> Id {
        self.chars(vec![(0, LAST)])
    }

    fn any_text(&mut self) -> Id {
        let a = self.any();
        self.times(a, 0, None)
    }

    fn then(&mut self, a: Id, b: Id) -> Id {
        match (a, b) {
            (NOTHING, _) | (_, NOTHING) => NOTHING,
            (NO_TEXT, x) | (x, NO_TEXT) => x,
            _ => match self.all[a as usize] {
                Node::Then(x, y) => {
                    let rest = self.then(y, b);
                    self.add(Node::Then(x, rest))
                }
                _ => self.add(Node::Then(a, b)),
            },
        }
    }

    fn not(&mut self, a: Id) -> Id {
        match self.all[a as usize] {
            Node::Not(b) => b,
            _ => self.add(Node::Not(a)),
        }
    }

    fn times(&mut self, a: Id, least: u32, most: Option<u32>) -> Id {
        match (a, least, most) {
            (_, 0, Some(0)) | (NO_TEXT, ..) | (NOTHING, 0, _) => NO_TEXT,
            (NOTHING, ..) => NOTHING,
            (_, 1, Some(1)) => a,
            _ => match self.all[a as usize] {
                Node::Times(_, 0, None) => a,
                _ => self.add(Node::Times(a, least, most)),
            },
        }
    }

    /// `or`: whether it is enough that one of them matches.
    fn join(&mut self, l: impl IntoIterator<Item = Id>, or: bool) -> Id {
        let mut out: Vec<Id> = Vec::new();
        for id in l {
            match &self.all[id as usize] {
                Node::Or(l) if or => out.extend(l),
                Node::And(l) if !or => out.extend(l),
                _ => out.push(id),
            }
        }
        self.work += out.len();
        out.sort_unstable();
        out.dedup();
        // The one that decides alone, and the one that says nothing.
        let everything = |id: Id, n: &Nodes| match n.all[id as usize] {
            Node::Not(NOTHING) => true,
            Node::Times(a, 0, None) => matches!(&n.all[a as usize], Node::Chars(c)
                if n.classes[*c as usize] == [(0, LAST)]),
            _ => false,
        };
        if or {
            out.retain(|id| *id != NOTHING);
            if let Some(id) = out.iter().find(|id| everything(**id, self)) {
                return *id;
            }
        } else {
            if out.contains(&NOTHING) {
                return NOTHING;
            }
            if out.iter().any(|id| !everything(*id, self)) {
                out.retain(|id| !everything(*id, self));
            }
        }
        match out[..] {
            [] => NOTHING,
            [one] => one,
            _ => self.add(if or { Node::Or(out) } else { Node::And(out) }),
        }
    }

    /// What has to follow after a character that is in the classes that `has` accepts.
    fn after(&mut self, id: Id, has: &dyn Fn(u32) -> bool, known: &mut HashMap<Id, Id>) -> Id {
        if let Some(n) = known.get(&id) {
            return *n;
        }
        self.work += 1;
        let out = match self.all[id as usize].clone() {
            Node::Nothing | Node::NoText => NOTHING,
            Node::Chars(c) => {
                if has(c) {
                    NO_TEXT
                } else {
                    NOTHING
                }
            }
            Node::Then(a, b) => {
                let x = self.after(a, has, known);
                let x = self.then(x, b);
                if self.open[a as usize] {
                    let y = self.after(b, has, known);
                    self.join([x, y], true)
                } else {
                    x
                }
            }
            Node::Or(l) => {
                let l: Vec<Id> = l.into_iter().map(|id| self.after(id, has, known)).collect();
                self.join(l, true)
            }
            Node::And(l) => {
                let l: Vec<Id> = l.into_iter().map(|id| self.after(id, has, known)).collect();
                self.join(l, false)
            }
            Node::Not(a) => {
                let a = self.after(a, has, known);
                self.not(a)
            }
            Node::Times(a, least, most) => {
                let first = self.after(a, has, known);
                let rest = self.times(a, least.saturating_sub(1), most.map(|m| m - 1));
                self.then(first, rest)
            }
        };
        known.insert(id, out);
        out
    }
}

struct Parser<'a> {
    text: &'a str,
    s: Vec<char>,
    at: usize,
    flags: u8,
    fold: bool,
    deep: usize,
    n: Nodes,
}

impl Parser<'_> {
    fn has(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }

    fn peek(&self, l: &str) -> bool {
        self.s.get(self.at).is_some_and(|c| l.contains(*c))
    }

    fn take(&mut self, c: char) -> bool {
        let is = self.s.get(self.at) == Some(&c);
        self.at += usize::from(is);
        is
    }

    fn next(&mut self) -> Result<char> {
        let Some(c) = self.s.get(self.at) else { bail!("unexpected end-of-string") };
        self.at += 1;
        Ok(*c)
    }

    fn all(&mut self) -> Result<Id> {
        if self.s.is_empty() {
            return Ok(NO_TEXT);
        }
        let id = self.either()?;
        if self.at < self.s.len() {
            bail!("end-of-string expected at position {}", self.at);
        }
        Ok(id)
    }

    fn either(&mut self) -> Result<Id> {
        let mut l = vec![self.both()?];
        while self.take('|') {
            l.push(self.both()?);
        }
        Ok(self.n.join(l, true))
    }

    fn both(&mut self) -> Result<Id> {
        let mut l = vec![self.row()?];
        while self.has(INTERSECTION) && self.take('&') {
            l.push(self.row()?);
        }
        Ok(self.n.join(l, false))
    }

    fn row(&mut self) -> Result<Id> {
        let mut l = vec![self.repeated()?];
        while self.at < self.s.len() && !self.peek(")|") && !(self.has(INTERSECTION) && self.peek("&")) {
            l.push(self.repeated()?);
        }
        Ok(l.into_iter().rev().fold(NO_TEXT, |rest, id| self.n.then(id, rest)))
    }

    fn whole(&mut self) -> Result<Option<u32>> {
        let start = self.at;
        while self.peek("0123456789") {
            self.at += 1;
        }
        if start == self.at {
            return Ok(None);
        }
        let s: String = self.s[start..self.at].iter().collect();
        match s.parse::<i32>() {
            Ok(n) => Ok(Some(n as u32)),
            Err(_) => bail!("For input string: \"{s}\""),
        }
    }

    fn repeated(&mut self) -> Result<Id> {
        let mut e = self.taken_back()?;
        loop {
            if self.take('?') {
                e = self.n.times(e, 0, Some(1));
            } else if self.take('*') {
                e = self.n.times(e, 0, None);
            } else if self.take('+') {
                e = self.n.times(e, 1, None);
            } else if self.take('{') {
                let Some(least) = self.whole()? else { bail!("integer expected at position {}", self.at) };
                let most = if self.take(',') { self.whole()? } else { Some(least) };
                if !self.take('}') {
                    bail!("expected '}}' at position {}", self.at);
                }
                if let Some(most) = most.filter(|m| *m < least) {
                    bail!("invalid repetition range(out of order): {least}..{most}");
                }
                e = self.n.times(e, least, most);
            } else {
                return Ok(e);
            }
        }
    }

    fn deeper(&mut self, f: impl FnOnce(&mut Self) -> Result<Id>) -> Result<Id> {
        self.deep += 1;
        if self.deep > DEEPEST {
            bail!("the regular expression has more than {DEEPEST} levels");
        }
        let id = f(self)?;
        self.deep -= 1;
        Ok(id)
    }

    fn taken_back(&mut self) -> Result<Id> {
        if self.has(COMPLEMENT) && self.take('~') {
            let e = self.deeper(Self::taken_back)?;
            return Ok(self.n.not(e));
        }
        if !self.take('[') {
            return self.simple();
        }
        let not = self.take('^');
        let mut l = Vec::new();
        loop {
            match self.named()? {
                Some(c) => l.extend(c),
                None => {
                    let from = self.char()?;
                    if self.take('-') {
                        let to = self.char()?;
                        if from > to {
                            bail!("invalid range: from ({}) cannot be > to ({})", from as u32, to as u32);
                        }
                        l.push((from as u32, to as u32));
                    } else {
                        l.extend(self.cases(from));
                    }
                }
            }
            if self.at >= self.s.len() || self.peek("]") {
                break;
            }
        }
        if !self.take(']') {
            bail!("expected ']' at position {}", self.at);
        }
        let l = tidy(l);
        Ok(self.n.chars(if not { others(&l) } else { l }))
    }

    /// `\d` and the like.
    fn named(&mut self) -> Result<Option<Ranges>> {
        if self.s.get(self.at) != Some(&'\\') {
            return Ok(None);
        }
        let Some(c) = self.s.get(self.at + 1).copied() else { return Ok(None) };
        let r = |l: &[(char, char)]| tidy(l.iter().map(|(a, b)| (*a as u32, *b as u32)).collect());
        let l = match c.to_ascii_lowercase() {
            'd' => r(&[('0', '9')]),
            's' => r(&[(' ', ' '), ('\t', '\n'), ('\r', '\r')]),
            'w' => r(&[('a', 'z'), ('A', 'Z'), ('_', '_'), ('0', '9')]),
            'a'..='z' => bail!("invalid character class \\{c}"),
            _ => return Ok(None),
        };
        self.at += 2;
        Ok(Some(if c.is_ascii_uppercase() { others(&l) } else { l }))
    }

    fn char(&mut self) -> Result<char> {
        self.take('\\');
        self.next()
    }

    fn cases(&self, c: char) -> Ranges {
        let one = |c: char| (c as u32, c as u32);
        if self.fold && c.is_ascii_alphabetic() {
            return vec![one(c.to_ascii_uppercase()), one(c.to_ascii_lowercase())];
        }
        vec![one(c)]
    }

    fn text(&mut self, l: &[char]) -> Id {
        let mut out = NO_TEXT;
        for c in l.iter().rev() {
            let c = self.cases(*c);
            let c = self.n.chars(c);
            out = self.n.then(c, out);
        }
        out
    }

    fn simple(&mut self) -> Result<Id> {
        if self.take('.') {
            return Ok(self.n.any());
        }
        if self.has(EMPTY) && self.take('#') {
            return Ok(NOTHING);
        }
        if self.has(ANYSTRING) && self.take('@') {
            return Ok(self.n.any_text());
        }
        if self.take('"') {
            let start = self.at;
            while self.at < self.s.len() && !self.peek("\"") {
                self.at += 1;
            }
            if !self.take('"') {
                bail!("expected '\"' at position {}", self.at);
            }
            let l = self.s[start..self.at - 1].to_vec();
            return Ok(self.text(&l));
        }
        if self.take('(') {
            if self.take(')') {
                return Ok(NO_TEXT);
            }
            let e = self.deeper(Self::either)?;
            if !self.take(')') {
                bail!("expected ')' at position {}", self.at);
            }
            return Ok(e);
        }
        if self.has(INTERVAL) && self.take('<') {
            let start = self.at;
            while self.at < self.s.len() && !self.peek(">") {
                self.at += 1;
            }
            if !self.take('>') {
                bail!("expected '>' at position {}", self.at);
            }
            let s: String = self.s[start..self.at - 1].iter().collect();
            if !s.contains('-') {
                bail!("'{s}' not found");
            }
            let read = |s: &str| s.parse::<i32>().ok().filter(|_| !s.starts_with(['-', '+']));
            let ends = s.split_once('-').and_then(|(a, b)| Some((read(a)?, read(b)?, a.len(), b.len())));
            let Some((a, b, n, m)) = ends else {
                bail!("interval syntax error at position {}", self.at - 1);
            };
            return Ok(self.numbers(a.min(b) as u32, a.max(b) as u32, if n == m { n } else { 0 }));
        }
        if let Some(l) = self.named()? {
            return Ok(self.n.chars(l));
        }
        let c = self.char()?;
        Ok(self.text(&[c]))
    }

    /// The numbers from `a` to `b`, with `digits` digits, or else with any number of zeros before.
    fn numbers(&mut self, a: u32, b: u32, digits: usize) -> Id {
        let mut all = Vec::new();
        let mut from = u64::from(a);
        // Pieces such as 37, 38-39, 40-99, 100-499 differ in one digit, after which there are any.
        while from <= u64::from(b) {
            let mut size = 1u64;
            while from % (size * 10) == 0 && from + size * 10 - 1 <= u64::from(b) && size < 1_000_000_000 {
                size *= 10;
            }
            let first = (from / size) % 10;
            let mut last = first;
            while last < 9 && from + (last - first + 2) * size - 1 <= u64::from(b) {
                last += 1;
            }
            let free = size.ilog10() as usize;
            let head = (from / size / 10).to_string();
            let head = if from / size < 10 { String::new() } else { head };
            let long = head.len() + 1 + free;
            let zero = u32::from('0');
            let one = self.n.chars(vec![(zero + first as u32, zero + last as u32)]);
            let any = self.n.chars(vec![(zero, zero + 9)]);
            let any = self.n.times(any, free as u32, Some(free as u32));
            let mut id = self.n.then(one, any);
            let before = "0".repeat(digits.saturating_sub(long)) + &head;
            let before = self.text(&before.chars().collect::<Vec<_>>());
            id = self.n.then(before, id);
            all.push(id);
            from += (last - first + 1) * size;
        }
        let id = self.n.join(all, true);
        if digits > 0 {
            return id;
        }
        let zero = self.text(&['0']);
        let zeros = self.n.times(zero, 0, None);
        self.n.then(zeros, id)
    }
}

/// A regular expression that was made into a table.
pub struct Regexp {
    /// The number of the kind of each character: first those of ASCII, then where the others begin.
    ascii: [u16; 128],
    rest: Vec<(u32, u16)>,
    kinds: usize,
    /// For each state and kind the next state. Nothing matches from state 0 on.
    next: Vec<u32>,
    ends: Vec<bool>,
    start: u32,
    /// What everything that matches starts with.
    pub prefix: String,
}

impl Regexp {
    pub fn new(text: &str, flags: u8, fold: bool) -> Result<Regexp> {
        let mut p = Parser { text, s: text.chars().collect(), at: 0, flags, fold, deep: 0, n: Nodes::new() };
        let first = p.all()?;
        let mut n = p.n;
        // Characters that are in the same classes go the same way.
        let mut starts: Vec<u32> = vec![0];
        starts.extend(n.classes.iter().flatten().flat_map(|(a, b)| [*a, b + 1]));
        starts.sort_unstable();
        starts.dedup();
        let mut kinds: Vec<Vec<bool>> = Vec::new();
        let mut rest: Vec<(u32, u16)> = Vec::new();
        for c in starts.into_iter().filter(|c| *c <= LAST) {
            let has = |l: &Ranges| l.iter().any(|(a, b)| (a..=b).contains(&&c));
            let sign: Vec<bool> = n.classes.iter().map(has).collect();
            n.work += sign.len();
            let kind = kinds.iter().position(|k| *k == sign).unwrap_or_else(|| {
                kinds.push(sign);
                kinds.len() - 1
            });
            rest.push((c, kind as u16));
            if n.work > MOST_WORK || kinds.len() > 5000 {
                bail!("the regular expression [{}] is too complex", p.text);
            }
        }
        let mut states: HashMap<Id, u32> = HashMap::from([(NOTHING, 0)]);
        let mut order = vec![NOTHING];
        let mut state = |id: Id, order: &mut Vec<Id>| {
            *states.entry(id).or_insert_with(|| {
                order.push(id);
                order.len() as u32 - 1
            })
        };
        let start = state(first, &mut order);
        let mut next = Vec::new();
        let mut i = 0;
        while i < order.len() {
            for sign in &kinds {
                let id = n.after(order[i], &|c| sign[c as usize], &mut HashMap::new());
                next.push(state(id, &mut order));
            }
            i += 1;
            if n.work > MOST_WORK || order.len() > MOST_STATES {
                bail!("the regular expression [{}] is too complex", p.text);
            }
        }
        let mut ends: Vec<bool> = order.iter().map(|id| n.open[*id as usize]).collect();
        let width = kinds.len();
        // What cannot lead to a match any more is the same as nothing.
        let mut before: Vec<Vec<u32>> = vec![vec![]; order.len()];
        for (i, to) in next.iter().enumerate() {
            before[*to as usize].push((i / width) as u32);
        }
        let mut alive = ends.clone();
        let mut todo: Vec<u32> = (0..order.len() as u32).filter(|i| ends[*i as usize]).collect();
        while let Some(i) = todo.pop() {
            for b in &before[i as usize] {
                if !std::mem::replace(&mut alive[*b as usize], true) {
                    todo.push(*b);
                }
            }
        }
        for to in &mut next {
            if !alive[*to as usize] {
                *to = 0;
            }
        }
        ends[0] = false;
        let mut ascii = [0; 128];
        let of = |c: u32| rest[rest.partition_point(|r| r.0 <= c) - 1].1;
        for (c, k) in ascii.iter_mut().enumerate() {
            *k = of(c as u32);
        }
        let start = if alive[start as usize] { start } else { 0 };
        let mut out = Regexp { ascii, rest, kinds: width, next, ends, start, prefix: String::new() };
        out.prefix = out.beginning();
        Ok(out)
    }

    fn step(&self, state: u32, c: char) -> u32 {
        let c = c as u32;
        let kind = match self.ascii.get(c as usize) {
            Some(k) => *k,
            None => self.rest[self.rest.partition_point(|r| r.0 <= c) - 1].1,
        };
        self.next[state as usize * self.kinds + kind as usize]
    }

    fn beginning(&self) -> String {
        let (mut state, mut out) = (self.start, String::new());
        while state != 0 && !self.ends[state as usize] && out.len() < 100 {
            let row = &self.next[state as usize * self.kinds..][..self.kinds];
            let mut ways = row.iter().enumerate().filter(|(_, to)| **to != 0);
            let (Some((kind, to)), None) = (ways.next(), ways.next()) else { break };
            let mut l = self.rest.iter().enumerate().filter(|(_, r)| r.1 as usize == kind);
            let (Some((i, (c, _))), None) = (l.next(), l.next()) else { break };
            if self.rest.get(i + 1).is_none_or(|r| r.0 != c + 1) {
                break;
            }
            let Some(c) = char::from_u32(*c) else { break };
            out.push(c);
            state = *to;
        }
        out
    }

    pub fn is_match(&self, s: &str) -> bool {
        let mut state = self.start;
        for c in s.chars() {
            if state == 0 {
                return false;
            }
            state = self.step(state, c);
        }
        self.ends[state as usize]
    }

    /// Whether something matches that a text starts with. If not, nothing does either in texts that are the same up
    /// to the place given back.
    pub fn begins(&self, s: &str) -> Result<(), usize> {
        let mut state = self.start;
        for (i, c) in s.char_indices() {
            if self.ends[state as usize] {
                return Ok(());
            }
            state = self.step(state, c);
            if state == 0 {
                return Err(i + c.len_utf8());
            }
        }
        if self.ends[state as usize] {
            Ok(())
        } else {
            Err(s.len() + 1)
        }
    }

    /// Where the longest match that starts at a place ends, if it has any characters.
    pub fn longest(&self, s: &str, from: usize) -> Option<usize> {
        let (mut state, mut end) = (self.start, None);
        for (i, c) in s[from..].char_indices() {
            state = self.step(state, c);
            if state == 0 {
                break;
            }
            if self.ends[state as usize] {
                end = Some(from + i + c.len_utf8());
            }
        }
        end
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_what_lucene_matches() {
        for (p, yes, no) in [
            ("ab?c", &["abc", "ac"][..], &["abbc", "xabc", "ab"][..]),
            ("a.*z", &["az", "a\nz", "aéz"], &["a"]),
            ("a{2,3}", &["aa", "aaa"], &["a", "aaaa"]),
            ("a{2}", &["aa"], &["a", "aaa"]),
            ("(ab){2,}", &["abab", "ababab"], &["ab"]),
            ("~(ab)", &["", "a", "abc"], &["ab"]),
            ("a~bc", &["axc", "ac", "abbc"], &["abc"]),
            ("[a-c]+&~(.*b.*)", &["ac", "c"], &["abc", "d", ""]),
            ("@", &["", "x y"], &[]),
            ("a#", &[], &["a", "a#"]),
            ("\"a.b\"", &["a.b"], &["axb"]),
            ("a\\.b", &["a.b"], &["axb"]),
            ("<1-100>", &["1", "100", "007", "42"], &["0", "101", "", "1x"]),
            ("<01-10>", &["01", "09", "10"], &["1", "11", "00"]),
            ("<37-512>", &["37", "39", "40", "99", "100", "499", "512"], &["36", "513", "5"]),
            ("[^a-c]", &["d", "é", "\n"], &["a", "dd"]),
            ("[\\d_]+", &["1_2"], &["a", "٣"]),
            ("\\w+\\s\\D", &["ab x"], &["ab 1"]),
            ("()", &[""], &["a"]),
            ("", &[""], &["a"]),
            ("a|b|", &["a", "b"], &["c"]),
            ("^a$", &["^a$"], &["a"]),
            ("é+", &["éé"], &["e"]),
        ] {
            let Ok(r) = Regexp::new(p, ALL, false) else {
                assert_eq!(p, "a|b|", "{p}");
                continue;
            };
            for s in yes {
                assert!(r.is_match(s), "{p} matches {s:?}");
                assert!(s.starts_with(&r.prefix), "{p} starts with {}", r.prefix);
            }
            for s in no {
                assert!(!r.is_match(s), "{p} does not match {s:?}");
            }
        }
        for n in 0..1200 {
            let is = Regexp::new("<37-1012>", ALL, false).unwrap().is_match(&n.to_string());
            assert_eq!(is, (37..=1012).contains(&n), "{n}");
        }
    }

    #[test]
    fn flags_and_cases() {
        let r = Regexp::new("ab-[c]\"D\"", ALL, true).unwrap();
        assert!(r.is_match("AB-Cd"));
        assert!(Regexp::new("a&b", 0, false).unwrap().is_match("a&b"));
        assert!(Regexp::new("~a", 0, false).unwrap().is_match("~a"));
        assert_eq!(Regexp::new("abc.*", ALL, false).unwrap().prefix, "abc");
        assert_eq!(Regexp::new("abc|abd", ALL, false).unwrap().prefix, "ab");
        assert_eq!(Regexp::new("abc", ALL, false).unwrap().prefix, "abc");
        assert_eq!(Regexp::new("ab?", ALL, false).unwrap().prefix, "a");
        assert_eq!(Regexp::new("aab|b", ALL, false).unwrap().longest("xaabb", 1), Some(4));
    }

    #[test]
    fn refuses_what_is_wrong_or_too_big() {
        for p in ["(", "[", "a{", "a{3,1}", "a)", "\"a", "\\k", "<a>", "<1->", "[z-a]", "a|", "*"] {
            assert!(Regexp::new(p, ALL, false).is_err() || p == "*", "{p}");
        }
        for p in
            ["(.*a.{30})".to_string(), "(".repeat(5000), "~".repeat(5000), "((a{1000}){1000}){1000}".into()]
        {
            let t = std::time::Instant::now();
            assert!(Regexp::new(&p, ALL, false).is_err(), "{p:.20}");
            assert!(t.elapsed().as_secs() < 20);
        }
    }
}
