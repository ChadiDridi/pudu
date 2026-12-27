//! Processors for single values: texts, numbers and lists. After the module `ingest-common` of Elasticsearch
//! 7.10 (Apache License 2.0, see NOTICE).

use std::sync::Arc;

use serde_json::{json, Value};

use super::doc::{class, too_large, wrong_class, Doc, Field, MOST};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use crate::analysis::{chars, java as patterns, java::Regex, Replacement};
use crate::fields::{java_double, short};
use crate::mustache::java;

type Made = Result<Does, Fail>;

/// Something done to a text, or to each text of a list.
pub fn each(o: &mut Opts, f: impl Fn(&str) -> Result<Value, Fail> + Send + Sync + 'static) -> Made {
    let field = o.field("field")?;
    let ignore = o.on("ignore_missing", false)?;
    let target = o.text("target_field")?.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = d.find(&p, ignore)?;
        let new = match &*v {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot process it.", p.text))),
            Value::String(s) => f(s)?,
            Value::Array(l) => {
                let one = |v: &Value| match v {
                    Value::String(s) => f(s),
                    Value::Null => Err(no_class()),
                    v => {
                        let (name, c) = (&p.text, class(v));
                        let m = format!("value [{}] of type [{c}] in list field [{name}]", java(v));
                        Err(Fail::arg(m + " cannot be cast to [java.lang.String]"))
                    }
                };
                l.iter().map(one).collect::<Result<_, _>>()?
            }
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        let to = target.at(d)?;
        d.set(&to, new)?;
        Ok(Flow::Go)
    }))
}

fn no_class() -> Fail {
    Fail::null("Cannot invoke \"Object.getClass()\" because \"value\" is null")
}

fn trimmed(s: &str) -> &str {
    s.trim_matches(|c: char| c <= ' ')
}

/// The usual processors for texts.
pub fn simple(kind: &str, o: &mut Opts) -> Option<Made> {
    Some(match kind {
        "lowercase" => each(o, |s| Ok(s.to_lowercase().into())),
        "uppercase" => each(o, |s| Ok(s.to_uppercase().into())),
        "trim" => each(o, |s| Ok(trimmed(s).into())),
        "html_strip" => {
            let f = chars::html(vec![]);
            each(o, move |s| Ok(f(s).text.into()))
        }
        "urldecode" => each(o, |s| url_decoded(s).map(Value::from)),
        "bytes" => each(o, |s| bytes(s).map(Value::from)),
        "gsub" => gsub(o),
        _ => return None,
    })
}

fn url_decoded(s: &str) -> Result<String, Fail> {
    let wrong = |why: String| Fail::arg(why);
    let b = s.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let Some(hex) = b.get(i + 1..i + 3) else {
                    return Err(wrong("URLDecoder: Incomplete trailing escape (%) pattern".into()));
                };
                let hex = String::from_utf8_lossy(hex);
                let n = u8::from_str_radix(&hex, 16).map_err(|_| {
                    let m = "URLDecoder: Illegal hex characters in escape (%) pattern - Error at index";
                    let at = hex.bytes().position(|b| !b.is_ascii_hexdigit()).unwrap_or(0);
                    wrong(format!("{m} {at} in: \"{hex}\""))
                })?;
                out.push(n);
                i += 2;
            }
            b => out.push(b),
        }
        i += 1;
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// `1.5kb` in bytes.
fn bytes(s: &str) -> Result<i64, Fail> {
    let failed =
        |more: &str| Fail::parse(format!("failed to parse setting [Ingest Field] with value [{s}]{more}"));
    let t = s.to_lowercase();
    let t = trimmed(&t);
    const UNITS: [(&str, u32); 10] = [
        ("k", 10),
        ("kb", 10),
        ("m", 20),
        ("mb", 20),
        ("g", 30),
        ("gb", 30),
        ("t", 40),
        ("tb", 40),
        ("p", 50),
        ("pb", 50),
    ];
    let whole = |s: &str| s.strip_prefix('+').unwrap_or(s).parse::<i64>();
    if let Some((n, shift)) = UNITS.iter().find_map(|(u, shift)| Some((t.strip_suffix(u)?, *shift))) {
        let n = trimmed(n);
        return match (whole(n), java_double(n)) {
            (Ok(n), _) => Ok(n.checked_shl(shift).unwrap_or(i64::MAX)),
            (_, Some(f)) => Ok((f * 2f64.powi(shift as i32)) as i64),
            _ => Err(failed("").by("number_format_exception", format!("For input string: \"{n}\""))),
        };
    }
    match (t.strip_suffix('b'), t) {
        (Some(n), _) => {
            let n = trimmed(n);
            whole(n)
                .map_err(|_| failed("").by("number_format_exception", format!("For input string: \"{n}\"")))
        }
        (_, "-1") => Ok(-1),
        (_, "0") => Ok(0),
        _ => Err(failed(" as a size in bytes: unit is missing or unrecognized")),
    }
}

/// A regular expression of Java.
pub fn regex(o: &Opts, option: &str, s: &str) -> Result<Regex, Fail> {
    patterns::regex(s, "")
        .map_err(|e| o.about(o.wrong(option, format!("Invalid regex pattern. {e:#}")), Some(option)))
}

/// What a text makes a pattern do that never ends.
fn too_long(e: fancy_regex::Error) -> Fail {
    Fail::arg(format!("the pattern takes too long for this text: {e}"))
}

/// Replaces what matches.
pub fn replaced(re: &Regex, s: &str, with: &Result<Replacement, String>) -> Result<String, Fail> {
    let (mut out, mut at) = (String::with_capacity(s.len()), 0);
    for c in patterns::finds(re, s) {
        let c = c.map_err(too_long)?;
        let with = with.as_ref().map_err(|m| match m.starts_with("No group ") {
            true if !m.contains("name") => Fail::new("index_out_of_bounds_exception", m.as_str()),
            _ => Fail::arg(m.as_str()),
        })?;
        let Some(m) = c.get(0) else { continue };
        out.push_str(&s[at..m.start()]);
        out.push_str(&with.fill(&c));
        at = m.end();
        if out.len() > MOST {
            return Err(too_large());
        }
    }
    out.push_str(&s[at..]);
    Ok(out)
}

fn gsub(o: &mut Opts) -> Made {
    let pattern = o.need("pattern")?;
    let with = o.need("replacement")?;
    let re = regex(o, "pattern", &pattern)?;
    let with = Replacement::new(&with, re.groups() - 1).map_err(|e| e.to_string());
    each(o, move |s| replaced(&re, s, &with).map(Value::from))
}

/// Cuts a text the way Java does: `limit` is the most parts, 0 leaves out empty ones at the end.
pub fn split(re: &Regex, s: &str, limit: i32) -> Result<Vec<String>, Fail> {
    let (mut out, mut at, most) = (Vec::new(), 0, limit.max(0) as usize);
    for c in patterns::finds(re, s) {
        let c = c.map_err(too_long)?;
        let Some(m) = c.get(0) else { continue };
        if most > 0 && out.len() + 1 >= most {
            break;
        }
        // Nothing comes before the first letter.
        if m.end() == 0 {
            continue;
        }
        out.push(s[at..m.start()].to_string());
        at = m.end();
        if out.len() * 32 > MOST {
            return Err(too_large());
        }
    }
    if out.is_empty() {
        return Ok(vec![s.into()]);
    }
    out.push(s[at..].to_string());
    if limit == 0 {
        while out.last().is_some_and(String::is_empty) {
            out.pop();
        }
    }
    Ok(out)
}

pub fn split_up(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let ignore = o.on("ignore_missing", false)?;
    let target = o.text("target_field")?.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    let by = o.need("separator")?;
    let limit = if o.on("preserve_trailing", false)? { -1 } else { 0 };
    let re = patterns::regex(&by, "").map_err(|e| Fail::new("pattern_syntax_exception", format!("{e:#}")));
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = d.find(&p, ignore)?;
        let l = match &*v {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot split.", p.text))),
            Value::String(s) => split(re.as_ref().map_err(Clone::clone)?, s, limit)?,
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        let to = target.at(d)?;
        d.set(&to, json!(l))?;
        Ok(Flow::Go)
    }))
}

pub fn join(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let by = o.need("separator")?;
    let target = o.text("target_field")?.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let s = match &*d.get(&p)? {
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot join.", p.text))),
            Value::Array(l) if l.contains(&Value::Null) => return Err(Fail::null("null")),
            Value::Array(l) if l.len().saturating_mul(by.len()) > MOST => return Err(too_large()),
            Value::Array(l) => l.iter().map(java).collect::<Vec<_>>().join(&by),
            v => return Err(wrong_class(&p, v, "java.util.List")),
        };
        let to = target.at(d)?;
        d.set(&to, s.into())?;
        Ok(Flow::Go)
    }))
}

/// Values of one kind in their order. Java does not compare others.
fn sorted(l: &[Value], down: bool) -> Result<Vec<Value>, Fail> {
    let mut l = l.to_vec();
    for w in l.windows(2) {
        if w.contains(&Value::Null) {
            return Err(Fail::null(
                "Cannot invoke \"java.lang.Comparable.compareTo(Object)\" because \"a[runHi]\" is null",
            ));
        }
        if class(&w[0]) != class(&w[1]) {
            let (a, b) = if down { (1, 0) } else { (0, 1) };
            return Err(Fail::cast(class(&w[a]), class(&w[b])));
        }
        if w[0].is_array() || w[0].is_object() {
            return Err(Fail::cast(class(&w[0]), "java.lang.Comparable"));
        }
    }
    let units = |v: &Value| v.as_str().unwrap_or_default().encode_utf16().collect::<Vec<_>>();
    match l.first() {
        Some(Value::String(_)) => l.sort_by_cached_key(units),
        Some(Value::Bool(_)) => l.sort_by_key(|v| v.as_bool()),
        Some(Value::Number(n)) if n.is_f64() => {
            l.sort_by(|a, b| a.as_f64().unwrap_or(0.0).total_cmp(&b.as_f64().unwrap_or(0.0)));
        }
        Some(Value::Number(_)) => l.sort_by_key(|v| (v.as_u64(), v.as_i64())),
        _ => {}
    }
    Ok(l)
}

pub fn sort(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = o.text("target_field")?.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    let down = match o.text("order")?.as_deref() {
        None | Some("asc") => false,
        Some("desc") => true,
        Some(s) => {
            return Err(o.wrong(
                "order",
                format!("Sort direction [{s}] not recognized. Valid values are: [asc, desc]"),
            ));
        }
    };
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let mut l = match &*d.get(&p)? {
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot sort.", p.text))),
            Value::Array(l) => sorted(l, down)?,
            v => return Err(wrong_class(&p, v, "java.util.List")),
        };
        if down {
            l.reverse();
        }
        let to = target.at(d)?;
        d.set(&to, l.into())?;
        Ok(Flow::Go)
    }))
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum To {
    Integer,
    Long,
    Float,
    Double,
    Boolean,
    Ip,
    Text,
    Auto,
}

/// A whole number, also in hexadecimal digits.
fn whole(s: &str, long: bool) -> Result<i64, String> {
    let no = |s: &str, more: &str| format!("For input string: \"{s}\"{more}");
    let n = match s.strip_prefix("-0x").map(|t| (true, t)).or(s.strip_prefix("0x").map(|t| (false, t))) {
        Some((minus, t)) => {
            let n = i128::from_str_radix(t, 16).ok().filter(|_| !t.starts_with(['+', '-']));
            n.map(|n| if minus { -n } else { n }).ok_or_else(|| no(t, " under radix 16"))?
        }
        None => s.parse::<i128>().map_err(|_| no(s, ""))?,
    };
    let fits = if long { i64::try_from(n).ok() } else { i32::try_from(n).ok().map(i64::from) };
    fits.ok_or_else(|| no(s, if s.contains('x') { " under radix 16" } else { "" }))
}

fn real(s: &str) -> Result<f64, String> {
    match java_double(s) {
        Some(f) => Ok(f),
        None if trimmed(s).is_empty() => Err("empty String".into()),
        None => Err(format!("For input string: \"{s}\"")),
    }
}

/// A number that JSON may not know.
pub fn number(f: f64) -> Value {
    serde_json::Number::from_f64(f).map_or_else(|| crate::asked::java_text(f).into(), Value::Number)
}

impl To {
    fn new(o: &Opts, s: &str) -> Result<To, Fail> {
        Ok(match s.to_uppercase().as_str() {
            "INTEGER" => To::Integer,
            "LONG" => To::Long,
            "FLOAT" => To::Float,
            "DOUBLE" => To::Double,
            "BOOLEAN" => To::Boolean,
            "IP" => To::Ip,
            "STRING" => To::Text,
            "AUTO" => To::Auto,
            _ => return Err(o.wrong("type", format!("type [{s}] not supported, cannot convert field."))),
        })
    }

    fn name(self) -> &'static str {
        match self {
            To::Integer => "integer",
            To::Long => "long",
            To::Float => "float",
            To::Double => "double",
            To::Boolean => "boolean",
            To::Ip => "ip",
            To::Text => "string",
            To::Auto => "auto",
        }
    }

    fn run(self, v: &Value) -> Result<Value, Fail> {
        if v.is_null() {
            return Err(match self {
                To::Auto => return Ok(Value::Null),
                To::Ip => Fail::arg("[null] is not a valid ipv4/ipv6 address"),
                _ => Fail::null("Cannot invoke \"Object.toString()\" because \"value\" is null"),
            });
        }
        let s = java(v);
        let not = |why: String| {
            Fail::arg(format!("unable to convert [{s}] to {}", self.name()))
                .by("number_format_exception", why)
        };
        Ok(match self {
            To::Integer | To::Long => whole(&s, self == To::Long).map_err(not)?.into(),
            To::Double => number(real(&s).map_err(not)?),
            To::Float => number(short(real(&s).map_err(not)?)),
            To::Boolean if s.eq_ignore_ascii_case("true") => true.into(),
            To::Boolean if s.eq_ignore_ascii_case("false") => false.into(),
            To::Boolean => {
                return Err(Fail::arg(format!("[{s}] is not a boolean value, cannot convert to boolean")));
            }
            To::Ip if !v.is_string() => return Err(Fail::cast(class(v), "java.lang.String")),
            To::Ip => match address(&s) {
                Some(_) => v.clone(),
                None => return Err(Fail::arg(format!("'{s}' is not an IP string literal."))),
            },
            To::Text => s.into(),
            To::Auto if !v.is_string() => v.clone(),
            To::Auto => {
                let l = [To::Boolean, To::Integer, To::Long, To::Float];
                l.iter().find_map(|t| t.run(v).ok()).unwrap_or_else(|| v.clone())
            }
        })
    }
}

/// An address of the internet, which may name its network card.
pub fn address(s: &str) -> Option<std::net::IpAddr> {
    s.split_once('%')
        .map_or(s, |(a, card)| if a.contains(':') && !card.is_empty() { a } else { s })
        .parse()
        .ok()
}

pub fn convert(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let to = o.need("type")?;
    let target = o.text("target_field")?.map_or_else(|| field.clone(), |t| Field::fixed(&t));
    let ignore = o.on("ignore_missing", false)?;
    let to = To::new(o, &to)?;
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = d.find(&p, ignore)?;
        let new = match &*v {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => {
                let m = format!("Field [{}] is null, cannot be converted to type [{}]", p.text, to.name());
                return Err(Fail::arg(m));
            }
            Value::Array(l) => l.iter().map(|v| to.run(v)).collect::<Result<_, _>>()?,
            v => to.run(v)?,
        };
        let p = target.at(d)?;
        d.set(&p, new)?;
        Ok(Flow::Go)
    }))
}

/// A value with templates in it.
#[derive(Clone, Debug)]
pub enum Filled {
    Plain(Value),
    Text(Arc<crate::mustache::Template>),
    List(Vec<Filled>),
    Map(Vec<(Filled, Filled)>),
}

impl Filled {
    pub fn new(o: &Opts, v: Value, escape: crate::mustache::Escape) -> Result<Filled, Fail> {
        let one = |v: Value| Filled::new(o, v, escape);
        Ok(match v {
            Value::String(s) if s.contains("{{") => Filled::Text(Arc::new(o.escaped(&s, escape)?)),
            Value::Array(l) => Filled::List(l.into_iter().map(one).collect::<Result<_, _>>()?),
            Value::Object(m) => Filled::Map(
                m.into_iter().map(|(k, v)| Ok((one(k.into())?, one(v)?))).collect::<Result<_, Fail>>()?,
            ),
            v => Filled::Plain(v),
        })
    }

    pub fn is_template(&self) -> bool {
        matches!(self, Filled::Text(_))
    }

    pub fn value(&self, d: &Doc) -> Result<Value, Fail> {
        Ok(match self {
            Filled::Plain(v) => v.clone(),
            Filled::Text(t) => d.render(t)?.into(),
            Filled::List(l) => l.iter().map(|v| v.value(d)).collect::<Result<_, _>>()?,
            Filled::Map(l) => {
                let one = |(k, v): &(Filled, Filled)| Ok((java(&k.value(d)?), v.value(d)?));
                Value::Object(l.iter().map(one).collect::<Result<_, Fail>>()?)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn as_java_cuts() {
        let run = |by: &str, s: &str, limit: i32| split(&patterns::regex(by, "").unwrap(), s, limit).unwrap();
        assert_eq!(run(",", "a,b,,", 0), ["a", "b"]);
        assert_eq!(run(",", "a,b,,", -1), ["a", "b", "", ""]);
        assert_eq!(run(",", ",a", 0), ["", "a"]);
        assert_eq!(run("", "abc", 0), ["a", "b", "c"]);
        assert_eq!(run("=", "a=b=c", 2), ["a", "b=c"]);
        assert_eq!(run("x", "", 0), [""]);
        assert_eq!(run(",", ",,", 0), [""; 0]);
    }

    #[test]
    fn numbers() {
        assert_eq!(whole("0x1F", false), Ok(31));
        assert_eq!(whole("-0x1f", true), Ok(-31));
        assert_eq!(whole("+3", false), Ok(3));
        assert_eq!(whole("9999999999", false), Err("For input string: \"9999999999\"".into()));
        assert_eq!(whole("9999999999", true), Ok(9_999_999_999));
        assert!(whole(" 1", true).is_err() && whole("", true).is_err());
        assert_eq!(To::Auto.run(&json!("1.5")).unwrap(), json!(1.5));
        assert_eq!(To::Auto.run(&json!("x")).unwrap(), json!("x"));
        assert_eq!(To::Float.run(&json!("0.1")).unwrap(), json!(0.1));
        for (s, n) in [("1.5kb", 1536), ("10MB", 10 << 20), ("7b", 7), (" 2 k ", 2048), ("0", 0)] {
            assert_eq!(bytes(s).unwrap(), n);
        }
        assert!(bytes("7").unwrap_err().why.ends_with("unit is missing or unrecognized"));
    }
}
