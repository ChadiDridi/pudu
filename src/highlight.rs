//! Shows where a query matched: `highlight` of a search. What is found, and which pieces of a text are
//! chosen, is what the `unified` highlighter of Elasticsearch and Apache Lucene gives.

use std::cell::OnceCell;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};
use tantivy::query::Query;
use tantivy::schema::Field;
use tantivy::Term;

use crate::analysis::{units, END};
use crate::error::EsError;
use crate::mapping::{FieldType, Mapping};
use crate::query::marks::{Mark, Shown, Word, Words};
use crate::storage::{glob, Fields};

mod breaks;

/// What stands between the values of a list.
const BETWEEN: char = '\0';

/// How a field is highlighted.
#[derive(Clone, Debug)]
pub struct Options {
    pub pre: String,
    pub post: String,
    pub size: i64,
    pub count: i64,
    by_score: bool,
    /// Whether only what was looked for in the field itself is shown.
    require: bool,
    /// How much is shown of a field without a match.
    no_match: i64,
    limit: Option<usize>,
    /// Shows the words only, not the sentences they are in.
    words: bool,
    html: bool,
    kind: String,
    pub query: Option<Value>,
    matched: Vec<String>,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            pre: "<em>".into(),
            post: "</em>".into(),
            size: 100,
            count: 5,
            by_score: false,
            require: true,
            no_match: 0,
            limit: None,
            words: false,
            html: false,
            kind: "unified".into(),
            query: None,
            matched: vec![],
        }
    }
}

/// `highlight` of a request.
#[derive(Clone, Debug)]
pub struct Highlight {
    /// The options for fields of which none is asked for.
    pub all: Options,
    pub fields: Vec<(String, Options)>,
}

/// What the parser of Elasticsearch calls a value.
fn token(v: &Value) -> &'static str {
    match v {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

fn wrong(m: String) -> anyhow::Error {
    EsError::bad("x_content_parse_exception", m).into()
}

impl Options {
    /// Reads an option, `of` a field or of all. False if there is no such option.
    fn read(&mut self, of: &str, k: &str, v: &Value) -> Result<bool> {
        let unread = || wrong(format!("[{of}] failed to parse field [{k}]"));
        let other = || wrong(format!("[{of}] {k} doesn't support values of type: {}", token(v)));
        let number = |least: i64| match v {
            Value::Number(n) => {
                let n = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(i64::MAX);
                if n < least || i32::try_from(n).is_err() {
                    Err(unread())
                } else {
                    Ok(n)
                }
            }
            Value::String(s) => match s.trim().parse::<f64>() {
                Ok(f) if f as i64 >= least && f.abs() <= f64::from(i32::MAX) => Ok(f as i64),
                _ => Err(unread()),
            },
            _ => Err(other()),
        };
        let string = || v.as_str().map(str::to_string).ok_or_else(other);
        let tag = || -> Result<Option<String>> {
            let l = match v {
                Value::Array(l) => l.iter().collect(),
                Value::Null | Value::Object(_) => return Err(other()),
                v => vec![v],
            };
            if l.iter().any(|v| v.is_object() || v.is_array() || v.is_null()) {
                return Err(unread());
            }
            Ok(l.first().map(|v| v.as_str().map_or_else(|| v.to_string(), str::to_string)))
        };
        let least = i64::from(i32::MIN);
        match k {
            "fragment_size" => self.size = number(least)?,
            "number_of_fragments" => self.count = number(least)?,
            "no_match_size" => self.no_match = number(least)?,
            "max_analyzed_offset" => self.limit = Some(number(1)? as usize),
            "boundary_max_scan" | "phrase_limit" => drop(number(least)?),
            "fragment_offset" if of != "highlight" => drop(number(least)?),
            "require_field_match" | "force_source" | "highlight_filter" => {
                let b = match v {
                    Value::Bool(b) => *b,
                    Value::String(s) if s == "true" || s == "false" => s == "true",
                    Value::String(_) => return Err(unread()),
                    _ => return Err(other()),
                };
                if k == "require_field_match" {
                    self.require = b;
                }
            }
            "order" => self.by_score = string()?.eq_ignore_ascii_case("score"),
            "type" => self.kind = string()?,
            "fragmenter" | "boundary_chars" | "boundary_scanner_locale" => drop(string()?),
            "boundary_scanner" => match &*string()?.to_lowercase() {
                "sentence" => self.words = false,
                "word" => self.words = true,
                // Only for the other highlighter with vectors.
                "chars" if self.kind == "fvh" => {}
                "chars" => {
                    let m = "Invalid boundary scanner type: chars";
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                _ => return Err(unread()),
            },
            "tags_schema" => match &*string()? {
                "default" => (self.pre, self.post) = ("<em>".into(), "</em>".into()),
                "styled" => (self.pre, self.post) = ("<em class=\"hlt1\">".into(), "</em>".into()),
                _ => return Err(unread()),
            },
            "encoder" => {
                let html = string()? == "html";
                // For a field it says nothing.
                if of == "highlight" {
                    self.html = html;
                }
            }
            "pre_tags" | "post_tags" => {
                let Some(t) = tag()? else {
                    return Err(EsError::parsing("pre_tags or post_tags must not be empty").into());
                };
                *(if k == "pre_tags" { &mut self.pre } else { &mut self.post }) = t;
            }
            "highlight_query" => match v {
                Value::Object(_) => self.query = Some(v.clone()),
                _ => return Err(other()),
            },
            "options" if v.is_object() => {}
            "options" => return Err(other()),
            "matched_fields" if of != "highlight" => {
                let l = match v {
                    Value::Array(l) => l.iter().map(|v| v.as_str().map(str::to_string)).collect(),
                    Value::String(s) => Some(vec![s.clone()]),
                    _ => return Err(other()),
                };
                match l {
                    Some(l) => self.matched = l,
                    None => return Err(unread()),
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn read_all<'a>(&mut self, of: &str, l: impl Iterator<Item = (&'a String, &'a Value)>) -> Result<()> {
        let (mut pre, mut post) = (false, false);
        for (k, v) in l {
            if !self.read(of, k, v)? {
                return Err(wrong(format!("[{of}] unknown field [{k}]")));
            }
            pre |= k == "pre_tags";
            post |= k == "post_tags";
        }
        if pre && !post {
            return Err(EsError::parsing("pre_tags are set but post_tags are not set").into());
        }
        Ok(())
    }
}

impl Highlight {
    pub fn parse(v: &Value) -> Result<Highlight> {
        let Some(o) = v.as_object() else {
            return Err(EsError::parsing(format!("Unknown key for a {} in [highlight].", token(v))).into());
        };
        let mut all = Options::default();
        all.read_all("highlight", o.iter().filter(|(k, _)| *k != "fields"))?;
        let mut fields = Vec::new();
        let mut one = |name: &String, v: &Value| {
            let Some(o) = v.as_object() else {
                return Err(wrong(format!("[highlight_field] Expected START_OBJECT but was: {}", token(v))));
            };
            let mut own = all.clone();
            own.read_all("highlight_field", o.iter())?;
            fields.push((name.clone(), own));
            Ok(())
        };
        match o.get("fields") {
            None => {}
            Some(Value::Object(o)) => o.iter().try_for_each(|(k, v)| one(k, v))?,
            Some(Value::Array(l)) => {
                for v in l {
                    let mut entries = v.as_object().into_iter().flatten();
                    match (entries.next(), entries.next()) {
                        (Some((k, v)), None) => one(k, v)?,
                        _ => return Err(wrong(
                            "[fields] can be a single object with any number of fields or an array where \
                                 each entry is an object with a single field"
                                .into(),
                        )),
                    }
                }
            }
            Some(v) => {
                return Err(wrong(format!("[highlight] fields doesn't support values of type: {}", token(v))))
            }
        }
        Ok(Highlight { all, fields })
    }
}

/// A document of which something is shown.
pub struct Page<'a> {
    pub index: &'a str,
    /// Its number in the index, for messages.
    pub doc: u32,
    pub fields: &'a Fields,
    pub mapping: &'a Mapping,
    /// How long the texts of a field can be at most.
    pub limit: usize,
    /// What the fields that were asked for have in this document.
    pub values: Map<String, Value>,
    /// Whether a part of a query matches the document.
    pub holds: &'a dyn Fn(&dyn Query) -> bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Text,
    Keyword,
    Other,
}

impl Page<'_> {
    /// What kind of field it is, and whether it is among those that a pattern stands for.
    fn kind(&self, name: &str) -> Option<(Kind, bool)> {
        let name = self.mapping.real(name);
        let ty = self.mapping.type_name(name);
        Some(match self.mapping.fields.get(name) {
            Some(FieldType::Text { .. }) => (Kind::Text, ty != "search_as_you_type"),
            Some(FieldType::Keyword { .. }) if ty == "keyword" => (Kind::Keyword, true),
            Some(_) => (Kind::Other, false),
            None => {
                let parent = name.strip_suffix(".keyword").and_then(|p| self.mapping.fields.get(p));
                matches!(parent, Some(FieldType::Text { keyword: Some(_) }))
                    .then_some((Kind::Keyword, true))?
            }
        })
    }

    /// What is shown of the document, by field. `queries` has the one for each field that was asked for.
    pub fn show(&self, h: &Highlight, queries: &[&dyn Query]) -> Result<Map<String, Value>> {
        let mut out = BTreeMap::new();
        for ((pattern, o), q) in h.fields.iter().zip(queries) {
            if !matches!(&*o.kind, "unified" | "plain" | "fvh") {
                let m = format!("unknown highlighter type [{}] for the field [{pattern}]", o.kind);
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            let several = pattern.contains('*');
            for (name, l) in self.values.iter().filter(|(name, _)| glob(pattern, name)) {
                let Some((kind, usual)) = self.kind(name) else { continue };
                if several && !usual {
                    continue;
                }
                if o.kind == "fvh"
                    && self.mapping.definition(self.mapping.real(name))["term_vector"]
                        != "with_positions_offsets"
                {
                    if several {
                        continue;
                    }
                    let m = format!(
                        "the field [{name}] should be indexed with term vector with position offsets to be used \
                         with fast vector highlighter"
                    );
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                let l = self.pieces(name, kind, o, *q, l)?;
                if !l.is_empty() {
                    out.insert(name.clone(), json!(l));
                }
            }
        }
        Ok(out.into_iter().collect())
    }

    fn pieces(&self, name: &str, kind: Kind, o: &Options, q: &dyn Query, l: &Value) -> Result<Vec<String>> {
        let mut text = String::new();
        for (i, v) in l.as_array().into_iter().flatten().enumerate() {
            if i > 0 {
                text.push(BETWEEN);
            }
            match v {
                Value::String(s) => text.push_str(s),
                v => text.push_str(&v.to_string()),
            }
        }
        let own = [name.to_string()];
        let names = if o.matched.is_empty() || o.kind == "plain" { &own[..] } else { &o.matched };
        if !o.require && !o.matched.is_empty() && o.kind == "unified" {
            let m = "Matched fields are not supported when [require_field_match] is set to [false]";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        if text.len() > self.limit && o.limit.is_none_or(|n| n > self.limit) {
            let n = units(&text);
            if n > self.limit {
                let m = format!(
                    "The length [{n}] of field [{name}] in doc[{}]/index[{}] exceeds the \
                     [index.highlight.max_analyzed_offset] limit [{limit}]. To avoid this error, set the query \
                     parameter [max_analyzed_offset] to a value less than index setting [{limit}] and this will \
                     tolerate long field values by truncating them.",
                    self.doc,
                    self.index,
                    limit = self.limit
                );
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        let mut marks = Vec::new();
        let apart = !o.require || o.kind == "plain" || crate::query::marks::looks_into_objects(q);
        if kind != Kind::Other {
            for name in names {
                self.marks(name, (o, apart), q, &text, &mut marks);
            }
        }
        marks.sort_by_key(|m| (m.start, m.end, m.word));
        let mut times = HashMap::new();
        if apart {
            let mut known = HashSet::new();
            marks.retain(|m| known.insert((m.start, m.end, m.what.clone(), m.word)));
            marks.iter().for_each(|m| *times.entry(m.what.clone()).or_default() += 1.0);
        }
        if let Some(n) = o.limit {
            let end = most(&text, n);
            marks.retain(|m| m.start <= end);
        }
        if marks.is_empty() {
            return Ok(start_of(&text, o).into_iter().collect());
        }
        Ok(cut(&text, &marks, o, &times))
    }

    /// Adds what the query found in the texts, taken as those of the field `name`.
    /// `apart` if each word is looked for by itself.
    fn marks(
        &self,
        name: &str,
        (o, apart): (&Options, bool),
        q: &dyn Query,
        text: &str,
        out: &mut Vec<Mark>,
    ) {
        let path = self.mapping.real(name);
        let Some((kind, _)) = self.kind(path) else { return };
        let mut words = Vec::new();
        let field: Field;
        if kind == Kind::Text {
            field = self.fields.text;
            let Ok(a) = self.mapping.analyzer_of(path) else { return };
            let (mut from, mut at) = (0, -1i64);
            for value in text.split(BETWEEN) {
                let end = o.limit.map_or(value.len(), |n| most(value, n));
                a.each(value, |t| {
                    at += i64::from(t.inc);
                    if t.kind != END && t.start <= end {
                        let (start, end) = (from + t.start, from + t.end);
                        words.push(Word { text: t.text.clone(), at: at.max(0) as u32, start, end });
                    }
                });
                at += i64::from(a.gap);
                from += value.len() + BETWEEN.len_utf8();
            }
        } else {
            field = self.fields.keyword;
            let mut from = 0;
            for (at, value) in (0..).zip(text.split(BETWEEN)) {
                words.push(Word { text: value.into(), at, start: from, end: from + value.len() });
                from += value.len() + BETWEEN.len_utf8();
            }
        }
        let mut base = Term::from_field_json_path(field, path, true);
        base.append_type_and_str("");
        let shown = Shown {
            path,
            base: base.serialized_value_bytes().to_vec(),
            any: !o.require,
            // As Elasticsearch does where it cannot ask the query itself.
            apart,
            words: Words::new(words),
            holds: self.holds,
        };
        shown.find(q, true, out);
    }
}

/// The place `n` units of Java after another one, as an offset in bytes. In the middle of a character that is
/// one more than where the character starts.
fn onward(text: &str, from: usize, n: usize) -> usize {
    let mut left = n;
    for (i, c) in text[from..].char_indices() {
        if left < c.len_utf16() {
            return from + i + left;
        }
        left -= c.len_utf16();
    }
    text.len()
}

/// The last place that is no more than `n` units away from the start.
fn most(text: &str, n: usize) -> usize {
    let mut at = 0;
    let here = text.char_indices().take_while(|(_, c)| {
        at += c.len_utf16();
        at - c.len_utf16() <= n
    });
    here.last().map_or(0, |(i, _)| i)
}

/// The place `n` units before another one, if there are as many.
fn back(text: &str, from: usize, n: usize) -> Option<usize> {
    let mut left = n;
    for (i, c) in text[..from].char_indices().rev() {
        if left == 0 {
            return Some(i + c.len_utf8());
        }
        if left < c.len_utf16() {
            return Some(i + 1);
        }
        left -= c.len_utf16();
    }
    (left == 0).then_some(0)
}

/// The last break before a place.
fn before(l: &[usize], at: usize) -> usize {
    l[..l.partition_point(|b| *b < at)].last().copied().unwrap_or(0)
}

/// The first break after a place.
fn after(l: &[usize], at: usize) -> usize {
    l.get(l.partition_point(|b| *b <= at)).or(l.last()).copied().unwrap_or(0)
}

/// The middle of a mark, around which there should be something to see.
fn middle(text: &str, m: &Mark) -> usize {
    onward(text, m.start, (units(&text[m.start..m.end]) / 2).max(1))
}

/// One value, from which pieces are cut.
struct Cutter<'a> {
    text: &'a str,
    sentences: OnceCell<Vec<usize>>,
    words: OnceCell<Vec<usize>>,
    /// The sentences that the last piece was cut from, and where it ended.
    window: (usize, usize),
    end: usize,
}

impl Cutter<'_> {
    fn new(text: &str) -> Cutter<'_> {
        Cutter { text, sentences: OnceCell::new(), words: OnceCell::new(), window: (0, 0), end: 0 }
    }

    fn words(&self) -> &[usize] {
        self.words.get_or_init(|| breaks::words(self.text))
    }

    /// The piece that starts before a place and ends after another one, as sentences of up to `size` or a part
    /// of one.
    fn piece(&mut self, (at, past): (usize, usize), size: usize, words: bool) -> (usize, usize) {
        let text = self.text;
        if words {
            return (before(self.words(), at), after(self.words(), past));
        }
        let sentences = self.sentences.get_or_init(|| breaks::sentences(text));
        let (mut from, mut to);
        if at > self.window.0 && at < self.window.1 {
            // Another one in a sentence that was too long for the last piece.
            (from, to) = (self.end, self.window.1);
        } else {
            (from, to) = (before(sentences, at), after(sentences, past));
            if size > 0 {
                let most = onward(text, from, size);
                while to < most {
                    let more = after(sentences, to);
                    if more > most || more == to {
                        break;
                    }
                    to = more;
                }
            }
            self.window = (from, to);
        }
        if size > 0 && onward(text, from, size) < to {
            let here = if text.is_char_boundary(at) { (at, size) } else { (at - 1, size - 1) };
            if let Some(b) = back(text, here.0, here.1).filter(|b| *b > from) {
                from = from.max(before(self.words(), b));
            }
            let least = at.max(onward(text, from, size));
            if least < self.window.1 {
                to = after(self.words(), least);
            }
        }
        self.end = to;
        (from, to)
    }
}

struct Piece {
    start: usize,
    end: usize,
    marks: Vec<usize>,
    score: f32,
}

/// The pieces of a text that show the marks best. `times` says how often something is in the text, where it
/// counts more to have what is there less.
fn cut(text: &str, marks: &[Mark], o: &Options, times: &HashMap<Arc<str>, f64>) -> Vec<String> {
    let whole = o.count == 0;
    let size = match o.size {
        -1 => 100,
        n => n.max(0) as usize,
    };
    let count = if o.count < 0 { 5 } else { o.count as usize };
    let mut pieces: Vec<Piece> = Vec::new();
    let mut value = (0, text.find(BETWEEN).unwrap_or(text.len()));
    let mut cutter = Cutter::new(&text[value.0..value.1]);
    for (i, m) in marks.iter().enumerate().take_while(|(_, m)| m.start < text.len()) {
        let last = pieces.last().map_or(0, |p| p.end);
        if pieces.is_empty() || m.start >= last {
            // An empty value can have a mark, which is all of it.
            let at = if m.start == m.end { m.start } else { middle(text, m) };
            while value.1 < text.len() && at > value.1 {
                let from = value.1 + BETWEEN.len_utf8();
                value = (from, text[from..].find(BETWEEN).map_or(text.len(), |i| from + i));
                cutter = Cutter::new(&text[value.0..value.1]);
            }
            let (start, end) = match whole || m.start == m.end {
                true => value,
                false => {
                    let past = onward(text, m.start, units(&text[m.start..m.end]) / 2).max(value.0);
                    let (from, to) = cutter.piece((at - value.0, past - value.0), size, o.words);
                    (value.0 + from, value.0 + to)
                }
            };
            let (start, end) = (start.max(last).min(m.start), end.max(m.end));
            pieces.push(Piece { start, end, marks: vec![], score: 0.0 });
        }
        pieces.last_mut().expect("there is one").marks.push(i);
    }
    let more = !whole && pieces.len() > count;
    if more || o.by_score {
        score(text, marks, &mut pieces, times);
    }
    let best = |a: &Piece, b: &Piece| b.score.partial_cmp(&a.score).unwrap_or(Ordering::Equal);
    if more {
        pieces.sort_by(|a, b| best(a, b).then(b.start.cmp(&a.start)));
        pieces.truncate(count);
        pieces.sort_by_key(|p| p.start);
    }
    if o.by_score {
        pieces.sort_by(best);
    }
    pieces.iter().map(|p| written(text, p, marks, o)).collect()
}

/// How well pieces show what was looked for, as Lucene's `PassageScorer` has it: those with several
/// different things, short ones, and those near the start of the text.
fn score(text: &str, marks: &[Mark], pieces: &mut [Piece], times: &HashMap<Arc<str>, f64>) {
    const K1: f32 = 1.2;
    const B: f32 = 0.75;
    const PIVOT: f32 = 87.0;
    let docs = 1.0 + units(text) as f32 / PIVOT;
    let (mut byte, mut unit) = (0, 0);
    for p in pieces {
        unit += units(&text[byte..p.start]);
        byte = p.start;
        let len = units(&text[p.start..p.end.max(p.start)]) as f32;
        let mut found: Vec<(&Mark, f32)> = Vec::new();
        for m in p.marks.iter().map(|i| &marks[*i]) {
            match found.iter_mut().find(|f| f.0.what == m.what) {
                Some(f) => f.1 += 1.0,
                None => found.push((m, 1.0)),
            }
        }
        let norm = K1 * ((1.0 - B) + B * (len / PIVOT));
        let mut sum = 0.0;
        for (m, n) in found {
            let odds = 1.0 + (f64::from(docs) + 0.5) / (times.get(&m.what).copied().unwrap_or(1.0) + 0.5);
            sum += n / (n + norm) * ((K1 + 1.0) * odds.ln() as f32);
        }
        p.score = sum * (1.0 + 1.0 / f64::from(PIVOT + unit as f32).ln() as f32);
    }
}

fn put(out: &mut String, s: &str, html: bool) {
    if !html {
        return out.push_str(s);
    }
    for c in s.chars() {
        match c {
            '"' => out.push_str("&quot;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\'' => out.push_str("&#x27;"),
            '/' => out.push_str("&#x2F;"),
            c => out.push(c),
        }
    }
}

/// Without the white space around it, as Java sees that. Whole values stay as they are.
fn trimmed(s: &str, o: &Options) -> String {
    if o.count == 0 {
        s.into()
    } else {
        s.trim_matches(|c| c <= ' ').into()
    }
}

fn written(text: &str, p: &Piece, marks: &[Mark], o: &Options) -> String {
    let (mut out, mut at) = (String::new(), p.start);
    let mut l = p.marks.iter().map(|i| &marks[*i]).peekable();
    while let Some(m) = l.next() {
        // Those that overlap are shown as one, but not beyond the piece, which has all of the first one.
        let mut end = m.end;
        while let Some(m) = l.next_if(|m| m.start < end) {
            end = end.max(m.end);
        }
        let end = end.min(p.end);
        put(&mut out, &text[at..m.start], o.html);
        out.push_str(&o.pre);
        put(&mut out, &text[m.start..end], o.html);
        out.push_str(&o.post);
        at = end;
    }
    put(&mut out, &text[at.min(p.end)..p.end], o.html);
    trimmed(&out, o)
}

/// How a text without any mark starts, if that is wanted.
fn start_of(text: &str, o: &Options) -> Option<String> {
    let n = usize::try_from(o.no_match).ok().filter(|n| *n > 0)?;
    let value = text.split(BETWEEN).find(|v| !v.is_empty())?;
    let least = onward(value, 0, n);
    let end = if least < value.len() { after(&breaks::words(value), least) } else { value.len() };
    let mut out = String::new();
    put(&mut out, &value[..end], o.html);
    Some(trimmed(&out, o))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mark(text: &str, what: &str) -> Vec<Mark> {
        let one =
            |(start, s): (usize, &str)| Mark { start, end: start + s.len(), what: what.into(), word: start };
        text.match_indices(what).map(one).collect()
    }

    /// The pieces with all of some words marked.
    fn shown(text: &str, words: &[&str], o: &Options) -> Vec<String> {
        let mut marks: Vec<Mark> = words.iter().flat_map(|w| mark(text, w)).collect();
        marks.sort_by_key(|m| (m.start, m.end));
        cut(text, &marks, o, &HashMap::new())
    }

    // What is expected here is what Elasticsearch 8.17 answers.
    #[test]
    fn pieces() {
        let text = "Beta one two. Beta six ten. Alfa one two.";
        let o = Options { size: 0, ..Options::default() };
        assert_eq!(shown(text, &["six"], &o), ["Beta <em>six</em> ten."]);
        assert_eq!(
            shown(text, &["one", "six"], &Options { count: 1, ..o.clone() }),
            ["Beta <em>one</em> two."]
        );
        let by_score = Options { by_score: true, ..o.clone() };
        assert_eq!(
            shown(text, &["Beta", "Alfa", "one"], &by_score),
            ["<em>Beta</em> <em>one</em> two.", "<em>Alfa</em> <em>one</em> two.", "<em>Beta</em> six ten."]
        );
        // Sentences are put together while they fit.
        assert_eq!(shown(text, &["six"], &Options::default()), ["Beta <em>six</em> ten. Alfa one two."]);
        let small = Options { size: 5, ..o.clone() };
        assert_eq!(shown(text, &["six"], &small), ["Beta <em>six</em>"]);
        // A mark ends with its piece, which has all of the first one.
        let text = "wi john.doe@example.com york jumping york wi timeout";
        let long = [("wi john.doe@example.com york jumping", 0), ("jumping york wi", 29)];
        let marks = long.map(|(s, start)| Mark { start, end: start + s.len(), what: s.into(), word: start });
        let words = Options { words: true, ..o.clone() };
        let l = cut(text, &marks, &words, &HashMap::new());
        assert_eq!(l, ["<em>wi john.doe@example.com york jumping</em>"]);
        // Whole values are left as they are.
        let whole = Options { count: 0, ..Options::default() };
        assert_eq!(shown(" a b \0b\0 c", &["b"], &whole), [" a <em>b</em> ", "<em>b</em>"]);
        let html = Options { html: true, ..whole };
        assert_eq!(shown("<b> & 'c'/", &["c"], &html), ["&lt;b&gt; &amp; &#x27;<em>c</em>&#x27;&#x2F;"]);
    }

    #[test]
    fn breaks_of_java() {
        let words = |s: &str| {
            let l = breaks::words(s);
            l.windows(2).map(|w| s[w[0]..w[1]].to_string()).collect::<Vec<_>>()
        };
        assert_eq!(
            words("O'Neil's e.g. 3.14, wi-fi"),
            ["O'Neil's", " ", "e.g", ".", " ", "3.14", ",", " ", "wi-fi"]
        );
        let sentences = |s: &str| {
            let l = breaks::sentences(s);
            l.windows(2).map(|w| s[w[0]..w[1]].to_string()).collect::<Vec<_>>()
        };
        assert_eq!(
            sentences("One two. Three? four! \"Five.\" Six"),
            ["One two. ", "Three? ", "four! ", "\"Five.\" ", "Six"]
        );
        assert_eq!(sentences("One e.g. two.\nThree"), ["One e.g. two.\n", "Three"]);
    }

    /// Any text with any marks gives pieces of the text.
    #[test]
    fn whatever_comes() {
        const PARTS: [&str; 24] = [
            "a", "B", "é", "👍", "東", "京", " ", " ", " ", ".", "?", "\n", "\0", "\0", "\"", "(", ")",
            "\u{85}", "\u{2029}", "ß", "'", "-", "3", "\u{301}",
        ];
        let mut seed = 1u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        for _ in 0..40_000 {
            let text: String = (0..next(40)).map(|_| PARTS[next(PARTS.len())]).collect();
            let mut places: Vec<usize> = text.char_indices().map(|c| c.0).collect();
            places.push(text.len());
            let mut marks = Vec::new();
            for word in 0..next(6) {
                let (a, b) = (places[next(places.len())], places[next(places.len())]);
                marks.push(Mark {
                    start: a.min(b),
                    end: a.max(b),
                    what: format!("{}", next(3)).into(),
                    word,
                });
            }
            marks.sort_by_key(|m| (m.start, m.end));
            let o = Options {
                pre: "<".into(),
                post: ">".into(),
                size: [-1, 0, 1, 2, 5, 10, 100][next(7)],
                count: [-1, 0, 1, 2, 10][next(5)],
                by_score: next(2) == 0,
                words: next(3) == 0,
                ..Options::default()
            };
            let l = cut(&text, &marks, &o, &HashMap::new());
            assert!(o.count < 1 || l.len() <= o.count as usize);
            for piece in l {
                let bare: String = piece.chars().filter(|c| !matches!(c, '<' | '>')).collect();
                assert!(text.contains(&bare), "{piece:?} is not in {text:?}");
                assert_eq!(piece.matches('<').count(), piece.matches('>').count(), "{piece:?}");
            }
            for n in [0, 1, 3, 50] {
                start_of(&text, &Options { no_match: n, ..o.clone() });
            }
        }
    }
}
