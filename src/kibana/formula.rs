//! The small scripts of the time series builder, such as
//! `params.n > 0 ? (params.user + params.system) / params.n : null`.

use serde_json::{json, Value};

use super::{call, Refused};

const DEPTH: usize = 30;

struct P<'a> {
    c: Vec<char>,
    i: usize,
    depth: usize,
    /// The formula of a variable.
    var: &'a dyn Fn(&str) -> Option<Value>,
}

pub fn parse(s: &str, var: &dyn Fn(&str) -> Option<Value>) -> Result<Value, Refused> {
    let s = s.trim().trim_end_matches(';').trim();
    let s = s.strip_prefix("return ").unwrap_or(s);
    let mut p = P { c: s.chars().collect(), i: 0, depth: 0, var };
    p.ws();
    let v = p.choice()?;
    if p.i < p.c.len() {
        return Err(p.fail());
    }
    Ok(v)
}

/// The operators of each level, the loosest first, and the function they stand for.
const LEVELS: [&[(&str, &str)]; 6] = [
    &[("||", "or")],
    &[("&&", "and")],
    &[("==", "eq"), ("!=", "ne")],
    &[("<=", "lte"), (">=", "gte"), ("<", "lt"), (">", "gt")],
    &[("+", "add"), ("-", "subtract")],
    &[("*", "multiply"), ("/", "divide"), ("%", "mod")],
];

impl P<'_> {
    fn fail(&self) -> Refused {
        let all: String = self.c.iter().collect();
        format!("its script [{all}] is not supported")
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

    fn choice(&mut self) -> Result<Value, Refused> {
        self.depth += 1;
        if self.depth > DEPTH {
            return Err(self.fail());
        }
        let mut v = self.binary(0)?;
        if self.eat("?") {
            let yes = self.choice()?;
            if !self.eat(":") {
                return Err(self.fail());
            }
            v = call("ifelse", vec![v, yes, self.choice()?]);
        }
        self.depth -= 1;
        Ok(v)
    }

    fn binary(&mut self, level: usize) -> Result<Value, Refused> {
        let Some(ops) = LEVELS.get(level) else {
            return self.unary();
        };
        let mut v = self.binary(level + 1)?;
        while let Some((_, f)) = ops.iter().find(|(o, _)| self.eat(o)) {
            v = call(f, vec![v, self.binary(level + 1)?]);
        }
        Ok(v)
    }

    fn unary(&mut self) -> Result<Value, Refused> {
        self.depth += 1;
        if self.depth > DEPTH {
            return Err(self.fail());
        }
        let v = if self.eat("-") {
            match self.unary()? {
                Value::Number(n) => json!(-n.as_f64().unwrap_or_default()),
                v => call("multiply", vec![v, json!(-1)]),
            }
        } else if self.eat("(") {
            let v = self.choice()?;
            if !self.eat(")") {
                return Err(self.fail());
            }
            v
        } else {
            self.word()?
        };
        self.depth -= 1;
        Ok(v)
    }

    fn word(&mut self) -> Result<Value, Refused> {
        let start = self.i;
        while self.c.get(self.i).is_some_and(|c| c.is_alphanumeric() || *c == '_' || *c == '.') {
            self.i += 1;
        }
        let w: String = self.c[start..self.i].iter().collect();
        self.ws();
        if w == "null" {
            return Ok(Value::Null);
        }
        if w.starts_with(|c: char| c.is_ascii_digit()) {
            let n = w.trim_end_matches(['L', 'f', 'd', 'D', 'F']).parse::<f64>();
            return n.map(|n| json!(n)).map_err(|_| self.fail());
        }
        if let Some(f) = w.strip_prefix("Math.") {
            let known = ["abs", "ceil", "floor", "round", "sqrt", "cbrt", "exp", "log", "pow", "max", "min"];
            if !known.contains(&f) || !self.eat("(") {
                return Err(self.fail());
            }
            let mut args = vec![self.choice()?];
            while self.eat(",") {
                args.push(self.choice()?);
            }
            if !self.eat(")") {
                return Err(self.fail());
            }
            let f = match f {
                "max" => "pick_max",
                "min" => "pick_min",
                f => f,
            };
            return Ok(call(f, args));
        }
        let v = w.strip_prefix("params.").and_then(|n| match n {
            "_interval" => Some(call("interval", vec![])),
            n => (self.var)(n),
        });
        v.ok_or_else(|| self.fail())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripts() {
        let var = |n: &str| ["a", "b"].contains(&n).then(|| json!(n));
        let f = |s: &str| parse(s, &var).map(|v| v.to_string());
        let call = |f: &str, args: &str| format!("{{\"fn\":\"{f}\",\"args\":[{args}]}}");
        assert_eq!(f("params.a * 8").unwrap(), call("multiply", "\"a\",8.0"));
        assert_eq!(f("-1.5").unwrap(), "-1.5");
        let test = call("and", &format!("{},{}", call("ne", "\"a\",null"), call("gt", "\"a\",0.0")));
        let want = call("ifelse", &format!("{test},{},null", call("multiply", "\"a\",-1.0")));
        assert_eq!(f("params.a != null && params.a > 0 ? params.a * -1 : null").unwrap(), want);
        let sum = call("add", "\"a\",\"b\"");
        assert_eq!(f("return (params.a+params.b)/2;").unwrap(), call("divide", &format!("{sum},2.0")));
        assert_eq!(f("Math.max(params.a, 0)").unwrap(), call("pick_max", "\"a\",0.0"));
        for bad in
            ["", "params.c", "a", "params.a +", "(params.a", "x -> 1", "params.a; params.b", "doc['a'].value"]
        {
            assert!(f(bad).is_err(), "{bad}");
        }
        assert!(f(&"(".repeat(100_000)).is_err());
        assert!(f(&"-".repeat(100_000)).is_err());
    }
}
