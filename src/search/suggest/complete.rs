//! The suggester `completion`: documents with an input that starts with what somebody has written so far.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tantivy::postings::TermInfo;
use tantivy::schema::IndexRecordOption;
use tantivy::{DocAddress, DocSet, InvertedIndexReader, Term, TERMINATED};

use super::{flag, int, wrong, Common};
use crate::analysis::regexp::{self, Regexp};
use crate::complete::{cell, parts, Complete, CONTEXT, NEXT, PART};
use crate::error::{token, EsError};
use crate::fields::text;
use crate::geo;
use crate::halt;
use crate::mapping::{FieldType, Target};
use crate::query::{self, Ctx, Edits};
use crate::search::{Hit, Place};

/// How many words are compared at once.
const MOST_AT_ONCE: usize = 20_000;
/// So many words that do not match, before those that cannot match either are jumped over.
const IDLE: usize = 8;

/// What a search asks for.
pub struct Completion {
    own: Own,
    fuzzy: Option<Fuzzy>,
    flags: u8,
    contexts: Option<Map<String, Value>>,
    /// Whether each input is shown only once.
    once: bool,
}

/// What to look for, if it is not the text for all suggesters.
enum Own {
    Nothing,
    Start(String),
    Regexp(String),
}

#[derive(Clone, Copy)]
struct Fuzzy {
    most: usize,
    /// How long a text has to be to have mistakes, and how much of it has none.
    least: usize,
    exact: usize,
    swaps: bool,
    /// Whether characters are compared, and not bytes.
    wide: bool,
}

/// A document, the input that was found, and the contexts it was found in.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Done {
    pub hit: Hit,
    pub text: String,
    pub contexts: BTreeMap<String, Vec<String>>,
}

fn unreadable<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("x_content_parse_exception", m).into())
}

/// The error for a value that an option cannot have.
fn field<T>(of: &str, k: &str, r: Result<T>) -> Result<T> {
    r.or_else(|_| unreadable(format!("[{of}] failed to parse field [{k}]")))
}

fn unknown<T>(of: &str, k: &str) -> Result<T> {
    unreadable(format!("[{of}] unknown field [{k}]"))
}

/// A number that is not less than this.
fn from(least: i64, v: &Value) -> Result<usize> {
    match int(v)? {
        n if n >= least => Ok(n as usize),
        n => wrong(format!("{n} is too small")),
    }
}

impl Fuzzy {
    const USUAL: Fuzzy = Fuzzy { most: 1, least: 3, exact: 1, swaps: true, wide: false };

    fn parse(o: &Map<String, Value>) -> Result<Fuzzy> {
        let mut f = Fuzzy::USUAL;
        for (k, v) in o {
            let name = &**k;
            match name {
                // How long the text is does not count, so this takes one of a usual length.
                "fuzziness" => f.most = field("fuzzy", name, Edits::parse(v))?.of("usual").into(),
                "min_length" => f.least = field("fuzzy", name, from(0, v))?,
                "prefix_length" => f.exact = field("fuzzy", name, from(0, v))?,
                "transpositions" => f.swaps = field("fuzzy", name, flag(v))?,
                "unicode_aware" => f.wide = field("fuzzy", name, flag(v))?,
                "max_determinized_states" => field("fuzzy", name, from(0, v)).map(|_| ())?,
                _ => return unknown("fuzzy", name),
            }
        }
        Ok(f)
    }
}

/// The flags of a regular expression.
fn flags_of(o: &Map<String, Value>) -> Result<u8> {
    let mut flags = regexp::ALL;
    for (k, v) in o {
        match &**k {
            "flags" => match v {
                Value::Number(n) => match n.as_u64().and_then(|n| u8::try_from(n).ok()) {
                    Some(n) => flags = n,
                    None => return wrong("Illegal syntax flag"),
                },
                v => flags = field("regex", k, query::flags(&text(v)))?,
            },
            "flags_value" => flags = field("regex", k, from(0, v))?.try_into().unwrap_or(regexp::ALL),
            "max_determinized_states" => field("regex", k, from(0, v)).map(|_| ())?,
            _ => return unknown("regex", k),
        }
    }
    Ok(flags)
}

impl Completion {
    pub(super) fn parse(
        o: &Map<String, Value>,
        c: &mut Common,
        start: Option<String>,
        regex: Option<String>,
    ) -> Result<Completion> {
        let own = match (start, regex) {
            (Some(s), _) => Own::Start(s),
            (None, Some(s)) => Own::Regexp(s),
            _ => Own::Nothing,
        };
        let mut x = Completion { own, fuzzy: None, flags: regexp::ALL, contexts: None, once: false };
        for (k, v) in o {
            let other =
                || unreadable(format!("[completion] {k} doesn't support values of type: {}", token(v)));
            match (&**k, v) {
                ("size", v) => c.size = Some(field("completion", k, from(1, v))?),
                ("shard_size", v) => match field("completion", k, int(v))? {
                    n if n > 0 => c.each = Some(n as usize),
                    n => return wrong(format!("ShardSize must be positive but was: {n}")),
                },
                ("skip_duplicates", v) => x.once = field("completion", k, flag(v))?,
                ("fuzzy", Value::Bool(b)) => x.fuzzy = b.then_some(Fuzzy::USUAL),
                ("fuzzy", Value::Object(o)) => x.fuzzy = Some(Fuzzy::parse(o)?),
                ("regex", Value::Object(o)) => x.flags = flags_of(o)?,
                ("contexts" | "context", Value::Object(o)) => x.contexts = Some(o.clone()),
                ("fuzzy" | "regex" | "contexts" | "context", _) => return other(),
                (_, v) if c.take(k, v)? => {}
                _ => return unknown("completion", k),
            }
        }
        if x.fuzzy.is_some() && matches!(x.own, Own::Regexp(_)) {
            return wrong("can not use 'fuzzy' options with 'regex'");
        }
        Ok(x)
    }
}

/// A context that a search wants, by its number and its value or how that starts.
struct Wish {
    boost: u32,
    open: bool,
}

type Wishes = BTreeMap<String, Wish>;

impl Completion {
    fn wishes(&self, c: &Complete, name: &str) -> Result<Wishes> {
        let mut out = Wishes::new();
        match &self.contexts {
            Some(_) if c.contexts.is_empty() => {
                return wrong(format!("suggester [{name}] doesn't expect any context"));
            }
            _ if c.contexts.is_empty() => return Ok(out),
            _ => {}
        }
        for (k, v) in self.contexts.iter().flatten() {
            let Some(i) = c.contexts.iter().position(|x| x.name == *k) else { return wrong(c.unknown(k)) };
            for v in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice) {
                let l = match c.contexts[i].geo {
                    Some(n) => place(v, n as usize)?,
                    None => vec![category(v)?],
                };
                for (value, wish) in l {
                    if let Some(at) = value.encode_utf16().position(|c| c == CONTEXT as u16) {
                        return wrong(format!(
                            "Illegal value [{value}] UTF-16 codepoint [0x1d] at position {at} is a reserved character"
                        ));
                    }
                    out.insert(c.starts(i, &value, true), wish);
                }
            }
        }
        if out.is_empty() {
            return wrong("Missing mandatory contexts in context query");
        }
        Ok(out)
    }
}

fn category(v: &Value) -> Result<(String, Wish)> {
    let plain = |v: &Value| v.is_string() || v.is_number() || v.is_boolean();
    let bad = || unreadable("category context must be a string, number or boolean");
    let mut wish = Wish { boost: 1, open: false };
    let o = match v {
        Value::Object(o) => o,
        v if plain(v) => return Ok((text(v), wish)),
        _ => return unreadable("category context must be an object, string, number or boolean"),
    };
    let mut value = None;
    for (k, v) in o {
        match &**k {
            "context" if plain(v) => value = Some(text(v)),
            "boost" => match from(1, v) {
                Ok(n) => wish.boost = n as u32,
                Err(_) => return bad(),
            },
            "prefix" => match flag(v) {
                Ok(b) => wish.open = b,
                Err(_) => return bad(),
            },
            _ => return bad(),
        }
    }
    match value {
        Some(s) => Ok((s, wish)),
        None => wrong("category must not be null"),
    }
}

/// The length of a geohash, given as such or by how large its cell may be.
fn precision(v: &Value) -> Result<usize> {
    let n = match (v, text(v).parse::<i64>()) {
        (Value::Number(_), _) => int(v)?,
        (_, Ok(n)) => n,
        _ => match geo::length(v) {
            Some(m) => geo::levels(m).into(),
            None => return wrong("not a length"),
        },
    };
    match n {
        1..=12 => Ok(n as usize),
        _ => wrong(format!("Invalid geohash aggregation precision of {n}. Must be between 1 and 12.")),
    }
}

/// The cells of a place and around it, for a context whose geohashes have this length.
fn place(v: &Value, length: usize) -> Result<Vec<(String, Wish)>> {
    let bad = |m: String| anyhow::Error::from(EsError::bad("parse_exception", m));
    let (mut point, mut lat, mut lon) = (None, None, None);
    let (mut boost, mut most, mut around) = (1, 12, vec![]);
    match v {
        Value::String(s) => {
            let odd = s.chars().find(|c| !c.is_ascii() || geo::from_hash(&c.to_string()).is_none());
            if let Some(c) = odd {
                return Err(bad(format!("unsupported symbol [{c}] in geohash [{s}]")));
            }
            point = geo::from_hash(s.get(..12).unwrap_or(s)).map(|x| x.0);
        }
        Value::Object(o) => {
            let real = |k, v| field("geo", k, super::real(v)).map(Some);
            for (k, v) in o {
                match (&**k, v) {
                    ("context", Value::Object(_)) => {
                        point = Some(geo::read(v, true, false, false).map_err(bad)?);
                    }
                    ("context", v) => {
                        let m = format!("[geo] context doesn't support values of type: {}", token(v));
                        return unreadable(m);
                    }
                    ("lat", v) => lat = real(k, v)?,
                    ("lon", v) => lon = real(k, v)?,
                    ("boost", v) => boost = field("geo", k, from(1, v))? as u32,
                    ("precision", v) => most = field("geo", k, precision(v))?,
                    ("neighbours", v) => {
                        let l = v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice);
                        around = field("geo", k, l.iter().map(precision).collect())?;
                    }
                    _ => return unknown("geo", k),
                }
            }
        }
        _ => return Err(bad("geo context must be an object or string".into())),
    }
    let Some(p) = point.or(lat.zip(lon)) else { return wrong("geoPoint must not be null") };
    let own = cell(p, length.min(most) as u32);
    let mut all = vec![own.clone()];
    if around.is_empty() && own.len() == length {
        all.extend(geo::hashes_around(&own));
    }
    for n in around.into_iter().filter(|n| *n < own.len()) {
        all.push(own[..n].into());
        all.extend(geo::hashes_around(&own[..n]));
    }
    Ok(all.into_iter().map(|h| (Wish { boost, open: h.len() < length }, h)).map(|(w, h)| (h, w)).collect())
}

/// What an input has to start with.
enum How {
    Same(Vec<String>),
    /// Each of the texts, and how it is compared.
    Near(Vec<(String, Near)>),
    Like(Box<Regexp>),
}

/// A text that may have mistakes.
struct Near {
    units: Vec<u32>,
    f: Fuzzy,
}

/// The units of a text that are compared, and where each ends.
fn units(s: &str, wide: bool) -> impl Iterator<Item = (u32, usize)> + '_ {
    let chars = wide.then(|| s.char_indices().map(|(i, c)| (c as u32, i + c.len_utf8())));
    let bytes = (!wide).then(|| s.bytes().enumerate().map(|(i, b)| (b.into(), i + 1)));
    chars.into_iter().flatten().chain(bytes.into_iter().flatten())
}

impl Near {
    fn new(s: &str, f: Fuzzy) -> Near {
        let units: Vec<u32> = units(s, f.wide).map(|u| u.0).collect();
        let short = units.len() <= f.exact || units.len() < f.least;
        let f = if short { Fuzzy { most: 0, exact: units.len(), ..f } } else { f };
        Near { units, f }
    }

    /// What all inputs that match start with.
    fn start<'s>(&self, s: &'s str) -> &'s str {
        match self.f.exact {
            0 => "",
            n if self.f.wide => s.char_indices().nth(n).map_or(s, |c| &s[..c.0]),
            // Half a character is nothing that a text could be compared with.
            n => (0..=n).rev().find_map(|n| s.get(..n)).unwrap_or_default(),
        }
    }

    /// Where the shortest start of an input ends that is near enough. If there is none, no input that is the same up
    /// to the place given back has one.
    fn reach(&self, s: &str) -> Result<usize, usize> {
        let (exact, rest) = self.units.split_at(self.f.exact);
        let (mut l, mut at) = (units(s, self.f.wide), 0);
        for u in exact {
            match l.next() {
                Some((x, end)) if x == *u => at = end,
                Some((_, end)) => return Err(end),
                None => return Err(s.len() + 1),
            }
        }
        // How many mistakes it takes from here to each place in the rest: for the last two units and this one.
        let mut last: Vec<usize> = (0..=rest.len()).collect();
        let (mut older, mut before) = (vec![], None);
        if rest.len() <= self.f.most {
            return Ok(at);
        }
        for (n, (u, end)) in l.enumerate() {
            let mut row = Vec::with_capacity(last.len());
            row.push(n + 1);
            for (i, x) in rest.iter().enumerate() {
                let mut d = (last[i] + usize::from(*x != u)).min(last[i + 1] + 1).min(row[i] + 1);
                if self.f.swaps && i > 0 && before == Some(*x) && rest[i - 1] == u {
                    d = d.min(older[i - 1] + 1);
                }
                row.push(d);
            }
            if row[rest.len()] <= self.f.most {
                return Ok(end);
            }
            if row.iter().all(|d| *d > self.f.most) {
                return Err(end);
            }
            (older, last, before) = (last, row, Some(u));
        }
        Err(s.len() + 1)
    }
}

/// How much two texts have in common at their start. Lucene compares characters with bytes if characters count.
fn common(a: &str, b: &str, wide: bool) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(a, b)| a == b && (!wide || a.is_ascii())).count()
}

/// The score of an input, like Lucene makes it.
fn score(weight: u32, boost: f32) -> f32 {
    match (weight, boost) {
        (w, 0.0) => w as f32,
        (0, b) => b,
        (w, b) => w as f32 * b,
    }
}

/// Texts in the order of Java.
pub fn order(a: &str, b: &str) -> Ordering {
    match a.bytes().zip(b.bytes()).find(|(a, b)| a != b) {
        Some((x, y)) if x >= 0xee && y >= 0xee => a.encode_utf16().cmp(b.encode_utf16()),
        Some((x, y)) => x.cmp(&y),
        None => a.len().cmp(&b.len()),
    }
}

/// The first bytes that come after all that start like these.
fn after(mut key: Vec<u8>) -> Option<Vec<u8>> {
    while key.last() == Some(&u8::MAX) {
        key.pop();
    }
    *key.last_mut()? += 1;
    Some(key)
}

/// A word of the index that matches.
struct Match {
    score: f32,
    input: String,
    word: String,
    info: TermInfo,
}

impl Match {
    /// Those with the same score come in the order of what is compared, not of what is shown.
    fn order(&self, score: f32, word: &str) -> Ordering {
        score.total_cmp(&self.score).then_with(|| (*self.word).cmp(word))
    }
}

/// What is looked for in a field of one index.
struct Finder {
    how: How,
    wishes: Wishes,
    /// What the words start with that can match. None starts like another one.
    starts: Vec<String>,
}

impl Finder {
    fn new(how: How, wishes: Wishes) -> Finder {
        let own: Vec<&str> = match &how {
            How::Same(l) => l.iter().map(String::as_str).collect(),
            How::Near(l) => l.iter().map(|(s, n)| n.start(s)).collect(),
            How::Like(r) => vec![&r.prefix],
        };
        let mut all: Vec<String> = Vec::new();
        for (v, w) in &wishes {
            match w.open {
                true => all.push(v.clone()),
                // A gap at the start does not have to be asked for.
                false => {
                    all.extend(own.iter().flat_map(|s| ["", NEXT].map(|gap| format!("{v}{CONTEXT}{gap}{s}"))))
                }
            }
        }
        if wishes.is_empty() {
            all.extend(own.into_iter().map(String::from));
        }
        all.sort_unstable();
        let mut starts: Vec<String> = Vec::new();
        for s in all {
            if starts.last().is_none_or(|l| !s.starts_with(&**l)) {
                starts.push(s);
            }
        }
        Finder { how, wishes, starts }
    }

    /// How much an input counts by how it starts. If it does not match, no input that is the same up to the place
    /// given back does.
    fn start(&self, form: &str) -> Result<usize, usize> {
        match &self.how {
            How::Same(l) => match l.iter().any(|s| form.starts_with(&**s)) {
                true => Ok(0),
                false => Err(l.iter().map(|s| common(form, s, false)).max().unwrap_or(0) + 1),
            },
            How::Near(l) => {
                let (mut end, mut dead) = (None, 0);
                for (_, n) in l {
                    match n.reach(form) {
                        Ok(e) => end = Some(end.map_or(e, |x: usize| x.min(e))),
                        Err(e) => dead = dead.max(e),
                    }
                }
                let Some(end) = end else { return Err(dead) };
                Ok(l.iter().map(|(s, n)| common(&form[..end], s, n.f.wide)).max().unwrap_or(0))
            }
            How::Like(r) => r.begins(form).map(|()| 0),
        }
    }

    /// The same for a word of the index, with its context.
    fn judge(&self, word: &str) -> Result<f32, usize> {
        let (mut boost, mut from) = (0, 0);
        if !self.wishes.is_empty() {
            let Some(at) = word.find(CONTEXT) else { return Err(word.len()) };
            let fits = |(v, w): (&String, &Wish)| word[..at] == **v || w.open && word[..at].starts_with(&**v);
            if !self.wishes.iter().any(fits) {
                return Err(at + 1);
            }
            let near = self.wishes.iter().filter(|(v, _)| word[..at].starts_with(&***v));
            boost = near.max_by_key(|(v, _)| v.len()).map_or(0, |(_, w)| w.boost);
            from = at + 1;
        }
        let form = word[from..].split(PART).next().unwrap_or_default();
        let gap = || form.strip_prefix(NEXT).filter(|_| from > 0);
        let own = self.start(form).or_else(|end| match gap() {
            Some(form) => self.start(form).map_err(|e| end.max(e + 1)),
            None => Err(end),
        });
        own.map(|n| boost as f32 + n as f32).map_err(|end| from + end)
    }

    /// Calls something with each word that matches: without what all words of the field start with, its boost, and
    /// where its documents are.
    fn each(
        &self,
        index: &InvertedIndexReader,
        base: &[u8],
        mut found: impl FnMut(&str, f32, &TermInfo) -> Result<()>,
    ) -> Result<()> {
        let mut n = 0u32;
        for start in &self.starts {
            let start = [base, start.as_bytes()].concat();
            let mut from = Some(start.clone());
            while let Some(first) = from.take() {
                let mut l = index.terms().range().ge(&first).into_stream()?;
                let mut idle = 0;
                while l.advance() && l.key().starts_with(&start) {
                    n = n.wrapping_add(1);
                    if n.is_multiple_of(1024) {
                        halt::check()?;
                    }
                    let Ok(word) = std::str::from_utf8(&l.key()[base.len()..]) else { continue };
                    match self.judge(word) {
                        Ok(boost) => {
                            idle = 0;
                            found(word, boost, l.value())?;
                        }
                        Err(_) if idle < IDLE => idle += 1,
                        Err(end) => {
                            let end = (base.len() + end).min(l.key().len());
                            from = after(l.key()[..end].to_vec());
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// The best words that come after another one, and whether there are more.
    fn best(
        &self,
        index: &InvertedIndexReader,
        base: &[u8],
        last: Option<&Match>,
        most: usize,
    ) -> Result<(Vec<Match>, bool)> {
        let (mut l, mut more): (Vec<Match>, _) = (Vec::new(), false);
        let sort = |l: &mut Vec<Match>| l.sort_unstable_by(|a, b| a.order(b.score, &b.word));
        // Once there are enough, the last one of them tells what does not have to be kept.
        let mut worst = false;
        self.each(index, base, |word, boost, info| {
            let Some((_, _, weight, input)) = parts(word, !self.wishes.is_empty()) else { return Ok(()) };
            let score = score(weight, boost);
            if last.is_some_and(|m| m.order(score, word) != Ordering::Less) {
                return Ok(());
            }
            if worst && l[most - 1].order(score, word) == Ordering::Less {
                more = true;
                return Ok(());
            }
            l.push(Match { score, input: input.into(), word: word.into(), info: info.clone() });
            if l.len() >= 2 * most {
                sort(&mut l);
                l.truncate(most);
                (worst, more) = (true, true);
            }
            Ok(())
        })?;
        sort(&mut l);
        more |= l.len() > most;
        l.truncate(most);
        Ok((l, more))
    }
}

/// An option that was found in a segment.
struct Choice {
    score: f32,
    input: String,
    word: String,
    /// The place of its segment in the order they were written.
    rank: u32,
    segment: u32,
    doc: u32,
}

/// Looks in one place, which is `empty` if its documents are elsewhere.
pub(super) fn find(
    ctx: &Ctx<'_>,
    x: &Completion,
    (name, all): (&str, &str),
    each: usize,
    p: &Place,
    empty: bool,
) -> Result<Vec<Done>> {
    let m = ctx.mapping;
    let Target::Completion(path) = ctx.resolve(name) else {
        return match m.fields.contains_key(m.real(name)) || !matches!(ctx.resolve(name), Target::Unmapped) {
            true => wrong(format!("Field [{name}] is not a completion suggest field")),
            false => wrong(format!("no mapping found for field [{name}]")),
        };
    };
    let Some(c) = m.rules(&path).complete.clone().filter(|_| m.fields[&path] == FieldType::Completion) else {
        return wrong(format!("Field [{name}] is not a completion suggest field"));
    };
    let wishes = x.wishes(&c, name)?;
    let (own, is_regexp) = match &x.own {
        Own::Nothing => (all, false),
        Own::Start(s) => (&**s, false),
        Own::Regexp(s) => (&**s, true),
    };
    for (c, what) in [('\u{1e}', "HOLE character U+001E"), ('\u{1f}', "unit separator character U+001F")] {
        if own.contains(c) {
            return wrong(format!("Term text cannot contain {what}; this character is reserved"));
        }
    }
    let how = if is_regexp {
        How::Like(Box::new(Regexp::new(own, x.flags, false).or_else(|e| wrong(e.to_string()))?))
    } else {
        let forms = c.forms(&c.search, own)?;
        match x.fuzzy {
            Some(f) => {
                How::Near(forms.into_iter().map(|s| (Near::new(&s, f), s)).map(|(n, s)| (s, n)).collect())
            }
            None => How::Same(forms),
        }
    };
    let nothing =
        matches!(&how, How::Same(l) if l.is_empty()) || matches!(&how, How::Near(l) if l.is_empty());
    if empty || nothing || own.is_empty() {
        return Ok(vec![]);
    }
    let finder = Finder::new(how, wishes);
    let ranks = p.data().ranks(&p.searcher)?;
    let mut l = options(ctx, x, &finder, (&path, &ranks), each, p)?;
    let mut contexts = if c.contexts.is_empty() {
        vec![BTreeMap::new(); l.len()]
    } else {
        contexts_of(ctx, &c, &finder, &path, &l, p)?
    };
    let out = l.drain(..).zip(contexts.drain(..)).map(|(o, contexts)| Done {
        hit: Hit::suggested(p.at, o.rank, DocAddress::new(o.segment, o.doc), o.score),
        text: o.input,
        contexts,
    });
    Ok(out.collect())
}

fn base(ctx: &Ctx<'_>, path: &str) -> Vec<u8> {
    let mut t = Term::from_field_json_path(ctx.fields.text, path, true);
    t.append_type_and_str("");
    t.serialized_value_bytes().to_vec()
}

/// The best options of all segments. Each document counts once.
fn options(
    ctx: &Ctx<'_>,
    x: &Completion,
    finder: &Finder,
    (path, ranks): (&str, &[u32]),
    each: usize,
    p: &Place,
) -> Result<Vec<Choice>> {
    let base = base(ctx, path);
    // The objects of a `nested` field have their own inputs. Nobody is told about documents that may not be seen.
    let known = ctx.inside(ctx.mapping.nested_around(path).pop()).known(true);
    let mut out: Vec<Choice> = Vec::new();
    for (s, r) in p.searcher.segment_readers().iter().enumerate() {
        let index = r.inverted_index(ctx.fields.text)?;
        let known = known.as_ref().map(|k| k(r)).transpose()?;
        let shown = |d| r.alive_bitset().is_none_or(|b| b.is_alive(d)) && known.as_ref().is_none_or(|k| k(d));
        let (mut docs, mut inputs, mut n) = (HashSet::new(), HashSet::new(), 0);
        let (mut last, mut most) = (None, each.saturating_mul(4).clamp(64, MOST_AT_ONCE));
        while n < each {
            let (l, more) = finder.best(&index, &base, last.as_ref(), most)?;
            for m in &l {
                if x.once && inputs.contains(&m.input) {
                    continue;
                }
                let mut l = index.read_postings_from_terminfo(&m.info, IndexRecordOption::Basic)?;
                while l.doc() != TERMINATED && n < each {
                    let doc = l.doc();
                    if shown(doc) && docs.insert(doc) {
                        n += 1;
                        let (input, word) = (m.input.clone(), m.word.clone());
                        out.push(Choice {
                            score: m.score,
                            input,
                            word,
                            rank: ranks[s],
                            segment: s as u32,
                            doc,
                        });
                        if x.once {
                            inputs.insert(m.input.clone());
                            break;
                        }
                    }
                    l.advance();
                }
                if n >= each {
                    break;
                }
                halt::check()?;
            }
            match l.into_iter().next_back().filter(|_| more) {
                Some(m) => last = Some(m),
                None => break,
            }
            most = (most * 8).min(MOST_AT_ONCE);
        }
    }
    out.sort_by(|a, b| {
        let first = b.score.total_cmp(&a.score).then_with(|| order(&a.input, &b.input));
        first.then_with(|| (a.rank, a.doc).cmp(&(b.rank, b.doc)))
    });
    if x.once {
        let mut seen = HashSet::new();
        out.retain(|o| seen.insert(o.input.clone()));
    }
    out.truncate(each);
    Ok(out)
}

/// The contexts in which the inputs of some options match.
fn contexts_of(
    ctx: &Ctx<'_>,
    c: &Arc<Complete>,
    finder: &Finder,
    path: &str,
    l: &[Choice],
    p: &Place,
) -> Result<Vec<BTreeMap<String, Vec<String>>>> {
    let base = base(ctx, path);
    let rest = |word: &str| word.split_once(CONTEXT).map_or(String::new(), |w| w.1.to_string());
    let mut out = vec![BTreeMap::<String, Vec<String>>::new(); l.len()];
    for (s, r) in p.searcher.segment_readers().iter().enumerate() {
        let mut of: HashMap<String, Vec<(u32, usize)>> = HashMap::new();
        for (i, o) in l.iter().enumerate().filter(|(_, o)| o.segment as usize == s) {
            of.entry(rest(&o.word)).or_default().push((o.doc, i));
        }
        if of.is_empty() {
            continue;
        }
        of.values_mut().for_each(|l| l.sort_unstable());
        let index = r.inverted_index(ctx.fields.text)?;
        finder.each(&index, &base, |word, _, info| {
            let Some(l) = of.get(&rest(word)) else { return Ok(()) };
            let Some((value, ..)) = parts(word, true) else { return Ok(()) };
            let number = usize::from(word.as_bytes()[0].wrapping_sub(b'0'));
            let Some(context) = c.contexts.get(number) else { return Ok(()) };
            let mut docs = index.read_postings_from_terminfo(info, IndexRecordOption::Basic)?;
            for (doc, i) in l {
                if docs.doc() <= *doc && docs.seek(*doc) == *doc {
                    out[*i].entry(context.name.clone()).or_default().push(value.into());
                }
            }
            Ok(())
        })?;
    }
    Ok(out)
}

impl Done {
    /// Its place among others.
    pub fn order(&self, other: &Done) -> Ordering {
        let score = |d: &Done| d.hit.score.unwrap_or_default();
        let place = |d: &Done| (d.hit.index, d.hit.rank, d.hit.addr);
        let first = score(other).total_cmp(&score(self)).then_with(|| order(&self.text, &other.text));
        first.then_with(|| place(self).cmp(&place(other)))
    }

    /// The option as text, given its document as search results show it.
    pub fn json(&self, hit: &str) -> String {
        let mut o = format!("{{\"text\":{},{}", json!(self.text), &hit[1..]);
        if !self.contexts.is_empty() {
            o.pop();
            o.push_str(&format!(",\"contexts\":{}}}", json!(self.contexts)));
        }
        o
    }
}

/// The best of what all places found.
pub(super) fn merge(x: &Completion, l: &mut Vec<Done>, most: usize) {
    l.sort_by(Done::order);
    if x.once {
        let mut seen = HashSet::new();
        l.retain(|d| seen.insert(d.text.clone()));
    }
    l.truncate(most);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reach(q: &str, f: Fuzzy, s: &str) -> Option<usize> {
        Near::new(q, f).reach(s).ok()
    }

    #[test]
    fn mistakes() {
        let f = Fuzzy::USUAL;
        assert_eq!(reach("hotle", f, "hotel\u{1f}monaco"), Some(4));
        assert_eq!(reach("hotel", f, "hotel\u{1f}monaco"), Some(4));
        assert_eq!(reach("hit", f, "hotel"), Some(3));
        assert_eq!(reach("hit", Fuzzy { most: 2, ..f }, "hotel"), Some(1));
        assert_eq!(reach("xotel", f, "hotel"), None);
        assert_eq!(reach("xotel", Fuzzy { exact: 0, ..f }, "hotel"), Some(5));
        assert_eq!(reach("hi", f, "hotel"), None);
        assert_eq!(reach("hi", f, "hilton"), Some(2));
        assert_eq!(reach("hotel mraco", Fuzzy { most: 2, swaps: false, ..f }, "hotel monaco"), Some(12));
        assert_eq!(reach("éclair", Fuzzy { exact: 0, wide: true, ..f }, "eclair"), Some(6));
        assert_eq!(reach("éclair", Fuzzy { exact: 0, ..f }, "eclair"), None);
        // What does not match says up to where.
        assert_eq!(Near::new("hotel", f).reach("abc"), Err(1));
        assert_eq!(Near::new("hotel", f).reach("hxyel"), Err(3));
        assert_eq!(Near::new("hotel", f).reach("ho"), Err(3));
    }

    #[test]
    fn order_of_java() {
        assert_eq!(order("a", "ab"), Ordering::Less);
        assert_eq!(order("Z", "a"), Ordering::Less);
        assert_eq!(order("\u{1f600}", "\u{ff01}"), Ordering::Less);
        assert_eq!(order("é", "e"), Ordering::Greater);
        assert_eq!(after(vec![1, 2, 255]), Some(vec![1, 3]));
    }

    #[test]
    fn starts_do_not_overlap() {
        let wishes = |l: &[(&str, bool)]| -> Wishes {
            l.iter().map(|(s, open)| (s.to_string(), Wish { boost: 1, open: *open })).collect()
        };
        let f = Finder::new(How::Same(vec!["ab".into(), "a".into(), "b".into()]), Wishes::new());
        assert_eq!(f.starts, ["a", "b"]);
        assert_eq!(f.judge("abc\0\0"), Ok(0.0));
        assert_eq!(f.judge("cab\0\0"), Err(1));
        let f = Finder::new(How::Same(vec!["x".into()]), wishes(&[("0caf", true), ("0cafe", false)]));
        assert_eq!(f.starts, ["0caf"]);
        assert_eq!(f.judge("0cafes\u{1d}xy\0\0"), Ok(1.0));
        assert_eq!(f.judge("0cafes\u{1d}\u{1f}xy\0\0"), Ok(1.0));
        assert_eq!(f.judge("0cafes\u{1d}yx\0\0"), Err(8));
        assert_eq!(f.judge("0bar\u{1d}x\0\0"), Err(5));
    }
}
