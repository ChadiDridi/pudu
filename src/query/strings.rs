//! Queries written by people: the syntax of Lucene (`query_string`, and the search bar), and the simple one
//! that is never wrong. Both are read like the parsers of Lucene do, with all that is peculiar about them.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Value};

use super::ask::{illegal, weighed, wrong, Many, Options, Rewrite, Weighed};
use super::text::{at_least, boosted, too_many, Asked, Blank, Cut, Edits, Fuzzy, How, MOST_CLAUSES};
use super::{text, Ctx, Q};
use crate::analysis::{regexp, Analyzer};
use crate::dates::Zone;
use crate::error::EsError;
use crate::mapping::Target;
use crate::score::{AnyOf, Bool, Boosted, Constant, DisMax, Every, Nothing};

/// How deep parentheses can go.
const DEEPEST: usize = 50;

/// What both syntaxes need to know to make queries.
struct Strings<'a> {
    ctx: Ctx<'a>,
    /// Where words are searched that no field is named for.
    fields: Vec<Weighed>,
    /// Whether these are all that there are.
    every: bool,
    /// Whether they were not listed, so that words without a field can also start with `<` or `>`.
    unlisted: bool,
    /// The type of the search, and what the other fields count beside the best one.
    kind: Many,
    tie: f32,
    how: How,
    /// The analyzer for what is in quotes, if there is another one for that.
    quote: Option<Arc<Analyzer>>,
    /// How different words with a `~` may be.
    fuzzy: Fuzzy,
    /// Whether words with a `*` go through the analyzer.
    cut_starts: bool,
    /// Whether a pattern may start with one of the signs.
    leading: bool,
    /// What is added to the names of fields for phrases.
    suffix: Option<String>,
    rewrite: Option<Rewrite>,
    /// Whether this is the simple syntax.
    simple: bool,
}

const LONG: &[&str] = &[
    "query",
    "default_field",
    "fields",
    "default_operator",
    "analyzer",
    "quote_analyzer",
    "allow_leading_wildcard",
    "max_determinized_states",
    "enable_position_increments",
    "escape",
    "fuzzy_prefix_length",
    "fuzzy_max_expansions",
    "fuzzy_rewrite",
    "phrase_slop",
    "fuzziness",
    "analyze_wildcard",
    "rewrite",
    "minimum_should_match",
    "quote_field_suffix",
    "lenient",
    "time_zone",
    "type",
    "tie_breaker",
    "auto_generate_synonyms_phrase_query",
    "fuzzy_transpositions",
];

const SHORT: &[&str] = &[
    "query",
    "fields",
    "default_operator",
    "analyzer",
    "flags",
    "lenient",
    "analyze_wildcard",
    "minimum_should_match",
    "quote_field_suffix",
    "auto_generate_synonyms_phrase_query",
    "fuzzy_prefix_length",
    "fuzzy_max_expansions",
    "fuzzy_transpositions",
];

impl<'a> Ctx<'a> {
    pub fn query_string(&self, b: &Value) -> Result<Q> {
        let o = Options::new("query_string", b.as_object());
        o.only(LONG)?;
        let Some(query) = o.get("query").map(text) else {
            return wrong("[query_string] must be provided with a [query]");
        };
        let kind = o.get("type").map(|t| Many::parse(&text(t))).transpose()?.unwrap_or(Many::Best);
        let zone = match o.get("time_zone").map(text) {
            None => self.zone,
            Some(z) => match Zone::parse(&z) {
                Some(z) => z,
                None => return wrong(format!("Unknown time-zone ID: {z}")),
            },
        };
        let slop = o.number("phrase_slop")?.unwrap_or(0).clamp(0, u32::MAX.into()) as u32;
        let mut s = self.strings(&o, kind)?;
        s.ctx.zone = zone;
        s.how.slop = slop;
        s.quote = o.get("quote_analyzer").map(|a| self.analyzer_named(&text(a), o.query)).transpose()?;
        s.fuzzy.edits = o.edits()?.unwrap_or(Edits::Auto(3, 6));
        s.leading = o.on("allow_leading_wildcard", true)?;
        s.tie = o.real("tie_breaker")?.unwrap_or(kind.tie());
        s.rewrite = Rewrite::parse(o.get("rewrite"))?;
        let least = o.get("minimum_should_match").map(text);
        if query.trim().is_empty() {
            return Ok(Box::new(Nothing));
        }
        let read = match o.on("escape", false)? {
            true => escaped(&query),
            false => query.clone(),
        };
        let fail = |m: String| -> anyhow::Error {
            EsError::bad("query_shard_exception", format!("Failed to parse query [{query}]: {m}")).into()
        };
        let tokens = cut(&read).map_err(fail)?;
        let mut r = Reader { with: &s, tokens, at: 0, depth: 0 };
        let q = r.whole().map_err(|e| match e {
            Wrong::Syntax(m) => fail(m),
            Wrong::Query(e) => e,
        })?;
        q.map_or_else(|| Ok(Box::new(Nothing) as Q), |q| at_least_in(q, least.as_deref()))
    }

    pub fn simple_query_string(&self, b: &Value) -> Result<Q> {
        let o = Options::new("simple_query_string", b.as_object());
        for k in b.as_object().into_iter().flat_map(|m| m.keys()) {
            if !SHORT.contains(&k.as_str()) && k != "boost" && k != "_name" {
                return wrong(format!("[simple_query_string] unsupported field [{k}]"));
            }
        }
        o.only(SHORT)?;
        let Some(query) = o.get("query").map(text) else {
            return wrong("[simple_query_string] query text missing");
        };
        let flags = match o.get("flags") {
            None => ALL,
            Some(Value::Number(n)) => n.as_i64().map_or(ALL, |n| n as u32 & ALL),
            Some(s) => simple_flags(&text(s))?,
        };
        let s = self.strings(&o, Many::Most)?;
        let least = o.get("minimum_should_match").map(text);
        if query.trim() == "*" {
            return Ok(Box::new(Every));
        }
        let query: Vec<char> = query.chars().collect();
        let mut r = Simple { with: &s, flags, text: &query, depth: 0 };
        match r.part(0, query.len())? {
            None => Ok(Box::new(Nothing)),
            Some(q) => at_least(q, least.as_deref()),
        }
    }

    /// What both have in common.
    fn strings(&self, o: &Options, kind: Many) -> Result<Strings<'a>> {
        let named = match (o.map.and_then(|m| m.get("fields")), o.get("default_field")) {
            (Some(Value::Array(l)), Some(_)) if !l.is_empty() => {
                return super::ask::refused(format!(
                    "Validation Failed: 1: [{}] cannot use [fields] parameter in conjunction with [default_field];",
                    o.query
                ));
            }
            (Some(Value::Array(l)), _) if !l.is_empty() => {
                l.iter().map(|f| weighed(&text(f))).collect::<Result<_>>()?
            }
            (_, Some(f)) => vec![weighed(&text(f))?],
            _ => self.usual()?,
        };
        let every = named.iter().any(|f| f.0 == "*");
        let prefix = o.number("fuzzy_prefix_length")?.unwrap_or(0).max(0) as usize;
        let expansions = o.number("fuzzy_max_expansions")?.unwrap_or(50).max(0) as usize;
        let usual = every || o.query == "query_string" && self.mapping.lenient;
        let ctx = self.forgiving(o.on("lenient", usual)?);
        Ok(Strings {
            fields: self.weighed_fields(named)?,
            ctx,
            every,
            unlisted: o.query == "query_string"
                && !matches!(o.map.and_then(|m| m.get("fields")), Some(Value::Array(l)) if !l.is_empty()),
            kind,
            tie: kind.tie(),
            how: How {
                form: kind.form(),
                and: o.and("default_operator")?,
                analyzer: o.get("analyzer").map(|a| self.analyzer_named(&text(a), o.query)).transpose()?,
                phrases: o.on("auto_generate_synonyms_phrase_query", true)?,
                blank: Blank::Skipped,
                ..How::default()
            },
            quote: None,
            fuzzy: Fuzzy {
                edits: Edits::Fixed(2),
                prefix,
                expansions,
                swaps: o.on("fuzzy_transpositions", true)?,
            },
            cut_starts: o.on("analyze_wildcard", false)?,
            leading: true,
            suffix: o.get("quote_field_suffix").map(text),
            rewrite: None,
            simple: o.query == "simple_query_string",
        })
    }
}

/// Applies `minimum_should_match` to what has several parts, also if that counts more or less than usual.
fn at_least_in(q: Q, least: Option<&str>) -> Result<Q> {
    match q.downcast::<Boosted>() {
        Ok(b) => Ok(Box::new(Boosted(at_least_in(b.0, least)?, b.1))),
        Err(q) => at_least(q, least),
    }
}

/// Puts a backslash before each sign that means something.
fn escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\+-!():^[]\"{}~*?|&/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

impl Strings<'_> {
    /// The fields that are meant by a name, or by none.
    fn named(&self, field: Option<&str>, quoted: bool) -> Result<Vec<Weighed>> {
        let l = match field {
            None => self.fields.clone(),
            Some("*") if self.every => self.fields.clone(),
            Some(f) => self.ctx.weighed_fields(vec![(f.to_string(), 1.0)])?,
        };
        let Some(suffix) = self.suffix.as_ref().filter(|_| quoted) else { return Ok(l) };
        let one = |(f, much): Weighed| {
            let other = format!("{f}{suffix}");
            let there = !matches!(self.ctx.resolve(&other), Target::Unmapped);
            (if there { other } else { f }, much)
        };
        Ok(l.into_iter().map(one).collect())
    }

    /// The same in several fields.
    fn each(&self, field: Option<&str>, f: impl Fn(&str) -> Result<Option<Q>>) -> Result<Option<Q>> {
        let mut l: Vec<Q> = Vec::new();
        let names = self.named(field, false)?;
        let known = !names.is_empty();
        for (name, much) in names {
            let q = match f(&name) {
                Err(_) if self.ctx.lenient => Some(Box::new(Nothing) as Q),
                q => q?,
            };
            l.extend(q.map(|q| boosted(q, much)));
        }
        Ok(match l.len() {
            // Without a word in any field it is as if nothing had been asked for.
            0 if known => None,
            0 => Some(Box::new(Nothing)),
            1 => l.pop(),
            _ => Some(Box::new(DisMax { list: l, tie: self.tie })),
        })
    }

    fn words(&self, field: Option<&str>, s: &str) -> Result<Option<Q>> {
        if field.is_some() || self.unlisted {
            for (sign, up, incl) in
                [(">=", false, true), ("<=", true, true), (">", false, false), ("<", true, false)]
            {
                if let Some(end) = s.strip_prefix(sign).filter(|e| !e.is_empty()) {
                    let end = Some((end.to_string(), incl));
                    return if up { self.range(field, None, end) } else { self.range(field, end, None) };
                }
            }
        }
        if field == Some("_exists_") {
            return self.exists(s).map(Some);
        }
        self.ctx.many(&self.named(field, false)?, &json!(s), self.kind, self.tie, &self.how)
    }

    fn phrase(&self, field: Option<&str>, s: &str, slop: Option<u32>, tie: f32) -> Result<Option<Q>> {
        if field == Some("_exists_") {
            return self.exists(s).map(Some);
        }
        let how = How {
            form: Many::Phrase.form(),
            slop: slop.unwrap_or(self.how.slop),
            quote: self.quote.clone(),
            ..self.how.clone()
        };
        self.ctx.many(&self.named(field, true)?, &json!(s), Many::Phrase, tie, &how)
    }

    fn exists(&self, field: &str) -> Result<Q> {
        if !field.contains('*') {
            return Ok(Box::new(Constant(self.ctx.exists(field)?)));
        }
        let l = self.ctx.weighed_fields(vec![(field.to_string(), 1.0)])?;
        let should = l.iter().map(|f| self.ctx.exists(&f.0)).collect::<Result<_>>()?;
        Ok(Box::new(Constant(Box::new(Bool { should, ..Bool::default() }))))
    }

    fn range(
        &self,
        field: Option<&str>,
        lo: Option<(String, bool)>,
        hi: Option<(String, bool)>,
    ) -> Result<Option<Q>> {
        self.each(field, |f| {
            let a = self.ctx.asked(f);
            let end =
                |e: &Option<(String, bool)>| e.as_ref().map(|(s, incl)| (json!(self.form(&a, s)), *incl));
            self.ctx.range(f, end(&lo), end(&hi), None, self.ctx.zone).map(Some)
        })
    }

    /// What becomes of a part of a word in a field.
    fn form(&self, a: &Asked, s: &str) -> String {
        match (&self.how.analyzer, &a.of) {
            (Some(x), Target::Text(_) | Target::Keyword(_) | Target::Version(_)) => x.form(s),
            (_, Target::Text(_)) => match a.place.as_ref().and_then(|p| p.text()) {
                Some(t) => t.search.form(s),
                None => s.to_string(),
            },
            // The others do that themselves.
            _ => s.to_string(),
        }
    }

    fn alike(&self, field: Option<&str>, s: &str, edits: Edits) -> Result<Option<Q>> {
        // How different it may be depends on how it is written, not on what becomes of it.
        let fuzzy = Fuzzy { edits: Edits::Fixed(edits.of(s)), ..self.fuzzy };
        self.each(field, |f| {
            let a = self.ctx.asked(f);
            self.ctx.searchable(f, &a.of)?;
            self.ctx.like(&a, &self.form(&a, s), &fuzzy).map(Some)
        })
    }

    fn start(&self, field: Option<&str>, s: &str) -> Result<Option<Q>> {
        self.each(field, |f| {
            let a = self.ctx.asked(f);
            self.ctx.patterned(&a, "prefix")?;
            let words = match (&a.of, self.cut_starts) {
                (Target::Text(_), true) => self.ctx.cutter(&a, &self.how),
                _ => None,
            };
            match words {
                Some(c) => self.cut_start(&a, &Cut::new(&c, s)?),
                None => self.ctx.start_as(&a, &self.form(&a, s), false, self.rewrite).map(Some),
            }
        })
    }

    /// Words of which the last one is the start of one.
    fn cut_start(&self, a: &Asked, cut: &Cut) -> Result<Option<Q>> {
        let mut groups: Vec<Vec<&str>> = Vec::new();
        for w in &cut.words {
            if w.inc > 0 || groups.is_empty() {
                groups.push(vec![]);
            }
            groups.last_mut().expect("one was just added").push(&w.text);
        }
        let Some((last, before)) = groups.split_last() else { return Ok(None) };
        let mut l: Vec<Q> = Vec::new();
        for g in before {
            l.push(match g[..] {
                [w] if self.simple => self.ctx.term(&a.name, &json!(w))?,
                // Here they count even in fields where words usually do not.
                _ => self.ctx.same(a, g)?,
            });
        }
        let mut ends = Vec::new();
        for w in last {
            ends.push(self.ctx.start_as(a, w, false, self.rewrite)?);
        }
        let end =
            if ends.len() == 1 { ends.remove(0) } else { Box::new(Bool { should: ends, ..Bool::default() }) };
        if l.is_empty() {
            return Ok(Some(end));
        }
        l.push(end);
        Ok(Some(match self.how.and {
            true => Box::new(Bool { must: l, ..Bool::default() }),
            false => Box::new(Bool { should: l, ..Bool::default() }),
        }))
    }

    fn pattern(&self, field: Option<&str>, p: &str) -> Result<Option<Q>, Wrong> {
        if p == "*" {
            if field == Some("*") || field.is_none() && self.every {
                return Ok(Some(Box::new(Every)));
            }
            return Ok(self.each(field, |f| Ok(Some(Box::new(Constant(self.ctx.exists(f)?)))))?);
        }
        if !self.leading && p.starts_with(['*', '?']) {
            return Err(Wrong::Syntax("'*' or '?' not allowed as first character in WildcardQuery".into()));
        }
        Ok(self.each(field, |f| {
            let a = self.ctx.asked(f);
            self.ctx.patterned(&a, "wildcard")?;
            let p = super::ask::formed(p, |s| self.form(&a, s));
            self.ctx.wildcard_of(&a, &p, false, self.rewrite).map(Some)
        })?)
    }

    fn regexp(&self, field: Option<&str>, p: &str) -> Result<Option<Q>> {
        self.each(field, |f| {
            let a = self.ctx.asked(f);
            self.ctx.patterned(&a, "regexp")?;
            self.ctx.regexp_of(&a, p, regexp::ALL, false, self.rewrite).map(Some)
        })
    }
}

/// Why something could not be read: it is written wrong, or it asks for what cannot be done.
enum Wrong {
    Syntax(String),
    Query(anyhow::Error),
}

impl From<anyhow::Error> for Wrong {
    fn from(e: anyhow::Error) -> Wrong {
        Wrong::Query(e)
    }
}

/// The signs and words of the syntax of Lucene.
#[derive(Clone, Debug, PartialEq)]
enum Sign {
    And,
    Or,
    Not,
    Plus,
    Minus,
    /// One of these with a space behind it, which is a word that means nothing.
    Bare(char),
    Open,
    Close,
    Colon,
    /// `*` alone.
    Star,
    Boost(f32),
    Slop(Option<f32>),
    /// A word, as it is written.
    Word(String),
    Start(String),
    Pattern(String),
    Regexp(String),
    Quoted(String),
    /// Two ends, each with whether it belongs to the range. None is open.
    Range(End, End),
}

type End = Option<(String, bool)>;

fn blank(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{3000}')
}

/// Cuts a query into signs and words. The longest one that fits is taken, as in the grammar of Lucene.
fn cut(s: &str) -> Result<Vec<Sign>, String> {
    let c: Vec<char> = s.chars().collect();
    let (mut out, mut i) = (Vec::new(), 0);
    while let Some(&ch) = c.get(i) {
        if blank(ch) {
            i += 1;
            continue;
        }
        let alone = c.get(i + 1).copied().is_some_and(blank);
        let sign = match ch {
            '+' | '-' | '!' if alone => Sign::Bare(ch),
            '+' => Sign::Plus,
            '-' => Sign::Minus,
            '!' => Sign::Not,
            '(' => Sign::Open,
            ')' => Sign::Close,
            ':' => Sign::Colon,
            '"' => {
                let mut end = i + 1;
                while end < c.len() && c[end] != '"' {
                    end += if c[end] == '\\' { 2 } else { 1 };
                }
                if end >= c.len() {
                    return Err(format!("the quote at position {i} is never closed"));
                }
                let text = c[i + 1..end].iter().collect();
                i = end;
                Sign::Quoted(text)
            }
            '~' | '^' => {
                let n = number(&c[i + 1..]);
                let value = c[i + 1..i + 1 + n].iter().collect::<String>().parse::<f32>().ok();
                i += n;
                match (ch, value) {
                    ('~', v) => Sign::Slop(v),
                    (_, Some(v)) => Sign::Boost(v),
                    _ => return Err(format!("there has to be a number after the '^' at position {}", i)),
                }
            }
            '[' | '{' => {
                let (range, end) = range(&c, i)?;
                i = end;
                range
            }
            ']' | '}' => return Err(format!("unexpected '{ch}' at position {i}")),
            '/' if regexp_end(&c, i).is_some() => {
                let end = regexp_end(&c, i).unwrap_or(i);
                let text = c[i + 1..end].iter().collect();
                i = end;
                Sign::Regexp(text)
            }
            _ => {
                let (sign, end) = word(&c, i)?;
                i = end - 1;
                sign
            }
        };
        out.push(sign);
        i += 1;
    }
    Ok(out)
}

/// How many characters at the start are a number.
fn number(c: &[char]) -> usize {
    let digits = |c: &[char]| c.iter().take_while(|c| c.is_ascii_digit()).count();
    let n = digits(c);
    let more = c.get(n).filter(|c| n > 0 && **c == '.').map_or(0, |_| digits(&c[n + 1..]));
    if more > 0 {
        n + 1 + more
    } else {
        n
    }
}

/// Where a regular expression ends. Paths are far more often in logs than these, so there has to be an end
/// of the word behind the second slash. Lucene takes `/api/v1` for `/api/` and `v1`, which is of no use.
fn regexp_end(c: &[char], start: usize) -> Option<usize> {
    let mut end = start + 1;
    while end < c.len() && c[end] != '/' {
        end += if c[end] == '\\' { 2 } else { 1 };
    }
    let next = c.get(end + 1).copied();
    (end < c.len() && next.is_none_or(|n| blank(n) || matches!(n, ')' | '^' | '~'))).then_some(end)
}

fn range(c: &[char], start: usize) -> Result<(Sign, usize), String> {
    let mut i = start + 1;
    let mut parts: Vec<(String, bool)> = Vec::new();
    loop {
        while c.get(i).copied().is_some_and(blank) {
            i += 1;
        }
        match c.get(i) {
            None => return Err(format!("the range at position {start} is never closed")),
            Some(']' | '}') => break,
            Some('"') if c.get(i + 1).is_some_and(|c| *c != '"') => {
                let mut end = i + 1;
                while end < c.len() && c[end] != '"' {
                    end += if c[end] == '\\' && c.get(end + 1) == Some(&'"') { 2 } else { 1 };
                }
                if end >= c.len() {
                    return Err(format!("the quote at position {i} is never closed"));
                }
                parts.push((c[i + 1..end].iter().collect(), true));
                i = end + 1;
            }
            Some(_) => {
                let end = (i..c.len()).find(|e| matches!(c[*e], ' ' | ']' | '}')).unwrap_or(c.len());
                parts.push((c[i..end].iter().collect(), false));
                i = end;
            }
        }
    }
    let [(lo, a), (to, false), (hi, b)] = &parts[..] else {
        return Err(format!("the range at position {start} has to be like [1 TO 5]"));
    };
    if to != "TO" {
        return Err(format!("expected TO in the range at position {start}"));
    }
    let end = |s: &String, quoted: bool, incl: bool| -> Result<End, String> {
        Ok(if s == "*" && !quoted { None } else { Some((plain(s)?, incl)) })
    };
    Ok((Sign::Range(end(lo, *a, c[start] == '[')?, end(hi, *b, c[i] == ']')?), i))
}

/// A word, maybe with signs that stand for other characters, and where it ends.
fn word(c: &[char], start: usize) -> Result<(Sign, usize), String> {
    let mut i = start;
    let mut signs = 0;
    while let Some(&ch) = c.get(i) {
        match ch {
            '\\' if i + 1 == c.len() => return Err("a term can not end with an escape character".into()),
            '\\' => i += 1,
            '*' | '?' => signs += 1,
            '-' | '+' if i > start => {}
            // Not in Lucene, but a path is a word here.
            '/' => {}
            _ if blank(ch) || "+-!():^[]\"{}~".contains(ch) => break,
            _ => {}
        }
        i += 1;
    }
    let s: String = c[start..i].iter().collect();
    let escaped = i >= 2 && c[i - 2] == '\\';
    Ok((
        match &*s {
            "AND" | "&&" => Sign::And,
            "OR" | "||" => Sign::Or,
            "NOT" => Sign::Not,
            "*" => Sign::Star,
            _ if signs == 0 => Sign::Word(s),
            _ if signs == 1 && s.ends_with('*') && !escaped => Sign::Start(s[..s.len() - 1].to_string()),
            _ => Sign::Pattern(s),
        },
        i,
    ))
}

/// Takes the backslashes out.
fn plain(s: &str) -> Result<String, String> {
    if !s.contains('\\') {
        return Ok(s.to_string());
    }
    let mut out = String::with_capacity(s.len());
    let mut l = s.chars();
    // Two halves of a character that Java needs two units for.
    let mut units: Vec<u16> = Vec::new();
    while let Some(c) = l.next() {
        let marked = c == '\\';
        let c = if marked { l.next().ok_or("a term can not end with an escape character")? } else { c };
        if marked && c == 'u' {
            let hex: String = l.by_ref().take(4).collect();
            let digits = hex.len() == 4 && hex.chars().all(|c| c.is_ascii_hexdigit());
            let n = u16::from_str_radix(&hex, 16).ok().filter(|_| digits);
            units.push(n.ok_or("there have to be four hexadecimal digits after \\u")?);
            continue;
        }
        out.push_str(&String::from_utf16_lossy(&std::mem::take(&mut units)));
        out.push(c);
    }
    out.push_str(&String::from_utf16_lossy(&units));
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Occur {
    Must,
    Should,
    Not,
}

/// Reads the syntax of Lucene. There is no precedence in it: `AND` makes what is on both sides of it
/// required, and everything else stays optional. So `a AND b OR c` finds what `a AND b` finds, and `c` only
/// counts for the score.
struct Reader<'s, 'a> {
    with: &'s Strings<'a>,
    tokens: Vec<Sign>,
    at: usize,
    depth: usize,
}

impl Reader<'_, '_> {
    fn whole(&mut self) -> Result<Option<Q>, Wrong> {
        let q = self.group(None)?;
        match self.tokens.get(self.at) {
            None => Ok(q),
            Some(_) => self.unexpected(),
        }
    }

    fn unexpected<T>(&self) -> Result<T, Wrong> {
        Err(Wrong::Syntax(match self.tokens.get(self.at) {
            None => "unexpected end".into(),
            Some(t) => match t {
                Sign::Open => "unexpected '('".into(),
                Sign::Close => "unexpected ')'".into(),
                Sign::Colon => "unexpected ':'".into(),
                Sign::Boost(_) => "unexpected '^'".into(),
                Sign::Slop(_) => "unexpected '~'".into(),
                t => format!("unexpected {}", format!("{t:?}").to_uppercase()),
            },
        }))
    }

    /// Whether the next words are to be cut together, as one text.
    fn run(&self, ahead: usize) -> bool {
        // Not if one is a name, or has something behind it that belongs to it only.
        matches!(self.tokens.get(self.at + ahead), Some(Sign::Word(_)))
            && !matches!(
                self.tokens.get(self.at + ahead + 1),
                Some(Sign::Colon | Sign::Star | Sign::Slop(_) | Sign::Boost(_) | Sign::And | Sign::Or)
            )
    }

    fn eat(&mut self, s: &Sign) -> bool {
        let hit = self.tokens.get(self.at) == Some(s);
        self.at += usize::from(hit);
        hit
    }

    /// Everything up to the end or to a closing parenthesis.
    fn group(&mut self, field: Option<&str>) -> Result<Option<Q>, Wrong> {
        self.depth += 1;
        if self.depth > DEEPEST {
            return Err(Wrong::Syntax("too many nested groups".into()));
        }
        let and = self.with.how.and;
        let mut l: Vec<(Occur, Q)> = Vec::new();
        // Whether the first thing is one that stays as it is if there is nothing else.
        let (mut first, mut alone) = (true, false);
        loop {
            if l.len() > MOST_CLAUSES {
                return Err(too_many(MOST_CLAUSES).into());
            }
            if matches!(self.tokens.get(self.at), Some(Sign::Word(_))) && self.run(1) {
                let mut s = String::new();
                while s.is_empty() || self.run(0) {
                    if let Some(Sign::Word(w)) = self.tokens.get(self.at) {
                        s.push_str(if s.is_empty() { "" } else { " " });
                        s.push_str(w);
                    }
                    self.at += 1;
                }
                let q = self.with.words(field, &plain(&s).map_err(Wrong::Syntax)?)?;
                alone |= first && q.as_ref().is_some_and(|q| !q.is::<Bool>());
                add_run(&mut l, q, and);
                first = false;
                if self.over() {
                    break;
                }
                continue;
            }
            let joint = match self.tokens.get(self.at) {
                Some(Sign::And) if !first => Some(Occur::Must),
                Some(Sign::Or) if !first => Some(Occur::Should),
                _ => None,
            };
            self.at += usize::from(joint.is_some());
            let sign = match self.tokens.get(self.at) {
                Some(Sign::Plus) => Some(Occur::Must),
                Some(Sign::Minus | Sign::Not) => Some(Occur::Not),
                _ => None,
            };
            self.at += usize::from(sign.is_some());
            let q = self.clause(field)?;
            if let Some(last) = l.last_mut().filter(|l| l.0 != Occur::Not) {
                match joint {
                    Some(Occur::Must) => last.0 = Occur::Must,
                    Some(Occur::Should) if and => last.0 = Occur::Should,
                    _ => {}
                }
            }
            if let Some(q) = q {
                // Where everything is required, an `OR` counts more than a `+`.
                let occur = match (sign, joint) {
                    (Some(Occur::Not), _) => Occur::Not,
                    (_, Some(Occur::Should)) if and => Occur::Should,
                    (Some(_), _) | (_, Some(Occur::Must)) => Occur::Must,
                    _ if and => Occur::Must,
                    _ => Occur::Should,
                };
                alone |= first && sign.is_none();
                l.push((occur, q));
            }
            first = false;
            if self.over() {
                break;
            }
        }
        self.depth -= 1;
        if l.is_empty() {
            return Ok(None);
        }
        if alone && l.len() == 1 {
            return Ok(l.pop().map(|l| l.1));
        }
        let mut b = Bool::default();
        for (o, q) in l {
            match o {
                Occur::Must => b.must.push(q),
                Occur::Should => b.should.push(q),
                Occur::Not => b.not.push(q),
            }
        }
        if b.must.is_empty() && b.should.is_empty() {
            b.filter.push(Box::new(Every));
        }
        Ok(Some(Box::new(b)))
    }

    fn over(&self) -> bool {
        matches!(
            self.tokens.get(self.at),
            None | Some(Sign::Close | Sign::Colon | Sign::Boost(_) | Sign::Slop(_))
        )
    }

    fn clause(&mut self, field: Option<&str>) -> Result<Option<Q>, Wrong> {
        let mut own = None;
        if self.tokens.get(self.at + 1) == Some(&Sign::Colon) {
            own = match self.tokens.get(self.at) {
                Some(Sign::Star) => Some("*".to_string()),
                Some(Sign::Word(w)) => Some(plain(w).map_err(Wrong::Syntax)?),
                // Lucene wants a backslash before the sign.
                Some(Sign::Pattern(w)) => Some(w.clone()),
                Some(Sign::Start(w)) => Some(format!("{w}*")),
                _ => None,
            };
        }
        self.at += if own.is_some() { 2 } else { 0 };
        let field = own.as_deref().or(field);
        if self.eat(&Sign::Open) {
            let q = self.group(field)?;
            if !self.eat(&Sign::Close) {
                return self.unexpected();
            }
            let boost = self.boost();
            return Ok(q.map(|q| boosted(q, boost)));
        }
        let Some(t) = self.tokens.get(self.at).cloned() else { return self.unexpected() };
        if matches!(
            t,
            Sign::And
                | Sign::Or
                | Sign::Not
                | Sign::Plus
                | Sign::Minus
                | Sign::Close
                | Sign::Colon
                | Sign::Boost(_)
                | Sign::Slop(_)
        ) {
            return self.unexpected();
        }
        self.at += 1;
        let mut boost = 1.0;
        let mut slop = None;
        if !matches!(t, Sign::Range(..)) {
            // In any order, but each only once.
            match self.tokens.get(self.at) {
                Some(Sign::Boost(_)) => {
                    boost = self.boost();
                    slop = self.slop();
                }
                Some(Sign::Slop(_)) => {
                    slop = self.slop();
                    boost = self.boost();
                }
                _ => {}
            }
        } else {
            boost = self.boost();
        }
        let s = self.with;
        let plain = |s: &str| plain(s).map_err(Wrong::Syntax);
        let q = match (t, slop) {
            (Sign::Star, _) => s.pattern(field, "*")?,
            (Sign::Pattern(p), _) => s.pattern(field, &p)?,
            (Sign::Start(p), _) => s.start(field, &plain(&p)?)?,
            (Sign::Regexp(p), _) => s.regexp(field, &p)?,
            (Sign::Quoted(p), slop) => {
                s.phrase(field, &plain(&p)?, slop.map(|n| n.unwrap_or(0.0) as u32), s.tie)?
            }
            (Sign::Range(lo, hi), _) => s.range(field, lo, hi)?,
            (Sign::Word(w), Some(n)) => {
                let edits = match n {
                    None => s.fuzzy.edits,
                    Some(n) => Edits::parse(&json!(n))?,
                };
                s.alike(field, &plain(&w)?, edits)?
            }
            (Sign::Word(w), None) => s.words(field, &plain(&w)?)?,
            (Sign::Bare(c), _) => s.words(field, &c.to_string())?,
            _ => return self.unexpected(),
        };
        Ok(q.map(|q| boosted(q, boost)))
    }

    fn boost(&mut self) -> f32 {
        match self.tokens.get(self.at) {
            Some(Sign::Boost(n)) => {
                self.at += 1;
                *n
            }
            _ => 1.0,
        }
    }

    fn slop(&mut self) -> Option<Option<f32>> {
        match self.tokens.get(self.at) {
            Some(Sign::Slop(n)) => {
                self.at += 1;
                Some(*n)
            }
            _ => None,
        }
    }
}

/// Adds what was made of several words. If these are only words, they stand beside the other clauses.
fn add_run(l: &mut Vec<(Occur, Q)>, q: Option<Q>, and: bool) {
    let Some(q) = q else { return };
    let usual = if and { Occur::Must } else { Occur::Should };
    match q.downcast::<Bool>() {
        Ok(b) => {
            let word = |q: &Q| q.downcast_ref::<AnyOf>().is_some_and(|a| a.words.len() == 1);
            let words = b.must.iter().chain(&b.should).all(word);
            let as_is = |o: Occur| if words { o } else { usual };
            l.extend(b.must.into_iter().map(|q| (as_is(Occur::Must), q)));
            l.extend(b.should.into_iter().map(|q| (as_is(Occur::Should), q)));
        }
        Err(q) => l.push((usual, q)),
    }
}

const AND: u32 = 1;
const NOT: u32 = 1 << 1;
const OR: u32 = 1 << 2;
const PREFIX: u32 = 1 << 3;
const PHRASE: u32 = 1 << 4;
const PRECEDENCE: u32 = 1 << 5;
const ESCAPE: u32 = 1 << 6;
const WHITESPACE: u32 = 1 << 7;
const FUZZY: u32 = 1 << 8;
const NEAR: u32 = 1 << 9;
const ALL: u32 = (1 << 10) - 1;

fn simple_flags(s: &str) -> Result<u32> {
    let mut out = 0;
    for f in s.split('|').map(str::trim).filter(|f| !f.is_empty()) {
        out |= match f.to_uppercase().as_str() {
            "ALL" => ALL,
            "NONE" => return Ok(0),
            "AND" => AND,
            "NOT" => NOT,
            "OR" => OR,
            "PREFIX" => PREFIX,
            "PHRASE" => PHRASE,
            "PRECEDENCE" => PRECEDENCE,
            "ESCAPE" => ESCAPE,
            "WHITESPACE" => WHITESPACE,
            "FUZZY" => FUZZY,
            "NEAR" | "SLOP" => NEAR,
            _ => return illegal(format!("Unknown simple_query_string flag [{f}]")),
        };
    }
    Ok(if s.trim().is_empty() { ALL } else { out })
}

/// Reads the simple syntax: `+` is "and", `|` is "or", `-` negates what follows. Signs apply from left to
/// right, and those that make no sense are left out.
struct Simple<'s, 'a> {
    with: &'s Strings<'a>,
    flags: u32,
    text: &'s [char],
    depth: usize,
}

/// What was read so far.
#[derive(Default)]
struct Tree {
    top: Option<Q>,
    now: Option<Occur>,
    before: Option<Occur>,
    not: bool,
}

impl Tree {
    fn add(&mut self, q: Option<Q>, and: bool) -> Result<()> {
        let Some(mut q) = q else { return Ok(()) };
        if self.not {
            q = Box::new(Bool { not: vec![q], should: vec![Box::new(Every)], ..Bool::default() });
        }
        let now = self.now.take();
        let Some(top) = self.top.take() else {
            self.top = Some(q);
            return Ok(());
        };
        let now = now.unwrap_or(if and { Occur::Must } else { Occur::Should });
        let mut b = match (self.before == Some(now), top) {
            (true, top) => match top.downcast::<Bool>() {
                Ok(b) => b,
                Err(top) => Box::new(Bool { should: vec![top], ..Bool::default() }),
            },
            (false, top) if now == Occur::Must => Box::new(Bool { must: vec![top], ..Bool::default() }),
            (false, top) => Box::new(Bool { should: vec![top], ..Bool::default() }),
        };
        let l = if now == Occur::Must { &mut b.must } else { &mut b.should };
        l.push(q);
        if l.len() > MOST_CLAUSES {
            return Err(too_many(MOST_CLAUSES));
        }
        self.before = Some(now);
        self.top = Some(b);
        Ok(())
    }
}

impl Simple<'_, '_> {
    fn is(&self, i: usize, c: char, flag: u32) -> bool {
        self.flags & flag != 0 && self.text[i] == c
    }

    fn blank(&self, i: usize) -> bool {
        self.flags & WHITESPACE != 0 && matches!(self.text[i], ' ' | '\t' | '\n' | '\r')
    }

    /// Whether a word ends here.
    fn ends(&self, i: usize) -> bool {
        self.is(i, '"', PHRASE)
            || self.is(i, '|', OR)
            || self.is(i, '+', AND)
            || self.is(i, '(', PRECEDENCE)
            || self.is(i, ')', PRECEDENCE)
            || self.blank(i)
    }

    fn part(&mut self, from: usize, to: usize) -> Result<Option<Q>> {
        let (mut t, mut i) = (Tree::default(), from);
        let and = self.with.how.and;
        while i < to {
            if self.is(i, '(', PRECEDENCE) {
                match self.closing(i + 1, to) {
                    // Without a second one it means nothing.
                    None => i += 1,
                    Some(end) if end == i + 1 => {
                        t.now = None;
                        i = end + 1;
                    }
                    Some(end) => {
                        self.depth += 1;
                        if self.depth > DEEPEST {
                            return Err(EsError::parsing("too many nested groups").into());
                        }
                        let q = self.part(i + 1, end)?;
                        self.depth -= 1;
                        t.add(q, and)?;
                        i = end + 1;
                    }
                }
            } else if self.is(i, ')', PRECEDENCE) || self.blank(i) {
                i += 1;
            } else if self.is(i, '"', PHRASE) {
                i = self.phrase(i + 1, to, &mut t)?;
            } else if self.is(i, '+', AND) || self.is(i, '|', OR) {
                if t.now.is_none() && t.top.is_some() {
                    t.now = Some(if self.text[i] == '+' { Occur::Must } else { Occur::Should });
                }
                i += 1;
            } else if self.is(i, '-', NOT) {
                t.not = !t.not;
                i += 1;
                continue;
            } else {
                i = self.word(i, to, &mut t)?;
            }
            t.not = false;
        }
        Ok(t.top)
    }

    fn closing(&self, from: usize, to: usize) -> Option<usize> {
        let (mut deep, mut i) = (1, from);
        while i < to {
            match self.text[i] {
                '\\' if self.flags & ESCAPE != 0 => i += 1,
                '(' => deep += 1,
                ')' => {
                    deep -= 1;
                    if deep == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    fn phrase(&self, from: usize, to: usize, t: &mut Tree) -> Result<usize> {
        let (mut s, mut i) = (String::new(), from);
        while i < to && self.text[i] != '"' {
            if self.is(i, '\\', ESCAPE) {
                i += 1;
            }
            s.extend(self.text[..to].get(i));
            i += 1;
        }
        if i >= to {
            return Ok(from);
        }
        if i == from {
            t.now = None;
            return Ok(i + 1);
        }
        let mut slop = 0;
        i += 1;
        if i < to && self.is(i, '~', NEAR) {
            if i + 1 < to {
                (slop, i) = self.distance(i, to);
            }
            // Lucene skips what comes after the number, whatever it is.
            i += 1;
        }
        t.add(self.with.phrase(None, &s, Some(slop), 0.0)?, self.with.how.and)?;
        Ok(i)
    }

    /// The number after a `~`, and where it ends. Without one it is two, and something else is zero.
    fn distance(&self, at: usize, to: usize) -> (u32, usize) {
        let end = (at + 1..to).find(|i| self.ends(*i)).unwrap_or(to);
        let s: String = self.text[at + 1..end].iter().collect();
        (if s.is_empty() { 2 } else { s.parse::<i32>().map_or(0, |n| n.max(0) as u32) }, end)
    }

    fn word(&self, from: usize, to: usize, t: &mut Tree) -> Result<usize> {
        let (mut s, mut i) = (String::new(), from);
        let (mut start, mut fuzzy) = (false, false);
        while i < to {
            if self.is(i, '\\', ESCAPE) {
                start = false;
                i += 1;
                s.extend(self.text[..to].get(i));
                i += 1;
                continue;
            }
            if self.ends(i) {
                break;
            }
            if !s.is_empty() && self.is(i, '~', FUZZY) {
                fuzzy = true;
                break;
            }
            start = !s.is_empty() && self.is(i, '*', PREFIX);
            s.push(self.text[i]);
            i += 1;
        }
        if s.is_empty() {
            return Ok(i.max(from + 1));
        }
        let q = if fuzzy {
            let (n, end) = self.distance(i, to);
            i = end;
            match n.min(2) {
                0 => self.with.words(None, &s)?,
                n => self.with.alike(None, &s, Edits::Fixed(n as u8))?,
            }
        } else if start {
            s.pop();
            self.with.start(None, &s)?
        } else {
            self.with.words(None, &s)?
        };
        t.add(q, self.with.how.and)?;
        Ok(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signs(s: &str) -> Vec<Sign> {
        cut(s).unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn cuts_like_lucene() {
        let w = |s: &str| Sign::Word(s.into());
        assert_eq!(signs("a AND b"), [w("a"), Sign::And, w("b")]);
        assert_eq!(signs("a||b && !c"), [w("a||b"), Sign::And, Sign::Not, w("c")]);
        assert_eq!(signs("- a -b"), [Sign::Bare('-'), w("a"), Sign::Minus, w("b")]);
        assert_eq!(signs("a-b:c*"), [w("a-b"), Sign::Colon, Sign::Start("c".into())]);
        assert_eq!(signs(r"c\*"), [w(r"c\*")]);
        assert_eq!(signs(r"c?\*"), [Sign::Pattern(r"c?\*".into())]);
        assert_eq!(signs("*"), [Sign::Star]);
        assert_eq!(signs("x^2.5~1"), [w("x"), Sign::Boost(2.5), Sign::Slop(Some(1.0))]);
        assert_eq!(signs("\"a \\\" b\"~"), [Sign::Quoted("a \\\" b".into()), Sign::Slop(None)]);
        assert_eq!(signs("/api/v1 /a b/"), [w("/api/v1"), Sign::Regexp("a b".into())]);
        let end = |s: &str, incl| Some((s.to_string(), incl));
        assert_eq!(signs("[1 TO *}"), [Sign::Range(end("1", true), None)]);
        assert_eq!(signs("{\"a b\" TO c]"), [Sign::Range(end("a b", false), end("c", true))]);
        for s in ["\"a", "a]", "a^b", "a\\", "[1 TO", "[1 2]", "[TO 2]", "a^"] {
            assert!(cut(s).is_err(), "{s}");
        }
    }

    #[test]
    fn backslashes() {
        assert_eq!(plain(r"a\:b\\c\u0041").unwrap(), r"a:b\cA");
        assert_eq!(plain(r"\ud83d\udc4d!").unwrap(), "👍!");
        assert_eq!(plain(r"\\u0041u12").unwrap(), r"\u0041u12");
        for s in [r"\u00g1", r"\u+041", r"\u004"] {
            assert!(plain(s).is_err(), "{s}");
        }
        assert_eq!(plain(&escaped("a+b (c) \\ \"d\"")).unwrap(), "a+b (c) \\ \"d\"");
    }
}
