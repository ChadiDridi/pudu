//! `intervals`: words that have to be near each other, by rules that can be in each other.

use std::collections::HashMap;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value};

use super::ask::{illegal, refused, wrong, Options, Pattern};
use super::text::{Asked, Cut, Edits, Fuzzy, Graph};
use super::{Ctx, Q};
use crate::analysis::{regexp, Analyzer, Token};
use crate::docs::Program;
use crate::error::{token, EsError};
use crate::mapping::Target;
use crate::score::{Alike, Beside, Intervals, Nothing, Place, Source, Test, TooMany};
use crate::script::V;

/// How deep rules may be in each other.
const DEEPEST: usize = 30;

const RULES: &str = "match, any_of, all_of, prefix, wildcard, regexp, range";

/// What a rule asks for.
enum What {
    Match {
        text: String,
        gaps: i64,
        ordered: bool,
    },
    /// Words that start with something, or that a pattern accepts.
    Like(&'static str, String),
    Fuzzy(String, Fuzzy),
    /// Both ends, and whether they are part of it.
    Range([(String, bool); 2]),
    All {
        rules: Vec<Rule>,
        gaps: i64,
        ordered: bool,
    },
    Any(Vec<Rule>),
}

struct Rule {
    what: What,
    filter: Option<Box<Filter>>,
    /// Another field to look for the words in.
    field: Option<String>,
    analyzer: Option<String>,
}

enum Filter {
    Rule(String, Rule),
    Script(Program),
}

fn unlike<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("x_content_parse_exception", m).into())
}

/// The options of a rule, of which each has to be of the right kind.
struct Said<'v> {
    name: &'static str,
    map: &'v Map<String, Value>,
}

impl<'v> Said<'v> {
    fn new(name: &'static str, v: &'v Value, known: &[&str]) -> Result<Said<'v>> {
        let Some(map) = v.as_object() else {
            return unlike(format!("[{name}] Expected START_OBJECT but was: {}", token(v)));
        };
        match map.keys().find(|k| !known.contains(&k.as_str())) {
            Some(k) => unlike(format!("[{name}] unknown field [{k}]")),
            None => Ok(Said { name, map }),
        }
    }

    fn of(&self, k: &str, kinds: &[&str]) -> Result<Option<&'v Value>> {
        match self.map.get(k) {
            Some(v) if !kinds.contains(&token(v)) => {
                unlike(format!("[{}] {k} doesn't support values of type: {}", self.name, token(v)))
            }
            v => Ok(v),
        }
    }

    fn text(&self, k: &str) -> Result<Option<String>> {
        Ok(self.of(k, &["VALUE_STRING"])?.map(super::text))
    }

    fn needs(&self, k: &str) -> Result<String> {
        match self.text(k)? {
            Some(s) => Ok(s),
            None => illegal(format!("Required [{k}]")),
        }
    }

    /// The error if what is in an option makes no sense.
    fn failed<T>(&self, k: &str) -> Result<T> {
        unlike(format!("[{}] failed to parse field [{k}]", self.name))
    }

    fn whole(&self, k: &str, usual: i64) -> Result<i64> {
        let Some(v) = self.of(k, &["VALUE_NUMBER", "VALUE_STRING"])? else { return Ok(usual) };
        match v.as_f64().or_else(|| super::text(v).parse().ok()) {
            None => self.failed(k),
            Some(n) if n.trunc() < i32::MIN.into() || n.trunc() > i32::MAX.into() => unlike(format!(
                "Numeric value ({}) out of range of int ({} - {})",
                super::text(v),
                i32::MIN,
                i32::MAX
            )),
            Some(n) => Ok(n as i64),
        }
    }

    fn on(&self, k: &str, usual: bool) -> Result<bool> {
        match self.of(k, &["VALUE_BOOLEAN", "VALUE_STRING"])?.map(super::text).as_deref() {
            None => Ok(usual),
            Some("true") => Ok(true),
            Some("false") => Ok(false),
            Some(_) => self.failed(k),
        }
    }

    /// One end of a range, and whether it is part of it.
    fn end(&self, with: &str, without: &str) -> Result<(String, bool)> {
        match (self.text(with)?, self.text(without)?) {
            (Some(s), None) => Ok((s, true)),
            (None, Some(s)) => Ok((s, false)),
            _ => unlike("Failed to build [range] after last required field arrived"),
        }
    }

    /// Those of an option that has rules in it.
    fn rules(&self, depth: usize) -> Result<Vec<Rule>> {
        let list = match self.of("intervals", &["START_ARRAY", "START_OBJECT"])? {
            Some(Value::Array(l)) => &l[..],
            Some(v) => std::slice::from_ref(v),
            None => return illegal("Required [intervals]"),
        };
        list.iter().map(|v| within(self.name, "intervals", inner(v, depth + 1))).collect()
    }

    fn filter(&self, depth: usize) -> Result<Option<Box<Filter>>> {
        let Some(v) = self.of("filter", &["START_OBJECT"])? else { return Ok(None) };
        let mut l = v.as_object().into_iter().flatten();
        let Some((name, b)) = l.next() else { return wrong("Expected [FIELD_NAME] but got [END_OBJECT]") };
        if l.next().is_some() {
            return wrong("Expected [END_OBJECT] but got [FIELD_NAME]");
        }
        if name == "script" {
            if !b.is_object() {
                return unlike(format!("[script] Expected START_OBJECT but was: {}", token(b)));
            }
            if b.get("source").is_none() && b.get("id").is_none() {
                return self.failed("filter");
            }
            return Ok(Some(Box::new(Filter::Script(Program::about("interval", b)?))));
        }
        if !b.is_object() {
            return wrong(format!("Expected [START_OBJECT] but got [{}]", token(b)));
        }
        let rule = within(self.name, "filter", inner(b, depth + 1))?;
        Ok(Some(Box::new(Filter::Rule(name.clone(), rule))))
    }
}

/// If something is missing in a rule, the error is about the one that it is in.
fn within<T>(name: &str, k: &str, r: Result<T>) -> Result<T> {
    r.or_else(|e| match e.downcast_ref::<EsError>() {
        Some(e) if e.kind == "illegal_argument_exception" => {
            unlike(format!("[{name}] failed to parse field [{k}]"))
        }
        _ => Err(e),
    })
}

/// A rule in another one, where nothing else may be beside it.
fn inner(v: &Value, depth: usize) -> Result<Rule> {
    if depth > DEEPEST {
        return refused(format!("[intervals] has more than {DEEPEST} rules in each other"));
    }
    let Some(o) = v.as_object() else {
        return wrong(format!("Expected [START_OBJECT] but got [{}]", token(v)));
    };
    let mut l = o.iter();
    let Some((name, b)) = l.next() else { return wrong("Expected [FIELD_NAME] but got [END_OBJECT]") };
    let rule = Rule::parse(name, b, depth)?;
    match l.next() {
        Some(_) => wrong("Expected [END_OBJECT] but got [FIELD_NAME]"),
        None => Ok(rule),
    }
}

impl Rule {
    fn parse(name: &str, b: &Value, depth: usize) -> Result<Rule> {
        // Which options there are, with those that say where to look at the end.
        let known: (&'static str, &[&str]) = match name {
            "match" => ("match", &["query", "max_gaps", "ordered", "filter", "analyzer", "use_field"]),
            "prefix" => ("prefix", &["prefix", "analyzer", "use_field"]),
            "wildcard" => ("wildcard", &["pattern", "analyzer", "use_field"]),
            "regexp" => ("regexp", &["pattern", "analyzer", "use_field"]),
            "fuzzy" => {
                ("fuzzy", &["term", "prefix_length", "transpositions", "fuzziness", "analyzer", "use_field"])
            }
            "range" => ("range", &["gte", "gt", "lte", "lt", "analyzer", "use_field"]),
            "all_of" => ("all_of", &["intervals", "max_gaps", "ordered", "filter"]),
            "any_of" => ("any_of", &["intervals", "filter"]),
            _ => return wrong(format!("Unknown interval type [{name}], expecting one of [{RULES}]")),
        };
        let s = Said::new(known.0, b, known.1)?;
        let (field, analyzer) = (s.text("use_field")?, s.text("analyzer")?);
        let mut filter = None;
        let what = match known.0 {
            "match" => {
                let (gaps, ordered) = (s.whole("max_gaps", -1)?, s.on("ordered", false)?);
                filter = s.filter(depth)?;
                What::Match { text: s.needs("query")?, gaps, ordered }
            }
            "all_of" => {
                let (gaps, ordered) = (s.whole("max_gaps", -1)?, s.on("ordered", false)?);
                filter = s.filter(depth)?;
                What::All { rules: s.rules(depth)?, gaps, ordered }
            }
            "any_of" => {
                filter = s.filter(depth)?;
                What::Any(s.rules(depth)?)
            }
            "fuzzy" => {
                let edits = match b.get("fuzziness") {
                    None => Edits::Auto(3, 6),
                    Some(v) => Edits::parse(v).or_else(|_| s.failed("fuzziness"))?,
                };
                let (prefix, swaps) = (s.whole("prefix_length", 0)?, s.on("transpositions", true)?);
                let word = s.needs("term")?;
                let Ok(prefix) = usize::try_from(prefix) else {
                    return refused("prefixLength cannot be negative.");
                };
                What::Fuzzy(word, Fuzzy { edits, prefix, expansions: usize::MAX, swaps })
            }
            "range" => What::Range([s.end("gte", "gt")?, s.end("lte", "lt")?]),
            k => What::Like(k, s.needs(known.1[0])?),
        };
        Ok(Rule { what, filter, field, analyzer })
    }
}

/// The words that are asked for, each with a number.
#[derive(Default)]
struct Words {
    list: Vec<(Arc<Place>, String)>,
    known: HashMap<(String, String), u32>,
}

impl Words {
    fn of(&mut self, place: &Arc<Place>, w: String) -> u32 {
        let next = self.list.len() as u32;
        *self.known.entry((place.path.clone(), w.clone())).or_insert_with(|| {
            self.list.push((place.clone(), w));
            next
        })
    }
}

/// Too many ways to put parts together.
fn fits(s: Result<Source, TooMany>) -> Result<Source> {
    s.or_else(|_| illegal("Too many disjunctions to expand"))
}

/// Some that are near each other. No limit is -1.
fn near(l: Vec<Source>, gaps: i64, ordered: bool) -> Result<Source> {
    if l.is_empty() {
        return Ok(Source::Nothing);
    }
    let one = l.len() == 1;
    if gaps == 0 && ordered && !one {
        return fits(Source::block(l));
    }
    let all = if ordered { Source::ordered(l) } else { Source::unordered(l) };
    if gaps == -1 || one {
        Ok(all)
    } else {
        fits(all.gaps(gaps))
    }
}

impl Ctx<'_> {
    pub fn intervals(&self, b: &Value) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return wrong("[intervals] query malformed, no start_object after query name");
        };
        let mut l = o.iter();
        let Some((field, v)) = l.next() else { return wrong("Expected [FIELD_NAME] but got [END_OBJECT]") };
        let Some(rules) = v.as_object() else {
            return wrong(format!("Expected [START_OBJECT] but got [{}]", token(v)));
        };
        let mut rule: Option<(&str, Rule)> = None;
        for (name, b) in rules.iter().filter(|(k, _)| *k != "boost" && *k != "_name") {
            if let Some((first, _)) = &rule {
                let m = format!("Only one interval rule can be specified, found [{first}] and [{name}]");
                return wrong(m);
            }
            rule = Some((name, Rule::parse(name, b, 0)?));
        }
        let Some((_, rule)) = rule else { return wrong("Missing intervals from interval query definition") };
        if l.next().is_some() {
            return wrong("Expected [END_OBJECT] but got [FIELD_NAME]");
        }
        // What it is, is looked at by those who asked for this query.
        Options::new("intervals", Some(rules)).boost()?;
        let a = self.asked(field);
        if self.is_missing(&a) && field != "_id" {
            return Ok(Box::new(Nothing));
        }
        let mut words = Words::default();
        let source = self.source((&a, &a), &rule, &mut words)?;
        self.spend(words.list.len())?;
        if source == Source::Nothing {
            return Ok(Box::new(Nothing));
        }
        Ok(Box::new(Intervals { path: field.clone(), words: words.list, source }))
    }

    /// Where the words of a field are, or an error if that is not known.
    fn known_places<'a>(&self, a: &'a Asked) -> Result<&'a Arc<Place>> {
        let ty = self.mapping.type_name(self.mapping.real(&a.name));
        let place = a.place.as_ref().filter(|p| p.text().is_some() && matches!(a.of, Target::Text(_)));
        let Some(place) = place.filter(|_| ["text", "match_only_text"].contains(&ty)) else {
            return refused(format!(
                "Can only use interval queries on text fields - not on [{}] {}",
                a.name,
                self.which_is(&a.name)
            ));
        };
        if !a.placed() || self.searchable(&a.name, &a.of).is_err() {
            return refused(format!(
                "Cannot create intervals over field [{}] with no positions indexed",
                a.name
            ));
        }
        Ok(place)
    }

    /// Where the words are of a field that is read although nobody asked whether it is one for that. None if
    /// it has no words at all.
    fn read<'a>(&self, a: &'a Asked) -> Result<Option<&'a Arc<Place>>> {
        let indexed = matches!(a.of, Target::Text(_) | Target::Keyword(_)) && self.rules(&a.of).index;
        match a.place.as_ref().filter(|_| indexed) {
            Some(p) if a.placed() => Ok(Some(p)),
            None => Ok(None),
            _ => illegal(format!(
                "Cannot create an IntervalIterator over field {} because it has no indexed positions",
                a.name
            )),
        }
    }

    /// What a rule asks for. Its words are those of the first field, and are made the way the second one makes
    /// them: a filter of a rule with `use_field` is about the field of the query again, but keeps that.
    fn source(&self, (a, like): (&Asked, &Asked), rule: &Rule, words: &mut Words) -> Result<Source> {
        let used = rule.field.as_ref().map(|f| self.asked(f));
        if used.as_ref().is_some_and(|a| self.is_missing(a)) {
            return Ok(Source::Nothing);
        }
        let source = match &rule.what {
            What::All { rules, gaps, ordered } => {
                let l: Result<Vec<_>> = rules.iter().map(|r| self.source((a, like), r, words)).collect();
                near(l?, *gaps, *ordered)?
            }
            What::Any(rules) => {
                let l: Result<Vec<_>> = rules.iter().map(|r| self.source((a, like), r, words)).collect();
                Source::or(l?)
            }
            _ => match &used {
                None => self.words_of((a, like), rule, words)?,
                Some(a) => Source::Kept(Box::new(self.words_of((a, a), rule, words)?)),
            },
        };
        match rule.filter.as_deref() {
            None => Ok(source),
            Some(Filter::Rule(how, rule)) => {
                let other = self.source((a, used.as_ref().unwrap_or(like)), rule, words)?;
                fits(match how.as_str() {
                    "containing" => source.beside(other, Beside::Containing),
                    "contained_by" => source.beside(other, Beside::ContainedBy),
                    "not_containing" => source.beside(other, Beside::NotContaining),
                    "not_contained_by" => source.beside(other, Beside::NotContainedBy),
                    "overlapping" => source.beside(other, Beside::Overlapping),
                    "not_overlapping" => source.beside(other, Beside::NotOverlapping),
                    "before" => source.before(other),
                    "after" => source.after(other),
                    _ => return refused(format!("Unknown filter type [{how}]")),
                })
            }
            Some(Filter::Script(p)) => {
                let (p, failure) = (p.clone(), self.failure.clone());
                let test = move |start: i64, end: i64, gaps: i64| {
                    let one = |(k, n): (&str, i64)| (k.to_string(), V::Int(n));
                    let own = [("start", start), ("end", end), ("gaps", gaps)].map(one);
                    match p.eval(vec![], vec![("interval", V::map(own.into_iter().collect()))]) {
                        Ok(V::Bool(b)) => b,
                        Ok(v) => {
                            failure.set(format!(
                                "the script of a filter has to say true or false, not [{}]",
                                v.text()
                            ));
                            false
                        }
                        Err(e) => {
                            failure.set(e);
                            false
                        }
                    }
                };
                Ok(Source::Test(Box::new(source), Test(Arc::new(test))))
            }
        }
    }

    /// Where the words are that a rule asks for by itself.
    fn words_of(&self, (a, of): (&Asked, &Asked), rule: &Rule, words: &mut Words) -> Result<Source> {
        let analyzer = match (&rule.analyzer, of.place.as_ref().and_then(|p| p.text())) {
            (_, None) => return self.known_places(of).map(|_| Source::Nothing),
            (Some(n), _) => &self.analyzer_named(n, "intervals")?,
            (_, Some(t)) => &t.search,
        };
        if let What::Match { text, .. } = &rule.what {
            // Without words nobody asks what kind of field it is.
            if Cut::new(analyzer, text)?.words.is_empty() {
                return Ok(Source::Nothing);
            }
        }
        let own = self.known_places(of)?;
        let place = if a.name == of.name { own } else { self.read(a)?.unwrap_or(own) };
        // Nothing is there if the field is one that has no words.
        let none = a.name != of.name && self.read(a)?.is_none();
        let like = |shown: String, p: Pattern, words: &mut Words| {
            let l = self.words_like(place, &p, super::text::MOST_CLAUSES + 1)?;
            self.spend(l.len())?;
            let l = l.into_iter().map(|w| words.of(place, w)).collect();
            Ok(Source::Like(Alike { how: shown.into(), start: p.start, accept: Some(p.accept) }, l))
        };
        if none {
            return Ok(Source::Like(Alike { how: "".into(), start: String::new(), accept: None }, vec![]));
        }
        match &rule.what {
            What::Match { text, gaps, ordered } => {
                self.cut_text(analyzer, place, (text, *gaps, *ordered), words)
            }
            What::Like("prefix", s) => {
                let start = analyzer.form(s);
                let starts = own.text().and_then(|t| t.starts).filter(|(_, max)| start.len() <= *max);
                if let Some((min, max)) = starts {
                    // Elasticsearch looks for a start that is as long as those that are kept, or for the word itself.
                    let long = start.chars().count() + min.saturating_sub(start.len());
                    let (kept, word) = ((min..=max).contains(&long), start.clone());
                    let accept =
                        move |w: &str| w == word || (kept && w.chars().nth(long.max(1) - 1).is_some());
                    let p = Pattern { start, shown: String::new(), accept: Arc::new(accept) };
                    // Those are the ones of the field itself, not of another one that is read instead.
                    let l = self.words_like(own, &p, super::text::MOST_CLAUSES + 1)?;
                    self.spend(l.len())?;
                    let mut l: Vec<u32> = l.into_iter().map(|w| words.of(own, w)).collect();
                    if own.path != place.path {
                        l.push(words.of(place, p.start.clone()));
                    }
                    return Ok(Source::Like(
                        Alike {
                            how: format!("start {}", p.start).into(),
                            start: p.start,
                            accept: Some(p.accept),
                        },
                        l,
                    ));
                }
                // All words are the same to Lucene, no matter how they are asked for.
                let shown = if start.is_empty() { "*".to_string() } else { format!("prefix {start}") };
                like(shown, Pattern { start, shown: String::new(), accept: Arc::new(|_| true) }, words)
            }
            What::Like(kind, s) => {
                let s = analyzer.form(s);
                let p = match *kind {
                    "wildcard" => self.wildcard_form(of, &s, false)?,
                    _ => self.regexp_form(of, &s, regexp::ALL, false)?,
                };
                // The same is true for a pattern that is only a word.
                let same = s == "*" || s.chars().all(char::is_alphanumeric);
                like(if same { s } else { format!("{kind} {s}") }, p, words)
            }
            What::Fuzzy(s, f) => {
                let s = analyzer.form(s);
                let l = self.similar(place, &s, f)?;
                self.spend(l.len())?;
                let l = l.into_iter().map(|w| words.of(place, w.0)).collect();
                let how = format!("fuzzy {s} {} {} {}", f.edits.of(&s), f.prefix, f.swaps);
                Ok(Source::Like(Alike { how: how.into(), start: String::new(), accept: None }, l))
            }
            What::Range([lo, hi]) => {
                let (lo, hi) = ((analyzer.form(&lo.0), lo.1), (analyzer.form(&hi.0), hi.1));
                let shown = format!("range {lo:?} {hi:?}");
                let accept =
                    move |w: &str| (w > &*lo.0 || (lo.1 && w == lo.0)) && (w < &*hi.0 || (hi.1 && w == hi.0));
                let p = Pattern { start: String::new(), shown: String::new(), accept: Arc::new(accept) };
                like(shown, p, words)
            }
            What::All { .. } | What::Any(_) => Ok(Source::Nothing),
        }
    }

    /// The words of a text, as Lucene's `IntervalBuilder` puts them together.
    fn cut_text(
        &self,
        analyzer: &Analyzer,
        place: &Arc<Place>,
        (text, gaps, ordered): (&str, i64, bool),
        words: &mut Words,
    ) -> Result<Source> {
        let cut = Cut::new(analyzer, text)?;
        let l = &cut.words[..];
        // Words that were left out before one are part of it.
        let far = |s: Source, w: &Token| match w.inc {
            0 | 1 => s,
            n => s.extend(i64::from(n) - 1, 0),
        };
        let mut row = |l: &[Token]| -> Vec<Source> {
            l.iter().map(|w| far(Source::Word(words.of(place, w.text.clone())), w)).collect()
        };
        if let [w] = l {
            return Ok(Source::Word(words.of(place, w.text.clone())));
        }
        if l.iter().any(|w| w.len > 1) {
            let (g, mut parts) = (Graph::new(l), Vec::new());
            for at in g.joints().windows(2) {
                let ways = g.ways(at[0], at[1])?;
                if g.splits(at[0]) {
                    let l: Result<Vec<_>> = ways.iter().map(|w| near(row(w), 0, true)).collect();
                    parts.push(Source::or(l?));
                } else if let Some(way) = ways.first() {
                    parts.extend(row(way));
                }
            }
            return near(parts, gaps, ordered);
        }
        let mut parts = Vec::new();
        for l in l.chunk_by(|_, b| b.inc == 0) {
            let same = l.iter().map(|w| Source::Word(words.of(place, w.text.clone()))).collect();
            parts.push(far(Source::or(same), &l[0]));
        }
        near(parts, gaps, ordered)
    }
}
