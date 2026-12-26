//! Reads the part of Ruby that Logstash filters are written in: expressions, conditions, loops,
//! blocks, methods. No classes, no global variables, no `eval`.

use std::collections::HashSet;
use std::sync::Arc;

use super::{methods, pattern, statics, Block, Ex, Func, Lang, Lit, Op, Scope, Script, St, DEPTH, LINKS};

#[derive(Debug, Clone, PartialEq)]
enum T {
    Id(String),
    /// Starts with a capital, may hold `::`.
    Const(String),
    /// `name:` in a hash or call.
    Label(String),
    IVar(String),
    Group(usize),
    Int(i64),
    Float(f64),
    Text(Vec<Piece>),
    Words(Vec<String>),
    Regex(Vec<Piece>, String),
    Op(&'static str),
    Newline,
    End,
}

#[derive(Debug, Clone, PartialEq)]
enum Piece {
    Text(String),
    /// The source of `#{...}` and its line.
    Code(String, usize),
}

#[derive(Debug, Clone)]
struct Token {
    t: T,
    line: usize,
    /// A space comes before it.
    space: bool,
    /// And after it.
    after: bool,
}

const OPS: [&str; 61] = [
    "**=", "||=", "&&=", "<<=", ">>=", "<=>", "===", "...", "**", "&.", "=>", "->", "::", "&&", "||", "==",
    "!=", "=~", "!~", "<=", ">=", "<<", ">>", "+=", "-=", "*=", "/=", "%=", "|=", "&=", "^=", "..", "(", ")",
    "[", "]", "{", "}", ".", ",", ";", ":", "?", "+", "-", "*", "/", "%", "<", ">", "=", "!", "~", "&", "|",
    "^", "@", "$", "\\", "`", "#",
];

const KEYWORDS: &str =
    " if unless else elsif end while until for in do then and or not return next break case when \
    begin rescue ensure def true false nil redo retry yield class module self defined? raise loop ";

fn keyword(s: &str) -> bool {
    KEYWORDS.contains(&format!(" {s} "))
}

type Res<T> = Result<T, String>;

struct Lexer {
    b: Vec<char>,
    i: usize,
    line: usize,
}

impl Lexer {
    fn at(&self, n: usize) -> Option<char> {
        self.b.get(self.i + n).copied()
    }

    fn escape(&mut self, out: &mut String) {
        self.i += 1;
        let Some(c) = self.at(0) else { return };
        match c {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            '0' => out.push('\0'),
            'e' => out.push('\x1b'),
            's' => out.push(' '),
            'u' | 'x' => {
                let braces = self.at(1) == Some('{');
                let start = self.i + 1 + usize::from(braces);
                let max = if c == 'x' { 2 } else { 4 + 2 * usize::from(braces) };
                let hex: String = self.b[start.min(self.b.len())..]
                    .iter()
                    .take(max)
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                out.extend(u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32));
                self.i = start + hex.len() - usize::from(!braces);
            }
            '\n' => self.line += 1,
            c => out.push(c),
        }
        self.i += 1;
    }

    /// Text up to `close`, with `#{}` if asked for. Patterns keep their escapes.
    fn text(&mut self, open: char, close: char, inter: bool, regex: bool) -> Res<Vec<Piece>> {
        let line = self.line;
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut depth = 0;
        loop {
            let Some(c) = self.at(0) else { return Err(format!("line {line}: text without an end")) };
            if c == '\n' {
                self.line += 1;
            }
            if c == '\\' {
                match self.at(1) {
                    _ if regex => {
                        if self.at(1) != Some('/') {
                            cur.push('\\');
                        }
                        cur.extend(self.at(1));
                        self.i += 2;
                    }
                    _ if inter => self.escape(&mut cur),
                    Some(n) if n == close || n == '\\' || n == open => {
                        cur.push(n);
                        self.i += 2;
                    }
                    _ => {
                        cur.push('\\');
                        self.i += 1;
                    }
                }
                continue;
            }
            if inter && c == '#' && self.at(1) == Some('{') {
                self.i += 2;
                let (start, mut d, mut quote) = (self.i, 1, None);
                while let Some(c) = self.at(0) {
                    match (quote, c) {
                        (Some(_), '\\') => self.i += 1,
                        (Some(q), c) if c == q => quote = None,
                        (Some(_), _) => {}
                        (None, '"' | '\'') => quote = Some(c),
                        (None, '{') => d += 1,
                        (None, '}') => d -= 1,
                        _ => {}
                    }
                    if d == 0 {
                        break;
                    }
                    self.i += 1;
                }
                if !cur.is_empty() {
                    out.push(Piece::Text(std::mem::take(&mut cur)));
                }
                out.push(Piece::Code(self.b[start..self.i.min(self.b.len())].iter().collect(), self.line));
                self.i += 1;
                continue;
            }
            if c == close && depth == 0 {
                self.i += 1;
                break;
            }
            if open != close {
                depth += i32::from(c == open) - i32::from(c == close);
            }
            cur.push(c);
            self.i += 1;
        }
        if !cur.is_empty() || out.is_empty() {
            out.push(Piece::Text(cur));
        }
        Ok(out)
    }

    fn flags(&mut self) -> String {
        let s = self.i;
        while self.at(0).is_some_and(|c| c.is_ascii_alphabetic()) {
            self.i += 1;
        }
        self.b[s..self.i].iter().collect()
    }

    fn name(&mut self) -> String {
        let s = self.i;
        while self.at(0).is_some_and(|c| c.is_alphanumeric() || c == '_') {
            self.i += 1;
        }
        self.b[s..self.i].iter().collect()
    }
}

fn lex(s: &str, line: usize) -> Res<Vec<Token>> {
    let mut l = Lexer { b: s.chars().collect(), i: 0, line };
    let mut out: Vec<Token> = Vec::new();
    let mut brackets = 0i32;
    while let Some(c) = l.at(0) {
        let space = l.i == 0 || l.b[l.i - 1].is_whitespace();
        if c == '\n' {
            l.line += 1;
            l.i += 1;
            // A line that starts with a dot goes on with the one before.
            let mut j = l.i;
            while l.b.get(j).is_some_and(|c| c.is_whitespace()) {
                j += 1;
            }
            let goes_on = (l.b.get(j) == Some(&'.') && l.b.get(j + 1) != Some(&'.'))
                || (l.b.get(j) == Some(&'&') && l.b.get(j + 1) == Some(&'.'));
            if !goes_on && !matches!(out.last(), None | Some(Token { t: T::Newline, .. })) {
                out.push(Token { t: T::Newline, line: l.line - 1, space, after: true });
            }
            continue;
        }
        if c.is_whitespace() {
            l.i += 1;
            continue;
        }
        if c == '#' {
            while l.at(0).is_some_and(|c| c != '\n') {
                l.i += 1;
            }
            continue;
        }
        if c == '\\' && l.at(1) == Some('\n') {
            l.i += 2;
            l.line += 1;
            continue;
        }
        let line = l.line;
        let prev = out.last().map(|t| &t.t);
        let after_dot = matches!(prev, Some(T::Op("." | "&.")));
        // Whether a value has just ended, which makes `/` a division and `[` an index.
        let value = match prev {
            Some(T::Id(w)) => {
                after_dot || !keyword(w) || matches!(w.as_str(), "end" | "self" | "true" | "false" | "nil")
            }
            Some(T::Op(")" | "]" | "}")) => true,
            Some(T::Op(_) | T::Newline | T::Label(_)) | None => false,
            Some(_) => true,
        };
        let name_before = matches!(prev, Some(T::Id(_)));
        let next_space = l.at(1).is_none_or(char::is_whitespace);
        // `split /x/` but not `a / b`.
        let starts = !value || (name_before && space && !next_space && l.at(1) != Some('='));
        let t = match c {
            '"' | '\'' => {
                l.i += 1;
                let t = l.text(c, c, c == '"', false)?;
                if l.at(0) == Some(':') && l.at(1) != Some(':') && !matches!(prev, Some(T::Op("?"))) {
                    if let [Piece::Text(s)] = &t[..] {
                        // `{ "a": 1 }`
                        l.i += 1;
                        out.push(Token { t: T::Label(s.clone()), line, space, after: true });
                        continue;
                    }
                }
                T::Text(t)
            }
            '/' if starts => {
                l.i += 1;
                let t = l.text('/', '/', true, true)?;
                T::Regex(t, l.flags())
            }
            '%' if starts && matches!(l.at(1), Some('w' | 'i' | 'q' | 'Q' | 'r' | '(' | '[' | '{' | '|')) => {
                let kind = l.at(1).filter(|c| c.is_alphabetic());
                l.i += 1 + usize::from(kind.is_some());
                let open = l.at(0).ok_or("the script ends in the middle")?;
                let close = match open {
                    '(' => ')',
                    '[' => ']',
                    '{' => '}',
                    '<' => '>',
                    c => c,
                };
                l.i += 1;
                let t = l.text(open, close, !matches!(kind, Some('w' | 'i' | 'q')), kind == Some('r'))?;
                match (kind, &t[..]) {
                    (Some('w' | 'i'), [Piece::Text(s)]) => {
                        T::Words(s.split_whitespace().map(str::to_string).collect())
                    }
                    (Some('r'), _) => T::Regex(t, l.flags()),
                    _ => T::Text(t),
                }
            }
            ':' if l.at(1) == Some('"') && !value => {
                l.i += 2;
                T::Text(l.text('"', '"', true, false)?)
            }
            ':' if l.at(1).is_some_and(|c| c.is_alphabetic() || c == '_') && (!value || space) => {
                l.i += 1;
                let mut n = l.name();
                if matches!(l.at(0), Some('?' | '!')) {
                    n.extend(l.at(0));
                    l.i += 1;
                }
                T::Text(vec![Piece::Text(n)])
            }
            ':' if matches!(prev, Some(T::Op("(" | ",")))
                && matches!(l.at(1), Some('+' | '-' | '*' | '&' | '|')) =>
            {
                l.i += 2;
                T::Text(vec![Piece::Text(l.b[l.i - 1].to_string())])
            }
            '@' => {
                l.i += 1;
                if l.at(0) == Some('@') {
                    l.i += 1;
                }
                T::IVar(format!("@{}", l.name()))
            }
            '$' if l.at(1).is_some_and(|c| c.is_ascii_digit()) => {
                l.i += 1;
                T::Group(l.name().parse().map_err(|_| format!("line {line}: bad group"))?)
            }
            '$' if l.at(1) == Some('~') => {
                l.i += 2;
                T::Group(0)
            }
            '$' => return Err(format!("line {line}: global variables are not supported")),
            '?' if !value
                && l.at(1).is_some_and(char::is_alphanumeric)
                && !l.at(2).is_some_and(char::is_alphanumeric) =>
            {
                l.i += 2;
                T::Text(vec![Piece::Text(l.b[l.i - 1].to_string())])
            }
            c if c.is_ascii_digit() => {
                let s = l.i;
                let hex = c == '0' && matches!(l.at(1), Some('x' | 'b'));
                if hex {
                    let radix = if l.at(1) == Some('x') { 16 } else { 2 };
                    l.i += 2;
                    let n = l.name().replace('_', "");
                    T::Int(i64::from_str_radix(&n, radix).map_err(|_| format!("line {line}: bad number"))?)
                } else {
                    let mut float = false;
                    while let Some(c) = l.at(0) {
                        match c {
                            '0'..='9' | '_' => {}
                            '.' if !float && l.at(1).is_some_and(|c| c.is_ascii_digit()) => float = true,
                            'e' | 'E'
                                if l.at(1).is_some_and(|c| c.is_ascii_digit())
                                    || (matches!(l.at(1), Some('-' | '+'))
                                        && l.at(2).is_some_and(|c| c.is_ascii_digit())) =>
                            {
                                float = true;
                                l.i += 1;
                            }
                            _ => break,
                        }
                        l.i += 1;
                    }
                    let n: String = l.b[s..l.i].iter().filter(|c| **c != '_').collect();
                    let bad = |_| format!("line {line}: bad number {n}");
                    if float {
                        T::Float(n.parse().map_err(|_: std::num::ParseFloatError| bad(()))?)
                    } else {
                        T::Int(n.parse().map_err(|_: std::num::ParseIntError| bad(()))?)
                    }
                }
            }
            c if c.is_alphabetic() || c == '_' => {
                let mut n = l.name();
                let q = matches!(l.at(0), Some('?' | '!')) && l.at(1) != Some('=');
                // `x ? a : b` has a space before the question mark, `empty?` does not.
                if q && !(l.at(0) == Some('?') && l.at(1) == Some(':') && l.at(2) == Some(':')) {
                    n.extend(l.at(0));
                    l.i += 1;
                }
                if l.at(0) == Some(':')
                    && l.at(1) != Some(':')
                    && !after_dot
                    && !matches!(prev, Some(T::Op("?")))
                {
                    l.i += 1;
                    T::Label(n)
                } else if c.is_uppercase() && !after_dot {
                    while l.at(0) == Some(':')
                        && l.at(1) == Some(':')
                        && l.at(2).is_some_and(char::is_uppercase)
                    {
                        l.i += 2;
                        n = format!("{n}::{}", l.name());
                    }
                    T::Const(n)
                } else {
                    T::Id(n)
                }
            }
            _ => {
                let op = OPS.iter().find(|o| o.chars().enumerate().all(|(k, c)| l.at(k) == Some(c)));
                let op = op.ok_or_else(|| format!("line {line}: unexpected character '{c}'"))?;
                l.i += op.len();
                brackets += i32::from(matches!(*op, "(" | "[")) - i32::from(matches!(*op, ")" | "]"));
                if matches!(*op, "<<") && !value && l.at(0).is_some_and(|c| c == '~' || c == '-') {
                    return Err(format!("line {line}: here-documents are not supported"));
                }
                T::Op(op)
            }
        };
        let after = l.at(0).is_none_or(char::is_whitespace);
        out.push(Token { t, line, space, after });
    }
    let _ = brackets;
    out.push(Token { t: T::Newline, line: l.line, space: true, after: true });
    out.push(Token { t: T::End, line: l.line, space: true, after: true });
    Ok(out)
}

struct Parser {
    t: Vec<Token>,
    i: usize,
    scope: Scope,
    funcs: Vec<(String, Option<Func>)>,
    globals: HashSet<String>,
    depth: usize,
    links: usize,
    /// Inside the head of `while x do`, where `do` does not start a block.
    no_do: bool,
}

/// Reads the code of a filter. `globals` are the names that mean something, such as `event`.
pub fn parse(s: &str, globals: &[&str]) -> Res<Script> {
    let t = lex(s, 1)?;
    let mut funcs = Vec::new();
    for w in t.windows(2) {
        if let [Token { t: T::Id(d), .. }, Token { t: T::Id(n), .. }] = w {
            if d == "def" {
                funcs.push((n.clone(), None));
            }
        }
    }
    let globals = globals.iter().map(|s| s.to_string()).collect();
    let mut p = Parser { t, i: 0, scope: Scope::default(), funcs, globals, depth: 0, links: 0, no_do: false };
    let body = p.body(&[])?;
    if p.peek() != &T::End {
        return p.unexpected();
    }
    let funcs = p.funcs.into_iter().map(|(n, f)| f.ok_or_else(|| format!("method {n} has no body")));
    Ok(Script { lang: Lang::Ruby, body, slots: p.scope.slots, funcs: funcs.collect::<Res<_>>()? })
}

impl Parser {
    fn peek(&self) -> &T {
        &self.t[self.i].t
    }

    fn ahead(&self, n: usize) -> &T {
        self.t.get(self.i + n).map_or(&T::End, |t| &t.t)
    }

    fn next(&mut self) -> T {
        let t = self.t[self.i].t.clone();
        if self.i + 1 < self.t.len() {
            self.i += 1;
        }
        t
    }

    fn fail<X>(&self, m: impl std::fmt::Display) -> Res<X> {
        Err(format!("line {}: {m}", self.t[self.i].line))
    }

    /// Counts what makes the tree higher without a bracket: `a + b + c`, `a.b.c`.
    fn link(&mut self) -> Res<()> {
        self.links += 1;
        if self.links > LINKS {
            return self.fail("this expression is too long");
        }
        Ok(())
    }

    /// The expression has ended instead.
    fn unlink<T>(&mut self, t: T) -> Res<T> {
        self.links -= 1;
        Ok(t)
    }

    /// Of things beside each other, only the highest counts, which is kept in `high`.
    fn beside<T>(&mut self, high: &mut usize, f: impl FnOnce(&mut Self) -> Res<T>) -> Res<T> {
        let before = self.links;
        let r = f(self);
        *high = (*high).max(self.links);
        self.links = before;
        r
    }

    fn unexpected<X>(&self) -> Res<X> {
        let t = match self.peek() {
            T::End => "the end of the script".into(),
            T::Newline => "the end of the line".into(),
            T::Op(o) => format!("'{o}'"),
            T::Id(i) | T::Const(i) => format!("'{i}'"),
            T::Label(i) => format!("'{i}:'"),
            _ => "a value".into(),
        };
        self.fail(format!("did not expect {t} here"))
    }

    fn is(&self, w: &str) -> bool {
        match self.peek() {
            T::Op(o) => *o == w,
            T::Id(i) => i == w,
            _ => false,
        }
    }

    fn eat(&mut self, w: &str) -> bool {
        let y = self.is(w);
        if y {
            self.next();
        }
        y
    }

    fn need(&mut self, w: &str) -> Res<()> {
        if self.eat(w) {
            return Ok(());
        }
        match self.unexpected::<()>() {
            Err(e) => Err(format!("{e}, '{w}' is missing")),
            Ok(()) => Ok(()),
        }
    }

    fn lines(&mut self) {
        while matches!(self.peek(), T::Newline) || self.is(";") {
            self.next();
        }
    }

    fn newlines(&mut self) {
        while matches!(self.peek(), T::Newline) {
            self.next();
        }
    }

    /// Statements up to one of the words, which is left for the caller.
    fn body(&mut self, ends: &[&str]) -> Res<Vec<St>> {
        self.depth += 1;
        if self.depth > DEPTH {
            return self.fail("too many blocks inside each other");
        }
        let mut out = Vec::new();
        let mut high = self.links;
        loop {
            self.lines();
            if ends.iter().any(|e| self.is(e)) || self.peek() == &T::End {
                self.depth -= 1;
                self.links = high;
                return Ok(out);
            }
            out.push(self.beside(&mut high, Self::stmt)?);
            if !matches!(self.peek(), T::Newline | T::End)
                && !self.is(";")
                && !ends.iter().any(|e| self.is(e))
            {
                return self.unexpected();
            }
        }
    }

    fn stmt(&mut self) -> Res<St> {
        let mut s = self.simple()?;
        loop {
            self.link()?;
            if self.eat("if") {
                s = St::If(self.low()?, vec![s], vec![]);
            } else if self.eat("unless") {
                s = St::If(Ex::Not(Box::new(self.low()?)), vec![s], vec![]);
            } else if self.eat("while") {
                s = St::While(self.low()?, vec![s], false);
            } else if self.eat("until") {
                s = St::While(Ex::Not(Box::new(self.low()?)), vec![s], false);
            } else if self.eat("rescue") {
                s = St::Try(vec![s], None, vec![St::Ex(self.low()?)], vec![]);
            } else {
                return self.unlink(s);
            }
        }
    }

    fn ends_here(&self) -> bool {
        matches!(self.peek(), T::Newline | T::End)
            || [";", "}", "if", "unless", "end", ")"].iter().any(|w| self.is(w))
    }

    fn simple(&mut self) -> Res<St> {
        let T::Id(w) = self.peek().clone() else { return Ok(St::Ex(self.low()?)) };
        Ok(match w.as_str() {
            "return" | "next" | "break" => {
                self.next();
                let v = if self.ends_here() { None } else { Some(self.list_of_values()?) };
                match w.as_str() {
                    "return" => St::Return(v),
                    "next" => St::Next(v),
                    _ => St::Break,
                }
            }
            "raise" => {
                self.next();
                if self.ends_here() {
                    return Ok(St::Throw(Ex::Lit(Lit::Str("unhandled exception".into()))));
                }
                let paren = self.eat("(");
                let mut e = self.expr()?;
                if self.eat(",") {
                    e = self.expr()?;
                }
                if paren {
                    self.need(")")?;
                }
                St::Throw(e)
            }
            "require" | "require_relative" | "java_import" => {
                self.next();
                let paren = self.eat("(");
                let T::Text(t) = self.next() else { return self.fail("expected the name of a library") };
                if paren {
                    self.need(")")?;
                }
                match &t[..] {
                    [Piece::Text(n)]
                        if matches!(
                            n.as_str(),
                            "json"
                                | "time"
                                | "date"
                                | "uri"
                                | "cgi"
                                | "base64"
                                | "digest"
                                | "digest/sha2"
                                | "securerandom"
                                | "set"
                                | "openssl"
                                | "bigdecimal"
                        ) => {}
                    [Piece::Text(n)] => return self.fail(format!("library '{n}' is not available")),
                    _ => return self.fail("expected the name of a library"),
                }
                St::Ex(Ex::Lit(Lit::Null))
            }
            "def" => {
                self.next();
                let T::Id(name) = self.next() else { return self.fail("expected the name of a method") };
                let outer = std::mem::take(&mut self.scope);
                let paren = self.eat("(");
                let mut params = 0;
                let mut defaults = Vec::new();
                while let T::Id(n) = self.peek().clone() {
                    self.next();
                    let s = self.scope.add(&n);
                    params += 1;
                    if self.eat("=") {
                        let v = self.expr()?;
                        defaults.push(St::If(
                            Ex::Is(Box::new(Ex::Var(s)), super::Ty::Null),
                            vec![St::Let(s, None, Some(v))],
                            vec![],
                        ));
                    }
                    if !self.eat(",") {
                        break;
                    }
                }
                if paren {
                    self.need(")")?;
                }
                let body = self.rescued()?;
                self.need("end")?;
                let inner = std::mem::replace(&mut self.scope, outer);
                let f = Func { params, slots: inner.slots, body: [defaults, body].concat() };
                if let Some(e) = self.funcs.iter_mut().find(|(n, f)| *n == name && f.is_none()) {
                    e.1 = Some(f);
                }
                St::Ex(Ex::Lit(Lit::Null))
            }
            "while" | "until" => {
                self.next();
                let c = self.head()?;
                self.eat("do");
                let b = self.body(&["end"])?;
                self.need("end")?;
                St::While(if w == "until" { Ex::Not(Box::new(c)) } else { c }, b, false)
            }
            "for" => {
                self.next();
                let mut slots = Vec::new();
                loop {
                    let T::Id(n) = self.next() else { return self.fail("expected a name") };
                    slots.push(self.var(&n));
                    if !self.eat(",") {
                        break;
                    }
                }
                self.need("in")?;
                let e = self.head()?;
                self.eat("do");
                let b = self.body(&["end"])?;
                self.need("end")?;
                St::Each(slots, e, b)
            }
            _ => St::Ex(self.low()?),
        })
    }

    fn head(&mut self) -> Res<Ex> {
        let old = std::mem::replace(&mut self.no_do, true);
        let e = self.low();
        self.no_do = old;
        e
    }

    fn var(&mut self, n: &str) -> usize {
        self.scope.find(n).unwrap_or_else(|| self.scope.add(n))
    }

    /// A body that may have `rescue` and `ensure` before its `end`.
    fn rescued(&mut self) -> Res<Vec<St>> {
        let body = self.body(&["end", "rescue", "ensure"])?;
        let (mut slot, mut handler, mut ensure, mut any) = (None, vec![], vec![], false);
        while self.eat("rescue") {
            while let T::Const(_) = self.peek() {
                self.next();
                self.eat(",");
            }
            let mut s = None;
            if self.eat("=>") {
                let T::Id(n) = self.next() else { return self.fail("expected a name") };
                s = Some(self.var(&n));
            }
            self.eat("then");
            let h = self.body(&["end", "rescue", "ensure"])?;
            if !any {
                (slot, handler, any) = (s, h, true);
            }
        }
        if self.eat("ensure") {
            ensure = self.body(&["end"])?;
        }
        Ok(match (any, ensure.is_empty()) {
            (false, true) => body,
            (true, _) => vec![St::Try(body, slot, handler, ensure)],
            (false, false) => {
                // Run it in both cases, and pass the error on.
                let s = self.scope.add("");
                let again = St::Throw(Ex::Prop(Box::new(Ex::Var(s)), "message".into(), false));
                vec![St::Try(body, Some(s), vec![again], ensure)]
            }
        })
    }

    /// `and`, `or` and `not`, which bind less than everything else.
    fn low(&mut self) -> Res<Ex> {
        let mut l = self.low_not()?;
        loop {
            self.link()?;
            if self.eat("and") {
                self.newlines();
                l = Ex::And(Box::new((l, self.low_not()?)));
            } else if self.eat("or") {
                self.newlines();
                l = Ex::Or(Box::new((l, self.low_not()?)));
            } else {
                return self.unlink(l);
            }
        }
    }

    fn low_not(&mut self) -> Res<Ex> {
        let mut n = 0;
        while self.eat("not") {
            self.link()?;
            n += 1;
        }
        let e = self.expr()?;
        Ok((0..n).fold(e, |e, _| Ex::Not(Box::new(e))))
    }

    fn list_of_values(&mut self) -> Res<Ex> {
        let e = self.expr()?;
        if !self.is(",") {
            return Ok(e);
        }
        let mut l = vec![e];
        while self.eat(",") {
            self.newlines();
            l.push(self.expr()?);
        }
        Ok(Ex::List(l))
    }

    fn expr(&mut self) -> Res<Ex> {
        self.depth += 1;
        if self.depth > DEPTH {
            return self.fail("too many brackets inside each other");
        }
        let e = self.assignment();
        self.depth -= 1;
        e
    }

    /// A name that is assigned to exists from there on.
    fn place(&mut self) -> Option<Ex> {
        let T::Id(n) = self.peek().clone() else { return None };
        if keyword(&n) || self.globals.contains(&n) {
            return None;
        }
        let assigned = matches!(
            self.ahead(1),
            T::Op("=" | "+=" | "-=" | "*=" | "/=" | "%=" | "**=" | "||=" | "&&=" | "<<=" | "|=" | "&=")
        );
        assigned.then(|| {
            self.next();
            Ex::Var(self.var(&n))
        })
    }

    /// `a, b = ...`
    fn spread(&mut self) -> Res<Option<Ex>> {
        let mut k = 0;
        let mut names = Vec::new();
        loop {
            match self.ahead(k) {
                T::Id(n) if !keyword(n) => names.push(n.clone()),
                T::Op("*") => {}
                _ => return Ok(None),
            }
            match self.ahead(k + 1) {
                T::Op(",") => k += 2,
                T::Op("=") if names.len() > 1 => break,
                _ => return Ok(None),
            }
        }
        // Only at the start of a statement: `f(a, b = 1)` is something else.
        if self.i > 0
            && !matches!(self.t[self.i - 1].t, T::Newline | T::Op(";" | "{" | "|"))
            && !self.word_before()
        {
            return Ok(None);
        }
        self.i += k + 2;
        self.newlines();
        let to = names.iter().map(|n| Ex::Var(self.var(n))).collect();
        Ok(Some(Ex::Spread(to, Box::new(self.list_of_values()?))))
    }

    fn word_before(&self) -> bool {
        matches!(&self.t[self.i - 1].t, T::Id(w) if matches!(w.as_str(), "do" | "then" | "else" | "begin"))
    }

    fn assignment(&mut self) -> Res<Ex> {
        if let Some(e) = self.spread()? {
            return Ok(e);
        }
        let l = match self.place() {
            Some(v) => v,
            None => self.ternary()?,
        };
        let op = match self.peek() {
            T::Op("=") => None,
            T::Op("+=") => Some(Op::Add),
            T::Op("-=") => Some(Op::Sub),
            T::Op("*=") => Some(Op::Mul),
            T::Op("/=") => Some(Op::Div),
            T::Op("%=") => Some(Op::Mod),
            T::Op("**=") => Some(Op::Pow),
            T::Op("<<=") => Some(Op::Shl),
            T::Op("|=") => Some(Op::BitOr),
            T::Op("&=") => Some(Op::BitAnd),
            T::Op("||=" | "&&=") => {
                let or = self.next() == T::Op("||=");
                self.newlines();
                let v = self.expr()?;
                if or {
                    return Ok(Ex::SetIfNot(Box::new((l, v))));
                }
                return Ok(Ex::And(Box::new((l.clone(), Ex::Set(Box::new((l, v)), None)))));
            }
            _ => return Ok(l),
        };
        if !matches!(l, Ex::Var(_) | Ex::Index(..) | Ex::Global(_))
            && !matches!(&l, Ex::Call(_, _, a, None, _) if a.is_empty())
        {
            return self.fail("cannot assign to this");
        }
        self.next();
        self.newlines();
        // `x = a, b` makes a list, and `x = y rescue z` belongs together.
        let mut v = if matches!(l, Ex::Var(_)) && op.is_none() && self.depth == 2 {
            self.list_of_values()?
        } else {
            self.expr()?
        };
        if self.is("rescue") {
            self.next();
            v = Ex::Do(vec![St::Try(vec![St::Ex(v)], None, vec![St::Ex(self.expr()?)], vec![])]);
        }
        Ok(Ex::Set(Box::new((l, v)), op))
    }

    fn ternary(&mut self) -> Res<Ex> {
        let c = self.range()?;
        if self.is("?") {
            self.next();
            self.newlines();
            let a = self.expr()?;
            self.newlines();
            // `x ? a : b` where the lexer took `a :` for something else is not a problem: labels
            // are only made without a space.
            if let T::Label(_) = self.peek() {
                return self.fail("put a space before the ':'");
            }
            self.need(":")?;
            self.newlines();
            return Ok(Ex::Cond(Box::new((c, a, self.expr()?))));
        }
        Ok(c)
    }

    fn range(&mut self) -> Res<Ex> {
        let a = self.binary(1)?;
        if self.is("..") || self.is("...") {
            let open = self.next() == T::Op("...");
            // `1..` runs to the end.
            let b = if self.is("]") || self.is(")") { Ex::Lit(Lit::Null) } else { self.binary(1)? };
            return Ok(Ex::Range(Box::new((a, b)), open));
        }
        Ok(a)
    }

    fn binary(&mut self, min: u8) -> Res<Ex> {
        let mut l = self.unary()?;
        loop {
            self.link()?;
            let T::Op(o) = self.peek() else { return self.unlink(l) };
            let (p, op) = match *o {
                "||" => (1, None),
                "&&" => (2, None),
                "==" => (4, Some(Op::Eq)),
                "!=" => (4, Some(Op::Ne)),
                "=~" => (4, Some(Op::Find)),
                "!~" => (4, Some(Op::NotFind)),
                "===" => (4, Some(Op::Case)),
                "<=>" => (4, Some(Op::Cmp)),
                "<" => (5, Some(Op::Lt)),
                "<=" => (5, Some(Op::Le)),
                ">" => (5, Some(Op::Gt)),
                ">=" => (5, Some(Op::Ge)),
                "|" => (6, Some(Op::BitOr)),
                "^" => (6, Some(Op::BitXor)),
                "&" => (7, Some(Op::BitAnd)),
                "<<" => (8, Some(Op::Shl)),
                ">>" => (8, Some(Op::Shr)),
                "+" => (9, Some(Op::Add)),
                "-" => (9, Some(Op::Sub)),
                "*" => (10, Some(Op::Mul)),
                "/" => (10, Some(Op::Div)),
                "%" => (10, Some(Op::Mod)),
                "**" => (12, Some(Op::Pow)),
                _ => return self.unlink(l),
            };
            if p < min {
                return self.unlink(l);
            }
            self.next();
            self.newlines();
            // `**` goes from right to left, and `a && !b` takes everything after it.
            let r = if p == 12 {
                self.depth += 1;
                if self.depth > DEPTH * 2 {
                    return self.fail("this expression is too long");
                }
                let r = self.binary(12)?;
                self.depth -= 1;
                r
            } else {
                self.binary(p + 1)?
            };
            // `x << y` changes x: text has to be put back into the variable.
            let place = matches!(l, Ex::Var(_) | Ex::Index(..) | Ex::Global(_));
            let ab = Box::new((l, r));
            l = match (p, op) {
                (1, _) => Ex::Or(ab),
                (2, _) => Ex::And(ab),
                (_, Some(Op::Shl)) if place => Ex::Set(ab, Some(Op::Shl)),
                (_, Some(op)) => Ex::Bin(op, ab),
                _ => unreachable!(),
            };
        }
    }

    fn unary(&mut self) -> Res<Ex> {
        self.depth += 1;
        if self.depth > DEPTH * 2 {
            return self.fail("too many brackets inside each other");
        }
        let e = if self.eat("!") {
            Ex::Not(Box::new(self.unary()?))
        } else if self.eat("-") {
            match self.binary(12)? {
                Ex::Lit(Lit::Int(i)) => Ex::Lit(Lit::Int(-i)),
                Ex::Lit(Lit::Float(f)) => Ex::Lit(Lit::Float(-f)),
                e => Ex::Neg(Box::new(e)),
            }
        } else if self.eat("+") {
            self.unary()?
        } else if self.eat("~") {
            Ex::BitNot(Box::new(self.unary()?))
        } else {
            let e = self.primary()?;
            self.postfix(e)?
        };
        self.depth -= 1;
        Ok(e)
    }

    fn pieces(&mut self, t: Vec<Piece>) -> Res<Ex> {
        if let [Piece::Text(s)] = &t[..] {
            return Ok(Ex::Lit(Lit::Str(s.as_str().into())));
        }
        let mut out = Vec::new();
        for p in t {
            out.push(match p {
                Piece::Text(s) => Ex::Lit(Lit::Str(s.into())),
                Piece::Code(c, line) => {
                    let t = std::mem::replace(&mut self.t, lex(&c, line)?);
                    let i = std::mem::take(&mut self.i);
                    let b = self.body(&[]);
                    let rest = self.peek() != &T::End;
                    (self.t, self.i) = (t, i);
                    if rest {
                        return self.fail(format!("cannot read #{{{c}}}"));
                    }
                    let mut b = b?;
                    match b.pop() {
                        Some(St::Ex(e)) if b.is_empty() => e,
                        None => Ex::Lit(Lit::Null),
                        Some(l) => {
                            b.push(l);
                            Ex::Do(b)
                        }
                    }
                }
            });
        }
        Ok(Ex::Text(out))
    }

    /// Whether what follows a name is its first argument, without brackets.
    fn argument_follows(&self) -> bool {
        let t = &self.t[self.i];
        if !t.space {
            return false;
        }
        match &t.t {
            T::Id(w) => {
                !keyword(w)
                    || matches!(w.as_str(), "nil" | "true" | "false" | "not" | "self" | "case" | "defined?")
            }
            T::Const(_)
            | T::Label(_)
            | T::IVar(_)
            | T::Group(_)
            | T::Int(_)
            | T::Float(_)
            | T::Text(_)
            | T::Words(_)
            | T::Regex(..) => true,
            T::Op("[" | "!" | "->") => true,
            T::Op("-" | ":" | "&" | "*") => !t.after,
            _ => false,
        }
    }

    fn check(&self, m: &str) -> Res<()> {
        if methods::is_known(m) {
            return Ok(());
        }
        self.fail(format!("unknown or unsupported method '{m}'"))
    }

    /// The arguments of a call and its block.
    fn args(&mut self, brackets: bool) -> Res<(Vec<Ex>, Option<Box<Block>>)> {
        let (mut args, mut block, mut named) = (Vec::new(), None, Vec::new());
        let close = if brackets { ")" } else { "" };
        let old = self.no_do;
        self.no_do = old && !brackets;
        let mut high = self.links;
        loop {
            if brackets {
                self.newlines();
                if self.eat(close) {
                    break;
                }
            }
            match self.peek().clone() {
                T::Label(n) => {
                    self.next();
                    self.newlines();
                    named.push((Ex::Lit(Lit::Str(n.into())), self.beside(&mut high, Self::expr)?));
                }
                // `map(&:to_s)`
                T::Op("&") => {
                    self.next();
                    let T::Text(t) = self.next() else { return self.fail("expected a method name after &") };
                    let [Piece::Text(m)] = &t[..] else { return self.fail("expected a method name after &") };
                    self.check(m)?;
                    self.scope.names.push(vec![]);
                    let s = self.scope.add("");
                    self.scope.names.pop();
                    let call = Ex::Call(Box::new(Ex::Var(s)), m.as_str().into(), vec![], None, false);
                    block = Some(Box::new(Block { params: vec![s], body: vec![St::Ex(call)] }));
                }
                T::Op("*" | "**") => return self.fail("splat arguments are not supported"),
                _ => {
                    let e = self.beside(&mut high, Self::expr)?;
                    if self.eat("=>") {
                        self.newlines();
                        named.push((e, self.beside(&mut high, Self::expr)?));
                    } else {
                        args.push(e);
                    }
                }
            }
            self.skip_newlines_if(brackets);
            if !self.eat(",") {
                if brackets {
                    self.need(close)?;
                }
                break;
            }
            self.newlines();
        }
        self.no_do = old;
        self.links = high;
        if !named.is_empty() {
            args.push(Ex::Map(named));
        }
        Ok((args, block))
    }

    fn skip_newlines_if(&mut self, y: bool) {
        if y {
            self.newlines();
        }
    }

    fn block(&mut self) -> Res<Option<Box<Block>>> {
        let brace = self.is("{");
        if !brace && !(self.is("do") && !self.no_do) {
            return Ok(None);
        }
        self.next();
        self.newlines();
        self.scope.names.push(vec![]);
        let mut params = Vec::new();
        let mut parts = Vec::new();
        if self.eat("|") {
            while !self.eat("|") {
                match self.next() {
                    T::Id(n) => params.push(self.scope.add(&n)),
                    T::Op(",") => {}
                    // `|(a, b), i|`
                    T::Op("(") => {
                        let whole = self.scope.add("");
                        params.push(whole);
                        let mut to = Vec::new();
                        while !self.eat(")") {
                            let T::Id(n) = self.next() else { return self.fail("expected a name") };
                            to.push(Ex::Var(self.scope.add(&n)));
                            self.eat(",");
                        }
                        parts.push(St::Ex(Ex::Spread(to, Box::new(Ex::Var(whole)))));
                    }
                    _ => return self.fail("this kind of block parameter is not supported"),
                }
            }
        }
        let old = std::mem::replace(&mut self.no_do, false);
        let body = if brace {
            let b = self.body(&["}"])?;
            self.need("}")?;
            b
        } else {
            let b = self.rescued()?;
            self.need("end")?;
            b
        };
        self.no_do = old;
        self.scope.names.pop();
        Ok(Some(Box::new(Block { params, body: [parts, body].concat() })))
    }

    fn if_rest(&mut self) -> Res<Vec<St>> {
        if self.eat("elsif") {
            let c = self.head()?;
            self.eat("then");
            let a = self.body(&["elsif", "else", "end"])?;
            return Ok(vec![St::If(c, a, self.if_rest()?)]);
        }
        let b = if self.eat("else") { self.body(&["end"])? } else { vec![] };
        self.need("end")?;
        Ok(b)
    }

    fn primary(&mut self) -> Res<Ex> {
        let at = self.i;
        Ok(match self.next() {
            T::Int(i) => Ex::Lit(Lit::Int(i)),
            T::Float(f) => Ex::Lit(Lit::Float(f)),
            T::Text(t) => {
                let mut e = self.pieces(t)?;
                // Neighbours are one text.
                while let T::Text(t) = self.peek().clone() {
                    self.next();
                    e = Ex::Text(vec![e, self.pieces(t)?]);
                }
                e
            }
            T::Words(w) => Ex::List(w.into_iter().map(|w| Ex::Lit(Lit::Str(w.into()))).collect()),
            T::Regex(p, f) => match &p[..] {
                [Piece::Text(p)] => match pattern(p, &f) {
                    Ok(r) => Ex::Lit(Lit::Regex(r)),
                    Err(e) => return self.fail(e),
                },
                _ => {
                    if !f.is_empty() {
                        return self.fail("flags on a pattern with #{} are not supported");
                    }
                    let t = self.pieces(p)?;
                    Ex::Call(Box::new(Ex::Class("Regexp".into())), "new".into(), vec![t], None, false)
                }
            },
            T::IVar(n) => Ex::Global(n.as_str().into()),
            T::Group(i) => Ex::Group(i),
            T::Op("(") => {
                let old = std::mem::replace(&mut self.no_do, false);
                let mut b = self.body(&[")"])?;
                self.no_do = old;
                self.need(")")?;
                match b.pop() {
                    Some(St::Ex(e)) if b.is_empty() => e,
                    None => Ex::Lit(Lit::Null),
                    Some(l) => {
                        b.push(l);
                        Ex::Do(b)
                    }
                }
            }
            T::Op("[") => {
                let mut l = Vec::new();
                let mut high = self.links;
                loop {
                    self.newlines();
                    if self.eat("]") {
                        break;
                    }
                    l.push(self.beside(&mut high, Self::expr)?);
                    self.newlines();
                    if !self.eat(",") {
                        self.need("]")?;
                        break;
                    }
                }
                self.links = high;
                Ex::List(l)
            }
            T::Op("{") => {
                let mut m = Vec::new();
                let mut high = self.links;
                loop {
                    self.newlines();
                    if self.eat("}") {
                        break;
                    }
                    if let T::Label(n) = self.peek().clone() {
                        self.next();
                        self.newlines();
                        m.push((Ex::Lit(Lit::Str(n.into())), self.beside(&mut high, Self::expr)?));
                    } else {
                        let k = self.beside(&mut high, Self::expr)?;
                        self.newlines();
                        self.need("=>")?;
                        self.newlines();
                        m.push((k, self.beside(&mut high, Self::expr)?));
                    }
                    self.newlines();
                    if !self.eat(",") {
                        self.need("}")?;
                        break;
                    }
                }
                self.links = high;
                Ex::Map(m)
            }
            T::Op("->") => return self.fail("lambdas are not supported"),
            T::Const(n) => {
                if matches!(n.as_str(), "Integer" | "Float" | "String" | "Array")
                    && self.is("(")
                    && !self.t[self.i].space
                {
                    self.next();
                    let (args, _) = self.args(true)?;
                    return Ok(Ex::Call(
                        Box::new(Ex::Class(n.as_str().into())),
                        "()".into(),
                        args,
                        None,
                        false,
                    ));
                }
                if !statics::is_class(&n) {
                    self.i = at;
                    return self.fail(format!("{n} is not available"));
                }
                Ex::Class(n.as_str().into())
            }
            T::Id(n) => match n.as_str() {
                "true" | "false" => Ex::Lit(Lit::Bool(n == "true")),
                "nil" => Ex::Lit(Lit::Null),
                "if" | "unless" => {
                    let c = self.head()?;
                    self.eat("then");
                    let a = self.body(&["elsif", "else", "end"])?;
                    let b = self.if_rest()?;
                    let c = if n == "unless" { Ex::Not(Box::new(c)) } else { c };
                    Ex::Do(vec![St::If(c, a, b)])
                }
                "case" => {
                    let e = if matches!(self.peek(), T::Newline) { None } else { Some(self.head()?) };
                    self.lines();
                    let mut arms = Vec::new();
                    while self.eat("when") {
                        let mut tests = vec![self.head()?];
                        while self.eat(",") {
                            self.newlines();
                            tests.push(self.head()?);
                        }
                        self.eat("then");
                        arms.push((tests, self.body(&["when", "else", "end"])?));
                    }
                    let other = if self.eat("else") { self.body(&["end"])? } else { vec![] };
                    self.need("end")?;
                    Ex::Do(vec![St::Case(e, arms, other)])
                }
                "begin" => {
                    let b = self.rescued()?;
                    self.need("end")?;
                    // `begin ... end while x` runs at least once.
                    if self.is("while") || self.is("until") {
                        let until = self.next() == T::Id("until".into());
                        let c = self.low()?;
                        let c = if until { Ex::Not(Box::new(c)) } else { c };
                        return Ok(Ex::Do(vec![St::While(c, b, true)]));
                    }
                    Ex::Do(b)
                }
                "while" | "until" | "for" | "return" | "next" | "break" | "raise" => {
                    self.i = at;
                    Ex::Do(vec![self.simple()?])
                }
                "loop" => {
                    let Some(b) = self.block()? else { return self.fail("loop needs a block") };
                    Ex::Do(vec![St::While(Ex::Lit(Lit::Bool(true)), b.body, true)])
                }
                "defined?" => {
                    let paren = self.eat("(");
                    let known = match self.next() {
                        T::Id(n) => self.scope.find(&n).is_some() || self.globals.contains(&n),
                        T::IVar(n) => {
                            if paren {
                                self.need(")")?;
                            }
                            let v =
                                Box::new(Ex::Is(Box::new(Ex::Global(n.as_str().into())), super::Ty::Null));
                            return Ok(Ex::Not(v));
                        }
                        T::Const(n) => statics::is_class(&n),
                        _ => return self.fail("defined? works for names only"),
                    };
                    if paren {
                        self.need(")")?;
                    }
                    Ex::Lit(Lit::Bool(known))
                }
                "format" | "sprintf" | "rand" => {
                    let brackets = self.is("(") && !self.t[self.i].space;
                    let args = if brackets {
                        self.next();
                        self.args(true)?.0
                    } else if self.argument_follows() {
                        self.args(false)?.0
                    } else {
                        vec![]
                    };
                    Ex::Call(Box::new(Ex::Class("Kernel".into())), n.as_str().into(), args, None, false)
                }
                "puts" | "print" | "p" | "pp" if self.scope.find(&n).is_none() => {
                    let args = if self.is("(") && !self.t[self.i].space {
                        self.next();
                        self.args(true)?.0
                    } else if self.argument_follows() {
                        self.args(false)?.0
                    } else {
                        vec![]
                    };
                    Ex::Host("puts".into(), args)
                }
                _ => {
                    if let Some(i) = self.scope.find(&n) {
                        return Ok(Ex::Var(i));
                    }
                    if self.globals.contains(&n) {
                        return Ok(Ex::Global(n.as_str().into()));
                    }
                    if let Some(i) = self.funcs.iter().position(|(f, _)| *f == n) {
                        let args = if self.is("(") && !self.t[self.i].space {
                            self.next();
                            self.args(true)?.0
                        } else if self.argument_follows() {
                            self.args(false)?.0
                        } else {
                            vec![]
                        };
                        return Ok(Ex::Own(i, args));
                    }
                    self.i = at;
                    if keyword(&n) {
                        return self.unexpected();
                    }
                    return self.fail(format!("undefined variable or method '{n}'"));
                }
            },
            _ => {
                self.i = at;
                return self.unexpected();
            }
        })
    }

    fn postfix(&mut self, mut e: Ex) -> Res<Ex> {
        loop {
            self.link()?;
            if self.is(".") || self.is("&.") {
                let safe = self.next() == T::Op("&.");
                self.newlines();
                let name = match self.next() {
                    T::Id(n) | T::Const(n) => n,
                    T::Label(n) => {
                        // `a ? b.c: d`
                        self.i -= 1;
                        self.t[self.i].t = T::Op(":");
                        n
                    }
                    // `block.(x)` and operators as methods
                    _ => {
                        self.i -= 1;
                        return self.unexpected();
                    }
                };
                let class = matches!(e, Ex::Class(_));
                let (args, mut b) = if self.is("(") && !self.t[self.i].space {
                    self.next();
                    self.args(true)?
                } else if self.argument_follows()
                    && (!matches!(self.peek(), T::Op("[")) || matches!(e, Ex::Global(_)))
                {
                    self.args(false)?
                } else {
                    (vec![], None)
                };
                if let Some(x) = self.block()? {
                    b = Some(x);
                }
                if !class {
                    self.check(&name)?;
                }
                e = Ex::Call(Box::new(e), Arc::from(name.as_str()), args, b, safe);
            } else if self.is("[") && !self.t[self.i].space {
                self.next();
                self.newlines();
                let i = self.expr()?;
                e = match i {
                    // The ends may count from behind, so this is not a list of numbers.
                    Ex::Range(ab, open) => {
                        let (a, z) = *ab;
                        let open = Ex::Lit(Lit::Bool(open));
                        Ex::Call(Box::new(e), "slice_range".into(), vec![a, z, open], None, false)
                    }
                    i if self.eat(",") => {
                        let n = self.expr()?;
                        Ex::Call(Box::new(e), "slice".into(), vec![i, n], None, false)
                    }
                    i => Ex::Index(Box::new((e, i)), false),
                };
                self.newlines();
                self.need("]")?;
            } else if self.is("::") {
                self.next();
                let T::Const(n) = self.next() else { return self.fail("expected a name after ::") };
                e = Ex::Call(Box::new(e), Arc::from(n.as_str()), vec![], None, false);
            } else {
                return self.unlink(e);
            }
        }
    }
}
