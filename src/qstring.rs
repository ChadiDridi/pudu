//! Parser for the Lucene query syntax (`query_string`, and the search bar of the UI):
//! `status:[400 TO 499] AND (path:/api/* OR "time out"~2) -level:debug`.

use anyhow::{bail, Result};

#[derive(Debug, Clone, PartialEq)]
pub enum Ast {
    And(Vec<Ast>),
    Or(Vec<Ast>),
    Not(Box<Ast>),
    /// `+a b -c`: the lists are must, should and must not.
    Mixed(Vec<Ast>, Vec<Ast>, Vec<Ast>),
    Leaf(Option<String>, Leaf),
    All,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Leaf {
    Term(String),
    Phrase(String, u32),
    /// `*` and `?` are special, unless escaped with a backslash.
    Wildcard(String),
    Regex(String),
    Fuzzy(String, u8),
    /// Bounds with whether they are inclusive.
    Range(Option<(String, bool)>, Option<(String, bool)>),
    Exists,
}

#[derive(Clone, Copy, PartialEq)]
enum Occur {
    Must,
    Should,
    Not,
}

struct P<'a> {
    c: Vec<char>,
    i: usize,
    and_default: bool,
    depth: usize,
    src: &'a str,
}

pub fn parse(s: &str, and_default: bool) -> Result<Ast> {
    let mut p = P { c: s.chars().collect(), i: 0, and_default, depth: 0, src: s };
    p.ws();
    if p.i == p.c.len() {
        return Ok(Ast::All);
    }
    let a = p.group(&None)?;
    if p.i < p.c.len() {
        return p.fail(&format!("unexpected '{}'", p.c[p.i]));
    }
    Ok(a)
}

/// The `simple_query_string` syntax: `+` is "and", `|` is "or", `-` negates one word, and
/// nothing is ever an error. Operators apply from left to right.
pub fn parse_simple(s: &str, and_default: bool) -> Ast {
    let c: Vec<char> = s.chars().collect();
    simple(&c, &mut 0, and_default, 0).unwrap_or(Ast::All)
}

fn simple(c: &[char], i: &mut usize, and_default: bool, depth: usize) -> Option<Ast> {
    let mut top: Option<Ast> = None;
    let (mut op, mut last_op, mut negate) = (None, None, false);
    while let Some(&ch) = c.get(*i) {
        *i += 1;
        let branch = match ch {
            '+' | '|' => {
                if op.is_none() && top.is_some() {
                    op = Some(ch == '+');
                }
                continue;
            }
            '-' => {
                negate = !negate;
                continue;
            }
            ')' if depth > 0 => break,
            '(' if depth < 50 => simple(c, i, and_default, depth + 1),
            '(' | ')' => continue,
            '"' => {
                let start = *i;
                while *i < c.len() && c[*i] != '"' {
                    *i += if c[*i] == '\\' { 2 } else { 1 };
                }
                let text: String = c[start..(*i).min(c.len())].iter().collect();
                *i += 1;
                let slop = tilde(c, i).unwrap_or(0);
                if text.trim().is_empty() {
                    continue;
                }
                Some(Ast::Leaf(None, Leaf::Phrase(unescape(&text), slop)))
            }
            _ if ch.is_whitespace() => continue,
            _ => {
                *i -= 1;
                let start = *i;
                while *i < c.len()
                    && !c[*i].is_whitespace()
                    && !matches!(c[*i], '"' | '|' | '+' | '(' | ')' | '~')
                {
                    *i += if c[*i] == '\\' { 2 } else { 1 };
                }
                let raw: String = c[start..(*i).min(c.len())].iter().collect();
                let fuzzy = tilde(c, i);
                if raw.is_empty() {
                    continue;
                }
                Some(Ast::Leaf(
                    None,
                    match (raw.strip_suffix('*'), fuzzy) {
                        (_, Some(n)) => Leaf::Fuzzy(unescape(&raw), n.min(2) as u8),
                        (Some(p), _) if !p.is_empty() && !p.ends_with('\\') => {
                            // Only the last star is special.
                            Leaf::Wildcard(format!("{}*", p.replace('*', "\\*").replace('?', "\\?")))
                        }
                        (Some(""), _) => {
                            top.get_or_insert(Ast::All);
                            continue;
                        }
                        _ => Leaf::Term(unescape(&raw)),
                    },
                ))
            }
        };
        let Some(mut branch) = branch else { continue };
        if std::mem::take(&mut negate) {
            branch = Ast::Not(Box::new(branch));
        }
        let and = op.take().unwrap_or(and_default);
        top = Some(match top {
            None => branch,
            Some(Ast::And(mut v)) if last_op == Some(true) && and => {
                v.push(branch);
                Ast::And(v)
            }
            Some(Ast::Or(mut v)) if last_op == Some(false) && !and => {
                v.push(branch);
                Ast::Or(v)
            }
            Some(t) if and => Ast::And(vec![t, branch]),
            Some(t) => Ast::Or(vec![t, branch]),
        });
        if matches!(top, Some(Ast::And(_) | Ast::Or(_))) {
            last_op = Some(and);
        }
    }
    top
}

/// `~` and a number: the slop of a phrase, or how many typos to accept.
fn tilde(c: &[char], i: &mut usize) -> Option<u32> {
    if c.get(*i) != Some(&'~') {
        return None;
    }
    *i += 1;
    let start = *i;
    while c.get(*i).is_some_and(char::is_ascii_digit) {
        *i += 1;
    }
    Some(c[start..*i].iter().collect::<String>().parse().unwrap_or(2))
}

fn one(mut v: Vec<Ast>, f: fn(Vec<Ast>) -> Ast) -> Ast {
    if v.len() == 1 {
        v.pop().unwrap()
    } else {
        f(v)
    }
}

impl P<'_> {
    fn fail<T>(&self, msg: &str) -> Result<T> {
        bail!("Failed to parse query [{}]: {msg} at position {}", self.src, self.i)
    }

    fn ws(&mut self) {
        while self.c.get(self.i).is_some_and(|c| c.is_whitespace()) {
            self.i += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }

    fn eat(&mut self, s: &str) -> bool {
        let n = s.chars().count();
        let hit = self.i + n <= self.c.len() && s.chars().eq(self.c[self.i..self.i + n].iter().copied());
        if hit {
            self.i += n;
        }
        hit
    }

    fn word(&mut self, w: &str) -> bool {
        let start = self.i;
        if self.eat(w) && self.peek().is_none_or(|c| c.is_whitespace() || c == '(') {
            self.ws();
            return true;
        }
        self.i = start;
        false
    }

    /// Clauses and operators up to the end or a closing parenthesis.
    ///
    /// Lucene has no precedence: `AND` makes the clauses on both sides required, everything
    /// else stays optional. So `a AND b OR c` finds what `a AND b` finds, and `c` only counts
    /// for the score. People do write queries that rely on it; this follows Lucene exactly.
    fn group(&mut self, field: &Option<String>) -> Result<Ast> {
        self.depth += 1;
        if self.depth > 50 {
            return self.fail("too many nested groups");
        }
        let mut v: Vec<(Occur, Ast)> = vec![];
        loop {
            self.ws();
            let conj = match v.last_mut() {
                None => None,
                Some(_) if self.peek().is_none_or(|c| c == ')') => break,
                Some((last, _)) => {
                    let conj = self.conjunction();
                    match conj {
                        Some(Occur::Must) if *last != Occur::Not => *last = Occur::Must,
                        Some(Occur::Should) if *last != Occur::Not && self.and_default => {
                            *last = Occur::Should
                        }
                        _ => {}
                    }
                    conj
                }
            };
            let occur = if self.eat("+") {
                Occur::Must
            } else if self.eat("-") || self.word("NOT") || self.eat("!") {
                Occur::Not
            } else {
                conj.unwrap_or(if self.and_default { Occur::Must } else { Occur::Should })
            };
            v.push((occur, self.clause(field)?));
        }
        self.depth -= 1;
        let (mut must, mut should, mut not) = (vec![], vec![], vec![]);
        for (o, a) in v {
            match o {
                Occur::Must => must.push(a),
                Occur::Should => should.push(a),
                Occur::Not => not.push(a),
            }
        }
        Ok(match (must.len(), should.len(), not.len()) {
            (_, 0, 0) => one(must, Ast::And),
            (0, _, 0) => one(should, Ast::Or),
            (0, 0, 1) => Ast::Not(Box::new(not.pop().unwrap())),
            _ => Ast::Mixed(must, should, not),
        })
    }

    fn conjunction(&mut self) -> Option<Occur> {
        if self.word("AND") || self.eat("&&") {
            self.ws();
            Some(Occur::Must)
        } else if self.word("OR") || self.eat("||") {
            self.ws();
            Some(Occur::Should)
        } else {
            None
        }
    }

    fn clause(&mut self, field: &Option<String>) -> Result<Ast> {
        self.ws();
        let Some(c) = self.peek() else {
            return self.fail("unexpected end");
        };
        if c == '(' {
            self.i += 1;
            let a = self.group(field)?;
            self.ws();
            if !self.eat(")") {
                return self.fail("missing ')'");
            }
            self.boost();
            return Ok(a);
        }
        // A field name, if a colon follows.
        if !matches!(c, '"' | '[' | '{' | '/') {
            let start = self.i;
            let (raw, _) = self.bare(true);
            if self.peek() == Some(':') && !raw.is_empty() {
                self.i += 1;
                self.ws();
                let name = unescape(&raw);
                if name == "_exists_" {
                    let (f, _) = self.bare(false);
                    return Ok(Ast::Leaf(Some(unescape(&f)), Leaf::Exists));
                }
                if name == "*" && self.eat("*") {
                    return Ok(Ast::All);
                }
                return self.value(&Some(name));
            }
            self.i = start;
        }
        self.value(field)
    }

    fn value(&mut self, field: &Option<String>) -> Result<Ast> {
        let leaf = |l| Ok(Ast::Leaf(field.clone(), l));
        match self.peek() {
            None => self.fail("missing value"),
            Some('(') => self.clause(field),
            Some('"') => {
                let s = self.until('"')?;
                let mut slop = 0;
                if self.eat("~") {
                    slop = self.digits().parse().unwrap_or(0);
                }
                self.boost();
                leaf(Leaf::Phrase(unescape(&s), slop))
            }
            Some('/') => {
                // `/api/x` is far more common in logs than a regular expression, so the
                // closing slash has to end the clause.
                let start = self.i;
                if let Ok(s) = self.until('/') {
                    if self.peek().is_none_or(|c| c.is_whitespace() || c == ')')
                        && !s.contains(char::is_whitespace)
                    {
                        return leaf(Leaf::Regex(s.replace("\\/", "/")));
                    }
                }
                self.i = start;
                self.bare_value(field)
            }
            Some(open @ ('[' | '{')) => {
                self.i += 1;
                let lo = self.bound()?;
                self.ws();
                if !self.word("TO") {
                    return self.fail("expected TO in range");
                }
                let hi = self.bound()?;
                self.ws();
                let hi_incl = match self.peek() {
                    Some(']') => true,
                    Some('}') => false,
                    _ => return self.fail("missing ']' or '}'"),
                };
                self.i += 1;
                self.boost();
                let wrap = |s: String, incl| (s != "*").then_some((s, incl));
                leaf(Leaf::Range(wrap(lo, open == '['), wrap(hi, hi_incl)))
            }
            Some('>' | '<') => {
                let gt = self.eat(">") || !self.eat("<");
                let incl = self.eat("=");
                self.ws();
                let b = Some((self.bound()?, incl));
                leaf(if gt { Leaf::Range(b, None) } else { Leaf::Range(None, b) })
            }
            Some(_) => self.bare_value(field),
        }
    }

    fn bare_value(&mut self, field: &Option<String>) -> Result<Ast> {
        let (raw, wild) = self.bare(false);
        if raw.is_empty() {
            return self.fail("missing value");
        }
        let leaf = if raw == "*" {
            match field {
                None => return Ok(Ast::All),
                Some(_) => Leaf::Exists,
            }
        } else if wild {
            Leaf::Wildcard(raw)
        } else if self.eat("~") {
            Leaf::Fuzzy(unescape(&raw), self.digits().parse().unwrap_or(2).min(2))
        } else {
            Leaf::Term(unescape(&raw))
        };
        self.boost();
        Ok(Ast::Leaf(field.clone(), leaf))
    }

    /// Boosts are accepted and ignored.
    fn boost(&mut self) {
        if self.eat("^") {
            self.digits();
        }
    }

    fn digits(&mut self) -> String {
        let mut s = String::new();
        while let Some(c) = self.peek().filter(|c| c.is_ascii_digit() || *c == '.') {
            s.push(c);
            self.i += 1;
        }
        s
    }

    fn bound(&mut self) -> Result<String> {
        self.ws();
        if self.peek() == Some('"') {
            return Ok(unescape(&self.until('"')?));
        }
        let mut s = String::new();
        while let Some(c) = self.peek().filter(|c| !c.is_whitespace() && !matches!(c, ']' | '}' | ')')) {
            s.push(c);
            self.i += 1;
        }
        if s.is_empty() {
            return self.fail("missing bound");
        }
        Ok(unescape(&s))
    }

    fn until(&mut self, q: char) -> Result<String> {
        self.i += 1;
        let mut s = String::new();
        while let Some(c) = self.peek() {
            self.i += 1;
            if c == q {
                return Ok(s);
            }
            s.push(c);
            if c == '\\' {
                if let Some(n) = self.peek() {
                    s.push(n);
                    self.i += 1;
                }
            }
        }
        self.fail(&format!("missing closing {q}"))
    }

    /// A run of plain characters, escapes kept, and whether it has a live wildcard.
    fn bare(&mut self, name: bool) -> (String, bool) {
        let mut s = String::new();
        let mut wild = false;
        while let Some(c) = self.peek() {
            if c.is_whitespace() || matches!(c, '(' | ')' | '"' | '^' | '~') || (name && c == ':') {
                break;
            }
            wild |= c == '*' || c == '?';
            s.push(c);
            self.i += 1;
            if c == '\\' {
                if let Some(n) = self.peek() {
                    s.push(n);
                    self.i += 1;
                }
            }
        }
        (s, wild)
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        out.push(if c == '\\' { it.next().unwrap_or('\\') } else { c });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(f: Option<&str>, s: &str) -> Ast {
        Ast::Leaf(f.map(Into::into), Leaf::Term(s.into()))
    }

    #[test]
    fn precedence_and_groups() {
        let a = parse("a:1 AND b:2 OR c:3", false).unwrap();
        assert_eq!(
            a,
            Ast::Mixed(vec![t(Some("a"), "1"), t(Some("b"), "2")], vec![t(Some("c"), "3")], vec![])
        );
        let a = parse("(a AND b) OR c", false).unwrap();
        assert_eq!(a, Ast::Or(vec![Ast::And(vec![t(None, "a"), t(None, "b")]), t(None, "c")]));
        assert_eq!(parse("a OR b", true).unwrap(), Ast::Or(vec![t(None, "a"), t(None, "b")]));
        let a = parse("lvl:(warn OR error)", false).unwrap();
        assert_eq!(a, Ast::Or(vec![t(Some("lvl"), "warn"), t(Some("lvl"), "error")]));
        assert_eq!(parse("x y", true).unwrap(), Ast::And(vec![t(None, "x"), t(None, "y")]));
        assert_eq!(parse("NOT x", true).unwrap(), Ast::Not(Box::new(t(None, "x"))));
        assert!(matches!(parse("+a b -c", false).unwrap(), Ast::Mixed(..)));
        assert_eq!(
            parse("a AND NOT b", false).unwrap(),
            Ast::Mixed(vec![t(None, "a")], vec![], vec![t(None, "b")])
        );
    }

    #[test]
    fn simple_syntax() {
        let (a, b, c) = (t(None, "a"), t(None, "b"), t(None, "c"));
        let not = |x: &Ast| Ast::Not(Box::new(x.clone()));
        let p = |s| parse_simple(s, false);
        assert_eq!(p("a +b -c"), Ast::Or(vec![Ast::And(vec![a.clone(), b.clone()]), not(&c)]));
        assert_eq!(p("a | b c"), Ast::Or(vec![a.clone(), b.clone(), c.clone()]));
        assert_eq!(p("a + (b | c)"), Ast::And(vec![a.clone(), Ast::Or(vec![b.clone(), c])]));
        assert_eq!(parse_simple("a b", true), Ast::And(vec![a, b]));
        assert_eq!(p("tim*"), Ast::Leaf(None, Leaf::Wildcard("tim*".into())));
        assert_eq!(p("\"x y\"~3"), Ast::Leaf(None, Leaf::Phrase("x y".into(), 3)));
        assert_eq!(p("tmeout~1"), Ast::Leaf(None, Leaf::Fuzzy("tmeout".into(), 1)));
        for s in
            ["", "((", "))", "+", "-", "a -", "\"open", "~", "\\", "a\\", "*", "+|-()\"\"", "~~2~", "\"\\"]
        {
            p(s);
        }
    }

    #[test]
    fn leaves() {
        let l = |s| match parse(s, false).unwrap() {
            Ast::Leaf(_, l) => l,
            a => panic!("{a:?}"),
        };
        assert_eq!(l("s:[400 TO 499}"), Leaf::Range(Some(("400".into(), true)), Some(("499".into(), false))));
        assert_eq!(l("s:>=5"), Leaf::Range(Some(("5".into(), true)), None));
        assert_eq!(l("s:<5"), Leaf::Range(None, Some(("5".into(), false))));
        assert_eq!(l("\"time out\"~3"), Leaf::Phrase("time out".into(), 3));
        assert_eq!(l("path:/api/v1/users"), Leaf::Term("/api/v1/users".into()));
        assert_eq!(l("path:/ab+c/"), Leaf::Regex("ab+c".into()));
        assert_eq!(l("p:ab*"), Leaf::Wildcard("ab*".into()));
        assert_eq!(l("p:*"), Leaf::Exists);
        assert_eq!(l("_exists_:p"), Leaf::Exists);
        assert_eq!(l("rout~1"), Leaf::Fuzzy("rout".into(), 1));
        assert_eq!(l("t:12\\:30"), Leaf::Term("12:30".into()));
        assert_eq!(parse("*:*", false).unwrap(), Ast::All);
        assert_eq!(parse("  ", false).unwrap(), Ast::All);
    }

    #[test]
    fn errors_do_not_panic() {
        for s in ["(", "a:", "\"x", "a:[1 TO", "a:[1 2]", ")", "AND", "a OR", "-", "a:(b", "[", "~", "^"] {
            let _ = parse(s, false);
        }
        assert!(parse("(a", false).is_err());
        assert!(parse("a:[1 TO 2", false).is_err());
        assert!(parse(&"(".repeat(10_000), false).is_err());
    }
}
