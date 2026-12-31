//! `phrase`: the whole text with other words where these make more sense, judged by which words of the index
//! follow each other.
//!
//! The steps are those of `NoisyChannelSpellChecker` and what belongs to it in OpenSearch 2.11.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value};
use tantivy::collector::Count;
use tantivy::Searcher;

use super::spell::{Similar, Spelling, When};
use super::{
    flag, int, is_plain, malformed, no_parse, real, wrong, Asked, Choice, Common, Entry, Source, MOST_WORDS,
};
use crate::analysis::Analyzer;
use crate::error::{token, EsError};
use crate::fields::text;
use crate::halt;
use crate::score;

/// How many ways of putting words together are tried at most.
const MOST_TRIED: usize = 20_000_000;

pub struct Phrase {
    /// What is between words that are one in the index.
    separator: String,
    /// How likely it is that a word that is in the index is right.
    likely: f64,
    /// How much more than the text itself something has to count.
    confidence: f32,
    /// How many words may be wrong, or what share of them.
    errors: f32,
    grams: Option<usize>,
    /// Whether there have to be single words.
    single: bool,
    /// From so many words on, nothing is suggested.
    limit: usize,
    generators: Vec<Generator>,
    model: Model,
    tags: Option<(String, String)>,
    collate: Option<Collate>,
}

/// Where words that could have been meant come from.
struct Generator {
    field: String,
    size: usize,
    how: Spelling,
    before: Option<String>,
    after: Option<String>,
}

/// How much words that follow each other count if the index does not have all of them together.
#[derive(Clone, Copy)]
enum Model {
    Backoff(f64),
    Laplace(f64),
    /// How much three, two and single words count.
    Linear(f64, f64, f64),
}

/// A query that shows whether something can be found with a suggestion.
struct Collate {
    query: String,
    params: Map<String, Value>,
    /// Show also those with which nothing can be found.
    all: bool,
}

/// `null` for a text is the same as none.
fn number(v: &Value) -> Result<f32> {
    Ok(real(v)? as f32)
}

impl Phrase {
    pub fn parse(o: &Map<String, Value>, c: &mut Common) -> Result<Phrase> {
        let mut p = Phrase {
            separator: " ".into(),
            likely: f64::from(0.95f32),
            confidence: 1.0,
            errors: 0.5,
            grams: None,
            single: true,
            limit: 10,
            generators: vec![],
            model: Model::Backoff(0.4),
            tags: None,
            collate: None,
        };
        for (k, v) in o {
            match (k.as_str(), v) {
                ("direct_generator", Value::Array(l)) => {
                    for v in l {
                        let Some(o) = v.as_object() else {
                            return malformed(format!("suggester[phrase] doesn't support field [{k}]"));
                        };
                        p.generators.push(Generator::parse(o)?);
                    }
                }
                ("smoothing", Value::Object(o)) => {
                    for (k, v) in o {
                        p.model = Model::parse(k, v)?;
                    }
                }
                ("highlight", Value::Object(o)) => {
                    let (mut before, mut after) = (None, None);
                    for (k, v) in o.iter().filter(|x| is_plain(x.1)) {
                        match k.as_str() {
                            "pre_tag" => before = Some(text(v)),
                            "post_tag" => after = Some(text(v)),
                            _ => {
                                return malformed(format!(
                                    "suggester[phrase][highlight] doesn't support field [{k}]"
                                ))
                            }
                        }
                    }
                    p.tags = match (before, after) {
                        (Some(a), Some(b)) => Some((a, b)),
                        (None, None) => None,
                        _ => return wrong("Pre and post tag must both be null or both not be null."),
                    };
                }
                ("collate", Value::Object(o)) => p.collate = Collate::parse(o)?,
                (_, Value::Array(_) | Value::Object(_)) => {
                    return malformed(format!("suggester[phrase]  doesn't support array field [{k}]"));
                }
                (_, v) if is_plain(v) => {
                    if !c.take(k, v)? && !p.take(k, v)? {
                        return malformed(format!("suggester[phrase] doesn't support field [{k}]"));
                    }
                }
                _ => return malformed(format!("suggester[phrase] doesn't support field [{k}]")),
            }
        }
        Ok(p)
    }

    fn take(&mut self, k: &str, v: &Value) -> Result<bool> {
        match k {
            "real_word_error_likelihood" => match number(v)? {
                n if n > 0.0 => self.likely = n.into(),
                _ => return wrong("real_word_error_likelihood must be > 0.0"),
            },
            "confidence" => match number(v)? {
                n if n >= 0.0 => self.confidence = n,
                _ => return wrong("confidence must be >= 0.0"),
            },
            "separator" => self.separator = text(v),
            "max_errors" => match number(v)? {
                n if n > 0.0 => self.errors = n,
                _ => return wrong("max_error must be > 0.0"),
            },
            "gram_size" => match int(v)? {
                n if n >= 1 => self.grams = Some(n as usize),
                _ => return wrong("gramSize must be >= 1"),
            },
            "force_unigrams" => self.single = flag(v)?,
            "token_limit" => match int(v)? {
                n if n >= 1 => self.limit = n as usize,
                _ => return wrong("token_limit must be >= 1"),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Generator {
    fn of(field: &str) -> Generator {
        Generator { field: field.into(), size: 5, how: Spelling::default(), before: None, after: None }
    }

    fn parse(o: &Map<String, Value>) -> Result<Generator> {
        let mut g = Generator::of("");
        let mut named = false;
        for (k, v) in o {
            let bad = || {
                EsError::bad(
                    "x_content_parse_exception",
                    format!("[direct_generator] failed to parse field [{k}]"),
                )
            };
            if !is_plain(v) {
                let m = format!("[direct_generator] {k} doesn't support values of type: {}", token(v));
                return Err(EsError::bad("x_content_parse_exception", m).into());
            }
            match k.as_str() {
                "field" => (g.field, named) = (text(v), true),
                "size" => g.size = int(v).ok().filter(|n| *n > 0).ok_or_else(bad)? as usize,
                "pre_filter" => g.before = Some(text(v)),
                "post_filter" => g.after = Some(text(v)),
                "suggest_mode" => {
                    let v = text(v).to_lowercase();
                    g.how.when = match When::named(&v) {
                        Some(w) => w,
                        None => return wrong(format!("Illegal suggest mode {v}")),
                    };
                }
                "sort" | "string_distance" => drop(g.how.take(k, v)?),
                k => match g.how.take(k, v) {
                    Ok(true) => {}
                    Ok(false) => {
                        let m = format!("[direct_generator] unknown field [{k}]");
                        return Err(EsError::bad("x_content_parse_exception", m).into());
                    }
                    Err(_) => return Err(bad().into()),
                },
            }
        }
        if !named {
            return wrong("Required [field]");
        }
        Ok(g)
    }
}

impl Model {
    fn parse(k: &str, v: &Value) -> Result<Model> {
        let Some(o) = v.as_object() else {
            return malformed(format!("[smoothing] unknown token [{}] after [{k}]", token(v)));
        };
        let one = |k: &str, usual: f64| o.get(k).filter(|v| is_plain(v)).map_or(Ok(usual), real);
        Ok(match k {
            "stupid_backoff" => Model::Backoff(one("discount", 0.4)?),
            "laplace" => Model::Laplace(one("alpha", 0.5)?),
            // Elasticsearch writes about the longer name and takes only the other one.
            "linear" | "linear_interpolation" => {
                let names = ["trigram_lambda", "bigram_lambda", "unigram_lambda"];
                if let Some(k) = o.keys().find(|k| !names.contains(&k.as_str())) {
                    return wrong(format!(
                        "suggester[phrase][smoothing][linear] doesn't support field [{k}]"
                    ));
                }
                let mut l = [0.0; 3];
                for (x, k) in l.iter_mut().zip(names) {
                    *x = one(k, 0.0)?;
                    if *x < 0.0 {
                        return wrong(format!("{k} must be positive"));
                    }
                }
                if (l.iter().sum::<f64>() - 1.0).abs() > 0.001 {
                    return wrong("linear smoothing lambdas must sum to 1");
                }
                Model::Linear(l[0], l[1], l[2])
            }
            k => return wrong(format!("suggester[phrase] doesn't support object field [{k}]")),
        })
    }
}

impl Collate {
    fn parse(o: &Map<String, Value>) -> Result<Option<Collate>> {
        let (mut query, mut params, mut all) = (None, Map::new(), false);
        let script = |m: String| Err(EsError::bad("x_content_parse_exception", m).into());
        for (k, v) in o {
            match (k.as_str(), v) {
                ("query", Value::String(s)) => query = Some(s.clone()),
                ("query", Value::Object(o)) => {
                    for (k, v) in o {
                        match (k.as_str(), v) {
                            ("source" | "inline", Value::String(s)) => query = Some(s.clone()),
                            ("source" | "inline", v @ Value::Object(_)) => query = Some(v.to_string()),
                            ("id" | "stored", _) => {
                                let m = format!("unable to find script [{}] in cluster state", text(v));
                                return Err(EsError::new(404, "resource_not_found_exception", m).into());
                            }
                            ("params" | "options" | "lang", _) => {}
                            _ => return script(format!("[script] unknown field [{k}]")),
                        }
                    }
                    if query.is_none() {
                        return wrong(
                            "must specify either [source] for an inline script or [id] for a stored script",
                        );
                    }
                }
                ("params", Value::Object(o)) => params = o.clone(),
                ("prune", v) if is_plain(v) => match v {
                    Value::Bool(_) | Value::String(_) if flag(v).is_ok() => all = flag(v)?,
                    _ => {
                        return malformed("suggester[phrase][collate] prune must be either 'true' or 'false'")
                    }
                },
                ("query" | "params" | "prune", v) => {
                    let m = format!("[collate] {k} doesn't support values of type: {}", token(v));
                    return script(m);
                }
                _ => {
                    return malformed(format!("suggester[phrase][collate] doesn't support field [{k}]"));
                }
            }
        }
        Ok(query.map(|query| Collate { query, params, all }))
    }

    /// The query for one suggestion.
    fn query(&self, said: &str) -> Result<Value> {
        let said = Value::from(said);
        let text = filled(&self.query, |k| if k == "suggestion" { Some(&said) } else { self.params.get(k) })?;
        match serde_json::from_str(&text) {
            Ok(v) => Ok(v),
            Err(e) if e.is_eof() => {
                Err(EsError::bad("x_content_e_o_f_exception", "Unexpected end of file").into())
            }
            Err(e) => Err(EsError::bad("x_content_parse_exception", e.to_string()).into()),
        }
    }
}

/// Puts values in the places of their names in a template: `{{name}}` as a part of a JSON text, and `{{{name}}}` as
/// it is.
fn filled<'v>(template: &str, value: impl Fn(&str) -> Option<&'v Value>) -> Result<String> {
    let (mut out, mut rest) = (String::new(), template);
    while let Some(at) = rest.find("{{") {
        out.push_str(&rest[..at]);
        rest = &rest[at + 2..];
        let (raw, end) = match rest.strip_prefix('{') {
            Some(r) => {
                rest = r;
                (true, "}}}")
            }
            None => (false, "}}"),
        };
        let Some(to) = rest.find(end) else {
            return Err(EsError::bad(
                "general_script_exception",
                "Improperly closed variable in query-template",
            )
            .into());
        };
        let name = rest[..to].trim();
        rest = &rest[to + end.len()..];
        let (raw, name) = name.strip_prefix('&').map_or((raw, name), |n| (true, n.trim()));
        if name.starts_with(['#', '^', '/', '>', '!', '=']) {
            return no_parse(format!("sections of a template are not supported here: [{{{{{name}}}}}]"));
        }
        let Some(v) = value(name).filter(|v| !v.is_null()) else { continue };
        let v = text(v);
        if raw {
            out.push_str(&v);
        } else {
            let quoted = Value::from(v).to_string();
            out.push_str(&quoted[1..quoted.len() - 1]);
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// A word that could be there.
#[derive(Clone, Debug)]
struct Candidate {
    word: Arc<str>,
    /// How often it is in the index.
    times: u64,
    /// How much it is like the one that was given.
    like: f64,
    score: f64,
    /// Whether it is the one that was given.
    own: bool,
}

/// A word of the text, and what else could have been meant.
struct Slot {
    own: Candidate,
    other: Vec<Candidate>,
}

/// A field with words, for a generator or the model.
struct Words<'s> {
    place: Arc<score::Place>,
    searcher: &'s Searcher,
    /// How often there is a word at all, and how many documents and different words there are.
    all: u64,
    docs: u64,
    words: u64,
    times: RefCell<HashMap<String, u64>>,
}

impl<'s> Words<'s> {
    /// None if the field has no words here.
    fn open(place: Option<Arc<score::Place>>, searcher: &'s Searcher) -> Result<Option<Words<'s>>> {
        let Some(place) = place else { return Ok(None) };
        let l = place.vocabulary(searcher)?;
        let docs = searcher.segment_readers().iter().map(|r| u64::from(r.max_doc())).sum();
        if l.iter().all(|v| v.words == 0) {
            return Ok(None);
        }
        let all = l.iter().map(|v| v.times).sum();
        // How many different ones there are in several segments is not known, and Lucene then takes this.
        let words = if let [one] = &l[..] { one.words } else { docs };
        Ok(Some(Words { place, searcher, all, docs, words, times: RefCell::default() }))
    }

    fn times(&self, word: &str) -> Result<u64> {
        if let Some(n) = self.times.borrow().get(word) {
            return Ok(*n);
        }
        let n = self.place.times(self.searcher, word)?;
        self.times.borrow_mut().insert(word.into(), n);
        Ok(n)
    }

    fn score(&self, times: u64, like: f64) -> f64 {
        like * ((times as f64 + 1.0) / (self.all as f64 + 1.0))
    }
}

/// A generator that has words.
struct Open<'g, 's, 'c, 'a> {
    how: &'g Generator,
    source: Source<'c, 'a>,
    words: Words<'s>,
    before: Option<Arc<Analyzer>>,
    after: Option<Arc<Analyzer>>,
    /// How sure it is that a word is right if it is there.
    likely: f64,
}

/// Rounds like Java does.
fn round(f: f64) -> i64 {
    (f + 0.5).floor() as i64
}

impl Open<'_, '_, '_, '_> {
    fn before(&self, word: &str) -> String {
        match &self.before {
            Some(a) => a.tokens(word).pop().map(|t| t.text).unwrap_or_default(),
            None => word.into(),
        }
    }

    /// A word of the text itself.
    fn own(&self, word: &str) -> Result<Candidate> {
        let times = self.words.times(&self.before(word))?;
        Ok(Candidate { word: word.into(), times, like: 1.0, score: self.words.score(times, 1.0), own: true })
    }

    /// Adds what could have been meant instead of a word.
    fn draw(&self, s: &mut Slot) -> Result<()> {
        let word = self.before(&s.own.word);
        let mut how = self.how.how.clone();
        if how.when != When::Always {
            let docs = self.words.place.docs(self.words.searcher, &word)?;
            let flat =
                if how.least >= 1.0 { how.least as i64 } else { (self.words.docs as f32 * how.least) as i64 };
            // Another word has to be in many more documents than one that is there.
            let least = match docs {
                0 => 0,
                n => {
                    let n = n as f64;
                    let more = (n - flat as f64).log10() * (1.0 / 5f64.log10());
                    round(n * more + 1.0).clamp(0, i32::MAX.into())
                }
            };
            if least == i64::from(i32::MAX) {
                return Ok(());
            }
            how.least = how.least.max(least as f32);
        }
        let mut new: Vec<Candidate> = Vec::new();
        let mut add = |c: Candidate| {
            if !new.iter().any(|x| x.word == c.word) {
                new.push(c);
            }
        };
        for Similar { word, score, .. } in how.similar(&self.source, &word, self.how.size)? {
            let (times, like) = (self.words.times(&word)?, f64::from(score));
            let score = self.words.score(times, like);
            let c = Candidate { word: word.as_str().into(), times, like, score, own: false };
            let Some(a) = &self.after else {
                add(c);
                continue;
            };
            for t in a.tokens(&word) {
                let same = t.inc > 0 && t.text == word;
                add(Candidate {
                    word: t.text.into(),
                    like: if same { like } else { self.likely },
                    ..c.clone()
                });
            }
        }
        for c in s.other.drain(..) {
            add(c);
        }
        new.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.word.cmp(&b.word)));
        s.other = new;
        Ok(())
    }
}

/// Judges how much sense words make together.
struct Judge<'s> {
    words: Words<'s>,
    model: Model,
    separator: String,
    likely: f64,
    grams: usize,
}

const LITTLE: f64 = 0.00000000001;

impl Judge<'_> {
    fn one(&self, w: &Candidate) -> Result<f64> {
        let (n, all, words) =
            (self.words.times(&w.word)? as f64, self.words.all as f64, self.words.words as f64);
        Ok(match self.model {
            Model::Laplace(a) => (a + n) / (all + a * words),
            _ => (1.0 + n) / (all + words),
        })
    }

    fn joined(&self, l: &[&Candidate]) -> Result<u64> {
        let l: Vec<&str> = l.iter().map(|c| &*c.word).collect();
        self.words.times(&l.join(&self.separator))
    }

    fn two(&self, w: &Candidate, before: &Candidate) -> Result<f64> {
        let n = self.joined(&[before, w])?;
        Ok(match self.model {
            Model::Backoff(less) if n < 1 => less * self.one(w)?,
            Model::Backoff(_) => n as f64 / (before.times as f64 + LITTLE),
            Model::Laplace(a) => (a + n as f64) / (before.times as f64 + a * self.words.words as f64),
            Model::Linear(_, _, one) if n < 1 => one * self.one(w)?,
            Model::Linear(_, two, one) => {
                two * (n as f64 / (0.5 + before.times as f64)) + one * self.one(w)?
            }
        })
    }

    fn three(&self, w: &Candidate, before: &Candidate, first: &Candidate) -> Result<f64> {
        Ok(match self.model {
            Model::Backoff(less) => {
                let two = self.joined(&[before, w])?;
                if two < 1 {
                    return Ok(less * self.one(w)?);
                }
                match self.joined(&[first, before, w])? {
                    0 => less * (two as f64 / (before.times as f64 + LITTLE)),
                    n => n as f64 / (two as f64 + LITTLE),
                }
            }
            Model::Laplace(a) => {
                let (three, two) = (self.joined(&[first, before, w])?, self.joined(&[before, w])?);
                (a + three as f64) / (two as f64 + a * self.words.words as f64)
            }
            // In this order they are hardly ever found, but that is how it is.
            Model::Linear(much, ..) => match self.joined(&[w, before, first])? {
                0 => self.two(w, before)?,
                n => much * (n as f64 / (1.0 + self.joined(&[w, before])? as f64)) + self.two(w, before)?,
            },
        })
    }

    /// What the word at a place counts after those before it.
    fn score(&self, path: &[&Candidate], at: usize) -> Result<f64> {
        let w = path[at];
        let like = if w.like == 1.0 { self.likely } else { w.like };
        let much = if at == 0 || self.grams == 1 {
            self.one(w)?
        } else if at == 1 || self.grams == 2 {
            self.two(w, path[at - 1])?
        } else {
            self.three(w, path[at - 1], path[at - 2])?
        };
        Ok((like * much).log10())
    }
}

/// A text with other words. The one that counts the least is the greatest.
struct Correction<'x> {
    score: f64,
    path: Vec<&'x Candidate>,
}

impl Correction<'_> {
    fn joined(&self, tags: Option<&(String, String)>) -> String {
        let mut out = String::new();
        for (i, c) in self.path.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            let marks = |i: Option<usize>| i.and_then(|i| self.path.get(i)).is_some_and(|c| !c.own);
            match tags {
                Some((before, after)) if !c.own => {
                    if !marks(i.checked_sub(1)) {
                        out.push_str(before);
                    }
                    out.push_str(&c.word);
                    if !marks(Some(i + 1)) {
                        out.push_str(after);
                    }
                }
                _ => out.push_str(&c.word),
            }
        }
        out
    }
}

impl Ord for Correction<'_> {
    fn cmp(&self, o: &Self) -> Ordering {
        let words = || self.path.iter().map(|c| &c.word).cmp(o.path.iter().map(|c| &c.word));
        o.score.total_cmp(&self.score).then_with(words)
    }
}

impl PartialOrd for Correction<'_> {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl PartialEq for Correction<'_> {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o).is_eq()
    }
}

impl Eq for Correction<'_> {}

/// Tries all ways to put the words together, with only so many of them wrong.
struct Search<'x, 's> {
    slots: &'x [Slot],
    judge: &'x Judge<'s>,
    /// What a way has to count more than.
    least: f64,
    most: usize,
    best: BinaryHeap<Correction<'x>>,
    tried: usize,
}

impl<'x> Search<'x, '_> {
    fn go(&mut self, path: &mut Vec<&'x Candidate>, left: usize, sum: f64) -> Result<()> {
        let slot = &self.slots[path.len()];
        let other = slot.other.iter().take(if left > 0 { usize::MAX } else { 0 });
        for (c, left) in std::iter::once((&slot.own, left)).chain(other.map(|c| (c, left.saturating_sub(1))))
        {
            self.tried += 1;
            if self.tried % 4096 == 0 {
                halt::check()?;
            }
            if self.tried > MOST_TRIED {
                return wrong(format!(
                    "The [phrase] suggester stopped after trying {MOST_TRIED} combinations of words. Lower \
                     [max_errors], [token_limit] or [shard_size]"
                ));
            }
            path.push(c);
            let sum = sum + self.judge.score(path, path.len() - 1)?;
            if path.len() == self.slots.len() {
                self.add(path, sum.exp());
            } else {
                self.go(path, left, sum)?;
            }
            path.pop();
        }
        Ok(())
    }

    fn add(&mut self, path: &[&'x Candidate], score: f64) {
        if score <= self.least || score.is_nan() {
            return;
        }
        let new = Correction { score, path: path.to_vec() };
        if self.best.len() < self.most {
            self.best.push(new);
        } else if self.best.peek().is_some_and(|worst| new < *worst) {
            self.best.pop();
            self.best.push(new);
        }
    }
}

impl Phrase {
    /// What there is for the whole text.
    pub fn entry(&self, from: &Source<'_, '_>, a: &Asked, empty: bool, p: &super::Place) -> Result<Entry> {
        let mut out = Entry {
            text: a.text.clone(),
            offset: 0,
            length: crate::analysis::units(&a.text),
            options: vec![],
            least: f64::from_bits(1),
        };
        let (min, max, single) = from.analyzer.runs.unwrap_or((1, 1, true));
        let usual = [Generator::of(&a.field)];
        let generators = if self.generators.is_empty() {
            if min > 1 && !single && self.single {
                return wrong(format!(
                    "The default candidate generator for phrase suggest can't operate on field: [{}] since it doesn't \
                     emit unigrams. If this is intentional try to set the candidate generator field explicitly",
                    a.field
                ));
            }
            &usual[..]
        } else {
            &self.generators[..]
        };
        let analysis = &from.ctx.mapping.analysis;
        let named = |n: &Option<String>| match n {
            Some(n) => match analysis.analyzer(n) {
                Some(a) => Ok(Some(a)),
                None => wrong(format!("Analyzer [{n}] doesn't exists")),
            },
            None => Ok(None),
        };
        let searcher = from.ctx.searcher;
        let mut open = Vec::new();
        for how in generators {
            let (before, after) = (named(&how.before)?, named(&how.after)?);
            let place = from.ctx.asked(&how.field).place;
            let source = Source { ctx: from.ctx, place: place.clone(), analyzer: from.analyzer.clone() };
            if let Some(words) = Words::open(place.filter(|_| !empty), searcher)? {
                open.push(Open { how, source, words, before, after, likely: self.likely });
            }
        }
        let words = Words::open(from.place.clone().filter(|_| !empty), searcher)?;
        let (Some(words), Some(first)) = (words, open.first()) else { return Ok(out) };
        let mut slots: Vec<Slot> = Vec::new();
        let Some(tokens) = from.analyzer.all(std::slice::from_ref(&a.text), MOST_WORDS) else {
            return wrong(format!("The text of a suggestion has more than {MOST_WORDS} words"));
        };
        let (mut last, mut any) = (-1i64, false);
        for t in &tokens {
            let inc = i64::from(t.inc) - std::mem::replace(&mut last, i64::from(t.inc));
            if self.single && t.kind == "shingle" {
                continue;
            }
            any = true;
            match slots.last_mut() {
                Some(s) if inc == 0 && t.kind == "SYNONYM" => {
                    let word = first.before(&t.text);
                    if first.words.place.docs(searcher, &word)? > 0 {
                        let (times, like) = (first.words.times(&word)?, self.likely);
                        let score = first.words.score(times, like);
                        s.other.push(Candidate {
                            word: t.text.as_str().into(),
                            times,
                            like,
                            score,
                            own: false,
                        });
                    }
                }
                _ => slots.push(Slot { own: first.own(&t.text)?, other: vec![] }),
            }
        }
        if self.single && !any && !tokens.is_empty() {
            let m = "At least one unigram is required but all tokens were ngrams";
            return Err(EsError::new(500, "illegal_state_exception", m).into());
        }
        if slots.is_empty() || slots.len() >= self.limit {
            return Ok(out);
        }
        for s in &mut slots {
            for g in &open {
                g.draw(s)?;
            }
            s.other.truncate(a.each);
        }
        let judge = Judge {
            words,
            model: self.model,
            separator: self.separator.clone(),
            likely: self.likely,
            grams: self.grams.unwrap_or(max),
        };
        if self.confidence > 0.0 {
            let own: Vec<&Candidate> = slots.iter().map(|s| &s.own).collect();
            let mut sum = 0.0;
            for at in 0..own.len() {
                sum += judge.score(&own, at)?;
            }
            out.least = sum.exp() * f64::from(self.confidence);
        }
        let errors = match self.errors {
            n if n >= 1.0 => n as usize,
            n => round(f64::from(n * slots.len() as f32)) as usize,
        };
        let (least, best) = (out.least, BinaryHeap::new());
        let mut s = Search { slots: &slots, judge: &judge, least, most: a.each, best, tried: 0 };
        s.go(&mut Vec::new(), errors.max(1), 0.0)?;
        for c in s.best.into_sorted_vec() {
            let text = c.joined(None);
            let mut found = None;
            if let Some(query) = &self.collate {
                let there = self.finds(from, &query.query(&text)?, p)?;
                if !there && !query.all {
                    continue;
                }
                found = query.all.then_some(there);
            }
            let marked = self.tags.as_ref().map(|t| c.joined(Some(t)));
            let score = c.score as f32;
            if f64::from(score) > out.least {
                out.options.push(Choice { text, score, docs: 0, marked, found });
            }
        }
        Ok(out)
    }

    fn finds(&self, from: &Source<'_, '_>, q: &Value, p: &super::Place) -> Result<bool> {
        let q = from.ctx.visible(from.ctx.parse(q)?)?;
        halt::check()?;
        Ok(p.idx.crew.search(&p.searcher, &q, &Count)? > 0)
    }
}
