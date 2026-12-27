//! Fields of the type `completion`: what somebody may be about to write, to be found by how it starts.
//!
//! Each input is one word in the index, made of what is compared, the weight and the input itself. So the inputs that
//! start with something are next to each other, and nothing has to be kept in memory for them.
//!
//! What is compared, and what a context is, follows OpenSearch 2.11 and Lucene 9.12 (both Apache License 2.0).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::analysis::{Analysis, Analyzer, Similarity, TextField, END};
use crate::error::{token, EsError};
use crate::fields::{is_true, text, whole};
use crate::geo;

/// Between the words of an input, one for each place from one to the next.
pub const NEXT: &str = "\u{1f}";
/// After a context.
pub const CONTEXT: char = '\u{1d}';
/// After what is compared, and after the weight.
pub const PART: char = '\0';
/// The ways to read a text, of which synonyms can make many.
const MOST_WAYS: usize = 1000;
const MOST_CONTEXTS: usize = 10;

pub struct Complete {
    index: Arc<Analyzer>,
    pub search: Arc<Analyzer>,
    /// Whether it matters where words end.
    apart: bool,
    /// Whether words that are left out leave their place.
    places: bool,
    /// The most units of Java in an input.
    most: usize,
    pub contexts: Vec<Context>,
}

/// What suggestions can be limited to.
pub struct Context {
    pub name: String,
    /// The field that has it, besides what an input says itself.
    pub path: Option<String>,
    /// The length of the geohashes for places. Others are categories.
    pub geo: Option<u32>,
}

/// An input of a document.
#[derive(Clone, Debug, PartialEq)]
pub struct Input {
    text: String,
    weight: u32,
    /// The number of each context and its value.
    contexts: BTreeSet<(usize, String)>,
}

impl std::fmt::Debug for Complete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Complete({} contexts)", self.contexts.len())
    }
}

/// The parameters besides those that all types have.
pub const PARAMETERS: [&str; 7] = [
    "analyzer",
    "search_analyzer",
    "preserve_separators",
    "preserve_position_increments",
    "max_input_length",
    "max_input_len",
    "contexts",
];

/// Whether the contexts in the definition of a field are some that Elasticsearch would take.
pub fn check(def: &Map<String, Value>) -> Result<()> {
    for k in ["max_input_length", "max_input_len"] {
        match def.get(k).map(|v| (whole(v), text(v))) {
            Some((None, v)) => bail!("Failed to parse value [{v}] for [{k}]"),
            Some((Some(n), _)) if n <= 0 => bail!("[{k}] must be > 0 but was [{n}]"),
            _ => {}
        }
    }
    contexts(def).map(|_| ())
}

fn contexts(def: &Map<String, Value>) -> Result<Vec<Context>> {
    let one = |v: &Value| {
        let Some(o) = v.as_object() else { bail!("expected a list or an entry of context mapping") };
        let said = |k: &str| o.get(k).filter(|v| !v.is_null()).map(text);
        let Some(name) = said("name") else { bail!("missing [name] in context mapping") };
        let Some(ty) = said("type") else { bail!("missing [type] in context mapping") };
        let geo = match ty.to_uppercase().as_str() {
            "CATEGORY" => None,
            "GEO" => Some(precision(o.get("precision"))?),
            _ => bail!("No context type for [{ty}]"),
        };
        let known = |k: &str| matches!(k, "name" | "type" | "path") || k == "precision" && geo.is_some();
        let other: Vec<_> =
            o.iter().filter(|(k, _)| !known(k)).map(|(k, v)| format!(" [{k} : {}]", text(v))).collect();
        if !other.is_empty() {
            bail!("Mapping definition for [{name}] has unsupported parameters: {}", other.concat());
        }
        Ok(Context { name, path: said("path"), geo })
    };
    let l: Vec<Context> = match def.get("contexts") {
        None => vec![],
        Some(Value::Array(l)) if l.is_empty() => bail!("expected at least one context mapping"),
        Some(Value::Array(l)) => l.iter().map(one).collect::<Result<_>>()?,
        Some(v) => vec![one(v)?],
    };
    if l.len() > MOST_CONTEXTS {
        bail!("Limit of completion field contexts [{MOST_CONTEXTS}] has been exceeded");
    }
    Ok(l)
}

/// The length of geohashes in a mapping, given as such or by how large their cells may be.
fn precision(v: Option<&Value>) -> Result<u32> {
    Ok(match v {
        None | Some(Value::Null) => 6,
        Some(Value::Number(n)) if n.is_i64() => match n.as_i64() {
            Some(n @ 0..=20) => n as u32,
            _ => bail!("Invalid geohash precision of {n}. Must be between 1 and 12."),
        },
        Some(v) => match geo::length(v).filter(|m| *m >= 0.0) {
            Some(m) => level(m),
            None => bail!("For input string: \"{}\"", text(v)),
        },
    })
}

const AROUND: f64 = 2.0 * std::f64::consts::PI * 6_378_137.0;
const POLES: f64 = std::f64::consts::PI * 6_356_752.314_245;

/// The length of the geohashes whose cells are not larger than so many metres.
fn level(metres: f64) -> u32 {
    let n = geo::levels(metres);
    let size = {
        let width = AROUND / f64::from(1u32 << (n.div_ceil(2) * 3 + n / 2 * 2).min(31));
        let height = POLES / f64::from(1u32 << (n.div_ceil(2) * 2 + n / 2 * 3).min(31));
        width.hypot(height)
    };
    if size < metres {
        n.saturating_sub(1).max(1)
    } else {
        n
    }
}

/// Writes the parameters the way Elasticsearch shows them, with those that were left out.
pub fn tidy(def: &mut Map<String, Value>) {
    if let Some(v) = def.shift_remove("max_input_len") {
        def.insert("max_input_length".into(), v);
    }
    let most = def.get("max_input_length").and_then(whole).unwrap_or(50);
    def.insert("max_input_length".into(), json!(most));
    def.entry("analyzer").or_insert(json!("simple"));
    for k in ["preserve_separators", "preserve_position_increments"] {
        let on = def.get(k).and_then(is_true).unwrap_or(true);
        def.insert(k.into(), json!(on));
    }
    if def.contains_key("contexts") {
        let shown = |c: Context| {
            let ty = if c.geo.is_some() { "GEO" } else { "CATEGORY" };
            let mut o = json!({"name": c.name, "type": ty});
            if let Some(n) = c.geo {
                o["precision"] = json!(n);
            }
            if let Some(p) = c.path {
                o["path"] = json!(p);
            }
            o
        };
        if let Ok(l) = contexts(def) {
            def.insert("contexts".into(), l.into_iter().map(shown).collect());
        }
    }
}

impl Complete {
    pub fn new(def: &Map<String, Value>, analysis: &Analysis) -> Complete {
        let named = |k: &str| analysis.analyzer(def.get(k)?.as_str()?);
        let usual = || analysis.analyzer("simple").unwrap_or_else(|| analysis.usual().clone());
        let index = named("analyzer").unwrap_or_else(usual);
        let on = |k: &str| def.get(k).and_then(is_true).unwrap_or(true);
        Complete {
            search: named("search_analyzer").unwrap_or_else(|| index.clone()),
            index,
            apart: on("preserve_separators"),
            places: on("preserve_position_increments"),
            most: def.get("max_input_length").and_then(whole).map_or(50, |n| n.max(1) as usize),
            contexts: contexts(def).unwrap_or_default(),
        }
    }

    /// How its words get into the index: as they are, and without counting them.
    pub fn field(analysis: &Analysis) -> TextField {
        let whole = analysis.analyzer("keyword").unwrap_or_else(|| analysis.usual().clone());
        TextField {
            index: whole.clone(),
            search: whole.clone(),
            quote: whole,
            gap: 0,
            norms: false,
            freqs: false,
            places: false,
            similarity: Similarity::Boolean,
            parts: vec![],
            starts: None,
        }
    }

    /// The inputs in a value of a document. An input that is there twice counts with its highest weight.
    pub fn read(&self, path: &str, v: &Value) -> Result<Vec<Input>> {
        let mut out: Vec<Input> = Vec::new();
        let mut add = |new: Input| match out.iter_mut().find(|i| i.text == new.text) {
            Some(i) if i.weight < new.weight => *i = new,
            Some(_) => {}
            None => out.push(new),
        };
        let mut one = |v: &Value| -> Result<()> {
            match v {
                Value::String(s) => add(Input { text: s.clone(), weight: 1, contexts: BTreeSet::new() }),
                Value::Object(o) => self.object(path, o)?.into_iter().for_each(&mut add),
                v => {
                    let m =
                        format!("failed to parse [{path}]: expected text or object, but got {}", token(v));
                    return Err(EsError::parsing(m).into());
                }
            }
            Ok(())
        };
        match v {
            Value::Array(l) => l.iter().try_for_each(&mut one)?,
            v => one(v)?,
        }
        Ok(out)
    }

    fn object(&self, path: &str, o: &Map<String, Value>) -> Result<Vec<Input>> {
        let (mut texts, mut weight, mut contexts) = (Vec::new(), 1, BTreeSet::new());
        for (k, v) in o {
            match (k.as_str(), v) {
                ("input", Value::String(s)) => texts.push(s.clone()),
                ("input", Value::Array(l)) => {
                    for v in l {
                        match v.as_str() {
                            Some(s) => texts.push(s.to_string()),
                            None => {
                                let m =
                                    format!("input array must have string values, but was [{}]", token(v));
                                return malformed(m);
                            }
                        }
                    }
                }
                ("input", v) => {
                    return malformed(format!("input must be a string or array, but was [{}]", token(v)))
                }
                ("weight", v) => weight = heavy(v)?,
                ("contexts", _) if self.contexts.is_empty() => {
                    return malformed(format!("contexts field is not supported for field: [{path}]"));
                }
                ("contexts", Value::Object(o)) => {
                    for (name, v) in o {
                        let Some(i) = self.contexts.iter().position(|c| c.name == *name) else {
                            return malformed(self.unknown(name));
                        };
                        let l = match self.contexts[i].geo {
                            Some(n) => cells(v, n)?,
                            None => categories(v)?,
                        };
                        contexts.extend(l.into_iter().map(|v| (i, v)));
                    }
                }
                ("contexts", v) => {
                    return malformed(format!(
                        "contexts must be an object or an array , but was [{}]",
                        token(v)
                    ));
                }
                (k, _) => {
                    let m = "must be one of [contexts, input, weight]";
                    return malformed(format!("unknown field name [{k}], {m}"));
                }
            }
        }
        Ok(texts.into_iter().map(|text| Input { text, weight, contexts: contexts.clone() }).collect())
    }

    pub fn unknown(&self, name: &str) -> String {
        let l: BTreeSet<&str> = self.contexts.iter().map(|c| c.name.as_str()).collect();
        let l: Vec<&str> = l.into_iter().collect();
        format!("Unknown context name [{name}], must be one of [{}]", l.join(", "))
    }

    /// The words for an input. `found` has the contexts from other fields of the document.
    pub fn words(&self, path: &str, i: &Input, found: &[(usize, String)]) -> Result<Vec<String>> {
        let input = cut(&i.text, self.most);
        for (at, c) in input.encode_utf16().enumerate() {
            if matches!(c, 0 | 0x1e | 0x1f) {
                return malformed(reserved("input", input, c, at));
            }
        }
        let mut contexts = i.contexts.clone();
        contexts.extend(found.iter().cloned());
        for (_, v) in &contexts {
            let at = v.encode_utf16().position(|c| c == CONTEXT as u16);
            if let Some(at) = at {
                let m = reserved("value", v, CONTEXT as u16, at);
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        if contexts.is_empty() && !self.contexts.is_empty() {
            let m = format!("Contexts are mandatory in context enabled completion field [{path}]");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let mut out = Vec::new();
        for form in self.forms(&self.index, input)? {
            let weight = if i.weight == 1 { String::new() } else { i.weight.to_string() };
            let input = if input == form { "" } else { input };
            let rest = format!("{form}{PART}{weight}{PART}{input}");
            match contexts.is_empty() {
                true => out.push(rest),
                false => out.extend(contexts.iter().map(|(n, v)| start(*n, v, false) + &rest)),
            }
        }
        Ok(out)
    }

    /// What a text is compared by, for each way to read it.
    pub fn forms(&self, a: &Analyzer, text: &str) -> Result<Vec<String>> {
        let mut words: BTreeMap<usize, Vec<(String, usize)>> = BTreeMap::new();
        let (mut at, mut after) = (0, 0);
        a.each(text, |t| {
            if t.kind == END {
                after = t.inc;
                return;
            }
            let inc = if self.places { t.inc } else { t.inc.min(1) } as usize;
            // The first word is at 0 if nothing is before it.
            at = if words.is_empty() { inc.saturating_sub(1) } else { at + inc };
            let word = t.text.replace(PART, "").replace(NEXT, "\u{1f}\u{1f}");
            words.entry(at).or_default().push((word, at + t.len.max(1) as usize));
        });
        let Some(last) = words.keys().next_back().copied() else { return Ok(vec![]) };
        // Words that were left out at the end count, but not a space there.
        let after = if self.places { after as usize } else { 0 };
        let next = if self.apart { NEXT } else { "" };
        let (mut out, mut todo) = (Vec::new(), vec![(0, String::new())]);
        while let Some((at, so_far)) = todo.pop() {
            if at > last {
                out.push(so_far + &next.repeat(after));
                if out.len() > MOST_WAYS {
                    let m =
                        format!("There are more than {MOST_WAYS} ways to read a text of a completion field");
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                continue;
            }
            let start = if at == 0 { so_far } else { so_far + next };
            match words.get(&at) {
                Some(l) => todo.extend(l.iter().rev().map(|(w, end)| (*end, format!("{start}{w}")))),
                None => todo.push((at + 1, start)),
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// What the words with a context start with. With `open`, it is only known how the context starts.
    pub fn starts(&self, context: usize, value: &str, open: bool) -> String {
        start(context, value, open)
    }
}

fn start(context: usize, value: &str, open: bool) -> String {
    let mut s = String::with_capacity(value.len() + 2);
    s.push(char::from(b'0' + context as u8));
    s.push_str(value);
    if !open {
        s.push(CONTEXT);
    }
    s
}

/// The parts of a word: the context if there is one, what is compared, the weight and the input.
pub fn parts(word: &str, context: bool) -> Option<(&str, &str, u32, &str)> {
    let (context, word) = if context { word.get(1..)?.split_once(CONTEXT)? } else { ("", word) };
    let (form, rest) = word.split_once(PART)?;
    let (weight, input) = rest.split_once(PART)?;
    let weight = if weight.is_empty() { 1 } else { weight.parse().ok()? };
    Some((context, form, weight, if input.is_empty() { form } else { input }))
}

impl Input {
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether there is nothing in it.
    pub fn is_blank(&self) -> bool {
        self.text.chars().all(|c| c <= ' ')
    }

    /// The same as a value for a sub-field.
    pub fn value(&self) -> Value {
        json!({"input": self.text, "weight": self.weight})
    }
}

/// The error for a document whose value cannot be read.
fn malformed<T>(m: String) -> Result<T> {
    Err(EsError::bad("document_parsing_exception", format!("failed to parse: {m}")).into())
}

fn reserved(what: &str, s: &str, c: u16, at: usize) -> String {
    format!("Illegal {what} [{s}] UTF-16 codepoint [0x{c:x}] at position {at} is a reserved character")
}

/// The start of a text, with so many units of Java. Never half a character.
fn cut(s: &str, most: usize) -> &str {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= most {
            return &s[..i];
        }
        units += c.len_utf16();
    }
    s
}

fn heavy(v: &Value) -> Result<u32> {
    let n = match v {
        Value::Number(n) if n.is_f64() => None,
        Value::Number(n) => Some(n.as_i64().unwrap_or(i64::MAX)),
        Value::String(s) => s.parse::<i32>().ok().map(i64::from),
        v => return malformed(format!("weight must be a number or string, but was [{}]", token(v))),
    };
    match n {
        None => malformed(format!("weight must be an integer, but was [{}]", text(v))),
        Some(n) if !(0..=i64::from(i32::MAX)).contains(&n) => {
            malformed(format!("weight must be in the interval [0..2147483647], but was [{}]", text(v)))
        }
        Some(n) => Ok(n as u32),
    }
}

/// The error for a context that cannot be read.
fn unread(m: String) -> anyhow::Error {
    EsError::bad("parse_exception", m).into()
}

fn categories(v: &Value) -> Result<Vec<String>> {
    let plain = |v: &Value| !matches!(v, Value::Null | Value::Array(_) | Value::Object(_));
    match v {
        Value::Array(l) => match l.iter().find(|v| !plain(v)) {
            Some(v) => Err(unread(format!(
                "context array must have string, number or boolean values, but was [{}]",
                token(v)
            ))),
            None => Ok(l.iter().map(text).collect()),
        },
        v if plain(v) => Ok(vec![text(v)]),
        v => Err(unread(format!(
            "contexts must be a string, number or boolean or a list of string, number or boolean, but was [{}]",
            token(v)
        ))),
    }
}

/// The geohash of a point, or of the cell around it.
pub fn cell(p: geo::Point, length: u32) -> String {
    let length = length.min(12);
    geo::hash_text(geo::hash_cell(geo::pack(p), length), length)
}

/// The geohashes of the places in a document.
fn cells(v: &Value, length: u32) -> Result<Vec<String>> {
    let point = |v: &Value| geo::read(v, true, true, false).map(|p| cell(p, length)).map_err(unread);
    match v {
        Value::Array(l) if l.first().is_some_and(Value::is_number) => match l.len() {
            _ if !l.get(1).is_some_and(Value::is_number) => {
                Err(unread("latitude must be a numeric value".into()))
            }
            2 => Ok(vec![point(v)?]),
            _ => Err(unread("only two values [lon, lat] expected".into())),
        },
        Value::Array(l) => l.iter().map(point).collect(),
        // A geohash of a larger cell stays what it is.
        Value::String(s) if !s.contains([',', '(']) => {
            Ok(vec![s.chars().take(length as usize).collect::<String>()])
        }
        Value::Null => Err(unread("geo_point expected".into())),
        v => Ok(vec![point(v)?]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn field(def: Value) -> Complete {
        Complete::new(def.as_object().unwrap(), &Analysis::default())
    }

    #[test]
    fn forms_have_a_mark_for_each_place() {
        let forms = |def: Value, s: &str| {
            let c = field(def);
            c.forms(&c.search, s).unwrap()
        };
        assert_eq!(forms(json!({}), "Hotel  M"), ["hotel\u{1f}m"]);
        assert_eq!(forms(json!({}), "hotel "), ["hotel"]);
        assert!(forms(json!({}), " 12 ").is_empty());
        let stop = |more: Value| {
            let mut d = json!({"analyzer": "stop"});
            d.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            d
        };
        assert_eq!(forms(stop(json!({})), "the end of the day"), ["\u{1f}end\u{1f}\u{1f}\u{1f}day"]);
        assert_eq!(
            forms(stop(json!({"preserve_position_increments": false})), "the end of day"),
            ["end\u{1f}day"]
        );
        assert_eq!(forms(stop(json!({"preserve_separators": false})), "the end of day"), ["endday"]);
        assert!(forms(stop(json!({})), "the").is_empty());
    }

    #[test]
    fn words_can_be_taken_apart() {
        let c = field(json!({"contexts": [{"name": "a", "type": "category"}, {"name": "g", "type": "geo"}]}));
        let v =
            json!({"input": ["Big one", "x"], "weight": 5, "contexts": {"a": ["p", 7], "g": [10.0, 50.0]}});
        let l = c.read("s", &v).unwrap();
        let words = c.words("s", &l[0], &[(0, "q".into())]).unwrap();
        let got: Vec<_> = words.iter().map(|w| parts(w, true).unwrap()).collect();
        assert_eq!(got[0], ("7", "big\u{1f}one", 5, "Big one"));
        assert_eq!(got.iter().map(|p| p.0).collect::<Vec<_>>(), ["7", "p", "q", "u0zh7w"]);
        assert_eq!(parts(&c.words("s", &l[1], &[]).unwrap()[0], true).unwrap(), ("7", "x", 5, "x"));
        assert!(c.words("s", &c.read("s", &json!("x")).unwrap()[0], &[]).is_err());
        let plain = field(json!({"max_input_length": 5}));
        let l = plain.read("s", &json!(["abcd😀fgh", {"input": "z", "weight": 0}, "z"])).unwrap();
        assert_eq!(parts(&plain.words("s", &l[0], &[]).unwrap()[0], false).unwrap().3, "abcd😀");
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].weight, 1);
    }

    #[test]
    fn precisions() {
        for (v, n) in [(json!(4), 4), (json!("5km"), 5), (json!("4"), 9), (json!(null), 6)] {
            assert_eq!(precision(Some(&v)).unwrap(), n, "{v}");
        }
    }
}
