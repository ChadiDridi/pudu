//! Reads Painless.

use std::sync::Arc;

use super::{methods, pattern, statics, Block, Ex, Func, Lang, Lit, Op, Scope, Script, St, Ty, DEPTH, LINKS};

#[derive(Debug, Clone, PartialEq)]
enum T {
    Id(String),
    Int(i64),
    Float(f64),
    Str(String),
    Regex(String, String),
    Op(&'static str),
    End,
}

/// Longest first.
const OPS: [&str; 57] = [
    ">>>=", "===", "!==", "<<=", ">>=", ">>>", "==~", "?.", "?:", "->", "::", "++", "--", "&&", "||", "==",
    "!=", "<=", ">=", "+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "<<", ">>", "=~", "(", ")", "[", "]",
    "{", "}", ".", ",", ";", ":", "?", "+", "-", "*", "/", "%", "<", ">", "=", "!", "~", "&", "|", "^", "@",
    "#", "\\",
];

fn lex(s: &str) -> Result<Vec<(T, usize)>, String> {
    let b: Vec<char> = s.chars().collect();
    let mut out: Vec<(T, usize)> = Vec::new();
    let (mut i, mut line) = (0, 1);
    while i < b.len() {
        let c = b[i];
        if c == '\n' {
            line += 1;
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&'/') {
            while i < b.len() && b[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && b.get(i + 1) == Some(&'*') {
            i += 2;
            while i < b.len() && !(b[i] == '*' && b.get(i + 1) == Some(&'/')) {
                line += usize::from(b[i] == '\n');
                i += 1;
            }
            i += 2;
            continue;
        }
        let start = i;
        let t = if c.is_alphabetic() || c == '_' || c == '$' {
            while i < b.len() && (b[i].is_alphanumeric() || b[i] == '_' || b[i] == '$') {
                i += 1;
            }
            T::Id(b[start..i].iter().collect())
        } else if c.is_ascii_digit() {
            let hex = c == '0' && matches!(b.get(1 + i), Some('x' | 'X'));
            if hex {
                i += 2;
            }
            let mut float = false;
            while i < b.len() {
                match b[i] {
                    d if hex && d.is_ascii_hexdigit() => {}
                    '0'..='9' | '_' => {}
                    '.' if !hex && b.get(i + 1).is_some_and(char::is_ascii_digit) => float = true,
                    'e' | 'E' if !hex => {
                        float = true;
                        if matches!(b.get(i + 1), Some('+' | '-')) {
                            i += 1;
                        }
                    }
                    _ => break,
                }
                i += 1;
            }
            let n: String = b[start..i].iter().filter(|c| **c != '_').collect();
            let suffix =
                b.get(i).map(char::to_ascii_lowercase).filter(|c| matches!(c, 'l' | 'd' | 'f') && !hex);
            i += usize::from(suffix.is_some());
            let bad = || format!("line {line}: bad number {n}");
            if float || matches!(suffix, Some('d' | 'f')) {
                T::Float(n.parse().map_err(|_| bad())?)
            } else if hex {
                T::Int(i64::from_str_radix(&n[2..], 16).map_err(|_| bad())?)
            } else {
                T::Int(n.parse().map_err(|_| bad())?)
            }
        } else if c == '"' || c == '\'' {
            let mut t = String::new();
            i += 1;
            loop {
                match b.get(i) {
                    None => return Err(format!("line {line}: text without an end")),
                    Some('\\') => {
                        i += 1;
                        match b.get(i) {
                            Some('n') => t.push('\n'),
                            Some('t') => t.push('\t'),
                            Some('r') => t.push('\r'),
                            Some(c) => t.push(*c),
                            None => {}
                        }
                    }
                    Some(q) if *q == c => break,
                    Some(c) => t.push(*c),
                }
                i += 1;
            }
            i += 1;
            T::Str(t)
        } else {
            let value_before = match out.last() {
                Some((T::Id(k), _)) => !matches!(k.as_str(), "return" | "in" | "instanceof"),
                Some((T::Op(")" | "]" | "}"), _)) => true,
                Some((T::Op(_), _)) | None => false,
                Some(_) => true,
            };
            if c == '/' && !value_before {
                let mut t = String::new();
                i += 1;
                while b.get(i).is_some_and(|c| *c != '/' && *c != '\n') {
                    if b[i] == '\\' {
                        t.push('\\');
                        i += 1;
                    }
                    t.extend(b.get(i));
                    i += 1;
                }
                if b.get(i) != Some(&'/') {
                    return Err(format!("line {line}: pattern without an end"));
                }
                i += 1;
                let f = i;
                while b.get(i).is_some_and(char::is_ascii_alphabetic) {
                    i += 1;
                }
                T::Regex(t, b[f..i].iter().collect())
            } else {
                let op = OPS.iter().find(|o| o.chars().enumerate().all(|(k, c)| b.get(i + k) == Some(&c)));
                let op = op.ok_or_else(|| format!("line {line}: unexpected character '{c}'"))?;
                i += op.len();
                T::Op(op)
            }
        };
        out.push((t, line));
    }
    out.push((T::End, line));
    Ok(out)
}

fn ty(n: &str) -> Option<Ty> {
    Some(match n {
        "int" | "Integer" | "short" | "byte" | "Short" | "Byte" => Ty::Int,
        "long" | "Long" => Ty::Long,
        "double" | "float" | "Double" | "Float" => Ty::Float,
        "boolean" | "Boolean" => Ty::Bool,
        "String" | "char" | "Character" | "CharSequence" => Ty::Str,
        "List" | "ArrayList" | "Collection" | "Set" | "HashSet" | "Iterable" => Ty::List,
        "Map" | "HashMap" | "TreeMap" | "LinkedHashMap" => Ty::Map,
        "Number" => Ty::Number,
        "ZonedDateTime"
        | "Instant"
        | "JodaCompatibleZonedDateTime"
        | "LocalDateTime"
        | "LocalDate"
        | "LocalTime"
        | "Duration" => Ty::Time,
        "def" | "Object" | "Entry" | "Iterator" | "Matcher" | "Pattern" | "StringBuilder" | "Optional"
        | "ZoneId" | "DateTimeFormatter" | "GeoPoint" | "DayOfWeek" | "Month" => Ty::Any,
        _ => return None,
    })
}

struct Parser<'a> {
    t: Vec<(T, usize)>,
    i: usize,
    scope: Scope,
    /// Names the host gives a meaning.
    globals: &'a [&'a str],
    /// Functions of the host.
    host: &'a [&'a str],
    funcs: Vec<(String, Option<Func>)>,
    depth: usize,
    links: usize,
}

type Res<T> = Result<T, String>;

/// Reads a script. `globals` and `host` are the names that mean something where it runs.
pub fn parse(s: &str, globals: &[&str], host: &[&str]) -> Res<Script> {
    let scope = Scope::default();
    let mut p = Parser { t: lex(s)?, i: 0, scope, globals, host, funcs: vec![], depth: 0, links: 0 };
    // Functions may be used before they are defined.
    for w in p.t.windows(3) {
        if let [(T::Id(t), _), (T::Id(n), _), (T::Op("("), _)] = w {
            if ty(t).is_some() || t == "void" {
                p.funcs.push((n.clone(), None));
            }
        }
    }
    let mut body = Vec::new();
    while p.peek() != &T::End {
        p.links = 0;
        if !p.function()? {
            body.push(p.stmt()?);
        }
    }
    let funcs = p.funcs.into_iter().map(|(n, f)| f.ok_or_else(|| format!("function {n} has no body")));
    Ok(Script { lang: Lang::Painless, body, slots: p.scope.slots, funcs: funcs.collect::<Res<_>>()? })
}

impl Parser<'_> {
    fn peek(&self) -> &T {
        &self.t[self.i].0
    }

    fn ahead(&self, n: usize) -> &T {
        self.t.get(self.i + n).map_or(&T::End, |t| &t.0)
    }

    fn next(&mut self) -> T {
        let t = self.t[self.i].0.clone();
        if self.i + 1 < self.t.len() {
            self.i += 1;
        }
        t
    }

    fn fail<X>(&self, m: impl std::fmt::Display) -> Res<X> {
        Err(format!("line {}: {m}", self.t[self.i].1))
    }

    fn is(&self, o: &str) -> bool {
        matches!(self.peek(), T::Op(p) if *p == o)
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

    fn word(&self, w: &str) -> bool {
        matches!(self.peek(), T::Id(p) if p == w)
    }

    fn eat(&mut self, o: &str) -> bool {
        let y = self.is(o) || self.word(o);
        if y {
            self.next();
        }
        y
    }

    fn need(&mut self, o: &str) -> Res<()> {
        if self.eat(o) {
            return Ok(());
        }
        let t = match self.peek() {
            T::End => "the end".into(),
            T::Op(o) => format!("'{o}'"),
            T::Id(i) => format!("'{i}'"),
            t => format!("{t:?}"),
        };
        self.fail(format!("expected '{o}' but found {t}"))
    }

    fn id(&mut self) -> Res<String> {
        match self.next() {
            T::Id(s) => Ok(s),
            _ => {
                self.i = self.i.saturating_sub(1);
                self.fail("expected a name")
            }
        }
    }

    /// How many tokens a type takes here, if there is one followed by a name.
    fn declares(&self) -> Option<(Ty, usize)> {
        let T::Id(n) = self.peek() else { return None };
        let mut t = ty(n)?;
        let mut k = 1;
        if self.ahead(k) == &T::Op(".") {
            // Map.Entry
            if !matches!(self.ahead(k + 1), T::Id(e) if e == "Entry") {
                return None;
            }
            (t, k) = (Ty::Any, k + 2);
        }
        while self.ahead(k) == &T::Op("[") && self.ahead(k + 1) == &T::Op("]") {
            (t, k) = (Ty::List, k + 2);
        }
        matches!(self.ahead(k), T::Id(n) if n != "instanceof").then_some((t, k))
    }

    /// `int add(int a, int b) { ... }`
    fn function(&mut self) -> Res<bool> {
        let k = match self.declares() {
            Some((_, k)) => k,
            None if self.word("void") => 1,
            None => return Ok(false),
        };
        if self.ahead(k + 1) != &T::Op("(") {
            return Ok(false);
        }
        self.i += k;
        let name = self.id()?;
        self.need("(")?;
        let outer = std::mem::take(&mut self.scope);
        let mut params = 0;
        while !self.eat(")") {
            if let Some((_, k)) = self.declares() {
                self.i += k;
            }
            let n = self.id()?;
            self.scope.add(&n);
            params += 1;
            if !self.is(")") {
                self.need(",")?;
            }
        }
        let body = self.block()?;
        let inner = std::mem::replace(&mut self.scope, outer);
        let f = Func { params, slots: inner.slots, body };
        if let Some(e) = self.funcs.iter_mut().find(|(n, f)| *n == name && f.is_none()) {
            e.1 = Some(f);
        }
        Ok(true)
    }

    fn block(&mut self) -> Res<Vec<St>> {
        self.scope.names.push(vec![]);
        let mut out = Vec::new();
        if self.eat("{") {
            let mut high = self.links;
            while !self.eat("}") {
                if self.peek() == &T::End {
                    return self.fail("a '}' is missing");
                }
                out.push(self.beside(&mut high, Self::stmt)?);
            }
            self.links = high;
        } else {
            out.push(self.stmt()?);
        }
        self.scope.names.pop();
        Ok(out)
    }

    fn end(&mut self) -> Res<()> {
        if self.is("}") || self.peek() == &T::End || self.eat(";") {
            return Ok(());
        }
        self.need(";")
    }

    fn stmt(&mut self) -> Res<St> {
        self.depth += 1;
        if self.depth > DEPTH {
            return self.fail("too many brackets inside each other");
        }
        let s = self.stmt_inner();
        self.depth -= 1;
        s
    }

    fn declaration(&mut self) -> Res<Option<Vec<St>>> {
        let Some((t, k)) = self.declares() else { return Ok(None) };
        self.i += k;
        let mut out = Vec::new();
        loop {
            let n = self.id()?;
            let v = if self.eat("=") { Some(self.expr()?) } else { None };
            out.push(St::Let(self.scope.add(&n), Some(t), v));
            if !self.eat(",") {
                return Ok(Some(out));
            }
        }
    }

    fn stmt_inner(&mut self) -> Res<St> {
        let T::Id(w) = self.peek().clone() else {
            if self.is("{") {
                return Ok(St::Ex(Ex::Do(self.block()?)));
            }
            if self.eat(";") {
                return Ok(St::Ex(Ex::Lit(Lit::Null)));
            }
            let e = self.expr()?;
            self.end()?;
            return Ok(St::Ex(e));
        };
        match w.as_str() {
            "if" => {
                self.next();
                self.need("(")?;
                let c = self.expr()?;
                self.need(")")?;
                let a = self.block()?;
                let b = if self.eat("else") { self.block()? } else { vec![] };
                return Ok(St::If(c, a, b));
            }
            "while" => {
                self.next();
                self.need("(")?;
                let c = self.expr()?;
                self.need(")")?;
                let b = if self.eat(";") { vec![] } else { self.block()? };
                return Ok(St::While(c, b, false));
            }
            "do" => {
                self.next();
                let b = self.block()?;
                self.need("while")?;
                self.need("(")?;
                let c = self.expr()?;
                self.need(")")?;
                self.end()?;
                return Ok(St::While(c, b, true));
            }
            "for" => {
                self.next();
                self.need("(")?;
                self.scope.names.push(vec![]);
                let k = self.declares().map(|(_, k)| k);
                let each = match k {
                    Some(k) => match self.ahead(k + 1) {
                        T::Op(":") => true,
                        T::Id(i) => i == "in",
                        _ => false,
                    },
                    None => matches!(self.peek(), T::Id(_)) && matches!(self.ahead(1), T::Id(i) if i == "in"),
                };
                let s = if each {
                    self.i += k.unwrap_or(0);
                    let n = self.id()?;
                    self.next();
                    let e = self.expr()?;
                    self.need(")")?;
                    let slot = self.scope.add(&n);
                    St::Each(vec![slot], e, self.block()?)
                } else {
                    let init = match self.declaration()? {
                        Some(d) => d,
                        None if self.is(";") => vec![],
                        None => vec![St::Ex(self.expr()?)],
                    };
                    self.need(";")?;
                    let c = if self.is(";") { None } else { Some(self.expr()?) };
                    self.need(";")?;
                    let mut step = Vec::new();
                    while !self.is(")") {
                        step.push(self.expr()?);
                        self.eat(",");
                    }
                    self.need(")")?;
                    let b = if self.eat(";") { vec![] } else { self.block()? };
                    St::For(init, c, step, b)
                };
                self.scope.names.pop();
                return Ok(s);
            }
            "return" => {
                self.next();
                let e = if self.is(";") || self.is("}") || self.peek() == &T::End {
                    None
                } else {
                    Some(self.expr()?)
                };
                self.end()?;
                return Ok(St::Return(e));
            }
            "break" | "continue" => {
                self.next();
                self.end()?;
                return Ok(if w == "break" { St::Break } else { St::Next(None) });
            }
            "throw" => {
                self.next();
                let e = self.expr()?;
                self.end()?;
                return Ok(St::Throw(e));
            }
            "try" => {
                self.next();
                let body = self.block()?;
                let (mut slot, mut handler) = (None, vec![]);
                while self.eat("catch") {
                    self.need("(")?;
                    self.id()?;
                    self.scope.names.push(vec![]);
                    let n = self.id()?;
                    let s = self.scope.add(&n);
                    self.need(")")?;
                    let h = self.block()?;
                    self.scope.names.pop();
                    // There is only one kind of error here, so the first handler gets it.
                    if slot.is_none() {
                        (slot, handler) = (Some(s), h);
                    }
                }
                if slot.is_none() {
                    return self.fail("try without catch");
                }
                return Ok(St::Try(body, slot, handler, vec![]));
            }
            _ => {}
        }
        if let Some(mut d) = self.declaration()? {
            self.end()?;
            // The names have to stay visible after this statement, so no block around them.
            return Ok(if d.len() == 1 { d.remove(0) } else { St::Ex(Ex::Do(d)) });
        }
        let e = self.expr()?;
        self.end()?;
        Ok(St::Ex(e))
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

    fn assignment(&mut self) -> Res<Ex> {
        let l = self.ternary()?;
        let op = match self.peek() {
            T::Op("=") => None,
            T::Op("+=") => Some(Op::Add),
            T::Op("-=") => Some(Op::Sub),
            T::Op("*=") => Some(Op::Mul),
            T::Op("/=") => Some(Op::Div),
            T::Op("%=") => Some(Op::Mod),
            T::Op("&=") => Some(Op::BitAnd),
            T::Op("|=") => Some(Op::BitOr),
            T::Op("^=") => Some(Op::BitXor),
            T::Op("<<=") => Some(Op::Shl),
            T::Op(">>=") => Some(Op::Shr),
            T::Op(">>>=") => Some(Op::UShr),
            _ => return Ok(l),
        };
        if !matches!(l, Ex::Var(_) | Ex::Index(..) | Ex::Prop(..)) {
            return self.fail("cannot assign to this");
        }
        self.next();
        Ok(Ex::Set(Box::new((l, self.expr()?)), op))
    }

    fn ternary(&mut self) -> Res<Ex> {
        let c = self.binary(0)?;
        if self.eat("?") {
            let a = self.expr()?;
            self.need(":")?;
            return Ok(Ex::Cond(Box::new((c, a, self.expr()?))));
        }
        if self.eat("?:") {
            return Ok(Ex::Elvis(Box::new((c, self.expr()?))));
        }
        Ok(c)
    }

    fn binary(&mut self, min: u8) -> Res<Ex> {
        let mut l = self.unary()?;
        loop {
            self.link()?;
            if self.word("instanceof") {
                if min > 7 {
                    return self.unlink(l);
                }
                self.next();
                let n = self.id()?;
                let t = match n.as_str() {
                    "Entry" => Ty::Map,
                    n => match ty(n) {
                        Some(Ty::Any) | None => return self.fail(format!("unknown type [{n}]")),
                        Some(t) => t,
                    },
                };
                if self.eat(".") {
                    self.id()?;
                }
                l = Ex::Is(Box::new(l), t);
                continue;
            }
            let T::Op(o) = self.peek() else { return self.unlink(l) };
            let (p, op) = match *o {
                "||" => (1, None),
                "&&" => (2, None),
                "|" => (3, Some(Op::BitOr)),
                "^" => (4, Some(Op::BitXor)),
                "&" => (5, Some(Op::BitAnd)),
                "==" | "===" => (6, Some(Op::Eq)),
                "!=" | "!==" => (6, Some(Op::Ne)),
                "<" => (7, Some(Op::Lt)),
                "<=" => (7, Some(Op::Le)),
                ">" => (7, Some(Op::Gt)),
                ">=" => (7, Some(Op::Ge)),
                "<<" => (8, Some(Op::Shl)),
                ">>" => (8, Some(Op::Shr)),
                ">>>" => (8, Some(Op::UShr)),
                "+" => (9, Some(Op::Add)),
                "-" => (9, Some(Op::Sub)),
                "*" => (10, Some(Op::Mul)),
                "/" => (10, Some(Op::Div)),
                "%" => (10, Some(Op::Mod)),
                "=~" => (11, Some(Op::Find)),
                "==~" => (11, Some(Op::Match)),
                _ => return self.unlink(l),
            };
            if p < min.max(1) {
                return self.unlink(l);
            }
            self.next();
            let r = self.binary(p + 1)?;
            let ab = Box::new((l, r));
            l = match (p, op) {
                (1, _) => Ex::Or(ab),
                (2, _) => Ex::And(ab),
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
        let e = self.unary_inner();
        self.depth -= 1;
        e
    }

    fn unary_inner(&mut self) -> Res<Ex> {
        if self.eat("!") {
            return Ok(Ex::Not(Box::new(self.unary()?)));
        }
        if self.eat("-") {
            return Ok(match self.unary()? {
                Ex::Lit(Lit::Int(i)) => Ex::Lit(Lit::Int(i.wrapping_neg())),
                Ex::Lit(Lit::Float(f)) => Ex::Lit(Lit::Float(-f)),
                e => Ex::Neg(Box::new(e)),
            });
        }
        if self.eat("+") {
            return self.unary();
        }
        if self.eat("~") {
            return Ok(Ex::BitNot(Box::new(self.unary()?)));
        }
        if self.is("++") || self.is("--") {
            let n = if self.next() == T::Op("++") { 1 } else { -1 };
            return Ok(Ex::Step(Box::new(self.unary()?), n, false));
        }
        // A cast: a type in brackets, and something it can apply to.
        if self.is("(") {
            if let T::Id(n) = self.ahead(1) {
                let value = matches!(self.ahead(3), T::Id(i) if i != "instanceof")
                    || matches!(
                        self.ahead(3),
                        T::Int(_) | T::Float(_) | T::Str(_) | T::Op("(" | "[" | "!" | "-" | "~")
                    );
                if let (Some(t), T::Op(")"), true) = (ty(n), self.ahead(2), value) {
                    if self.scope.find(n).is_none() {
                        self.i += 3;
                        return Ok(Ex::Cast(t, Box::new(self.unary()?)));
                    }
                }
            }
        }
        let e = self.primary()?;
        let e = self.postfix(e)?;
        if self.is("++") || self.is("--") {
            let n = if self.next() == T::Op("++") { 1 } else { -1 };
            return Ok(Ex::Step(Box::new(e), n, true));
        }
        Ok(e)
    }

    /// Arguments, of which one may be a function.
    fn args(&mut self) -> Res<(Vec<Ex>, Option<Box<Block>>)> {
        let (mut args, mut block) = (Vec::new(), None);
        self.need("(")?;
        let mut high = self.links;
        while !self.eat(")") {
            match self.beside(&mut high, Self::lambda)? {
                Some(b) if block.is_none() => block = Some(Box::new(b)),
                Some(_) => return self.fail("only one function can be passed here"),
                None => args.push(self.beside(&mut high, Self::expr)?),
            }
            if !self.is(")") {
                self.need(",")?;
            }
        }
        self.links = high;
        Ok((args, block))
    }

    fn lambda(&mut self) -> Res<Option<Block>> {
        // `Integer::parseInt`
        if let (T::Id(c), T::Op("::"), T::Id(m)) = (self.peek(), self.ahead(1), self.ahead(2)) {
            let (c, m) = (c.clone(), m.clone());
            self.i += 3;
            self.scope.names.push(vec![]);
            let (a, b) = (self.scope.add(""), self.scope.add(""));
            self.scope.names.pop();
            let (x, y) = (Ex::Var(a), Ex::Var(b));
            let class = Ex::Class(c.as_str().into());
            let two = matches!(m.as_str(), "max" | "min" | "sum" | "compare" | "compareTo");
            if m == "new" {
                return Ok(Some(Block { params: vec![a], body: vec![St::Ex(self.create(&c, vec![])?)] }));
            }
            let is_static = matches!(c.as_str(), "Math" | "Objects")
                || m.starts_with("parse")
                || matches!(m.as_str(), "valueOf" | "compare" | "sum" | "max" | "min");
            let body = if is_static {
                Ex::Call(
                    Box::new(class),
                    m.as_str().into(),
                    if two { vec![x, y] } else { vec![x] },
                    None,
                    false,
                )
            } else {
                self.check(&m)?;
                Ex::Call(Box::new(x), m.as_str().into(), if two { vec![y] } else { vec![] }, None, false)
            };
            return Ok(Some(Block {
                params: if two { vec![a, b] } else { vec![a] },
                body: vec![St::Ex(body)],
            }));
        }
        let mut names = Vec::new();
        let mut k = 0;
        if matches!(self.peek(), T::Id(_)) && self.ahead(1) == &T::Op("->") {
            names.push(self.id()?);
        } else if self.is("(") {
            k += 1;
            loop {
                match self.ahead(k) {
                    T::Op(")") => break,
                    T::Op(",") => {}
                    T::Id(n) => {
                        // The last name before a comma is the parameter, others are types.
                        if matches!(self.ahead(k + 1), T::Op("," | ")")) {
                            names.push(n.clone());
                        }
                    }
                    _ => return Ok(None),
                }
                k += 1;
            }
            if self.ahead(k + 1) != &T::Op("->") {
                return Ok(None);
            }
            self.i += k + 1;
        } else {
            return Ok(None);
        }
        self.need("->")?;
        self.scope.names.push(vec![]);
        let params = names.iter().map(|n| self.scope.add(n)).collect();
        let body = if self.is("{") { self.block()? } else { vec![St::Ex(self.expr()?)] };
        self.scope.names.pop();
        Ok(Some(Block { params, body }))
    }

    fn check(&self, m: &str) -> Res<()> {
        if methods::is_known(m) || self.host.contains(&m) {
            return Ok(());
        }
        self.fail(format!("unknown or unsupported method [{m}]"))
    }

    fn create(&mut self, class: &str, args: Vec<Ex>) -> Res<Ex> {
        if !statics::is_class(class) {
            return self.fail(format!("unknown or unsupported class [{class}]"));
        }
        Ok(Ex::Call(Box::new(Ex::Class(class.into())), "new".into(), args, None, false))
    }

    fn primary(&mut self) -> Res<Ex> {
        let line = self.i;
        Ok(match self.next() {
            T::Int(i) => Ex::Lit(Lit::Int(i)),
            T::Float(f) => Ex::Lit(Lit::Float(f)),
            T::Str(s) => Ex::Lit(Lit::Str(s.into())),
            T::Regex(p, f) => match pattern(&p, &f) {
                Ok(r) => Ex::Lit(Lit::Regex(r)),
                Err(e) => return self.fail(e),
            },
            T::Op("(") => {
                let e = self.expr()?;
                self.need(")")?;
                e
            }
            T::Op("[") => {
                if self.eat(":") {
                    self.need("]")?;
                    return Ok(Ex::Map(vec![]));
                }
                if self.eat("]") {
                    return Ok(Ex::List(vec![]));
                }
                let mut high = self.links;
                let mut item = |p: &mut Self| p.beside(&mut high, Self::expr);
                let first = item(self)?;
                if self.eat(":") {
                    let mut m = vec![(first, item(self)?)];
                    while self.eat(",") {
                        let k = item(self)?;
                        self.need(":")?;
                        m.push((k, item(self)?));
                    }
                    self.need("]")?;
                    self.links = high;
                    return Ok(Ex::Map(m));
                }
                let mut l = vec![first];
                while self.eat(",") {
                    l.push(item(self)?);
                }
                self.need("]")?;
                self.links = high;
                Ex::List(l)
            }
            T::Id(n) => match n.as_str() {
                "true" | "false" => Ex::Lit(Lit::Bool(n == "true")),
                "null" => Ex::Lit(Lit::Null),
                "new" => {
                    let c = self.id()?;
                    if self.eat("[") {
                        let size = if self.is("]") { None } else { Some(self.expr()?) };
                        self.need("]")?;
                        if self.eat("{") {
                            let mut l = Vec::new();
                            let mut high = self.links;
                            while !self.eat("}") {
                                l.push(self.beside(&mut high, Self::expr)?);
                                self.eat(",");
                            }
                            self.links = high;
                            return Ok(Ex::List(l));
                        }
                        let Some(size) = size else { return self.fail("an array needs a size") };
                        let zero = match ty(&c) {
                            Some(Ty::Int | Ty::Long) => Lit::Int(0),
                            Some(Ty::Float) => Lit::Float(0.0),
                            Some(Ty::Bool) => Lit::Bool(false),
                            _ => Lit::Null,
                        };
                        return self.create("Array", vec![size, Ex::Lit(zero)]);
                    }
                    let (args, _) = self.args()?;
                    self.create(&c, args)?
                }
                _ if self.is("(") => {
                    if let Some(i) = self.funcs.iter().position(|(f, _)| *f == n) {
                        let (args, _) = self.args()?;
                        return Ok(Ex::Own(i, args));
                    }
                    if !self.host.contains(&n.as_str()) {
                        self.i = line;
                        return self.fail(format!("unknown call [{n}]"));
                    }
                    Ex::Host(n.as_str().into(), self.args()?.0)
                }
                _ => {
                    if let Some(i) = self.scope.find(&n) {
                        return Ok(Ex::Var(i));
                    }
                    if self.globals.contains(&n.as_str()) {
                        return Ok(Ex::Global(n.as_str().into()));
                    }
                    if statics::is_class(&n) {
                        return Ok(Ex::Class(n.as_str().into()));
                    }
                    self.i = line;
                    return self.fail(format!("cannot resolve symbol [{n}]"));
                }
            },
            _ => {
                self.i = line;
                return self.need("a value").map(|()| Ex::Lit(Lit::Null));
            }
        })
    }

    fn postfix(&mut self, mut e: Ex) -> Res<Ex> {
        loop {
            self.link()?;
            if self.is(".") || self.is("?.") {
                let safe = self.next() == T::Op("?.");
                let name = match self.next() {
                    T::Id(n) => n,
                    // `ctx.0` is a key as well.
                    T::Int(i) => i.to_string(),
                    _ => return self.fail("expected a name after the dot"),
                };
                let n: Arc<str> = name.as_str().into();
                if self.is("(") {
                    let (args, b) = self.args()?;
                    if matches!(&e, Ex::Class(c) if &**c == "ChronoUnit.") {
                        return self.fail("unknown call");
                    }
                    if !matches!(e, Ex::Class(_)) {
                        self.check(&name)?;
                    }
                    // `ChronoUnit.DAYS.between(a, b)`
                    if let Ex::Call(c, u, a, None, false) = &e {
                        if a.is_empty() && matches!(&**c, Ex::Class(c) if &**c == "ChronoUnit") {
                            let f = format!("{u}.{name}");
                            e = Ex::Call(c.clone(), f.as_str().into(), args, b, safe);
                            continue;
                        }
                    }
                    e = Ex::Call(Box::new(e), n, args, b, safe);
                } else if matches!(e, Ex::Class(_)) {
                    // `Integer.MAX_VALUE`
                    e = Ex::Call(Box::new(e), n, vec![], None, false);
                } else {
                    e = Ex::Prop(Box::new(e), n, safe);
                }
            } else if self.eat("[") {
                let i = self.expr()?;
                self.need("]")?;
                e = Ex::Index(Box::new((e, i)), false);
            } else {
                return self.unlink(e);
            }
        }
    }
}
