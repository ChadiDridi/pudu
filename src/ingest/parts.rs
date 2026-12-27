//! Processors that take texts apart: JSON, pairs, tables and patterns. After the module `ingest-common` and the
//! library `dissect` of Elasticsearch 7.10 (Apache License 2.0, see NOTICE).

use std::collections::{HashMap, HashSet};

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Value};

use super::doc::{wrong_class, Doc, Field, Path};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use super::texts::{number, replaced, split};
use crate::analysis::{java as patterns, java::Regex, Replacement};
use crate::fields::{java_double, short};
use crate::grok::{Cast, Grok, Library, TRACE};
use crate::mustache::java;

type Made = Result<Does, Fail>;

/// A text in a field, or nothing if that is fine.
fn text_of(d: &Doc, field: &Field, ignore: bool, what: &str) -> Result<Option<(Path, String)>, Fail> {
    let p = field.at(d)?;
    match &*d.find(&p, ignore)? {
        Value::Null if ignore => Ok(None),
        Value::Null => Err(Fail::arg(format!("field [{}] is null, cannot {what}.", p.text))),
        Value::String(s) => Ok(Some((p.into_owned(), s.clone()))),
        v => Err(wrong_class(&p, v, "java.lang.String")),
    }
}

/// JSON in which no object has a name twice.
struct Once(Value);

impl<'de> Deserialize<'de> for Once {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Once;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Once, E> {
                Ok(Once(v.into()))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Once, E> {
                Ok(Once(v.into()))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Once, E> {
                Ok(Once(v.into()))
            }

            fn visit_f64<E>(self, v: f64) -> Result<Once, E> {
                Ok(Once(json!(v)))
            }

            fn visit_str<E>(self, v: &str) -> Result<Once, E> {
                Ok(Once(v.into()))
            }

            fn visit_unit<E>(self) -> Result<Once, E> {
                Ok(Once(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Once, A::Error> {
                let mut l = Vec::new();
                while let Some(Once(v)) = a.next_element()? {
                    l.push(v);
                }
                Ok(Once(l.into()))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut a: A) -> Result<Once, A::Error> {
                let mut m = Map::new();
                while let Some((k, Once(v))) = a.next_entry::<String, Once>()? {
                    if m.contains_key(&k) {
                        return Err(serde::de::Error::custom(format!("Duplicate field '{k}'")));
                    }
                    m.insert(k, v);
                }
                Ok(Once(m.into()))
            }
        }
        d.deserialize_any(V)
    }
}

/// Reads JSON as Elasticsearch does. Without `whole` it is fine if more comes after it.
fn read_json(s: &str, twice: bool, whole: bool) -> Result<Value, Fail> {
    if s.trim().is_empty() {
        return Ok(Value::Null);
    }
    let wrong = |e: serde_json::Error| {
        let m = e.to_string();
        let m = m.split(" at line ").next().unwrap_or(&m);
        let why = format!("[{}:{}] {m}", e.line(), e.column());
        // A number could have gone on.
        if e.is_eof() && s.ends_with(|c: char| c.is_ascii_digit() || "+-eE".contains(c)) {
            let why = format!("[{}:{}] Unexpected end of file", e.line(), e.column() + 1);
            return Fail::new("x_content_e_o_f_exception", why).by("json_e_o_f_exception", m);
        }
        Fail::new("x_content_parse_exception", why).by("json_parse_exception", m)
    };
    // Nothing may follow a number or `true` directly, and what is no JSON is not half read.
    let start = s.trim_start_matches([' ', '\t', '\n', '\r']);
    if !start.starts_with(['{', '[', '"']) {
        let word = start.split([' ', '\t', '\n', '\r']).next().unwrap_or_default();
        serde_json::from_str::<Value>(word).map_err(wrong)?;
    }
    let mut d = serde_json::Deserializer::from_str(s);
    let v = match twice {
        true => Value::deserialize(&mut d).map_err(wrong)?,
        false => Once::deserialize(&mut d).map_err(wrong)?.0,
    };
    if whole && d.end().is_err() {
        let m = format!("The input {s} is not valid JSON and the strict_json_parsing parameter is true");
        return Err(Fail::arg(m));
    }
    Ok(v)
}

/// Puts objects into each other instead of replacing them.
fn merge(into: &mut Map<String, Value>, from: Map<String, Value>) {
    for (k, v) in from {
        match (into.get_mut(&k), v) {
            (Some(Value::Object(old)), Value::Object(new)) => merge(old, new),
            (_, v) => {
                into.insert(k, v);
            }
        }
    }
}

pub fn json(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = o.text("target_field")?;
    let root = o.on("add_to_root", false)?;
    let twice = o.on("allow_duplicate_keys", false)?;
    let whole = o.on("strict_json_parsing", true)?;
    let merges = match o.text("add_to_root_conflict_strategy")?.as_deref() {
        None => false,
        Some(_) if !root => {
            let m = "Cannot set `add_to_root_conflict_strategy` if `add_to_root` is false";
            return Err(o.wrong("add_to_root_conflict_strategy", m));
        }
        Some(s) => match s.to_uppercase().as_str() {
            "REPLACE" => false,
            "MERGE" => true,
            _ => {
                let m = format!("conflict strategy [{s}] not supported, cannot convert field.");
                return Err(o.wrong("add_to_root_conflict_strategy", m));
            }
        },
    };
    if root && target.is_some() && o.strict {
        return Err(
            o.wrong("target_field", "Cannot set a target field while also setting `add_to_root` to true")
        );
    }
    let target = target.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    Ok(Box::new(move |d, _| {
        let v = read_json(&java(&*d.get(&*field.at(d)?)?), twice, whole)?;
        if !root {
            let to = target.at(d)?;
            d.set(&to, v)?;
            return Ok(Flow::Go);
        }
        let Value::Object(m) = v else {
            return Err(Fail::arg("cannot add non-map fields to root of document"));
        };
        let (about, m): (Map<_, _>, Map<_, _>) = m.into_iter().partition(|(k, _)| super::fields::is_about(k));
        for (k, v) in about {
            d.set(&Path::new(&k)?, v)?;
        }
        if merges {
            merge(&mut d.source, m);
        } else {
            d.source.extend(m);
        }
        Ok(Flow::Go)
    }))
}

/// Takes some letters off both ends of a text.
fn trimmer(o: &Opts, option: &str, letters: Option<String>) -> Result<Option<Regex>, Fail> {
    let regex = |t: &str| super::texts::regex(o, option, &format!("(^([{t}]+))|([{t}]+$)"));
    letters
        .map(|t| match regex(&t) {
            // They were just letters.
            Err(_) if !o.strict => regex(&t.chars().map(|c| format!("\\{c}")).collect::<String>()),
            r => r,
        })
        .transpose()
}

pub fn pairs(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = o.text("target_field")?;
    let by_field = o.need("field_split")?;
    let by_value = o.need("value_split")?;
    let trim_key = o.text("trim_key")?;
    let trim_value = o.text("trim_value")?;
    let strip = o.on("strip_brackets", false)?;
    let prefix = o.text("prefix")?.unwrap_or_default();
    let only = o.texts("include_keys")?.map(HashSet::<String>::from_iter);
    let not = o.texts("exclude_keys")?.map(HashSet::<String>::from_iter);
    let ignore = o.on("ignore_missing", false)?;
    let (trim_key, trim_value) = (trimmer(o, "trim_key", trim_key)?, trimmer(o, "trim_value", trim_value)?);
    let brackets =
        patterns::regex("(^[\\(\\[<\"'])|([\\]\\)>\"']$)", "").map_err(|e| Fail::arg(e.to_string()))?;
    let re =
        |s: &str| patterns::regex(s, "").map_err(|e| Fail::new("pattern_syntax_exception", format!("{e:#}")));
    let (fields, values) = (re(&by_field), re(&by_value));
    // One or two letters are only looked at when there is a text.
    for (k, s, r) in [("field_split", &by_field, &fields), ("value_split", &by_value, &values)] {
        if s.chars().count() > 2 {
            if let Err(f) = r {
                return Err(o.about(f.clone(), Some(k)));
            }
        }
    }
    let before = target.map(|t| format!("{t}.")).unwrap_or_default() + &prefix;
    let nothing = Replacement::new("", 0).map_err(|e| e.to_string());
    Ok(Box::new(move |d, _| {
        let Some((p, s)) = text_of(d, &field, ignore, "extract key-value pairs")? else {
            return Ok(Flow::Go);
        };
        let (fields, values) =
            (fields.as_ref().map_err(Clone::clone)?, values.as_ref().map_err(Clone::clone)?);
        let without = |r: &Regex, s: &str| replaced(r, s, &nothing);
        for part in split(fields, &s, 0)? {
            let kv = split(values, &part, 2)?;
            let [k, v] = &kv[..] else {
                let m = format!("field [{}] does not contain value_split [{by_value}]", p.text);
                return Err(Fail::arg(m));
            };
            let k = trim_key.as_ref().map_or_else(|| Ok(k.clone()), |r| without(r, k))?;
            if only.as_ref().is_some_and(|l| !l.contains(&k)) || not.as_ref().is_some_and(|l| l.contains(&k))
            {
                continue;
            }
            let v = if strip { without(&brackets, v)? } else { v.clone() };
            let v = trim_value.as_ref().map_or_else(|| Ok(v.clone()), |r| without(r, &v))?;
            let to = Path::new(&format!("{before}{k}"))?;
            if d.has(&to) {
                d.append(&to, v.into(), true)?;
            } else {
                d.set(&to, v.into())?;
            }
        }
        Ok(Flow::Go)
    }))
}

/// The fields of a line of a table, as many as there are names for. Nothing stands for one without a value.
fn row(line: &str, sep: char, quote: char, trim: bool, most: usize) -> Result<Vec<Option<String>>, Fail> {
    let l: Vec<char> = line.chars().collect();
    let space = |c: char| c == ' ' || c == '\t';
    let text =
        |from: usize, to: usize| Some(l[from..to].iter().collect::<String>()).filter(|s| !s.is_empty());
    let (mut out, mut i, mut start) = (Vec::new(), 0, 0);
    while out.len() < most && i < l.len() {
        let c = l[i];
        if c == quote {
            let mut s = String::new();
            i += 1;
            loop {
                match l.get(i) {
                    None => return Err(Fail::arg("Unmatched quote")),
                    Some(c) if *c == quote && l.get(i + 1) == Some(&quote) => {
                        s.push(quote);
                        i += 2;
                    }
                    Some(c) if *c == quote => break,
                    Some(c) => {
                        s.push(*c);
                        i += 1;
                    }
                }
            }
            i += 1;
            out.push(Some(s).filter(|s| !s.is_empty()));
            while i < l.len() && l[i] != sep {
                if !space(l[i]) {
                    return Err(Fail::arg(format!("character '{}' after quoted field at {i}", l[i])));
                }
                i += 1;
            }
            i += 1;
            start = i;
        } else if c == sep {
            // Without `trim`, spaces before it get into the next field, as in Elasticsearch.
            out.push(None);
            start += 1;
            i += 1;
        } else if space(c) {
            i += 1;
            start += usize::from(trim);
        } else {
            while i < l.len() && l[i] != sep {
                if l[i] == '\n' || l[i] == '\r' || l[i] == quote {
                    return Err(Fail::arg(format!("Illegal character inside unquoted field at {i}")));
                }
                i += 1;
            }
            // Spaces at the end of the line stay in any case.
            let mut end = i;
            while trim && i < l.len() && end > start && space(l[end - 1]) {
                end -= 1;
            }
            out.push(text(start, end));
            i += 1;
            start = i;
        }
    }
    Ok(out)
}

pub fn csv(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let one = |o: &mut Opts, k: &str, usual: char, what: &str| -> Result<char, Fail> {
        let s = o.text(k)?.unwrap_or_else(|| usual.into());
        let mut l = s.chars();
        match (l.next(), l.next()) {
            (Some(c), None) => Ok(c),
            (c, _) if !o.strict => Ok(c.unwrap_or(usual)),
            _ => Err(o.wrong(
                k,
                format!(
                    "{what} has to be single character like {}",
                    if usual == ',' { ", or ;" } else { "\" or '" }
                ),
            )),
        }
    };
    let quote = one(o, "quote", '"', "quote")?;
    let sep = one(o, "separator", ',', "separator")?;
    let trim = o.on("trim", false)?;
    let empty = o.take("empty_value");
    let ignore = o.on("ignore_missing", false)?;
    let names = o.needed_list("target_fields")?;
    if names.is_empty() {
        return Err(o.wrong("target_fields", "target fields list can't be empty"));
    }
    let names: Vec<Field> = names.iter().map(|v| Field::fixed(&java(v))).collect();
    Ok(Box::new(move |d, _| {
        let Some((_, s)) = text_of(d, &field, ignore, "process it")? else { return Ok(Flow::Go) };
        for (f, v) in names.iter().zip(row(&s, sep, quote, trim, names.len())?) {
            let v = match (&empty, v) {
                (None, None) => continue,
                (Some(e), None) => e.clone(),
                (_, Some(v)) => v.into(),
            };
            let to = f.at(d)?;
            d.set(&to, v)?;
        }
        Ok(Flow::Go)
    }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Plain,
    Skip,
    Append(Option<i32>),
    /// Holds the name of a field, or its value.
    Name,
    Value,
}

struct Key {
    name: String,
    mark: Mark,
    /// Whether the text after it may be there several times.
    pads: bool,
    /// What comes after it.
    end: String,
}

struct Dissect {
    pattern: String,
    start: String,
    keys: Vec<Key>,
    /// How many fields there have to be.
    count: usize,
    between: String,
}

impl Dissect {
    fn new(pattern: &str, between: &str) -> Result<Dissect, Fail> {
        let wrong = |why: String| {
            let why = format!("Unable to parse pattern: {pattern} Reason: {why}");
            Fail::new("exception", format!("org.elasticsearch.dissect.DissectException$PatternParse: {why}"))
                .by("pattern_parse", why)
        };
        let (mut start, mut keys) = (None, Vec::new());
        let mut rest = pattern;
        while let Some(n) = rest.find("%{") {
            let Some(end) = rest[n + 2..].find('}') else { break };
            start.get_or_insert_with(|| rest[..n].to_string());
            let key = &rest[n + 2..n + 2 + end];
            rest = &rest[n + 3 + end..];
            // The text up to the next key.
            let next = rest.find("%{").filter(|n| rest[*n..].contains('}')).unwrap_or(rest.len());
            keys.push(Self::key(key, &rest[..next])?);
            rest = &rest[next..];
        }
        let plus: HashSet<String> =
            keys.iter().filter(|k| matches!(k.mark, Mark::Append(_))).map(|k| k.name.clone()).collect();
        for k in &mut keys {
            if k.mark == Mark::Plain && plus.contains(&k.name) {
                k.mark = Mark::Append(None);
            }
        }
        let count =
            keys.iter().filter(|k| k.mark != Mark::Skip).map(|k| &k.name).collect::<HashSet<_>>().len();
        if count == 0 {
            return Err(wrong("Unable to find any keys or delimiters.".into()));
        }
        let has = |n: &str, m: Mark| keys.iter().any(|k| k.name == n && k.mark == m);
        let mut alone = Vec::new();
        for k in keys.iter().filter(|k| matches!(k.mark, Mark::Name | Mark::Value)) {
            if !(has(&k.name, Mark::Name) && has(&k.name, Mark::Value)) && !alone.contains(&k.name) {
                alone.push(k.name.clone());
            }
        }
        if !alone.is_empty() {
            return Err(wrong(format!(
                "Found invalid key/reference associations: '{}' Please ensure each '*<key>' is matched with a matching '&<key>",
                alone.join(",")
            )));
        }
        let start = start.unwrap_or_default();
        Ok(Dissect { pattern: pattern.into(), start, keys, count, between: between.into() })
    }

    fn key(key: &str, end: &str) -> Result<Key, Fail> {
        let none = || {
            let why = format!("Unable to parse key: {key} Reason: The key name could not be determined");
            Fail::new("exception", format!("org.elasticsearch.dissect.DissectException$KeyParse: {why}"))
                .by("key_parse", why)
        };
        let (name, pads) = key.strip_suffix("->").map_or((key, false), |k| (k, true));
        let (mark, name) = match name.chars().next() {
            None => (Mark::Skip, ""),
            Some('?') => (Mark::Skip, &name[1..]),
            Some('*') => (Mark::Name, &name[1..]),
            Some('&') => (Mark::Value, &name[1..]),
            Some('+') => match name[1..].rsplit_once('/').and_then(|(n, at)| Some((n, at.parse().ok()?))) {
                Some((n, at)) => (Mark::Append(Some(at)), n),
                None => (Mark::Append(None), &name[1..]),
            },
            Some(_) => (Mark::Plain, name),
        };
        if name.is_empty() && !(mark == Mark::Skip) {
            return Err(none());
        }
        Ok(Key { name: name.into(), mark, pads, end: end.into() })
    }

    /// What each key stands for in a text.
    fn found<'t>(&self, s: &'t str) -> Option<Vec<&'t str>> {
        let mut rest = s.strip_prefix(self.start.as_str()).filter(|r| !r.is_empty())?;
        let mut out = Vec::with_capacity(self.keys.len());
        let mut keys = self.keys.iter().peekable();
        while let Some(k) = keys.next() {
            if k.end.is_empty() {
                out.push(std::mem::take(&mut rest));
                break;
            }
            let n = rest.find(k.end.as_str())?;
            out.push(&rest[..n]);
            rest = &rest[n + k.end.len()..];
            // The same text again means that there was nothing in between.
            let mut now = k;
            while let Some(r) = rest.strip_prefix(k.end.as_str()) {
                rest = r;
                if !now.pads {
                    let Some(next) = keys.next() else { break };
                    out.push("");
                    now = next;
                }
            }
            if rest.is_empty() && keys.peek().is_some() {
                // What is left stands for nothing.
                if keys.len() == 1 && keys.peek().is_some_and(|k| k.end.is_empty()) {
                    out.push("");
                }
                break;
            }
        }
        (out.len() == self.keys.len()).then_some(out)
    }

    fn run(&self, s: &str) -> Result<Vec<(String, String)>, Fail> {
        let fail = || {
            let m = format!("Unable to find match for dissect pattern: {} against source: {s}", self.pattern);
            Fail::new("find_match", m)
        };
        let l = self.found(s).ok_or_else(fail)?;
        let mut out: Vec<(String, String)> = Vec::new();
        let mut put = |k: String, v: String| match out.iter_mut().find(|o| o.0 == k) {
            Some(o) => o.1 = v,
            None => out.push((k, v)),
        };
        let mut added: Vec<(&str, Vec<(i32, &str)>)> = Vec::new();
        for (n, (k, v)) in self.keys.iter().zip(&l).enumerate() {
            match k.mark {
                Mark::Skip | Mark::Value => {}
                Mark::Plain => put(k.name.clone(), v.to_string()),
                Mark::Name => {
                    let value =
                        self.keys.iter().zip(&l).rfind(|(o, _)| o.mark == Mark::Value && o.name == k.name);
                    put(v.to_string(), value.map_or("", |v| v.1).to_string());
                }
                Mark::Append(at) => {
                    let one = (at.unwrap_or(n as i32), *v);
                    match added.iter_mut().find(|a| a.0 == k.name) {
                        Some(a) => a.1.push(one),
                        None => added.push((&k.name, vec![one])),
                    }
                }
            }
        }
        for (k, mut l) in added {
            l.sort_by_key(|l| l.0);
            put(k.into(), l.iter().map(|l| l.1).collect::<Vec<_>>().join(&self.between));
        }
        if out.len() == self.count {
            Ok(out)
        } else {
            Err(fail())
        }
    }
}

pub fn dissect(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let pattern = o.need("pattern")?;
    let between = o.text("append_separator")?.unwrap_or_default();
    let ignore = o.on("ignore_missing", false)?;
    let p = Dissect::new(&pattern, &between)?;
    Ok(Box::new(move |d, _| {
        let Some((_, s)) = text_of(d, &field, ignore, "process it")? else { return Ok(Flow::Go) };
        for (k, v) in p.run(&s)? {
            d.set(&Path::new(&k)?, v.into())?;
        }
        Ok(Flow::Go)
    }))
}

fn cast(s: &str, to: Cast) -> Result<Value, Fail> {
    let no = || Fail::new("number_format_exception", format!("For input string: \"{s}\""));
    Ok(match to {
        Cast::Str => s.into(),
        Cast::Int => s.parse::<i32>().map_err(|_| no())?.into(),
        Cast::Long => s.parse::<i64>().map_err(|_| no())?.into(),
        Cast::Float => number(short(java_double(s).ok_or_else(no)?)),
        Cast::Double => number(java_double(s).ok_or_else(no)?),
        Cast::Bool => s.eq_ignore_ascii_case("true").into(),
    })
}

pub fn grok(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let list: Vec<String> = o.needed_list("patterns")?.iter().map(java).collect();
    if list.is_empty() {
        return Err(o.wrong("patterns", "List of patterns must not be empty"));
    }
    let ignore = o.on("ignore_missing", false)?;
    let trace = o.on("trace_match", false)?;
    let library = match o.text("ecs_compatibility")?.as_deref() {
        None | Some("disabled") => Library::Legacy,
        Some("v1") => Library::Ecs,
        Some(s) => return Err(o.wrong("ecs_compatibility", format!("unsupported mode '{s}'"))),
    };
    let own: HashMap<String, String> =
        o.map("pattern_definitions")?.unwrap_or_default().into_iter().map(|(k, v)| (k, java(&v))).collect();
    let g = Grok::ingest(&list, &own, trace, library).map_err(|e| {
        o.wrong("patterns", format!("Invalid regex pattern found in: [{}]. {e:#}", list.join(", ")))
    })?;
    let single = list.len() == 1;
    Ok(Box::new(move |d, _| {
        let Some((_, s)) = text_of(d, &field, ignore, "process it")? else { return Ok(Flow::Go) };
        let Some(found) = g.captures(&s) else {
            return Err(Fail::arg(format!("Provided Grok expressions do not match field value: [{s}]")));
        };
        let mut which = None;
        for (i, (k, v, to)) in found.iter().enumerate() {
            if let Some(n) = k.strip_prefix(TRACE) {
                which = Some(n.trim_start_matches('.').to_string());
                continue;
            }
            // Several with one name become a list.
            if found[..i].iter().any(|f| f.0 == *k) {
                continue;
            }
            let more = found[i + 1..].iter().filter(|f| f.0 == *k).map(|f| cast(f.1, f.2));
            let more = more.collect::<Result<Vec<_>, _>>()?;
            let mut v = cast(v, *to)?;
            if !more.is_empty() {
                v = Value::Array(std::iter::once(v).chain(more).collect());
            }
            d.set(&Path::new(k)?, v)?;
        }
        if trace {
            let n = if single { "0".into() } else { which.unwrap_or_default() };
            d.set(&Path::new(TRACE)?, n.into())?;
        }
        Ok(Flow::Go)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows() {
        let texts = |l: Vec<Option<String>>| l.into_iter().map(Option::unwrap_or_default).collect::<Vec<_>>();
        let run = |s: &str, trim: bool| row(s, ',', '"', trim, 9).map(texts).map_err(|f| f.why);
        assert_eq!(run("a,b,,c", false).unwrap(), ["a", "b", "", "c"]);
        assert_eq!(run("a,\"b \"\"c\"\"\",d", false).unwrap(), ["a", "b \"c\"", "d"]);
        assert_eq!(run(" a , b ", false).unwrap(), [" a ", " b "]);
        assert_eq!(run(" a , b ", true).unwrap(), ["a", "b "]);
        assert_eq!(run(" ,a", false).unwrap(), ["", ",a"]);
        assert_eq!(run(" ,a, ", true).unwrap(), ["", "a"]);
        assert_eq!(run("\"open", false).unwrap_err(), "Unmatched quote");
        assert_eq!(texts(row("a,b,c", ',', '"', false, 2).unwrap()), ["a", "b"]);
    }

    #[test]
    fn dissected() {
        let run = |p: &str, s: &str| {
            let d = Dissect::new(p, " ").map_err(|f| f.why)?;
            d.run(s)
                .map(|l| l.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(";"))
                .map_err(|f| f.why)
        };
        assert_eq!(run("%{a} %{b}", "x y z").unwrap(), "a=x;b=y z");
        assert_eq!(run("%{a->} %{b}", "x   y").unwrap(), "a=x;b=y");
        assert_eq!(run("%{+a} %{b} %{+a}", "x y z").unwrap(), "b=y;a=x z");
        assert_eq!(run("%{+a/2} %{+a/1}", "x y").unwrap(), "a=y x");
        assert_eq!(run("%{*k}=%{&k}", "x=y").unwrap(), "x=y");
        assert_eq!(run("[%{a}] - %{b}", "[x] - y").unwrap(), "a=x;b=y");
        assert_eq!(run("%{a},%{b},%{c}", "x,,z").unwrap(), "a=x;b=;c=z");
        assert_eq!(run("%{?a} %{b}", "x y").unwrap(), "b=y");
        assert!(
            run("%{a} %{b}", "x").is_err() && run("x", "x").is_err() && run("%{*a} %{b}", "x y").is_err()
        );
    }

    #[test]
    fn json_as_it_is_read() {
        assert_eq!(read_json("{\"a\":1,\"a\":2}", true, true).unwrap(), json!({"a": 2}));
        assert!(read_json("{\"a\":1,\"a\":2}", false, true).unwrap_err().why.contains("Duplicate field 'a'"));
        assert_eq!(read_json("{\"a\":1} x", false, false).unwrap(), json!({"a": 1}));
        assert!(read_json("{\"a\":1} x", false, true).unwrap_err().why.contains("strict_json_parsing"));
    }
}
