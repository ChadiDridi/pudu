//! Splits the text of a query into words, for both languages.

use super::ast::{place, Node, Span};
use super::val::{Ty, Val};
use crate::error::EsError;

type Res<T> = Result<T, EsError>;

/// No query is nested deeper than this.
pub const DEPTH: usize = 100;
/// Each of these operators adds a level to the tree as well, all together no more than this.
const LINKS: usize = 300;

/// No query is longer than this, in bytes.
const LONG: usize = 1_000_000;

pub fn sized(text: &str) -> Res<()> {
    match text.len() > LONG {
        true => {
            Err(EsError::parsing(format!("the query is too large, [{}] bytes and not [{LONG}]", text.len())))
        }
        false => Ok(()),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Word(String),
    /// A name in quotes.
    Quoted(String),
    Str(String),
    Int(String),
    Dec(String),
    /// `?`, `?1` or `?name`. With two marks it is a name and not a value.
    Param(String, bool),
    Op(&'static str),
    End,
}

/// The longer ones first.
const OPS: [&str; 33] = [
    "<=>", "::", "==", "!=", "<>", "<=", ">=", "=~", "||", "|", ",", ".", "(", ")", "[", "]", "{", "}", "+",
    "-", "*", "/", "%", "=", "<", ">", ":", ";", "?", "!", "&", "^", "~",
];

pub struct Lexer<'a> {
    pub text: &'a str,
    /// Where the next token begins.
    pub pos: usize,
    /// Where the last one ended.
    pub last: usize,
    sql: bool,
    peeked: Option<(Tok, Span)>,
    pub depth: usize,
    links: usize,
    params: Vec<Param>,
    next_param: usize,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: Option<String>,
    pub value: Val,
    pub ty: Ty,
}

pub fn fail<T>(text: &str, at: usize, m: impl std::fmt::Display) -> Res<T> {
    let (l, c) = place(text, at);
    Err(EsError::parsing(format!("line {l}:{c}: {m}")))
}

impl<'a> Lexer<'a> {
    pub fn new(text: &'a str, sql: bool, params: Vec<Param>) -> Lexer<'a> {
        Lexer { text, pos: 0, last: 0, sql, peeked: None, depth: 0, links: 0, params, next_param: 0 }
    }

    pub fn fail<T>(&self, at: usize, m: impl std::fmt::Display) -> Res<T> {
        fail(self.text, at, m)
    }

    /// The rest of the text after spaces and comments.
    pub fn rest(&mut self) -> Res<&'a str> {
        loop {
            let t = &self.text[self.pos..];
            let s = t.trim_start();
            self.pos += t.len() - s.len();
            let line = if self.sql { s.starts_with("--") } else { s.starts_with("//") };
            if line {
                self.pos += s.find('\n').unwrap_or(s.len());
            } else if s.starts_with("/*") {
                match s.find("*/") {
                    Some(n) => self.pos += n + 2,
                    None => return self.fail(self.pos, "a comment does not end"),
                }
            } else {
                return Ok(s);
            }
        }
    }

    fn scan(&mut self) -> Res<(Tok, Span)> {
        let s = self.rest()?;
        let start = self.pos;
        let Some(c) = s.chars().next() else {
            return Ok((Tok::End, Span { start, end: start }));
        };
        let (tok, len) = match c {
            '"' if !self.sql => self.string(s)?,
            '\'' if self.sql => {
                let (t, n) = self.doubled(s, '\'')?;
                (Tok::Str(t), n)
            }
            '`' | '"' => {
                let (t, n) = self.doubled(s, c)?;
                (Tok::Quoted(t), n)
            }
            '0'..='9' => number(s),
            '.' if s[1..].starts_with(|c: char| c.is_ascii_digit()) => number(s),
            '?' => {
                let two = s.starts_with("??");
                let t = &s[1 + usize::from(two)..];
                let n = t.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(t.len());
                (Tok::Param(t[..n].into(), two), 1 + usize::from(two) + n)
            }
            c if c.is_alphabetic() || c == '_' || c == '@' => {
                let n = s.find(|c: char| !c.is_alphanumeric() && !"_@".contains(c)).unwrap_or(s.len());
                (Tok::Word(s[..n].into()), n)
            }
            _ => match OPS.iter().find(|o| s.starts_with(**o)) {
                Some(o) => (Tok::Op(o), o.len()),
                None => return self.fail(start, format!("token recognition error at: '{c}'")),
            },
        };
        Ok((tok, Span { start, end: start + len }))
    }

    fn string(&self, s: &str) -> Res<(Tok, usize)> {
        if let Some(t) = s.strip_prefix("\"\"\"") {
            let Some(n) = t.find("\"\"\"") else { return self.fail(self.pos, "a string does not end") };
            // Up to two more of them belong to the string.
            let n = n + t[n + 3..].chars().take(2).take_while(|c| *c == '"').count();
            return Ok((Tok::Str(t[..n].into()), n + 6));
        }
        let mut out = String::new();
        let mut it = s.char_indices().skip(1);
        while let Some((i, c)) = it.next() {
            match c {
                '"' => return Ok((Tok::Str(out), i + 1)),
                '\n' => break,
                '\\' => match it.next().map(|x| x.1) {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(c @ ('"' | '\\')) => out.push(c),
                    Some('u') if s[i + 2..].starts_with('{') => {
                        let hex = s[i + 3..].split('}').next().unwrap_or("");
                        match u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                            Some(c) => out.push(c),
                            None => return self.fail(self.pos + i, "a bad escape"),
                        }
                        it.nth(hex.chars().count() + 1);
                    }
                    _ => return self.fail(self.pos + i, "a bad escape, a backslash is written \\\\"),
                },
                c => out.push(c),
            }
        }
        self.fail(self.pos, "a string does not end")
    }

    /// In quotes, which are written twice inside.
    fn doubled(&self, s: &str, q: char) -> Res<(String, usize)> {
        let mut out = String::new();
        let mut it = s.char_indices().skip(1).peekable();
        while let Some((i, c)) = it.next() {
            if c != q {
                out.push(c);
            } else if it.peek().is_some_and(|x| x.1 == q) {
                out.push(q);
                it.next();
            } else {
                return Ok((out, i + 1));
            }
        }
        self.fail(self.pos, format!("no closing {q}"))
    }

    pub fn peek(&mut self) -> Res<&Tok> {
        if self.peeked.is_none() {
            self.peeked = Some(self.scan()?);
        }
        Ok(self.peeked.as_ref().map_or(&Tok::End, |p| &p.0))
    }

    /// Where the next token begins.
    pub fn at(&mut self) -> Res<usize> {
        self.peek()?;
        Ok(self.peeked.as_ref().map_or(self.pos, |p| p.1.start))
    }

    /// Whether something comes after the next token.
    pub fn then(&mut self, o: &str) -> Res<bool> {
        self.peek()?;
        let end = self.peeked.as_ref().map_or(self.pos, |p| p.1.end);
        Ok(self.text[end..].trim_start().starts_with(o))
    }

    /// Characters of some kind, whatever they are elsewhere, and where they begin.
    pub fn raw(&mut self, ok: impl Fn(char) -> bool) -> Res<(String, usize)> {
        let s = self.rest()?;
        let n = s.find(|c| !ok(c)).unwrap_or(s.len());
        let at = self.pos;
        self.pos += n;
        self.last = self.pos;
        self.peeked = None;
        Ok((s[..n].into(), at))
    }

    pub fn take(&mut self) -> Res<(Tok, Span)> {
        self.peek()?;
        let Some((t, s)) = self.peeked.take() else { return self.fail(self.pos, "unexpected end") };
        self.pos = s.end;
        self.last = s.end;
        Ok((t, s))
    }

    /// From some place to the end of the last token.
    pub fn since(&self, start: usize) -> Span {
        Span { start, end: self.last.max(start) }
    }

    pub fn is_op(&mut self, o: &str) -> Res<bool> {
        Ok(matches!(self.peek()?, Tok::Op(x) if *x == o))
    }

    pub fn op(&mut self, o: &str) -> Res<bool> {
        let there = self.is_op(o)?;
        if there {
            self.take()?;
        }
        Ok(there)
    }

    /// One of several operators.
    pub fn one_of(&mut self, l: &[&'static str]) -> Res<Option<&'static str>> {
        let Tok::Op(o) = self.peek()? else { return Ok(None) };
        let found = l.iter().find(|x| *x == o).copied();
        if found.is_some() {
            self.take()?;
        }
        Ok(found)
    }

    pub fn is_word(&mut self, w: &str) -> Res<bool> {
        Ok(matches!(self.peek()?, Tok::Word(x) if x.eq_ignore_ascii_case(w)))
    }

    pub fn word(&mut self, w: &str) -> Res<bool> {
        let there = self.is_word(w)?;
        if there {
            self.take()?;
        }
        Ok(there)
    }

    /// Several words after each other, or none of them.
    pub fn words(&mut self, l: &[&str]) -> Res<bool> {
        let (pos, last, peeked) = (self.pos, self.last, self.peeked.clone());
        for w in l {
            if !self.word(w)? {
                (self.pos, self.last, self.peeked) = (pos, last, peeked);
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn need_op(&mut self, o: &str) -> Res<()> {
        if self.op(o)? {
            return Ok(());
        }
        self.unexpected(&format!("'{o}'"))
    }

    pub fn need_word(&mut self, w: &str) -> Res<()> {
        if self.word(w)? {
            return Ok(());
        }
        self.unexpected(&w.to_uppercase())
    }

    pub fn unexpected<T>(&mut self, wanted: &str) -> Res<T> {
        let at = self.at()?;
        let what = match self.peek()? {
            Tok::End => "<EOF>".to_string(),
            _ => self.peeked.as_ref().map_or("", |p| &self.text[p.1.start..p.1.end]).to_string(),
        };
        self.fail(at, format!("mismatched input '{what}' expecting {wanted}"))
    }

    pub fn number(&mut self) -> Res<usize> {
        match self.take()? {
            (Tok::Int(s), at) => match s.parse() {
                Ok(n) => Ok(n),
                Err(_) => self.fail(at.start, format!("number [{s}] is too large")),
            },
            (Tok::Param(p, _), at) => {
                let p = self.param(&p, at.start)?;
                match p.value.as_int().and_then(|n| usize::try_from(n).ok()) {
                    Some(n) => Ok(n),
                    None => self.fail(at.start, "expected a whole number that is not negative"),
                }
            }
            (_, at) => self.fail(at.start, "expected a whole number that is not negative"),
        }
    }

    pub fn string_value(&mut self) -> Res<String> {
        match self.take()? {
            (Tok::Str(s), _) => Ok(s),
            (Tok::Param(p, _), at) => match self.param(&p, at.start)?.value {
                Val::Str(s) => Ok(s.to_string()),
                _ => self.fail(at.start, "expected a string"),
            },
            (_, at) => self.fail(at.start, "expected a string"),
        }
    }

    pub fn param(&mut self, name: &str, at: usize) -> Res<Param> {
        let found = match name.parse::<usize>() {
            Ok(n) => self.params.get(n.wrapping_sub(1)),
            Err(_) if name.is_empty() => {
                self.next_param += 1;
                self.params.get(self.next_param - 1)
            }
            Err(_) => self.params.iter().find(|p| p.name.as_deref() == Some(name)),
        };
        match found {
            Some(p) => Ok(p.clone()),
            None if name.is_empty() => self.fail(at, "Not enough actual parameters"),
            None => self.fail(at, format!("Unknown query parameter [{name}]")),
        }
    }

    /// Counts a level that a chain of operators adds.
    pub fn link(&mut self) -> Res<()> {
        self.links += 1;
        if self.links > LINKS {
            return self.fail(self.last, "the query has too many operators after each other");
        }
        Ok(())
    }
}

fn number(s: &str) -> (Tok, usize) {
    let digits = |s: &str| s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let mut n = digits(s);
    let mut whole = true;
    // `1.max` is none, but `1.` is.
    if s[n..].starts_with('.') && !s[n + 1..].starts_with(|c: char| c.is_alphabetic() || c == '.') {
        n += 1 + digits(&s[n + 1..]);
        whole = false;
    }
    if s[n..].starts_with(['e', 'E']) {
        let sign = usize::from(s[n + 1..].starts_with(['+', '-']));
        let d = digits(&s[n + 1 + sign..]);
        if d > 0 {
            n += 1 + sign + d;
            whole = false;
        }
    }
    (if whole { Tok::Int(s[..n].into()) } else { Tok::Dec(s[..n].into()) }, n)
}

/// The value of a whole number, with the smallest type that it fits into.
pub fn whole(s: &str, at: Span, negative: bool) -> Node {
    let n: Option<i64> = if negative { format!("-{s}").parse().ok() } else { s.parse().ok() };
    match n {
        Some(n) if i32::try_from(n).is_ok() => Node::lit(at, Val::Int(n), Ty::Int),
        Some(n) => Node::lit(at, Val::Int(n), Ty::Long),
        None => {
            let f: f64 = s.parse().unwrap_or(f64::INFINITY);
            if !negative && s.parse::<u64>().is_ok() {
                return Node::lit(at, Val::Num(f), Ty::Unsigned);
            }
            Node::lit(at, Val::Num(if negative { -f } else { f }), Ty::Double)
        }
    }
}

pub fn real(s: &str, at: Span, negative: bool) -> Node {
    let f: f64 = s.parse().unwrap_or(f64::NAN);
    Node::lit(at, Val::Num(if negative { -f } else { f }), Ty::Double)
}
