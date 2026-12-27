//! A document on its way through ingest pipelines, and the names of its fields as Elasticsearch reads them.
//! After `IngestDocument` of Elasticsearch 7.10 (Apache License 2.0, see NOTICE).

use std::borrow::Cow;

use serde_json::{json, Map, Value};

use super::fail::Fail;
use crate::mustache::{java, Names, Template};

/// What is known about a document besides its fields.
pub const ABOUT: [&str; 9] = [
    "_index",
    "_id",
    "_routing",
    "_version",
    "_version_type",
    "_dynamic_templates",
    "_if_seq_no",
    "_if_primary_term",
    "_type",
];

/// So much may a document take in memory while pipelines change it. A few steps that each copy all that is there
/// would need more than any machine has.
pub const MOST: usize = 192 << 20;
/// When so much came in, somebody looks how large the document is.
const LOOK: usize = 32 << 20;

/// Objects in each other, as many as Elasticsearch reads.
const DEEPEST: usize = 1000;

/// About what a value takes in memory.
pub fn weight(v: &Value) -> usize {
    32 + match v {
        Value::String(s) => s.len(),
        Value::Array(l) => l.iter().map(weight).sum(),
        Value::Object(m) => weigh(m),
        _ => 0,
    }
}

fn weigh(m: &Map<String, Value>) -> usize {
    m.iter().map(|(k, v)| 64 + k.len() + weight(v)).sum()
}

/// How many values are in each other.
fn depth(v: &Value) -> usize {
    match v {
        Value::Array(l) => 1 + l.iter().map(depth).max().unwrap_or(0),
        Value::Object(m) => 1 + m.values().map(depth).max().unwrap_or(0),
        _ => 0,
    }
}

pub fn too_large() -> Fail {
    Fail::arg(format!("the document gets too large in this pipeline, more than {} MB", MOST >> 20))
}

#[derive(Clone, Debug, Default)]
pub struct Doc {
    pub source: Map<String, Value>,
    /// `_index`, `_id` and the like.
    pub about: Map<String, Value>,
    /// `_ingest`: what the pipelines know, which is never stored.
    pub ingest: Map<String, Value>,
    /// What came in since somebody looked how large it is.
    grown: usize,
}

/// What Java calls a value.
pub fn class(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "java.lang.Boolean",
        Value::String(_) => "java.lang.String",
        Value::Array(_) => "java.util.ArrayList",
        Value::Object(_) => "java.util.HashMap",
        Value::Number(n) => match n.as_i64() {
            Some(i) if i32::try_from(i).is_ok() => "java.lang.Integer",
            Some(_) => "java.lang.Long",
            None if n.is_u64() => "java.math.BigInteger",
            None => "java.lang.Double",
        },
    }
}

/// The name of a field, taken apart.
#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub text: String,
    ingest: bool,
    parts: Vec<String>,
}

/// What Java says about a name that has only dots.
fn nameless() -> Fail {
    Fail::new("array_index_out_of_bounds_exception", "Index -1 out of bounds for length 0")
}

impl Path {
    pub fn new(text: &str) -> Result<Path, Fail> {
        if text.is_empty() {
            return Err(Fail::arg("path cannot be null nor empty"));
        }
        let (ingest, rest) = match text.strip_prefix("_ingest.") {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix("_source.").unwrap_or(text)),
        };
        if rest.is_empty() {
            return Err(Fail::arg(format!("path [{text}] is not valid")));
        }
        // Java leaves out what is empty at the end.
        let rest = rest.trim_end_matches('.');
        let parts = if rest.is_empty() { vec![] } else { rest.split('.').map(String::from).collect() };
        Ok(Path { text: text.into(), ingest, parts })
    }

    /// The same field below another one.
    pub fn below(&self, name: &str) -> Path {
        let mut p = self.clone();
        p.text = format!("{}.{name}", self.text);
        p.parts.push(name.into());
        p
    }

    fn at(&self) -> String {
        format!("as part of path [{}]", self.text)
    }

    fn not_there(&self, part: &str) -> Fail {
        Fail::arg(format!("field [{part}] not present {}", self.at()))
    }

    fn unknown(&self, part: &str, within: Option<&Value>) -> Fail {
        Fail::arg(match within {
            None | Some(Value::Null) => format!("cannot resolve [{part}] from null {}", self.at()),
            Some(v) => format!("cannot resolve [{part}] from object of type [{}] {}", class(v), self.at()),
        })
    }

    /// The place in a list that a part of the name stands for.
    fn place(&self, part: &str, len: usize) -> Result<usize, Fail> {
        let Ok(n) = part.parse::<i32>() else {
            let m = format!("[{part}] is not an integer, cannot be used as an index {}", self.at());
            return Err(Fail::arg(m));
        };
        usize::try_from(n).ok().filter(|n| *n < len).ok_or_else(|| {
            Fail::arg(format!("[{n}] is out of bounds for array with length [{len}] {}", self.at()))
        })
    }

    fn step<'v>(&self, v: &'v Value, part: &str) -> Result<&'v Value, Fail> {
        match v {
            Value::Object(m) => m.get(part).ok_or_else(|| self.not_there(part)),
            Value::Array(l) => Ok(&l[self.place(part, l.len())?]),
            v => Err(self.unknown(part, Some(v))),
        }
    }
}

/// The name of a field, or a template that makes one.
#[derive(Clone, Debug)]
pub enum Field {
    /// What is wrong with it is said when it is used.
    Fixed(Result<Path, Fail>),
    Made(Template),
}

impl Field {
    pub fn fixed(name: &str) -> Field {
        Field::Fixed(Path::new(name))
    }

    pub fn of(t: Template) -> Field {
        match t.fixed() {
            Some(s) => Field::fixed(s),
            None => Field::Made(t),
        }
    }

    /// Only the text, which may say nothing.
    pub fn name(&self, d: &Doc) -> Result<String, Fail> {
        match self {
            Field::Fixed(p) => p.as_ref().map(|p| p.text.clone()).map_err(Clone::clone),
            Field::Made(t) => d.render(t),
        }
    }

    pub fn at(&self, d: &Doc) -> Result<Cow<'_, Path>, Fail> {
        match self {
            Field::Fixed(p) => p.as_ref().map(Cow::Borrowed).map_err(Clone::clone),
            Field::Made(t) => Ok(Cow::Owned(Path::new(&d.render(t)?)?)),
        }
    }
}

fn is_about(name: &str) -> bool {
    name.starts_with('_') && ABOUT.contains(&name)
}

/// Whether `about` can have this value.
pub fn check_about(name: &str, v: &Value) -> Result<(), Fail> {
    let wrong = |want: &str| {
        let m = format!("{name} [{}] is wrong type, expected assignable to [{want}], not [", java(v));
        Fail::arg(m + class(v) + "]")
    };
    match (name, v) {
        ("_type", _) => return Err(Fail::arg("_type cannot be updated")),
        ("_version", Value::Null) => return Err(Fail::arg("_version cannot be null")),
        ("_version" | "_if_seq_no" | "_if_primary_term", v) => match v {
            Value::Null => {}
            Value::Number(n) if n.is_i64() => {}
            Value::Number(_) => {
                let (v, c) = (java(v), class(v));
                let m = format!("{name} may only be set to an int or a long but was [{v}] with type [{c}]");
                return Err(Fail::arg(m));
            }
            _ => return Err(wrong("java.lang.Number")),
        },
        ("_dynamic_templates", v) if !(v.is_null() || v.is_object()) => return Err(wrong("java.util.Map")),
        ("_dynamic_templates", _) => {}
        ("_version_type", v) => match v.as_str() {
            Some("internal" | "external" | "external_gte") => {}
            None if v.is_null() => {}
            None => return Err(wrong("java.lang.String")),
            Some(s) => {
                let m = "_version_type must be a null or one of [internal, external, external_gte] but was";
                return Err(Fail::arg(format!("{m} [{s}] with type [java.lang.String]")));
            }
        },
        (_, v) if !(v.is_null() || v.is_string()) => return Err(wrong("java.lang.String")),
        _ => {}
    }
    Ok(())
}

impl Doc {
    pub fn new(source: Map<String, Value>, index: &str, id: Option<&str>) -> Doc {
        let mut d = Doc { source, ..Doc::default() };
        d.about.insert("_index".into(), index.into());
        d.about.insert("_id".into(), json!(id));
        d.about.insert("_version".into(), (-3).into());
        d.ingest.insert("timestamp".into(), now().into());
        d
    }

    /// A text out of `about`.
    pub fn text(&self, name: &str) -> Option<&str> {
        self.about.get(name)?.as_str()
    }

    /// The fields and what is known about the document, as scripts see it.
    pub fn whole(&self) -> Map<String, Value> {
        let mut m = self.about.clone();
        m.extend(self.source.iter().map(|(k, v)| (k.clone(), v.clone())));
        m
    }

    pub fn first(&self, ingest: bool, name: &str) -> Option<&Value> {
        match (ingest, is_about(name)) {
            (true, _) => self.ingest.get(name),
            (_, true) => self.about.get(name),
            _ => self.source.get(name),
        }
    }

    /// All that there is, as the field `.` stands for.
    pub fn get(&self, p: &Path) -> Result<Cow<'_, Value>, Fail> {
        let Some((first, rest)) = p.parts.split_first() else {
            let all = if p.ingest { self.ingest.clone() } else { self.whole() };
            return Ok(Cow::Owned(all.into()));
        };
        let mut v = self.first(p.ingest, first).ok_or_else(|| p.not_there(first))?;
        for part in rest {
            v = p.step(v, part)?;
        }
        Ok(Cow::Borrowed(v))
    }

    /// Nothing for what is not there, if that is fine.
    pub fn find(&self, p: &Path, ignore_missing: bool) -> Result<Cow<'_, Value>, Fail> {
        self.get(p).or_else(|e| match ignore_missing && !self.has(p) {
            true => Ok(Cow::Owned(Value::Null)),
            false => Err(e),
        })
    }

    pub fn has(&self, p: &Path) -> bool {
        self.has_within(p).unwrap_or(false)
    }

    /// Whether it is there. A name of dots only is none.
    pub fn there(&self, p: &Path) -> Result<bool, Fail> {
        match p.parts.is_empty() {
            true => Err(nameless()),
            false => Ok(self.has(p)),
        }
    }

    /// Fails if it is a place in a list that this does not have, or has no name.
    pub fn has_within(&self, p: &Path) -> Result<bool, Fail> {
        let Some((first, rest)) = p.parts.split_first() else { return Err(nameless()) };
        let Some(mut v) = self.first(p.ingest, first) else { return Ok(false) };
        for part in rest {
            v = match v {
                Value::Object(m) => match m.get(part) {
                    Some(v) => v,
                    None => return Ok(false),
                },
                Value::Array(l) if part.parse::<i32>().is_ok() => &l[p.place(part, l.len())?],
                _ => return Ok(false),
            };
        }
        Ok(true)
    }

    pub fn set(&mut self, p: &Path, v: Value) -> Result<(), Fail> {
        self.grow(p, &v)?;
        self.put(p, |_| Some(v))
    }

    /// All there is about it in memory.
    pub fn weight(&self) -> usize {
        weigh(&self.source) + weigh(&self.about) + weigh(&self.ingest)
    }

    /// Fails if there is no room for another copy of a value.
    pub fn room(&self, v: &Value) -> Result<(), Fail> {
        let n = weight(v);
        if n > LOOK && n + self.weight() > MOST {
            return Err(too_large());
        }
        Ok(())
    }

    fn grow(&mut self, p: &Path, v: &Value) -> Result<(), Fail> {
        if p.parts.len() + depth(v) > DEEPEST {
            let m = format!("the document gets too deep in this pipeline, more than {DEEPEST} levels");
            return Err(Fail::arg(m));
        }
        self.grown += weight(v);
        if self.grown > LOOK {
            if self.weight() > MOST {
                return Err(too_large());
            }
            self.grown = 0;
        }
        Ok(())
    }

    /// Adds to a list, which it makes out of what is there.
    pub fn append(&mut self, p: &Path, v: Value, twice: bool) -> Result<(), Fail> {
        self.grow(p, &v)?;
        self.put(p, |old| {
            let (mut l, was_list) = match old {
                None => (vec![], true),
                Some(Value::Array(l)) => (std::mem::take(l), true),
                Some(v) => (vec![v.clone()], false),
            };
            let n = l.len();
            for v in super::list(v) {
                if twice || !l.contains(&v) {
                    l.push(v);
                }
            }
            (was_list || twice || l.len() > n).then_some(Value::Array(l))
        })
    }

    /// Replaces what is there by what `f` makes of it, if it makes something.
    fn put(&mut self, p: &Path, f: impl FnOnce(Option<&mut Value>) -> Option<Value>) -> Result<(), Fail> {
        let Some((last, before)) = p.parts.split_last() else { return Err(nameless()) };
        let mut names = before.iter();
        let mut v = match names.next() {
            None => {
                let map = match (p.ingest, is_about(last)) {
                    (true, _) => &mut self.ingest,
                    (_, true) => {
                        if let Some(v) = f(self.about.get_mut(last)) {
                            check_about(last, &v)?;
                            self.about.insert(last.clone(), v);
                        }
                        return Ok(());
                    }
                    _ => &mut self.source,
                };
                if let Some(v) = f(map.get_mut(last)) {
                    map.insert(last.clone(), v);
                }
                return Ok(());
            }
            Some(first) => {
                let map = match (p.ingest, is_about(first)) {
                    (true, _) => &mut self.ingest,
                    (_, true) => {
                        if !self.about.contains_key(first) {
                            check_about(first, &json!({}))?;
                        }
                        &mut self.about
                    }
                    _ => &mut self.source,
                };
                map.entry(first.as_str()).or_insert_with(|| json!({}))
            }
        };
        for part in names {
            v = match v {
                Value::Object(m) => m.entry(part.as_str()).or_insert_with(|| json!({})),
                Value::Array(l) => {
                    let n = p.place(part, l.len())?;
                    &mut l[n]
                }
                v => return Err(p.unknown(part, Some(v))),
            };
        }
        match v {
            Value::Object(m) => {
                if let Some(v) = f(m.get_mut(last)) {
                    m.insert(last.clone(), v);
                }
            }
            Value::Array(l) => {
                let n = p.place(last, l.len())?;
                if let Some(v) = f(Some(&mut l[n])) {
                    l[n] = v;
                }
            }
            Value::Null => {
                return Err(Fail::arg(format!("cannot set [{last}] with null parent {}", p.at())));
            }
            v => {
                let c = class(v);
                let m = format!("cannot set [{last}] with parent object of type [{c}] {}", p.at());
                return Err(Fail::arg(m));
            }
        }
        Ok(())
    }

    pub fn remove(&mut self, p: &Path) -> Result<Value, Fail> {
        let Some((last, before)) = p.parts.split_last() else { return Err(nameless()) };
        let Some((first, rest)) = before.split_first() else {
            let map = match (p.ingest, is_about(last)) {
                (true, _) => &mut self.ingest,
                (_, true) if last == "_version" => return Err(Fail::arg("_version cannot be removed")),
                (_, true) => &mut self.about,
                _ => &mut self.source,
            };
            return map.shift_remove(last).ok_or_else(|| p.not_there(last));
        };
        let map = match (p.ingest, is_about(first)) {
            (true, _) => &mut self.ingest,
            (_, true) => &mut self.about,
            _ => &mut self.source,
        };
        let mut v = map.get_mut(first).ok_or_else(|| p.not_there(first))?;
        for part in rest {
            v = match v {
                Value::Object(m) => m.get_mut(part).ok_or_else(|| p.not_there(part))?,
                Value::Array(l) => {
                    let n = p.place(part, l.len())?;
                    &mut l[n]
                }
                v => return Err(p.unknown(part, Some(v))),
            };
        }
        match v {
            Value::Object(m) => m.shift_remove(last).ok_or_else(|| p.not_there(last)),
            Value::Array(l) => {
                let n = p.place(last, l.len())?;
                Ok(l.remove(n))
            }
            Value::Null => Err(Fail::arg(format!("cannot remove [{last}] from null {}", p.at()))),
            v => {
                let c = class(v);
                Err(Fail::arg(format!("cannot remove [{last}] from object of type [{c}] {}", p.at())))
            }
        }
    }

    pub fn render(&self, t: &Template) -> Result<String, Fail> {
        match t.fixed() {
            Some(s) => Ok(s.into()),
            None => t.render(self).map_err(|e| {
                let why = "Error running com.github.mustachejava.codes.DefaultMustache";
                Fail::new("general_script_exception", why).by("mustache_exception", e)
            }),
        }
    }
}

impl Names for Doc {
    fn named(&self, name: &str) -> Option<Cow<'_, Value>> {
        if !name.starts_with('_') {
            return self.source.get(name).map(Cow::Borrowed);
        }
        // Without making a copy of everything.
        let within = |m: &'_ Map<String, Value>, rest: &str| m.get(rest).is_some();
        if let Some(rest) = name.strip_prefix("_source.") {
            if within(&self.source, rest) {
                return self.source.get(rest).map(Cow::Borrowed);
            }
        }
        if let Some(rest) = name.strip_prefix("_ingest.") {
            if within(&self.ingest, rest) {
                return self.ingest.get(rest).map(Cow::Borrowed);
            }
        }
        match name {
            "_source" => Some(Cow::Owned(self.whole().into())),
            "_ingest" => Some(Cow::Owned(self.ingest.clone().into())),
            n => self.first(false, n).map(Cow::Borrowed),
        }
    }
}

/// What a processor needs a field to be.
/// The time with all that the clock knows, three digits at a time.
fn now() -> String {
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let mut s = crate::formats::iso(t.as_millis() as i64);
    let rest = format!("{:06}", t.subsec_nanos() % 1_000_000);
    let rest = if rest.ends_with("000") { &rest[..3] } else { &rest[..] };
    if rest != "000" {
        s.insert_str(s.len() - 1, rest);
    }
    s
}

pub fn wrong_class(p: &Path, v: &Value, want: &str) -> Fail {
    // The version is always a long number.
    let (name, c) = (&p.text, if p.text == "_version" { "java.lang.Long" } else { class(v) });
    Fail::arg(format!("field [{name}] of type [{c}] cannot be cast to [{want}]"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Doc {
        let v = json!({"a": {"b": [1, {"c": null}], "s": "x"}, "n": null, "_ingest": 7});
        Doc::new(v.as_object().unwrap().clone(), "i", Some("1"))
    }

    fn why<T: std::fmt::Debug>(r: Result<T, Fail>) -> String {
        r.unwrap_err().why
    }

    #[test]
    fn what_names_mean() {
        let d = doc();
        let get = |p: &str| Path::new(p).and_then(|p| d.get(&p).map(Cow::into_owned));
        assert_eq!(get("a.b.0").unwrap(), json!(1));
        assert_eq!(get("_source.a.b.1.c").unwrap(), Value::Null);
        assert_eq!(get("_ingest").unwrap(), json!(7));
        assert_eq!(get("_index").unwrap(), json!("i"));
        assert!(get("_ingest.timestamp").unwrap().is_string());
        for (p, w) in [
            ("", "path cannot be null nor empty"),
            ("_ingest.", "path [_ingest.] is not valid"),
            ("x.y", "field [x] not present as part of path [x.y]"),
            ("a.x", "field [x] not present as part of path [a.x]"),
            ("a.b.x", "[x] is not an integer, cannot be used as an index as part of path [a.b.x]"),
            ("a.b.2", "[2] is out of bounds for array with length [2] as part of path [a.b.2]"),
            ("n.x", "cannot resolve [x] from null as part of path [n.x]"),
            ("a.s.x", "cannot resolve [x] from object of type [java.lang.String] as part of path [a.s.x]"),
        ] {
            assert_eq!(why(get(p)), w);
        }
    }

    #[test]
    fn changes() {
        let mut d = doc();
        let p = |s: &str| Path::new(s).unwrap();
        d.set(&p("q.r.s"), json!(1)).unwrap();
        d.set(&p("a.b.1"), json!("z")).unwrap();
        assert_eq!(
            json!(d.source),
            json!({"a": {"b": [1, "z"], "s": "x"}, "n": null, "_ingest": 7, "q": {"r": {"s": 1}}})
        );
        assert_eq!(why(d.set(&p("n.x"), json!(1))), "cannot set [x] with null parent as part of path [n.x]");
        d.append(&p("q.r.s"), json!([1, 2]), false).unwrap();
        d.append(&p("a.s"), json!("x"), false).unwrap();
        assert_eq!((&d.source["q"]["r"]["s"], &d.source["a"]["s"]), (&json!([1, 2]), &json!("x")));
        d.append(&p("a.s"), json!("x"), true).unwrap();
        assert_eq!(d.source["a"]["s"], json!(["x", "x"]));
        assert_eq!(d.remove(&p("a.b.0")).unwrap(), json!(1));
        assert_eq!(why(d.remove(&p("a.y"))), "field [y] not present as part of path [a.y]");
        assert!(why(d.set(&p("_id"), json!(5))).starts_with("_id [5] is wrong type"));
        assert!(d.set(&p("_version_type"), json!("external")).is_ok());
        assert_eq!(d.has_within(&p("a.b.7")).unwrap_err().kind, "illegal_argument_exception");
        assert!(!d.has(&p("a.b.7")) && d.has(&p("a.b.0")));
    }
}
