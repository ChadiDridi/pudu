//! Kibana's query language, translated to Lucene syntax.

use super::Refused;

const DEPTH: usize = 50;

struct P {
    c: Vec<char>,
    i: usize,
    depth: usize,
}

/// What a value was written as.
struct Word {
    text: String,
    quoted: bool,
    /// Has a `*` that is not escaped.
    wild: bool,
}

pub fn to_lucene(s: &str) -> Result<String, Refused> {
    let mut p = P { c: s.chars().collect(), i: 0, depth: 0 };
    p.ws();
    if p.i == p.c.len() {
        return Ok(String::new());
    }
    let q = p.or(None)?;
    if p.i < p.c.len() {
        return Err(p.fail());
    }
    Ok(if q == "*" || q == "*:*" { String::new() } else { q })
}

/// Escapes everything that means something in Lucene syntax.
fn escape(s: &str, keep_stars: bool) -> String {
    let mut out = String::new();
    for c in s.chars() {
        let special = "+-=&|><!(){}[]^\"~?:\\/ \t".contains(c) || (c == '*' && !keep_stars);
        if special {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Word {
    fn lucene(&self) -> String {
        let plain = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
        if self.quoted {
            quote(&self.text)
        } else if self.wild {
            escape(&self.text, true)
        } else if self.text.chars().all(plain) && !["AND", "OR", "NOT"].contains(&self.text.as_str()) {
            self.text.clone()
        } else {
            quote(&self.text)
        }
    }
}

impl P {
    fn fail(&self) -> Refused {
        let all: String = self.c.iter().collect();
        format!("the query [{all}] is not understood at character {}", self.i + 1)
    }

    fn ws(&mut self) {
        while self.c.get(self.i).is_some_and(|c| c.is_whitespace()) {
            self.i += 1;
        }
    }

    fn eat(&mut self, s: &str) -> bool {
        let n = s.chars().count();
        let hit = self.c.len() >= self.i + n && s.chars().eq(self.c[self.i..self.i + n].iter().copied());
        if hit {
            self.i += n;
            self.ws();
        }
        hit
    }

    /// `and`, `or` and `not`, in any case, as words of their own.
    fn at_keyword(&self, k: &str) -> bool {
        let end = self.i + k.len();
        let hit = self.c.len() >= end
            && k.chars().zip(&self.c[self.i..end]).all(|(a, b)| a == b.to_ascii_lowercase());
        hit && self.c.get(end).is_none_or(|c| c.is_whitespace() || "(){}".contains(*c))
    }

    fn keyword(&mut self, k: &str) -> bool {
        let hit = self.at_keyword(k);
        if hit {
            self.i += k.len();
            self.ws();
        }
        hit
    }

    /// With a field, the operands are values of it: `field: (a or b)`.
    fn or(&mut self, field: Option<&str>) -> Result<String, Refused> {
        self.depth += 1;
        if self.depth > DEPTH {
            return Err("the query is nested too deeply".into());
        }
        let mut l = vec![self.and(field)?];
        while self.keyword("or") {
            l.push(self.and(field)?);
        }
        self.depth -= 1;
        Ok(if l.len() == 1 { l.remove(0) } else { format!("({})", l.join(" OR ")) })
    }

    fn and(&mut self, field: Option<&str>) -> Result<String, Refused> {
        let mut l = vec![self.not(field)?];
        while self.keyword("and") {
            l.push(self.not(field)?);
        }
        Ok(if l.len() == 1 { l.remove(0) } else { format!("({})", l.join(" AND ")) })
    }

    fn not(&mut self, field: Option<&str>) -> Result<String, Refused> {
        if self.keyword("not") {
            self.depth += 1;
            if self.depth > DEPTH {
                return Err("the query is nested too deeply".into());
            }
            let q = self.not(field)?;
            self.depth -= 1;
            return Ok(format!("(NOT {q})"));
        }
        if self.eat("(") {
            let q = self.or(field)?;
            return if self.eat(")") { Ok(q) } else { Err(self.fail()) };
        }
        let w = self.word()?;
        if let Some(f) = field {
            return Ok(format!("{f}:{}", w.lucene()));
        }
        let name = escape(&w.text, false);
        for (op, open, close) in
            [("<=", "[* TO ", "]"), (">=", "[", " TO *]"), ("<", "[* TO ", "}"), (">", "{", " TO *]")]
        {
            if self.eat(op) {
                let v = self.word()?;
                let v = if v.text.chars().all(|c| c.is_alphanumeric() || ".-/".contains(c)) {
                    v.text
                } else {
                    quote(&v.text)
                };
                return Ok(format!("{name}:{open}{v}{close}"));
            }
        }
        if !self.eat(":") {
            return Ok(w.lucene());
        }
        if self.c.get(self.i) == Some(&'{') {
            return Err("queries on nested objects are not supported".into());
        }
        if self.eat("(") {
            let q = self.or(Some(&name))?;
            return if self.eat(")") { Ok(q) } else { Err(self.fail()) };
        }
        let v = self.word()?;
        let every = w.text == "*" && w.wild;
        Ok(if every { v.lucene() } else { format!("{name}:{}", v.lucene()) })
    }

    /// A quoted text, or words up to an operator.
    fn word(&mut self) -> Result<Word, Refused> {
        let mut text = String::new();
        if self.c.get(self.i) == Some(&'"') {
            self.i += 1;
            loop {
                match self.c.get(self.i) {
                    None => return Err(self.fail()),
                    Some('"') => break,
                    Some('\\') if self.i + 1 < self.c.len() => {
                        self.i += 1;
                        text.push(match self.c[self.i] {
                            'n' => '\n',
                            't' => '\t',
                            'r' => '\r',
                            c => c,
                        });
                    }
                    Some(c) => text.push(*c),
                }
                self.i += 1;
            }
            self.i += 1;
            self.ws();
            return Ok(Word { text, quoted: true, wild: false });
        }
        let mut wild = false;
        while let Some(c) = self.c.get(self.i).copied() {
            if c.is_whitespace() {
                self.ws();
                let end = ["and", "or"].iter().any(|k| self.at_keyword(k));
                match self.c.get(self.i) {
                    Some(c) if !end && !"():<>\"{}".contains(*c) => text.push(' '),
                    _ => break,
                }
                continue;
            }
            if "():<>\"{}".contains(c) {
                break;
            }
            if c == '\\' && self.i + 1 < self.c.len() {
                self.i += 1;
                text.push(self.c[self.i]);
            } else {
                wild |= c == '*';
                text.push(c);
            }
            self.i += 1;
        }
        if text.is_empty() {
            return Err(self.fail());
        }
        Ok(Word { text, quoted: false, wild })
    }
}

#[cfg(test)]
mod tests {
    use super::to_lucene;

    #[test]
    fn translates() {
        for (kql, want) in [
            ("", ""),
            (" * ", ""),
            ("FlightDelay : true ", "FlightDelay:true"),
            ("response:404 or response: 503", "(response:404 OR response:503)"),
            ("a:1 and not b:2", "(a:1 AND (NOT b:2))"),
            ("NOT (a:1 OR b:2) AND c:3", "((NOT (a:1 OR b:2)) AND c:3)"),
            ("tags : (error or \"not found\")", "(tags:error OR tags:\"not found\")"),
            ("bytes >= 1000 and bytes < 5000.5", "(bytes:[1000 TO *] AND bytes:[* TO 5000.5})"),
            ("@timestamp > \"2026-01-01T00:00:00Z\"", "@timestamp:{\"2026-01-01T00:00:00Z\" TO *]"),
            ("@timestamp >= now-1d/d", "@timestamp:[now-1d/d TO *]"),
            ("url.path: /api/*", "url.path:\\/api\\/*"),
            ("host.name: *", "host.name:*"),
            ("machine.os*: win", "machine.os\\*:win"),
            ("message: connection refused", "message:\"connection refused\""),
            ("message: a\\:b", "message:\"a:b\""),
            ("quick brown", "\"quick brown\""),
            ("order: OR", "order:\"OR\""),
            ("android: 1", "android:1"),
            ("ip: \"::1\"", "ip:\"::1\""),
        ] {
            assert_eq!(to_lucene(kql).unwrap(), want, "{kql}");
        }
        for bad in ["a:(1", "items: { a:1 }", "a:", "\"x", ")"] {
            assert!(to_lucene(bad).is_err(), "{bad}");
        }
        assert!(to_lucene(&"(".repeat(100_000)).is_err());
        assert!(to_lucene(&"not ".repeat(100_000)).is_err());
    }
}
