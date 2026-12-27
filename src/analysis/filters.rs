//! What happens to words after a text was cut: each filter takes a stream of them and gives another.
//! The behaviour is that of the filters of Apache Lucene with the same names.

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, LazyLock};

use super::java::Regex;

use super::tokenizers::{is_digit, units, Class};
use super::{Replacement, Token, Words, END};

pub type Filter = Arc<dyn for<'a> Fn(Words<'a>) -> Words<'a> + Send + Sync>;

/// Changes words one by one.
pub fn each(f: impl Fn(&mut Token) + Send + Sync + 'static) -> Filter {
    let f = Arc::new(f);
    Arc::new(move |l| {
        let f = f.clone();
        Box::new(l.map(move |mut t| {
            if t.kind != END {
                f(&mut t);
            }
            t
        }))
    })
}

/// Gives words another text.
pub fn text(f: impl Fn(&str) -> String + Send + Sync + 'static) -> Filter {
    each(move |t| t.text = f(&t.text))
}

/// Leaves out some words. The places where they were stay.
pub fn keep(f: impl Fn(&Token) -> bool + Send + Sync + 'static) -> Filter {
    let f = Arc::new(f);
    Arc::new(move |l| {
        let (f, mut gone) = (f.clone(), 0);
        Box::new(l.filter_map(move |mut t| {
            if t.kind != END && !f(&t) {
                gone += t.inc;
                return None;
            }
            t.inc += std::mem::take(&mut gone);
            Some(t)
        }))
    })
}

/// Leaves out some words, but not the last one if nothing comes after it in the text: whoever types
/// it may not be ready.
pub fn keep_last(f: impl Fn(&Token) -> bool + Send + Sync + 'static) -> Filter {
    many(
        || (0, None::<Token>),
        move |(gone, held), mut t, out| {
            if let Some(mut h) = held.take() {
                if t.kind == END && t.end <= h.end {
                    h.inc += std::mem::take(gone);
                    h.keyword = true;
                    out.push_back(h);
                } else {
                    *gone += h.inc;
                }
            }
            if t.kind != END && !f(&t) {
                *held = Some(t);
                return;
            }
            t.inc += std::mem::take(gone);
            out.push_back(t);
        },
    )
}

/// Makes any number of words of each, with something to remember from one to the next. The token at
/// the end is for `f` as well.
fn many<S: 'static>(
    new: impl Fn() -> S + Send + Sync + 'static,
    f: impl Fn(&mut S, Token, &mut VecDeque<Token>) + Send + Sync + 'static,
) -> Filter {
    let f = Arc::new(f);
    Arc::new(move |mut l| {
        let (f, mut state, mut out) = (f.clone(), new(), VecDeque::new());
        Box::new(std::iter::from_fn(move || {
            while out.is_empty() {
                f(&mut state, l.next()?, &mut out);
            }
            out.pop_front()
        }))
    })
}

/// A list of words, compared with regard to case or not.
#[derive(Clone, Default)]
pub struct Set {
    words: Arc<HashSet<String>>,
    fold: bool,
}

impl Set {
    pub fn new<S: AsRef<str>>(l: impl IntoIterator<Item = S>, fold: bool) -> Set {
        let word = |w: S| if fold { lowercase(w.as_ref()) } else { w.as_ref().to_string() };
        Set { words: Arc::new(l.into_iter().map(word).collect()), fold }
    }

    pub fn has(&self, w: &str) -> bool {
        if self.fold {
            self.words.contains(&lowercase(w))
        } else {
            self.words.contains(w)
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// Letter by letter, so that what comes before or after makes no difference.
pub fn lowercase(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    s.chars().map(low).collect()
}

fn low(c: char) -> char {
    c.to_lowercase().next().unwrap_or(c)
}

pub fn uppercase(s: &str) -> String {
    let up = |c: char| {
        let mut l = c.to_uppercase();
        match (l.next(), l.next()) {
            (Some(u), None) => u,
            _ => c,
        }
    };
    s.chars().map(up).collect()
}

pub fn lower() -> Filter {
    each(|t| {
        if t.text.is_ascii() {
            t.text.make_ascii_lowercase();
        } else {
            t.text = lowercase(&t.text);
        }
    })
}

pub fn greek(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{3c2}' => '\u{3c3}',
            '\u{386}' | '\u{3ac}' => '\u{3b1}',
            '\u{388}' | '\u{3ad}' => '\u{3b5}',
            '\u{389}' | '\u{3ae}' => '\u{3b7}',
            '\u{38a}' | '\u{3aa}' | '\u{3af}' | '\u{3ca}' | '\u{390}' => '\u{3b9}',
            '\u{38e}' | '\u{3ab}' | '\u{3cd}' | '\u{3cb}' | '\u{3b0}' => '\u{3c5}',
            '\u{38c}' | '\u{3cc}' => '\u{3bf}',
            '\u{38f}' | '\u{3ce}' => '\u{3c9}',
            c => low(c),
        })
        .collect()
}

pub fn irish(s: &str) -> String {
    let mut l = s.chars();
    match (l.next(), l.next()) {
        (Some(a @ ('n' | 't')), Some(b)) if "AEIOU\u{c1}\u{c9}\u{cd}\u{d3}\u{da}".contains(b) => {
            format!("{a}-{}", lowercase(&s[1..]))
        }
        _ => lowercase(s),
    }
}

static MARK: LazyLock<Class> = LazyLock::new(|| Class::new(r"\p{Mn}"));

pub fn turkish(s: &str) -> String {
    let l: Vec<char> = s.chars().collect();
    let (mut out, mut after) = (String::new(), false);
    for (i, c) in l.iter().enumerate() {
        after = *c == 'I' || after && MARK.has(*c);
        match c {
            '\u{307}' if after => {}
            'I' => {
                let dotted = l[i + 1..].iter().take_while(|c| MARK.has(**c)).any(|c| *c == '\u{307}');
                out.push(if dotted { 'i' } else { '\u{131}' });
                after = dotted;
            }
            c => out.push(low(*c)),
        }
    }
    out
}

/// Letters without their marks, where there is such a letter in ASCII.
pub fn fold(s: &str) -> String {
    /// Lines of what a list of characters becomes, a space, and the characters.
    static TABLE: LazyLock<Vec<(char, &str)>> = LazyLock::new(|| {
        let lines = include_str!("folding.txt").lines().filter_map(|l| l.split_once(' '));
        let mut l: Vec<_> = lines.flat_map(|(to, from)| from.chars().map(move |c| (c, to))).collect();
        l.sort_unstable();
        l
    });
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match TABLE.binary_search_by_key(&c, |e| e.0) {
            Ok(i) if !c.is_ascii() => out.push_str(TABLE[i].1),
            _ => out.push(c),
        }
    }
    out
}

pub fn ascii(both: bool) -> Filter {
    if !both {
        return each(|t| {
            if !t.text.is_ascii() {
                t.text = fold(&t.text);
            }
        });
    }
    many(
        || (),
        |_, t, out| {
            let folded = if t.text.is_ascii() { t.text.clone() } else { fold(&t.text) };
            let was = (folded != t.text).then(|| Token { inc: 0, ..t.clone() });
            out.push_back(Token { text: folded, ..t });
            out.extend(was);
        },
    )
}

pub fn elision(articles: Set) -> Filter {
    each(move |t| {
        if let Some((i, c)) = t.text.char_indices().find(|(_, c)| matches!(c, '\'' | '\u{2019}')) {
            if articles.has(&t.text[..i]) {
                t.text.drain(..i + c.len_utf8());
            }
        }
    })
}

/// What is before the first apostrophe.
pub fn apostrophe() -> Filter {
    each(|t| {
        if let Some(i) = t.text.find(['\'', '\u{2019}']) {
            t.text.truncate(i);
        }
    })
}

pub fn classic() -> Filter {
    each(|t| match t.kind {
        "<APOSTROPHE>" if t.text.ends_with("'s") || t.text.ends_with("'S") => {
            t.text.truncate(t.text.len() - 2)
        }
        "<ACRONYM>" => t.text.retain(|c| c != '.'),
        _ => {}
    })
}

pub fn digits(s: &str) -> String {
    // Digits come in rows of ten.
    let value = |c: char| (0..10).rev().find(|n| char::from_u32(c as u32 - n).is_some_and(|z| is_zero(z, c)));
    s.chars()
        .map(|c| match c {
            c if c.is_ascii() || !is_digit(c) => c,
            c => value(c).and_then(|n| char::from_digit(n, 10)).unwrap_or(c),
        })
        .collect()
}

/// Whether a character is the zero of the row that `c` is in.
fn is_zero(z: char, c: char) -> bool {
    let all = |from: u32| (from..from + 10).all(|n| char::from_u32(n).is_some_and(is_digit));
    if !all(z as u32) || !is_digit(z) {
        return false;
    }
    // The rows of mathematical digits follow each other.
    if ('\u{1d7ce}'..='\u{1d7ff}').contains(&c) {
        return (z as u32 - 0x1d7ce) % 10 == 0;
    }
    z as u32 == 0 || !char::from_u32(z as u32 - 1).is_some_and(is_digit)
}

pub fn pattern(re: Regex, with: Replacement, all: bool) -> Filter {
    text(move |s| {
        let (mut out, mut at) = (String::new(), 0);
        let most = if all { usize::MAX } else { 1 };
        for c in super::java::finds(&re, s).map_while(Result::ok).take(most) {
            let m = c.get(0).expect("the whole match");
            out.push_str(&s[at..m.start()]);
            out.push_str(&with.fill(&c));
            at = m.end();
        }
        out.push_str(&s[at..]);
        out
    })
}

/// The groups of some patterns become words of their own.
pub fn captures(patterns: Vec<Regex>, original: bool) -> Filter {
    many(
        || (),
        move |_, t, out| {
            if t.kind == END {
                return out.push_back(t);
            }
            let s = &t.text;
            let mut found: Vec<(usize, usize, usize)> = Vec::new();
            for (i, re) in patterns.iter().enumerate() {
                let mut own = Vec::new();
                for c in super::java::finds(re, s).map_while(Result::ok) {
                    let groups = c.iter().skip(1).flatten().map(|m| (m.start(), m.end()));
                    own.extend(groups.filter(|(a, b)| a < b && !(original && *a == 0 && *b == s.len())));
                }
                found.extend(own.into_iter().map(|(a, b)| (i, a, b)));
            }
            // Of each pattern in its order, and of those that come first the one furthest to the left.
            let mut next: Vec<VecDeque<(usize, usize)>> = vec![VecDeque::new(); patterns.len()];
            found.into_iter().for_each(|(i, a, b)| next[i].push_back((a, b)));
            let mut words = Vec::new();
            if original {
                words.push((0, s.len()));
            }
            while let Some(l) =
                next.iter_mut().filter(|l| !l.is_empty()).min_by_key(|l| l.front().map(|(a, _)| *a))
            {
                words.extend(l.pop_front());
            }
            if words.is_empty() {
                words.push((0, s.len()));
            }
            for (i, (a, b)) in words.into_iter().enumerate() {
                let inc = if i == 0 { t.inc } else { 0 };
                out.push_back(Token { inc, ..t.with(s[a..b].to_string()) });
            }
        },
    )
}

pub fn limit(most: usize) -> Filter {
    Arc::new(move |l| {
        let mut n = 0;
        Box::new(l.filter(move |t| {
            n += usize::from(t.kind != END);
            t.kind == END || n <= most
        }))
    })
}

/// Cuts what is longer than a number of characters.
pub fn truncate(most: usize) -> Filter {
    each(move |t| {
        let mut n = 0;
        if let Some((i, _)) = t.text.char_indices().find(|(_, c)| {
            n += c.len_utf16();
            n > most
        }) {
            t.text.truncate(i);
        }
    })
}

pub fn unique(same_place: bool) -> Filter {
    Arc::new(move |l| {
        let mut seen = HashSet::new();
        let mut gone = 0;
        Box::new(l.filter_map(move |mut t| {
            if t.kind == END {
                return Some(t);
            }
            if same_place && t.inc > 0 {
                seen.clear();
            }
            if seen.insert(t.text.clone()) {
                t.inc += std::mem::take(&mut gone);
                return Some(t);
            }
            if !same_place {
                gone += t.inc;
            }
            None
        }))
    })
}

/// Pieces of `min` to `max` characters of each word, or only those at one of its ends.
pub fn grams(min: usize, max: usize, original: bool, edge: Option<bool>) -> Filter {
    many(
        || 0,
        move |gap, mut t, out| {
            if t.kind == END {
                // Lucene does not add the places after the last word here.
                t.inc = *gap;
                return out.push_back(t);
            }
            *gap += t.inc;
            let l: Vec<(usize, char)> = t.text.char_indices().collect();
            let at = |i: usize| l.get(i).map_or(t.text.len(), |c| c.0);
            let mut add = |a: usize, b: usize| {
                let inc = std::mem::take(gap);
                out.push_back(Token { inc, ..t.with(t.text[at(a)..at(b)].to_string()) });
            };
            let n = l.len();
            if n < min {
                if original {
                    add(0, n);
                }
                return;
            }
            match edge {
                Some(back) => (min..=max.min(n)).for_each(|k| if back { add(n - k, n) } else { add(0, k) }),
                None => (0..n).for_each(|a| (min..=max.min(n - a)).for_each(|k| add(a, a + k))),
            }
            if original && n > max {
                add(0, n);
            }
        },
    )
}

/// Every `n` words that follow each other as one, along each of the ways through a text where words are at
/// the same place or reach over several. Where a word is missing there is nothing between the spaces.
/// The text counts as if `more` words were missing at its end.
pub fn runs(n: usize, more: usize) -> Filter {
    Arc::new(move |l| {
        let mut s = Runs { l, ahead: VecDeque::new(), end: None, route: vec![], ways: 0 };
        let mut over = false;
        Box::new(std::iter::from_fn(move || {
            if over {
                return None;
            }
            s.next(n, more).or_else(|| {
                over = true;
                s.end.take()
            })
        }))
    })
}

struct Runs<'a> {
    l: Words<'a>,
    /// The words from the one on that is the first of the next run.
    ahead: VecDeque<Token>,
    end: Option<Token>,
    /// The words of the last run, by where they are in `ahead`.
    route: Vec<usize>,
    /// How many there were with the same first word.
    ways: usize,
}

impl Runs<'_> {
    fn get(&mut self, i: usize) -> Option<&Token> {
        while self.ahead.len() <= i && self.end.is_none() {
            match self.l.next() {
                Some(t) if t.kind == END => self.end = Some(t),
                Some(t) => self.ahead.push_back(t),
                None => self.end = Some(Token { kind: END, ..Token::default() }),
            }
        }
        self.ahead.get(i)
    }

    /// The first word that comes after one, and not beside it.
    fn after(&mut self, mut i: usize) -> Option<usize> {
        let mut left = i64::from(self.ahead[i].len);
        loop {
            i += 1;
            left -= i64::from(self.get(i)?.inc);
            if left <= 0 {
                return Some(i);
            }
        }
    }

    /// Goes to the next word at the same place as the last of the run that has one.
    fn turn(&mut self) -> bool {
        while let Some(i) = self.route.pop() {
            if self.route.is_empty() {
                break;
            }
            if self.get(i + 1).is_some_and(|t| t.inc == 0) {
                self.route.push(i + 1);
                self.ways += 1;
                return self.ways <= WAYS;
            }
        }
        false
    }

    fn next(&mut self, n: usize, more: usize) -> Option<Token> {
        loop {
            let mut inc = 0;
            if !self.turn() {
                self.ahead.pop_front();
                self.ways = 0;
                inc = self.get(0)?.inc;
                self.route = vec![0];
            }
            if let Some(mut t) = self.run(n, more) {
                t.inc = inc;
                return Some(t);
            }
        }
    }

    /// What there is from the start of the route on, or none if the text ends before.
    fn run(&mut self, n: usize, more: usize) -> Option<Token> {
        let first = self.ahead[0].clone();
        let (mut text, mut end, mut i, mut at) = (first.text, first.end, 1, 1);
        while i < n {
            let next = match self.route.get(at) {
                Some(j) => Some(*j),
                None => {
                    let last = self.route[at - 1];
                    let j = self.after(last);
                    self.route.extend(j);
                    j
                }
            };
            let Some(j) = next else {
                let missing = self.end.as_ref().map_or(0, |e| e.inc as usize) + more;
                if i + missing < n {
                    return None;
                }
                (i..n).for_each(|_| text.push(' '));
                break;
            };
            at += 1;
            let t = &self.ahead[j];
            let holes = (t.inc as usize).saturating_sub(1);
            if i + holes + 1 > n {
                (i..n).for_each(|_| text.push(' '));
                break;
            }
            (0..=holes).for_each(|_| text.push(' '));
            text.push_str(&t.text);
            end = t.end;
            i += holes + 1;
        }
        Some(Token { text, start: first.start, end, inc: 0, len: 1, kind: "shingle", keyword: false })
    }
}

/// How many ways there may be from one word on. Lucene fails if there are more.
const WAYS: usize = 1000;

pub struct Shingles {
    pub min: usize,
    pub max: usize,
    /// Single words too, or only if there is nothing else.
    pub single: bool,
    pub single_if_none: bool,
    pub separator: String,
    /// Stands for a word that is not there.
    pub filler: String,
}

/// Neighbouring words together as one.
pub fn shingles(o: Shingles) -> Filter {
    let o = Arc::new(o);
    Arc::new(move |l| {
        let o = o.clone();
        let mut s = Shingling {
            l,
            window: VecDeque::new(),
            fillers: 0,
            held: None,
            last: None,
            size: 0,
            built: (0, String::new()),
            least: if o.single { 1 } else { o.min },
            none: true,
            here: false,
            o,
        };
        s.size = s.least;
        let mut over = false;
        Box::new(std::iter::from_fn(move || {
            if over {
                return None;
            }
            s.next().or_else(|| {
                over = true;
                // What was not asked for says where the end is.
                while s.last.is_none() && s.pull().is_some() {}
                s.last.take()
            })
        }))
    })
}

struct Shingling<'a> {
    l: Words<'a>,
    /// The words at hand, and whether they are fillers.
    window: VecDeque<(Token, bool)>,
    fillers: usize,
    /// The word after the fillers.
    held: Option<Token>,
    last: Option<Token>,
    size: usize,
    built: (usize, String),
    least: usize,
    none: bool,
    here: bool,
    o: Arc<Shingles>,
}

impl Shingling<'_> {
    fn filler(&self, at: usize, like: &Token) -> (Token, bool) {
        let kind = if like.kind == END { "word" } else { like.kind };
        (
            Token { text: self.o.filler.clone(), start: at, end: at, inc: 1, len: 1, kind, keyword: false },
            true,
        )
    }

    fn pull(&mut self) -> Option<(Token, bool)> {
        if self.fillers > 0 {
            self.fillers -= 1;
            let like = self.held.clone().or_else(|| self.last.clone())?;
            return Some(self.filler(like.start, &like));
        }
        if let Some(t) = self.held.take() {
            return Some((t, false));
        }
        if self.last.is_some() {
            return None;
        }
        let t = self.l.next()?;
        if t.kind == END {
            self.fillers = (t.inc as usize).min(self.o.max - 1);
            self.last = Some(t);
            return self.pull();
        }
        if t.inc > 1 {
            self.fillers = (t.inc as usize - 1).min(self.o.max - 1);
            self.held = Some(t);
            return self.pull();
        }
        Some((t, false))
    }

    fn shift(&mut self) {
        self.window.pop_front();
        while self.window.len() < self.o.max {
            match self.pull() {
                Some(t) => self.window.push_back(t),
                None => break,
            }
        }
        if self.o.single_if_none && self.none && self.least > 1 && self.window.len() < self.o.min {
            self.least = 1;
        }
        self.size = self.least;
        self.here = false;
    }

    fn advance(&mut self) {
        self.size = match self.size {
            1 if self.o.min > 1 => self.o.min,
            n if n == self.o.max => self.least,
            n => n + 1,
        };
    }

    fn next(&mut self) -> Option<Token> {
        let mut built = 0;
        if self.size == self.least || self.window.len() < self.size {
            self.shift();
            self.built = (0, String::new());
        } else {
            built = self.built.0;
        }
        if self.window.len() < self.size {
            return None;
        }
        let (mut fillers, mut end, mut i) = (true, 0, 0);
        while i < self.window.len() && built < self.size {
            i += 1;
            let (t, filler) = &self.window[i - 1];
            let filler = *filler;
            end = t.end;
            if built < i {
                if built > 0 {
                    self.built.1.push_str(&self.o.separator);
                }
                self.built.1.push_str(&t.text);
                built += 1;
            }
            if fillers && filler {
                if i == self.size {
                    self.advance();
                }
            } else {
                fillers = false;
            }
        }
        if fillers || built != self.size {
            return None;
        }
        let first = &self.window[0].0;
        let size = self.size;
        let t = Token {
            end,
            inc: u32::from(!self.here),
            len: if self.o.single { built } else { (built + 1).saturating_sub(self.o.min).max(1) } as u32,
            kind: if size > 1 { "shingle" } else { first.kind },
            ..first.with(self.built.1.clone())
        };
        self.none &= size == 1;
        self.here = true;
        self.built.0 = built;
        self.advance();
        Some(t)
    }
}

/// All different words in order as one.
pub fn fingerprint(separator: String, most: usize) -> Filter {
    Arc::new(move |mut l| {
        let (separator, mut done) = (separator.clone(), false);
        Box::new(std::iter::from_fn(move || {
            if done {
                return l.next();
            }
            done = true;
            let (mut words, mut size) = (std::collections::BTreeSet::new(), 0);
            let mut end = Token::default();
            for t in l.by_ref() {
                if t.kind == END {
                    end = t;
                    break;
                }
                if size <= most && !words.contains(&t.text) {
                    size += units(&t.text) + usize::from(!words.is_empty());
                    words.insert(t.text);
                }
            }
            if words.is_empty() || size > most {
                return Some(Token { inc: 1, ..end });
            }
            let text = words.into_iter().collect::<Vec<_>>().join(&separator);
            let t = Token { text, end: end.end, inc: 1, len: 1, kind: "fingerprint", ..Token::default() };
            l = Box::new(std::iter::once(Token { inc: 1, ..end }));
            Some(t)
        }))
    })
}

/// Common words are joined with their neighbours.
pub fn common(words: Set, query: bool) -> Filter {
    let joined = many(
        || None::<Token>,
        move |last: &mut Option<Token>, t, out| {
            if t.kind != END {
                if let Some(l) = last.as_ref().filter(|l| words.has(&l.text) || words.has(&t.text)) {
                    let text = format!("{}_{}", l.text, t.text);
                    let gram = Token { start: l.start, inc: 0, len: 2, kind: "gram", ..t.with(text) };
                    out.push_back(gram);
                }
                *last = Some(t.clone());
            }
            out.push_back(t);
        },
    );
    if !query {
        return joined;
    }
    // Only what is not in one of the joined words, and those.
    let picked = many(
        || (None::<Token>, false),
        |(last, gram), t, out| {
            let mut give = |mut l: Token| {
                if l.kind == "gram" {
                    (l.inc, l.len) = (1, 1);
                }
                out.push_back(l);
            };
            if t.kind == END {
                if let Some(l) = last.take().filter(|_| !*gram) {
                    give(l);
                }
                return out.push_back(t);
            }
            if t.kind != "gram" {
                if let Some(l) = last.take() {
                    *gram = l.kind == "gram";
                    give(l);
                }
            }
            *last = Some(t);
        },
    );
    Arc::new(move |l| picked(joined(l)))
}

/// Words that are in others.
pub fn decompound(words: Set, word: usize, min: usize, max: usize, longest: bool) -> Filter {
    many(
        || (),
        move |_, t, out| {
            let mut found = Vec::new();
            if t.kind != END && units(&t.text) >= word {
                let l: Vec<usize> = t.text.char_indices().map(|c| c.0).chain([t.text.len()]).collect();
                for a in 0..l.len() {
                    let fits = (min..=max).map_while(|n| Some(&t.text[l[a]..*l.get(a + n)?]));
                    let mut fits: Vec<&str> = fits.filter(|w| words.has(w)).collect();
                    if longest {
                        fits.drain(..fits.len().saturating_sub(1));
                    }
                    found.extend(fits.into_iter().map(|w| Token { inc: 0, ..t.with(w.into()) }));
                }
            }
            out.push_back(t);
            out.extend(found);
        },
    )
}

/// Each word once as it is, marked so that no stemmer changes it, and once more.
pub fn repeat() -> Filter {
    many(
        || (),
        |_, t, out| {
            if t.kind != END {
                out.push_back(Token { keyword: true, ..t.clone() });
                return out.push_back(Token { inc: 0, keyword: false, ..t });
            }
            out.push_back(t);
        },
    )
}

/// What each of several lists of filters makes of a word.
pub fn multiplex(lists: Vec<Vec<Filter>>) -> Filter {
    many(HashSet::<String>::new, move |seen, t, out| {
        if t.kind == END {
            return out.push_back(t);
        }
        if t.inc > 0 {
            seen.clear();
        }
        let mut inc = t.inc;
        for list in &lists {
            let mut l: Words = Box::new(std::iter::once(t.clone()));
            for f in list {
                l = f(l);
            }
            for w in l.filter(|w| w.kind != END) {
                if seen.insert(w.text.clone()) {
                    out.push_back(Token { inc: std::mem::take(&mut inc), ..w });
                }
            }
        }
    })
}

const KANA: &str = "\u{30fb}ヲァィゥェォャュョッーアイウエオカキクケコサシスセソタチツテトナニヌネノハヒフヘホマミムメモヤユヨラリルレロワン\u{3099}\u{309a}";

/// Wide letters become narrow, and narrow kana wide.
pub fn width(s: &str) -> String {
    let mut out: Vec<char> = Vec::new();
    for c in s.chars() {
        let c = match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{ff65}'..='\u{ff9f}' => {
                let joined = match (c, out.last()) {
                    ('\u{ff9e}', Some(p)) => voiced(*p),
                    ('\u{ff9f}', Some(p @ ('ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ'))) => {
                        char::from_u32(*p as u32 + 2)
                    }
                    _ => None,
                };
                if let Some(j) = joined {
                    out.pop();
                    j
                } else {
                    KANA.chars().nth(c as usize - 0xff65).unwrap_or(c)
                }
            }
            c => c,
        };
        out.push(c);
    }
    out.into_iter().collect()
}

fn voiced(p: char) -> Option<char> {
    let more = match p {
        'ウ' => 78,
        'ワ' | 'ヰ' | 'ヱ' | 'ヲ' => 8,
        'カ' | 'キ' | 'ク' | 'ケ' | 'コ' | 'サ' | 'シ' | 'ス' | 'セ' | 'ソ' | 'タ' | 'チ' | 'ツ' | 'テ'
        | 'ト' | 'ハ' | 'ヒ' | 'フ' | 'ヘ' | 'ホ' | 'ヽ' => 1,
        _ => return None,
    };
    char::from_u32(p as u32 + more)
}

/// Neighbouring characters of Chinese, Japanese and Korean in pairs.
pub fn bigrams(kinds: Vec<&'static str>, single: bool) -> Filter {
    #[derive(Default)]
    struct Run {
        l: VecDeque<(char, usize, usize)>,
        end: usize,
        /// Whether what is first in the list was already given, alone or in a pair.
        used: bool,
    }
    fn flush(r: &mut Run, single: bool, over: bool, out: &mut VecDeque<Token>) {
        let new = |text: String, start, end, inc, len, kind| Token {
            text,
            start,
            end,
            inc,
            len,
            kind,
            keyword: false,
        };
        while r.l.len() > 1 {
            let (a, b) = (r.l[0], r.l[1]);
            if single {
                out.push_back(new(a.0.into(), a.1, a.2, 1, 1, "<SINGLE>"));
            }
            let (inc, len) = if single { (0, 2) } else { (1, 1) };
            out.push_back(new([a.0, b.0].iter().collect(), a.1, b.2, inc, len, "<DOUBLE>"));
            r.l.pop_front();
            r.used = true;
        }
        if over {
            if let Some(a) = r.l.pop_front().filter(|_| single || !r.used) {
                out.push_back(new(a.0.into(), a.1, a.2, 1, 1, "<SINGLE>"));
            }
            r.used = false;
        }
    }
    many(Run::default, move |r, t, out| {
        if !kinds.contains(&t.kind) {
            flush(r, single, true, out);
            return out.push_back(t);
        }
        if t.start != r.end {
            flush(r, single, true, out);
        }
        r.end = t.end;
        let mut at = t.start;
        let plain = t.end - t.start == t.text.len();
        for c in t.text.chars() {
            let to = at + c.len_utf8();
            r.l.push_back(if plain { (c, at, to) } else { (c, t.start, t.end) });
            at = to;
        }
        flush(r, single, false, out);
    })
}

/// How `word_delimiter` and `word_delimiter_graph` take words apart.
#[derive(Default)]
pub struct Parts {
    pub words: bool,
    pub numbers: bool,
    pub join_words: bool,
    pub join_numbers: bool,
    pub join_all: bool,
    pub original: bool,
    pub cases: bool,
    pub numerics: bool,
    pub possessive: bool,
    pub ignore_keywords: bool,
    /// Whether the parts say where in the text they are.
    pub offsets: bool,
    /// Kinds of characters that are not as usual.
    pub types: Option<Vec<(char, u8)>>,
    pub protected: Set,
}

pub const LOWER: u8 = 1;
pub const UPPER: u8 = 2;
pub const DIGIT: u8 = 4;
pub const DELIMITER: u8 = 8;
pub const ALPHA: u8 = LOWER | UPPER;
pub const ALPHANUM: u8 = ALPHA | DIGIT;

fn kind_of(c: char, table: &Option<Vec<(char, u8)>>) -> u8 {
    static UPPERS: LazyLock<Class> = LazyLock::new(|| Class::new(r"\p{Lu}"));
    static LOWERS: LazyLock<Class> = LazyLock::new(|| Class::new(r"\p{Ll}"));
    static LETTERS: LazyLock<Class> = LazyLock::new(|| Class::new(r"[\p{L}\p{M}]"));
    static NUMBERS: LazyLock<Class> = LazyLock::new(|| Class::new(r"\p{N}"));
    if let Some(l) = table {
        if let Some((_, k)) = l.iter().rev().find(|(x, _)| *x == c) {
            return *k;
        }
    }
    match c {
        'a'..='z' => LOWER,
        'A'..='Z' => UPPER,
        '0'..='9' => DIGIT,
        c if c.is_ascii() => DELIMITER,
        '\u{aa}' | '\u{ba}' if table.is_none() => LOWER,
        c if c < '\u{100}' && table.is_none() && NUMBERS.has(c) => DELIMITER,
        c if UPPERS.has(c) => UPPER,
        c if LOWERS.has(c) => LOWER,
        c if LETTERS.has(c) => ALPHA,
        c if NUMBERS.has(c) => DIGIT,
        c if c as u32 > 0xffff => ALPHANUM,
        _ => DELIMITER,
    }
}

/// A part of a word: where it starts and ends, counted in characters, and its kind.
type Part = (usize, usize, u8);

impl Parts {
    /// The parts of a word, and whether they are one that only lost what was around it.
    fn split(&self, l: &[char]) -> (Vec<Part>, bool) {
        let kinds: Vec<u8> = l.iter().map(|c| kind_of(*c, &self.types)).collect();
        let is = |i: usize, k: u8| kinds[i] & k != 0;
        let Some(start) = (0..l.len()).find(|i| !is(*i, DELIMITER)) else { return (vec![], false) };
        let end = (start..l.len()).rev().find(|i| !is(*i, DELIMITER)).map_or(start, |i| i + 1);
        let possessive = |at: usize| {
            self.possessive
                && at > 2
                && l[at - 2] == '\''
                && matches!(l[at - 1], 's' | 'S')
                && is(at - 3, ALPHA)
                && (at == end || is(at, DELIMITER))
        };
        let breaks = |a: u8, b: u8| {
            let (alpha, digit) = (|k| k & ALPHA != 0, |k| k & DIGIT != 0);
            !(a & b != 0
                || !self.cases && alpha(a) && alpha(b)
                || a & UPPER != 0 && alpha(b)
                || !self.numerics && (alpha(a) && digit(b) || digit(a) && alpha(b)))
        };
        let last = possessive(end);
        let (mut out, mut at, mut skip) = (Vec::new(), start, false);
        loop {
            at += if std::mem::take(&mut skip) { 2 } else { 0 };
            while at < end && is(at, DELIMITER) {
                at += 1;
            }
            if at >= end {
                break;
            }
            let mut to = at + 1;
            while to < end && !breaks(kinds[to - 1], kinds[to]) {
                to += 1;
            }
            skip = to + 1 < end && possessive(to + 2);
            let kind = if kinds[at] == LOWER || kinds[at] == UPPER { ALPHA } else { kinds[at] };
            out.push((at, to, kind));
            at = to;
        }
        let single = out.first().is_some_and(|p| p.0 == start && p.1 == if last { end - 2 } else { end });
        (out, single)
    }

    fn joins(&self, kind: u8) -> bool {
        self.join_words && kind & ALPHA != 0 || self.join_numbers && kind & DIGIT != 0
    }

    fn gives(&self, kind: u8) -> bool {
        self.words && kind & ALPHA != 0 || self.numbers && kind & DIGIT != 0
    }
}

/// Parts that are joined to one word.
#[derive(Default)]
struct Joined {
    text: String,
    start: usize,
    end: usize,
    kind: u8,
    n: usize,
    /// The place of the first one.
    place: u32,
}

impl Joined {
    fn add(&mut self, l: &[char], p: Part, place: u32) {
        if self.n == 0 {
            (self.start, self.kind, self.place) = (p.0, p.2, place);
        }
        self.text.extend(&l[p.0..p.1]);
        self.end = p.1;
        self.n += 1;
    }
}

/// Takes words apart where the kind of character changes. All paths through what comes out are right.
pub fn parts_graph(o: Parts) -> Filter {
    many(
        || (0, 0),
        move |(gap, before): &mut (u32, usize), mut t, out| {
            if t.kind == END || o.ignore_keywords && t.keyword {
                if t.kind == END {
                    t.inc += *gap;
                }
                return out.push_back(t);
            }
            *gap += t.inc;
            let l: Vec<char> = t.text.chars().collect();
            let (parts, single) = o.split(&l);
            if parts.first().is_some_and(|p| p.0 == 0 && p.1 == l.len()) || o.protected.has(&t.text) {
                t.inc = std::mem::take(gap);
                return out.push_back(t);
            }
            if parts.is_empty() {
                if o.original {
                    *gap = 0;
                    out.push_back(t);
                }
                return;
            }
            // Words with their first and last place, and where in the word they were.
            let mut words: Vec<(String, u32, u32, usize, usize)> = Vec::new();
            let word = |p: Part| l[p.0..p.1].iter().collect::<String>();
            let mut at = 0;
            if single {
                words.push((word(parts[0]), 0, 1, parts[0].0, parts[0].1));
                at = 1;
            } else {
                let (mut run, mut all, mut last) = (Joined::default(), Joined::default(), 0);
                let mut flush = |run: &mut Joined, at: &mut u32, words: &mut Vec<_>| {
                    let r = std::mem::take(run);
                    if r.n == 0 {
                        return;
                    }
                    if *at == r.place {
                        *at += 1;
                    }
                    last = r.n;
                    if r.n != 1 || !o.gives(r.kind) {
                        words.push((r.text, r.place, *at, r.start, r.end));
                    }
                };
                for p in &parts {
                    if run.n > 0 && run.kind & p.2 == 0 {
                        flush(&mut run, &mut at, &mut words);
                    }
                    if o.joins(p.2) {
                        run.add(&l, *p, at);
                    }
                    if o.join_all {
                        all.add(&l, *p, at);
                    }
                    if o.gives(p.2) {
                        words.push((word(*p), at, at + 1, p.0, p.1));
                        at += 1;
                    }
                }
                flush(&mut run, &mut at, &mut words);
                if all.n > last {
                    if at == all.place {
                        at += 1;
                    }
                    words.push((all.text, all.place, at, all.start, all.end));
                }
            }
            words.sort_by_key(|w| (w.3, std::cmp::Reverse(w.4)));
            if o.original {
                words.insert(0, (t.text.clone(), 0, at.max(1), 0, l.len()));
            }
            let sizes: Vec<usize> = l
                .iter()
                .scan(0, |n, c| Some(std::mem::replace(n, *n + c.len_utf8())))
                .chain([t.text.len()])
                .collect();
            let exact = o.offsets && t.end - t.start == t.text.len();
            let mut place = 0;
            for (text, from, to, a, b) in words {
                let (start, end) =
                    if exact { (t.start + sizes[a], t.start + sizes[b]) } else { (t.start, t.end) };
                let start = start.max(*before);
                *before = start;
                let inc = std::mem::take(gap) + from - place;
                place = from;
                out.push_back(Token { start, end: end.max(start), inc, len: to - from, ..t.with(text) });
            }
        },
    )
}

/// How far the next part is from the word before, in the older way to take words apart.
#[derive(Default)]
struct Steps {
    gap: u32,
    given: bool,
    /// Whether what follows the original was given.
    followed: bool,
}

impl Steps {
    fn next(&mut self, joined: bool) -> u32 {
        if !self.given && !self.followed {
            (self.given, self.followed) = (true, true);
            return 0;
        }
        let inside = std::mem::replace(&mut self.given, true) && joined;
        let gap = std::mem::take(&mut self.gap);
        if inside {
            0
        } else {
            gap.max(1)
        }
    }
}

/// The older way to take words apart, in which a joined word is at the place of its last part.
pub fn parts(o: Parts) -> Filter {
    many(
        || (0, true),
        move |(gap, first): &mut (u32, bool), mut t, out| {
            if t.kind == END || o.ignore_keywords && t.keyword {
                return out.push_back(t);
            }
            *gap += t.inc;
            let l: Vec<char> = t.text.chars().collect();
            let (parts, single) = o.split(&l);
            if parts.first().is_some_and(|p| p.0 == 0 && p.1 == l.len()) || o.protected.has(&t.text) {
                t.inc = std::mem::take(gap);
                *first = false;
                return out.push_back(t);
            }
            if parts.is_empty() && !o.original {
                if t.inc == 1 && !*first {
                    *gap -= 1;
                }
                return;
            }
            if o.original {
                out.push_back(Token { inc: std::mem::take(gap), ..t.clone() });
                *first = false;
            }
            let mut steps = Steps { gap: std::mem::take(gap), given: false, followed: !o.original };
            let sizes: Vec<usize> = l
                .iter()
                .scan(0, |n, c| Some(std::mem::replace(n, *n + c.len_utf8())))
                .chain([t.text.len()])
                .collect();
            let exact = t.end - t.start == t.text.len();
            let make = |text: String, a: usize, b: usize, inc: u32| {
                let (start, end) =
                    if exact { (t.start + sizes[a], t.start + sizes[b]) } else { (t.start, t.end) };
                Token { start, end, inc, len: 1, ..t.with(text) }
            };
            let word = |p: &Part| l[p.0..p.1].iter().collect::<String>();
            let mut words = Vec::new();
            if single {
                let p = &parts[0];
                let mut w = make(word(p), p.0, p.1, steps.next(false));
                if !exact && t.start + sizes[p.0] <= t.end {
                    w.start = t.start + sizes[p.0];
                }
                words.push(w);
            } else {
                let (mut run, mut all, mut last) = (Joined::default(), Joined::default(), 0);
                let mut flush = |run: &mut Joined, steps: &mut Steps, words: &mut Vec<Token>| {
                    let r = std::mem::take(run);
                    last = r.n;
                    if r.n != 1 || !o.gives(r.kind) {
                        words.push(make(r.text, r.start, r.end, steps.next(true)));
                        steps.gap = 0;
                    }
                };
                for p in &parts {
                    if run.n > 0 && run.kind & p.2 == 0 {
                        flush(&mut run, &mut steps, &mut words);
                        steps.given = false;
                    }
                    if o.joins(p.2) {
                        run.add(&l, *p, 0);
                    }
                    if o.join_all {
                        all.add(&l, *p, 0);
                    }
                    if o.gives(p.2) {
                        words.push(make(word(p), p.0, p.1, steps.next(false)));
                    }
                }
                if run.n > 0 {
                    flush(&mut run, &mut steps, &mut words);
                }
                if all.n > last {
                    words.push(make(all.text, all.start, all.end, steps.next(true)));
                    steps.gap = 0;
                }
                words.sort_by_key(|w| (w.start, std::cmp::Reverse(w.inc)));
            }
            *gap = steps.gap;
            for mut w in words {
                if *first && w.inc == 0 {
                    w.inc = 1;
                }
                *first = false;
                out.push_back(w);
            }
        },
    )
}

/// Letters of the languages of Scandinavia that sound alike are written alike.
pub fn scandinavian(s: &str) -> String {
    let mut out: Vec<char> = Vec::new();
    let mut l = s.chars().peekable();
    while let Some(c) = l.next() {
        let next = l.peek().map(char::to_ascii_lowercase);
        let joined = match (c, next) {
            ('ä', _) => Some('æ'),
            ('Ä', _) => Some('Æ'),
            ('ö', _) => Some('ø'),
            ('Ö', _) => Some('Ø'),
            ('a', Some('a' | 'o')) => Some('å'),
            ('A', Some('a' | 'o')) => Some('Å'),
            ('a', Some('e')) => Some('æ'),
            ('A', Some('e')) => Some('Æ'),
            ('o', Some('e' | 'o')) => Some('ø'),
            ('O', Some('e' | 'o')) => Some('Ø'),
            _ => None,
        };
        if joined.is_some() && c.is_ascii() {
            l.next();
        }
        out.push(joined.unwrap_or(c));
    }
    out.into_iter().collect()
}

pub fn scandinavian_folding(s: &str) -> String {
    let mut out = String::new();
    let mut l = s.chars().peekable();
    while let Some(c) = l.next() {
        let next = l.peek().map(char::to_ascii_lowercase);
        match (c, next) {
            ('å' | 'ä' | 'æ', _) => out.push('a'),
            ('Å' | 'Ä' | 'Æ', _) => out.push('A'),
            ('ø' | 'ö', _) => out.push('o'),
            ('Ø' | 'Ö', _) => out.push('O'),
            ('a' | 'A', Some('a' | 'e' | 'o')) | ('o' | 'O', Some('e' | 'o')) => {
                out.push(c);
                l.next();
            }
            _ => out.push(c),
        }
    }
    out
}

pub fn german(s: &str) -> String {
    #[derive(PartialEq)]
    enum After {
        Other,
        Vowel,
        /// What may be an umlaut with the `e` that follows.
        Umlaut,
    }
    let (mut out, mut last) = (String::new(), After::Other);
    for c in s.chars() {
        last = match c {
            'a' | 'o' => After::Umlaut,
            'u' if last == After::Other => After::Umlaut,
            'e' if last == After::Umlaut => {
                last = After::Vowel;
                continue;
            }
            'u' | 'e' | 'i' | 'q' | 'y' | 'ä' | 'ö' | 'ü' => After::Vowel,
            _ => After::Other,
        };
        match c {
            'ä' => out.push('a'),
            'ö' => out.push('o'),
            'ü' => out.push('u'),
            'ß' => out.push_str("ss"),
            c => out.push(c),
        }
    }
    out
}

pub fn serbian(s: &str) -> String {
    const FROM: &str = "абвгдежзžијклмнопрстћцчčćуфхшš";
    const TO: &str = "abvgdezzzijklmnoprstcccccufhss";
    s.chars().fold(String::new(), |mut out, c| {
        match c {
            'ђ' | 'đ' => out.push_str("dj"),
            'љ' => out.push_str("lj"),
            'њ' => out.push_str("nj"),
            'џ' => out.push_str("dz"),
            c => out.push(FROM.chars().zip(TO.chars()).find(|p| p.0 == c).map_or(c, |p| p.1)),
        }
        out
    })
}

pub fn possessive() -> Filter {
    each(|t| {
        let mut l = t.text.char_indices().rev();
        if let (Some((_, 's' | 'S')), Some((i, '\'' | '\u{2019}' | '\u{ff07}'))) = (l.next(), l.next()) {
            t.text.truncate(i);
        }
    })
}

pub fn trim(s: &str) -> String {
    // Java trims by whether a character is a space, which some that hold words together are not.
    s.trim_matches(super::tokenizers::is_space).to_string()
}
