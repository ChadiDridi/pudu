//! Parser for the Logstash configuration language.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone)]
pub struct Plugin {
    pub name: String,
    /// Plugin values (`codec => multiline {...}`) become `{"@plugin": name, ...}`.
    pub opts: Map<String, Value>,
    pub line: usize,
}

#[derive(Debug, Clone)]
pub enum Stmt {
    Plugin(Plugin),
    If(Vec<(Cond, Vec<Stmt>)>, Vec<Stmt>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum RVal {
    Field(String),
    Lit(Value),
    List(Vec<RVal>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
pub enum Cond {
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
    Not(Box<Cond>),
    Cmp(RVal, CmpOp, RVal),
    In(RVal, RVal),
    Match(RVal, regex::Regex),
    Truthy(RVal),
}

#[derive(Debug, Default)]
pub struct Conf {
    pub inputs: Vec<Plugin>,
    pub filters: Vec<Stmt>,
    pub outputs: Vec<Stmt>,
}

struct P<'a> {
    b: &'a [u8],
    s: &'a str,
    i: usize,
    depth: usize,
}

pub fn parse(s: &str) -> Result<Conf> {
    let mut p = P { b: s.as_bytes(), s, i: 0, depth: 0 };
    let mut c = Conf::default();
    loop {
        p.ws();
        if p.i >= p.b.len() {
            return Ok(c);
        }
        let section = p.name()?;
        let stmts = p.block()?;
        match section.as_str() {
            "input" => {
                for s in stmts {
                    match s {
                        Stmt::Plugin(pl) => c.inputs.push(pl),
                        Stmt::If(..) => return p.fail("conditionals are not allowed in the input section"),
                    }
                }
            }
            "filter" => c.filters.extend(stmts),
            "output" => c.outputs.extend(stmts),
            s => return p.fail(&format!("expected input, filter or output, got '{s}'")),
        }
    }
}

impl<'a> P<'a> {
    fn line(&self) -> usize {
        self.b[..self.i.min(self.b.len())].iter().filter(|c| **c == b'\n').count() + 1
    }

    fn fail<T>(&self, m: &str) -> Result<T> {
        bail!("line {}: {m}", self.line())
    }

    fn ws(&mut self) {
        while let Some(&c) = self.b.get(self.i) {
            if c == b'#' {
                while self.b.get(self.i).is_some_and(|c| *c != b'\n') {
                    self.i += 1;
                }
            } else if c.is_ascii_whitespace() {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn eat(&mut self, t: &str) -> bool {
        self.ws();
        let hit = self.b[self.i..].starts_with(t.as_bytes());
        if hit {
            self.i += t.len();
        }
        hit
    }

    fn need(&mut self, t: &str) -> Result<()> {
        if self.eat(t) {
            return Ok(());
        }
        let found = self
            .s
            .get(self.i..)
            .and_then(|s| s.chars().next())
            .map_or("end of file".into(), |c| format!("'{c}'"));
        self.fail(&format!("expected '{t}', found {found}"))
    }

    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.b.get(self.i).copied()
    }

    fn bare(&mut self) -> &'a str {
        self.ws();
        let start = self.i;
        while self
            .b
            .get(self.i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'@' | b'.'))
        {
            self.i += 1;
        }
        &self.s[start..self.i]
    }

    fn name(&mut self) -> Result<String> {
        if matches!(self.peek(), Some(b'"' | b'\'')) {
            return self.string();
        }
        match self.bare() {
            "" => self.fail("expected a name"),
            s => Ok(s.to_string()),
        }
    }

    fn string(&mut self) -> Result<String> {
        self.ws();
        let q = self.b[self.i];
        let start = self.i;
        self.i += 1;
        let mut out: Vec<u8> = Vec::new();
        loop {
            match self.b.get(self.i) {
                None => {
                    self.i = start;
                    return self.fail("this string is never closed");
                }
                Some(&c) if c == q => {
                    self.i += 1;
                    return Ok(String::from_utf8(out)?);
                }
                // Backslashes stay, as in Logstash, except before a quote.
                Some(b'\\') if self.b.get(self.i + 1) == Some(&q) => {
                    out.push(q);
                    self.i += 2;
                }
                Some(&b'\\') if self.i + 1 < self.b.len() => {
                    out.extend_from_slice(&self.b[self.i..self.i + 2]);
                    self.i += 2;
                }
                Some(&c) => {
                    out.push(c);
                    self.i += 1;
                }
            }
        }
    }

    fn block(&mut self) -> Result<Vec<Stmt>> {
        self.depth += 1;
        if self.depth > 50 {
            return self.fail("blocks are nested too deeply");
        }
        self.need("{")?;
        let mut out = Vec::new();
        while !self.eat("}") {
            if self.peek().is_none() {
                return self.fail("missing '}'");
            }
            let line = self.line();
            let name = self.name()?;
            if name != "if" {
                out.push(Stmt::Plugin(self.plugin(name, line)?));
                continue;
            }
            let mut arms = vec![(self.or()?, self.block()?)];
            let mut other = vec![];
            loop {
                let save = self.i;
                if self.bare() != "else" {
                    self.i = save;
                    break;
                }
                let save = self.i;
                if self.bare() == "if" {
                    arms.push((self.or()?, self.block()?));
                } else {
                    self.i = save;
                    other = self.block()?;
                    break;
                }
            }
            out.push(Stmt::If(arms, other));
        }
        self.depth -= 1;
        Ok(out)
    }

    fn plugin(&mut self, name: String, line: usize) -> Result<Plugin> {
        self.need("{")?;
        let mut opts = Map::new();
        while !self.eat("}") {
            if self.peek().is_none() {
                return self.fail(&format!("missing '}}' of plugin '{name}'"));
            }
            let k = self.name()?;
            self.need("=>")?;
            let v = self.value()?;
            // An option given twice adds up.
            match (opts.get_mut(&k), v) {
                (Some(Value::Object(a)), Value::Object(b)) => a.extend(b),
                (Some(Value::Array(a)), Value::Array(b)) => a.extend(b),
                (_, v) => {
                    opts.insert(k, v);
                }
            }
        }
        Ok(Plugin { name, opts, line })
    }

    fn value(&mut self) -> Result<Value> {
        self.depth += 1;
        if self.depth > 50 {
            return self.fail("values are nested too deeply");
        }
        let v = match self.peek() {
            Some(b'"' | b'\'') => json!(self.string()?),
            Some(b'[') => {
                self.i += 1;
                let mut a = vec![];
                while !self.eat("]") {
                    a.push(self.value()?);
                    if !self.eat(",") {
                        self.need("]")?;
                        break;
                    }
                }
                Value::Array(a)
            }
            Some(b'{') => {
                self.i += 1;
                let mut m = Map::new();
                while !self.eat("}") {
                    let k = self.name()?;
                    self.need("=>")?;
                    let v = self.value()?;
                    m.insert(k, v);
                    self.eat(",");
                }
                Value::Object(m)
            }
            Some(_) => {
                let line = self.line();
                match self.bare() {
                    "" => return self.fail("expected a value"),
                    "true" => json!(true),
                    "false" => json!(false),
                    w => match w
                        .parse::<i64>()
                        .map(|n| json!(n))
                        .or_else(|_| w.parse::<f64>().map(|n| json!(n)))
                    {
                        Ok(n) => n,
                        Err(_) if self.peek() == Some(b'{') => {
                            let mut o = self.plugin(w.to_string(), line)?.opts;
                            o.insert("@plugin".into(), json!(w));
                            Value::Object(o)
                        }
                        Err(_) => json!(w),
                    },
                }
            }
            None => return self.fail("expected a value"),
        };
        self.depth -= 1;
        Ok(v)
    }

    fn word(&mut self, w: &str) -> bool {
        self.ws();
        let save = self.i;
        if self.bare() == w {
            return true;
        }
        self.i = save;
        false
    }

    fn or(&mut self) -> Result<Cond> {
        self.depth += 1;
        if self.depth > 50 {
            return self.fail("condition is nested too deeply");
        }
        let mut a = self.and()?;
        loop {
            if self.word("or") {
                a = Cond::Or(Box::new(a), Box::new(self.and()?));
            } else if self.word("xor") {
                let b = self.and()?;
                let both = Cond::And(Box::new(a.clone()), Box::new(b.clone()));
                a = Cond::And(
                    Box::new(Cond::Or(Box::new(a), Box::new(b))),
                    Box::new(Cond::Not(Box::new(both))),
                );
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(a)
    }

    fn and(&mut self) -> Result<Cond> {
        let mut a = self.cond()?;
        loop {
            if self.word("and") {
                a = Cond::And(Box::new(a), Box::new(self.cond()?));
            } else if self.word("nand") {
                a = Cond::Not(Box::new(Cond::And(Box::new(a), Box::new(self.cond()?))));
            } else {
                return Ok(a);
            }
        }
    }

    fn cond(&mut self) -> Result<Cond> {
        if self.eat("!") {
            return Ok(Cond::Not(Box::new(self.cond()?)));
        }
        if self.eat("(") {
            let c = self.or()?;
            self.need(")")?;
            return Ok(c);
        }
        let l = self.rval()?;
        for (t, op) in [
            ("==", CmpOp::Eq),
            ("!=", CmpOp::Ne),
            ("<=", CmpOp::Le),
            (">=", CmpOp::Ge),
            ("<", CmpOp::Lt),
            (">", CmpOp::Gt),
        ] {
            if self.eat(t) {
                return Ok(Cond::Cmp(l, op, self.rval()?));
            }
        }
        for (t, neg) in [("=~", false), ("!~", true)] {
            if self.eat(t) {
                let p = match self.peek() {
                    Some(b'/') => {
                        let start = self.i + 1;
                        self.i += 1;
                        while self.b.get(self.i).is_some_and(|c| *c != b'/') {
                            self.i += if self.b[self.i] == b'\\' { 2 } else { 1 };
                        }
                        let Some(p) = self.s.get(start..self.i) else {
                            return self.fail("missing closing '/'");
                        };
                        self.need("/")?;
                        p.replace("\\/", "/")
                    }
                    Some(b'"' | b'\'') => self.string()?,
                    _ => return self.fail("expected a regular expression"),
                };
                let re = match regex::Regex::new(&p) {
                    Ok(r) => r,
                    Err(e) => return self.fail(&format!("bad regular expression: {e}")),
                };
                let c = Cond::Match(l, re);
                return Ok(if neg { Cond::Not(Box::new(c)) } else { c });
            }
        }
        if self.word("in") {
            return Ok(Cond::In(l, self.rval()?));
        }
        if self.word("not") {
            if !self.word("in") {
                return self.fail("expected 'in' after 'not'");
            }
            return Ok(Cond::Not(Box::new(Cond::In(l, self.rval()?))));
        }
        Ok(Cond::Truthy(l))
    }

    fn rval(&mut self) -> Result<RVal> {
        match self.peek() {
            Some(b'[') => {
                // `[a][b]` is a field, `["a", "b"]` and `[1, 2]` are lists.
                let start = self.i;
                while self.b.get(self.i) == Some(&b'[') {
                    let Some(n) = self.b[self.i..].iter().position(|c| *c == b']') else {
                        return self.fail("missing ']'");
                    };
                    let inner = &self.s[self.i + 1..self.i + n];
                    if inner.is_empty() || inner.contains(['"', '\'', ',', '\n']) {
                        self.i = start + 1;
                        let mut l = vec![];
                        while !self.eat("]") {
                            l.push(self.rval()?);
                            if !self.eat(",") {
                                self.need("]")?;
                                break;
                            }
                        }
                        return Ok(RVal::List(l));
                    }
                    self.i += n + 1;
                }
                Ok(RVal::Field(self.s[start..self.i].to_string()))
            }
            _ => Ok(RVal::Lit(self.value()?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_config() {
        let c = parse(
            r#"
            # comment
            input { file { path => ["/var/log/a.log", '/b'] codec => multiline { pattern => "^\s" what => previous } } beats { port => 5044 } }
            filter {
              if [type] == "nginx" and ([status] >= 500 or "x" in [tags]) {
                grok { match => { "message" => "%{IP:ip} \"%{WORD:m}\"" } match => { "b" => "c" } }
              } else if [message] =~ /^\d+\/x/ or [a][b] !~ "z" {
                drop { }
              } else { mutate { add_field => { "a" => 1 "b" => true } remove_field => ["x"] } }
              if [lvl] not in ["debug", "trace"] { mutate { lowercase => ["lvl"] } }
              if ![ok] { drop {} }
            }
            output { elasticsearch { index => "a-%{+YYYY.MM.dd}" } stdout { codec => rubydebug } }
        "#,
        )
        .unwrap();
        assert_eq!(c.inputs.len(), 2);
        assert_eq!(c.inputs[0].opts["codec"]["@plugin"], "multiline");
        assert_eq!(c.inputs[1].opts["port"], 5044);
        let Stmt::If(arms, other) = &c.filters[0] else { panic!() };
        assert_eq!((arms.len(), other.len()), (2, 1));
        let Stmt::Plugin(g) = &arms[0].1[0] else { panic!() };
        assert_eq!(g.opts["match"]["message"], "%{IP:ip} \"%{WORD:m}\"");
        assert_eq!(g.opts["match"]["b"], "c");
        assert_eq!(c.outputs.len(), 2);
    }

    #[test]
    fn errors_have_lines_and_do_not_panic() {
        assert!(parse("input {\n  file {\n path = 1 } }").unwrap_err().to_string().starts_with("line 3"));
        for s in [
            "input",
            "input {",
            "x {}",
            "filter { if [a { } }",
            "filter { if [a] =~ / { } }",
            "output { a { b => \"",
            "filter { if [a] =~ /\\",
            "input { a { b => [1, } }",
            "é",
        ] {
            assert!(parse(s).is_err(), "{s}");
        }
    }
}
