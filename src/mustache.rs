//! Templates such as `Hello {{name}}`, the way mustache.java reads them (Apache License 2.0, see NOTICE), with
//! what Elasticsearch adds: lists by number and `size`, `toJson`, `join`, `url`, and texts made ready for JSON.

use std::borrow::Cow;

use serde_json::{Map, Value};

use crate::asked::java_text;
use crate::ingest::doc::weight;

/// Sections in each other.
const DEEPEST: usize = 50;
/// A template that repeats itself may get this long.
const LONGEST: usize = 32 << 20;

/// Where a template finds its values.
pub trait Names {
    fn named(&self, name: &str) -> Option<Cow<'_, Value>>;
}

impl Names for Map<String, Value> {
    fn named(&self, name: &str) -> Option<Cow<'_, Value>> {
        self.get(name).map(Cow::Borrowed)
    }
}

/// What texts are made ready for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Escape {
    Json,
    Url,
    None,
}

/// Elasticsearch has nowhere to take others from either.
pub const NO_PARTS: &str = "templates cannot use other templates";

impl Escape {
    /// By the media type of what the template makes.
    pub fn of(media: &str) -> Option<Escape> {
        Some(match media {
            "application/json" => Escape::Json,
            "application/x-www-form-urlencoded" => Escape::Url,
            "text/plain" => Escape::None,
            _ => return None,
        })
    }

    fn put(self, s: &str, out: &mut String) {
        match self {
            Escape::Json => json_text(s, out),
            Escape::Url => out.push_str(&url_text(s)),
            Escape::None => out.push_str(s),
        }
    }
}

fn json_text(s: &str, out: &mut String) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c < ' ' => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
}

/// As in the address of a form.
pub fn url_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'*' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// A value as Java shows it.
pub fn java(v: &Value) -> String {
    let mut out = String::new();
    show(v, &mut out);
    out
}

fn show(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::String(s) => out.push_str(s),
        Value::Number(n) if n.is_f64() => out.push_str(&java_text(n.as_f64().unwrap_or(0.0))),
        Value::Array(l) => {
            out.push('[');
            for (i, v) in l.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                show(v, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push('{');
            for (i, (k, v)) in java_order(m).into_iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                out.push_str(k);
                out.push('=');
                show(v, out);
            }
            out.push('}');
        }
        v => out.push_str(&v.to_string()),
    }
}

/// The entries of an object in the order in which a `HashMap` has them.
pub fn java_order(m: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut l: Vec<_> = m.iter().collect();
    let slots = (m.len() * 4).div_ceil(3).max(16).next_power_of_two() as u32;
    l.sort_by_cached_key(|(k, _)| {
        let h = k.encode_utf16().fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c.into()));
        (h ^ (h >> 16)) & (slots - 1)
    });
    l
}

#[derive(Clone, Debug, PartialEq)]
enum Part {
    Text(String),
    /// Whether it is made ready for where it goes.
    Value(String, bool),
    Section(String, Vec<Part>),
    /// For what is not there.
    Not(String, Vec<Part>),
    /// Something that other templates may replace, which there are none of here.
    Block(Vec<Part>),
    Json(String),
    Join(String, String),
    Url(Vec<Part>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Template {
    parts: Vec<Part>,
    escape: Escape,
}

impl Template {
    pub fn new(s: &str) -> Result<Template, String> {
        Self::with(s, Escape::Json)
    }

    /// Just a text, whatever is in it.
    pub fn plain(s: &str) -> Template {
        Template { parts: vec![Part::Text(s.into())], escape: Escape::None }
    }

    pub fn with(s: &str, escape: Escape) -> Result<Template, String> {
        if !s.contains("{{") {
            return Ok(Template::plain(s));
        }
        let mut r = Reader { rest: s, open: "{{".into(), close: "}}".into(), line: 0 };
        Ok(Template { parts: r.read(None, true, 0)?, escape })
    }

    /// The text, if it is always the same.
    pub fn fixed(&self) -> Option<&str> {
        match &self.parts[..] {
            [] => Some(""),
            [Part::Text(s)] => Some(s),
            _ => None,
        }
    }

    pub fn render(&self, names: &dyn Names) -> Result<String, String> {
        if let Some(s) = self.fixed() {
            return Ok(s.into());
        }
        let mut out = String::new();
        Render { names, escape: self.escape }.all(&self.parts, &mut vec![], &mut out)?;
        Ok(out)
    }
}

struct Reader<'a> {
    rest: &'a str,
    open: String,
    close: String,
    line: usize,
}

impl Reader<'_> {
    fn at(&self) -> String {
        format!("@[query-template:{}]", self.line.max(1))
    }

    fn next(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn read(&mut self, section: Option<&str>, mut new_line: bool, depth: usize) -> Result<Vec<Part>, String> {
        if depth > DEEPEST {
            return Err(format!("sections can be {DEEPEST} deep and no more"));
        }
        let mut out = Vec::new();
        let mut text = String::new();
        let mut blank = true;
        // A line with nothing but the marks of a section leaves no trace.
        let mut only_marks = self.line != 0;
        self.line = self.line.max(1);
        fn put(text: &mut String, out: &mut Vec<Part>) {
            if !text.is_empty() {
                out.push(Part::Text(std::mem::take(text)));
            }
        }
        loop {
            if self.rest.is_empty() {
                break;
            }
            if !self.rest.starts_with(self.open.as_str()) {
                let c = self.next().unwrap_or_default();
                if c == '\n' {
                    self.line += 1;
                    if !only_marks || !blank {
                        text.push('\n');
                    } else if text.ends_with('\r') {
                        text.pop();
                    }
                    put(&mut text, &mut out);
                    (only_marks, blank, new_line) = (false, true, true);
                    continue;
                }
                blank &= matches!(c, ' ' | '\t' | '\r');
                text.push(c);
                continue;
            }
            self.rest = &self.rest[self.open.len()..];
            let command = match self.rest.find(self.close.as_str()) {
                Some(end) => {
                    let c = self.rest[..end].to_string();
                    self.rest = &self.rest[end + self.close.len()..];
                    self.line += c.matches('\n').count();
                    c
                }
                None if self.rest.is_empty() => String::new(),
                None => return Err(format!("Improperly closed variable {}", self.at())),
            };
            let Some(sign) = command.chars().next() else {
                return Err(format!("Empty mustache {}", self.at()));
            };
            let name = command[sign.len_utf8()..].trim().to_string();
            match sign {
                '#' | '^' | '$' | '?' => {
                    let line = self.line;
                    let inner = self.read(Some(&name), new_line, depth + 1)?;
                    let lines = self.line - line;
                    if blank && lines > 0 {
                        text.clear();
                    }
                    put(&mut text, &mut out);
                    only_marks = lines > 0;
                    out.push(section_of(sign, &name, inner)?);
                }
                '/' => {
                    if new_line && blank {
                        text.clear();
                    }
                    put(&mut text, &mut out);
                    if section != Some(&name) {
                        let from = section.unwrap_or("null");
                        let line = self.line;
                        return Err(format!(
                            "Mismatched start/end tags: {from} != {name} in query-template:{line} {}",
                            self.at()
                        ));
                    }
                    return Ok(out);
                }
                '>' | '<' => return Err(NO_PARTS.into()),
                '{' => {
                    put(&mut text, &mut out);
                    let name = if self.close.chars().nth(1) == Some('}') {
                        self.rest = self.rest.strip_prefix('}').ok_or_else(|| {
                            let line = self.line;
                            format!("Improperly closed variable in query-template:{line} {}", self.at())
                        })?;
                        name
                    } else {
                        name.strip_suffix('}').unwrap_or(&name).trim().to_string()
                    };
                    out.push(Part::Value(name, false));
                }
                '&' => {
                    put(&mut text, &mut out);
                    out.push(Part::Value(name, false));
                }
                '%' | '!' => put(&mut text, &mut out),
                '=' => {
                    put(&mut text, &mut out);
                    let marks = name.strip_suffix('=').unwrap_or(&name);
                    match marks.split_whitespace().collect::<Vec<_>>()[..] {
                        [a, b] => (self.open, self.close) = (a.into(), b.into()),
                        _ => {
                            return Err(format!("Invalid delimiter string: {} {}", command.trim(), self.at()))
                        }
                    }
                }
                _ => {
                    put(&mut text, &mut out);
                    out.push(Part::Value(command.trim().into(), true));
                }
            }
            new_line = false;
        }
        put(&mut text, &mut out);
        match section {
            Some(s) => Err(format!("Failed to close '{s}' tag {}", self.at())),
            None => Ok(out),
        }
    }
}

/// The only text in a function, which is a name.
fn only_text(function: &str, l: &[Part]) -> Result<String, String> {
    match l {
        [Part::Text(s)] => Ok(s.clone()),
        [] => Ok(String::new()),
        _ => Err(format!("Mustache function [{function}] must contain one and only one identifier")),
    }
}

fn section_of(sign: char, name: &str, inner: Vec<Part>) -> Result<Part, String> {
    Ok(match (sign, name) {
        ('#', "toJson") => Part::Json(only_text(name, &inner)?),
        ('#', "url") => Part::Url(inner),
        ('#', "join") => Part::Join(only_text(name, &inner)?, ",".into()),
        ('#', n) if n.starts_with("join ") => {
            let by = n[5..].trim().strip_prefix("delimiter='").and_then(|s| s.strip_suffix('\''));
            let by = by.ok_or_else(|| format!("Mustache function [join] cannot read [{n}]"))?;
            Part::Join(only_text("join", &inner)?, by.into())
        }
        ('$', _) => Part::Block(inner),
        ('^', _) => Part::Not(name.into(), inner),
        // `?` is for once if there is something.
        _ => Part::Section(name.into(), inner),
    })
}

/// Something that names are looked for in.
type Scopes<'a> = Vec<Cow<'a, Value>>;

struct Render<'a> {
    names: &'a dyn Names,
    escape: Escape,
}

/// An entry of an object, or of a list by its number.
fn entry<'v>(v: &'v Value, name: &str) -> Result<Option<Cow<'v, Value>>, String> {
    Ok(match v {
        Value::Object(m) => m.get(name).map(Cow::Borrowed),
        Value::Array(l) if name == "size" => Some(Cow::Owned(l.len().into())),
        Value::Array(l) => match name.parse::<i64>() {
            Ok(i) => match usize::try_from(i).ok().and_then(|i| l.get(i)) {
                Some(v) => Some(Cow::Borrowed(v)),
                None => return Err(format!("there is no entry {i} in a list of {}", l.len())),
            },
            Err(_) => None,
        },
        _ => None,
    })
}

/// What a path within a value leads to.
fn inside<'v>(mut v: &'v Value, path: &str) -> Result<Option<Cow<'v, Value>>, String> {
    let mut rest = path;
    loop {
        if let Some(x) = entry(v, rest)? {
            return Ok(Some(x));
        }
        let Some((first, more)) = rest.split_once('.') else { return Ok(None) };
        match entry(v, first)? {
            Some(Cow::Borrowed(x)) => (v, rest) = (x, more),
            _ => return Ok(None),
        }
    }
}

impl Render<'_> {
    fn find<'s>(&'s self, name: &str, scopes: &'s Scopes<'_>) -> Result<Option<Cow<'s, Value>>, String> {
        if name == "." {
            return match scopes.last() {
                Some(v) if v.is_null() => Err("nothing is null".into()),
                Some(v) => Ok(Some(Cow::Borrowed(&**v))),
                None => Err("there is nothing that [.] could mean".into()),
            };
        }
        for v in scopes.iter().rev() {
            if let Some(x) = inside(v, name)? {
                return Ok(Some(x));
            }
        }
        if let Some(v) = self.names.named(name) {
            return Ok(Some(v));
        }
        let Some((first, more)) = name.split_once('.') else { return Ok(None) };
        Ok(match self.names.named(first) {
            Some(Cow::Borrowed(v)) => inside(v, more)?,
            Some(Cow::Owned(v)) => inside(&v, more)?.map(|v| Cow::Owned(v.into_owned())),
            None => None,
        })
    }

    fn all(&self, l: &[Part], scopes: &mut Scopes<'_>, out: &mut String) -> Result<(), String> {
        for p in l {
            if out.len() > LONGEST {
                return Err("the template makes too long a text".into());
            }
            match p {
                Part::Text(s) => out.push_str(s),
                Part::Value(name, escaped) => {
                    let Some(v) = self.find(name, scopes)? else { continue };
                    if weight(&v) > 4 * LONGEST {
                        return Err("the template makes too long a text".into());
                    }
                    let s = match &*v {
                        Value::Null => continue,
                        Value::Array(l) => {
                            let l = l.iter().enumerate().map(|(i, v)| format!("{i}={}", java(v)));
                            format!("{{{}}}", l.collect::<Vec<_>>().join(", "))
                        }
                        v => java(v),
                    };
                    if *escaped {
                        self.escape.put(&s, out);
                    } else {
                        out.push_str(&s);
                    }
                }
                Part::Section(name, inner) => {
                    let v = match self.find(name, scopes)? {
                        Some(v) if is_there(&v) => v.into_owned(),
                        _ => continue,
                    };
                    let l = match v {
                        Value::Array(l) => l,
                        v => vec![v],
                    };
                    let mut own: Scopes<'_> = scopes.iter().map(|v| Cow::Borrowed(&**v)).collect();
                    for v in l {
                        own.push(Cow::Owned(v));
                        self.all(inner, &mut own, out)?;
                        own.pop();
                    }
                }
                Part::Not(name, inner) => {
                    if !self.find(name, scopes)?.is_some_and(|v| is_there(&v)) {
                        self.all(inner, scopes, out)?;
                    }
                }
                Part::Block(inner) => self.all(inner, scopes, out)?,
                Part::Json(name) => match self.find(name, scopes)?.as_deref() {
                    None | Some(Value::Null) => {}
                    Some(v @ (Value::Array(_) | Value::Object(_))) => out.push_str(&v.to_string()),
                    Some(v) => out.push_str(&java(v)),
                },
                Part::Join(name, by) => match self.find(name, scopes)?.as_deref() {
                    Some(Value::Array(l)) => {
                        if l.contains(&Value::Null) {
                            return Err(format!("[{name}] has a null that cannot be joined"));
                        }
                        out.push_str(&l.iter().map(java).collect::<Vec<_>>().join(by));
                    }
                    _ => out.push_str(name),
                },
                Part::Url(inner) => {
                    let mut s = String::new();
                    self.all(inner, scopes, &mut s)?;
                    out.push_str(&url_text(&s));
                }
            }
        }
        Ok(())
    }
}

/// Whether a section is for this value.
fn is_there(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        Value::Array(l) => !l.is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn run(t: &str) -> String {
        let v = json!({
            "a": "x\"y\n", "n": 5, "f": 1e10, "z": null, "l": [1, "b", {"q": 1}], "o": {"k": "v", "m": {"x": [1, 2]}},
            "e": "", "el": [], "eo": {}, "zero": 0, "t": true, "a.b": "dot", "lo": [{"q": "1"}, {"q": "2"}],
        });
        match Template::new(t) {
            Ok(t) => t.render(v.as_object().unwrap()).unwrap_or_else(|e| format!("error: {e}")),
            Err(e) => format!("refused: {e}"),
        }
    }

    #[test]
    fn as_elasticsearch_has_it() {
        for (t, want) in [
            ("{{a}}|{{{a}}}|{{&a}}", "x\\\"y\\n|x\"y\n|x\"y\n"),
            ("{{n}} {{f}} {{z}}{{nope}}{{o.nope}}|{{ n }}", "5 1.0E10 |5"),
            (
                "{{l}} {{o}} {{o.m.x.1}} {{l.2.q}} {{l.size}} {{a.b}}",
                "{0=1, 1=b, 2={q=1}} {k=v, m={x=[1, 2]}} 2 1 3 dot",
            ),
            (
                "{{#n}}N{{/n}}{{#zero}}Z{{/zero}}{{#e}}E{{/e}}{{#el}}L{{/el}}{{#eo}}O{{/eo}}{{#z}}0{{/z}}",
                "NZO",
            ),
            ("{{^n}}N{{/n}}{{^e}}E{{/e}}{{^el}}L{{/el}}{{^eo}}O{{/eo}}{{^nope}}0{{/nope}}", "EL0"),
            ("{{#lo}}[{{q}}{{n}}]{{/lo}}{{#o}}{{k}}{{#m}}{{x.0}}{{k}}{{/m}}{{/o}}{{k}}", "[15][25]v1v"),
            ("{{#toJson}}o{{/toJson}}{{#toJson}}n{{/toJson}}", "{\"k\":\"v\",\"m\":{\"x\":[1,2]}}5"),
            ("{{#join}}lo{{/join}}{{#join delimiter='-'}}l{{/join delimiter='-'}}", "{q=1},{q=2}1-b-{q=1}"),
            ("{{#url}}{{n}} b/ü{{/url}}", "5+b%2F%C3%BC"),
            ("a\n{{! c }}\nb", "a\n\nb"),
            ("a\n  {{#t}}\nb\n  {{/t}}\nc", "a\nb\nc"),
            ("{{=<% %>=}}<%n%><%={{ }}=%>{{n}}", "55"),
            ("{{a}}}}{{ }}{ {n} }{{$n}}d{{/n}}", "x\\\"y\\n}}{ {n} }d"),
        ] {
            assert_eq!(run(t), want, "{t}");
        }
        for (t, why) in [
            ("{{", "refused: Empty mustache @[query-template:1]"),
            ("{{a", "refused: Improperly closed variable @[query-template:1]"),
            ("{{#a}}", "refused: Failed to close 'a' tag @[query-template:1]"),
            (
                "{{/a}}",
                "refused: Mismatched start/end tags: null != a in query-template:1 @[query-template:1]",
            ),
            ("{{>p}}", "refused: templates cannot use other templates"),
            ("{{l.9}}", "error: there is no entry 9 in a list of 3"),
        ] {
            assert_eq!(run(t), why, "{t}");
        }
    }
}
