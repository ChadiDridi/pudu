//! Text analysis: what a text is cut into, before it goes to the index or is searched for. Names,
//! parameters and results are those of Elasticsearch, which are mostly those of Apache Lucene.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Weak};

use anyhow::{bail, Result};
use parking_lot::Mutex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub mod chars;
mod define;
mod field;
pub mod filters;
pub mod java;
mod languages;
pub mod lists;
pub mod pack;
mod porter;
pub mod regexp;
#[allow(clippy::all)]
#[rustfmt::skip]
mod snowball;
mod stems;
mod synonyms;
mod tables;
mod tokenizers;

use chars::CharFilter;
pub use field::{Similarity, TextField, PAIRS, STARTS};
use filters::Filter;
use tokenizers::Tokenizer;
pub use tokenizers::{units, word, Class};

/// The kind of the token that says where the text ended, which each stream gives last.
pub const END: &str = "";

/// One word of a text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Token {
    pub text: String,
    /// Where it is in the text, in bytes.
    pub start: usize,
    pub end: usize,
    /// How many places it is after the word before.
    pub inc: u32,
    /// Over how many places it reaches.
    pub len: u32,
    pub kind: &'static str,
    /// Whether stemmers leave it alone.
    pub keyword: bool,
}

impl Token {
    /// Another word in the place of this one, which may be a long one that should not be copied for each part.
    fn with(&self, text: String) -> Token {
        let Token { start, end, inc, len, kind, keyword, .. } = *self;
        Token { text, start, end, inc, len, kind, keyword }
    }
}

pub type Words<'a> = Box<dyn Iterator<Item = Token> + 'a>;

/// What is put in the place of a match of a pattern, written like in Java: `$1` is a group.
#[derive(Clone)]
pub struct Replacement(Vec<Piece>);

#[derive(Clone)]
enum Piece {
    Text(String),
    Group(usize),
    Name(String),
}

impl Replacement {
    pub fn new(s: &str, groups: usize) -> Result<Replacement> {
        let (mut out, mut text, mut l) = (Vec::new(), String::new(), s.chars().peekable());
        while let Some(c) = l.next() {
            match c {
                '\\' => match l.next() {
                    Some(c) => text.push(c),
                    None => bail!("character to be escaped is missing"),
                },
                '$' => {
                    out.push(Piece::Text(std::mem::take(&mut text)));
                    if l.next_if_eq(&'{').is_some() {
                        let name: String = l.by_ref().take_while(|c| *c != '}').collect();
                        out.push(Piece::Name(name));
                        continue;
                    }
                    if l.peek().is_none() {
                        bail!("Illegal group reference: group index is missing");
                    }
                    let Some(mut n) = l.next().and_then(|c| c.to_digit(10)).map(|n| n as usize) else {
                        bail!("Illegal group reference");
                    };
                    if n > groups {
                        bail!("No group {n}");
                    }
                    // As many digits as there is a group for.
                    while let Some(d) = l.peek().and_then(|c| c.to_digit(10)) {
                        if n * 10 + d as usize > groups {
                            break;
                        }
                        n = n * 10 + d as usize;
                        l.next();
                    }
                    out.push(Piece::Group(n));
                }
                c => text.push(c),
            }
        }
        out.push(Piece::Text(text));
        Ok(Replacement(out))
    }

    pub fn fill(&self, c: &fancy_regex::Captures<str>) -> String {
        let mut out = String::new();
        for p in &self.0 {
            match p {
                Piece::Text(s) => out.push_str(s),
                Piece::Group(n) => out.push_str(c.get(*n).map_or("", |m| m.as_str())),
                Piece::Name(n) => out.push_str(c.name(n).map_or("", |m| m.as_str())),
            }
        }
        out
    }
}

/// Everything that happens to the texts of a field.
#[derive(Clone)]
pub struct Analyzer {
    chars: Vec<(String, CharFilter)>,
    tokenizer: (String, Tokenizer),
    filters: Vec<(String, Filter)>,
    /// Those of the filters that make sense for a part of a word as well, and the same for the text.
    forms: (Vec<CharFilter>, Vec<Filter>),
    /// The places between the values of a list.
    pub gap: u32,
    /// Whether it could make a word out of a text of any length.
    pub long: bool,
    /// The longest word, if it only cuts and makes letters small, for which there is a shorter way.
    plain: Option<usize>,
    /// Whether it was put together by hand, which `explain` shows.
    pub custom: bool,
    /// How many words it makes into one, the fewest and the most, and whether it gives single ones as well.
    pub runs: Option<(usize, usize, bool)>,
}

impl std::fmt::Debug for Analyzer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.filters.iter().map(|f| &*f.0).collect();
        write!(f, "Analyzer({} {names:?})", self.tokenizer.0)
    }
}

/// The steps of an analyzer and what each of them made.
pub struct Steps {
    pub chars: Vec<(String, Vec<String>)>,
    pub tokens: Vec<(String, Vec<Token>)>,
}

impl Analyzer {
    /// The same as `each` for one that only cuts and makes letters small, with less to carry about. False if
    /// it is not such a one.
    fn each_plain(&self, text: &str, mut f: impl FnMut(&str)) -> bool {
        let Some(most) = self.plain.filter(|n| *n <= 1000) else { return false };
        let mut at = 0;
        while let Some((start, end, _)) = word(text, at, most) {
            f(&text[start..end]);
            at = end;
        }
        true
    }

    /// Calls `f` for each word, and for the end.
    pub fn each(&self, text: &str, mut f: impl FnMut(&Token)) {
        self.while_wanted(text, |t| {
            f(t);
            true
        });
    }

    /// The same, but only until `f` has had enough.
    fn while_wanted(&self, text: &str, mut f: impl FnMut(&Token) -> bool) {
        if let Some(most) = self.plain {
            let (mut at, mut t) = (0, Token { inc: 1, len: 1, ..Token::default() });
            while let Some((start, end, kind)) = word(text, at, most) {
                t.text.clear();
                t.text.push_str(&text[start..end]);
                if t.text.is_ascii() {
                    t.text.make_ascii_lowercase();
                } else {
                    t.text = filters::lowercase(&t.text);
                }
                (t.start, t.end, t.kind, at) = (start, end, kind, end);
                if !f(&t) {
                    return;
                }
            }
            f(&Token { start: text.len(), end: text.len(), kind: END, ..Token::default() });
            return;
        }
        let (whole, (text, places)) = (text, self.prepare(text, self.chars.len()));
        let mut l = (self.tokenizer.1)(&text);
        for (_, filter) in &self.filters {
            l = filter(l);
        }
        for mut t in l {
            if !places.is_empty() {
                // Backwards through all changes, to a place where a character starts.
                for p in places.iter().rev() {
                    (t.start, t.end) = (p.place(t.start), p.place(t.end));
                }
                let edge = |i: usize| {
                    (0..=i.min(whole.len())).rev().find(|i| whole.is_char_boundary(*i)).unwrap_or(0)
                };
                (t.start, t.end) = (edge(t.start), edge(t.end));
            }
            if !f(&t) {
                return;
            }
        }
    }

    fn prepare<'a>(&self, text: &'a str, steps: usize) -> (Cow<'a, str>, Vec<chars::Filtered>) {
        let (mut text, mut places) = (Cow::Borrowed(text), Vec::new());
        for (_, c) in &self.chars[..steps] {
            let mut n = c(&text);
            text = Cow::Owned(std::mem::take(&mut n.text));
            places.push(n);
        }
        (text, places)
    }

    pub fn tokens(&self, text: &str) -> Vec<Token> {
        let mut out = Vec::new();
        self.each(text, |t| out.push(t.clone()));
        out.pop();
        out
    }

    /// How many words there are in a text, or with `places` how many places for words.
    pub fn count(&self, text: &str, places: bool) -> i64 {
        let mut n = 0;
        self.each(text, |t| n += if places { t.inc as i64 } else { i64::from(t.kind != END) });
        n
    }

    /// What becomes of a part of a word, for which cutting makes no sense.
    pub fn form(&self, text: &str) -> String {
        if self.plain.is_some() {
            return filters::lowercase(text);
        }
        let mut s = text.to_string();
        for c in &self.forms.0 {
            s = c(&s).text;
        }
        apply(&self.forms.1, s)
    }

    /// The words after each step, or none if they are more than `most`.
    pub fn steps(&self, texts: &[String], most: usize) -> Option<Steps> {
        let chars = (1..=self.chars.len())
            .map(|n| {
                let l = texts.iter().map(|t| self.prepare(t, n).0.into_owned()).collect();
                (self.chars[n - 1].0.clone(), l)
            })
            .collect();
        let tokens = (0..=self.filters.len())
            .map(|n| {
                let filters = self.filters[..n].to_vec();
                let part = Analyzer { filters, plain: None, gap: 0, ..self.clone() };
                let name = if n == 0 { &self.tokenizer.0 } else { &self.filters[n - 1].0 };
                Some((name.clone(), part.all(texts, most)?))
            })
            .collect::<Option<_>>()?;
        Some(Steps { chars, tokens })
    }

    fn with(&self, name: &str, f: Filter) -> Analyzer {
        let mut a = Analyzer { plain: None, ..self.clone() };
        a.filters.push((name.into(), f));
        a
    }

    /// The same, with other places between the values of a list.
    pub fn spaced(&self, gap: u32) -> Analyzer {
        Analyzer { gap, ..self.clone() }
    }

    /// The same, with `n` words that follow each other made into one.
    pub fn shingled(&self, n: usize) -> Analyzer {
        self.with("shingle", filters::runs(n, 0))
    }

    /// How the words start.
    fn starts(&self, min: usize, max: usize) -> Analyzer {
        self.with("edge_ngram", filters::grams(min, max, false, Some(false)))
    }

    /// How each word starts together with up to `n - 1` that follow it.
    fn typed(&self, n: usize) -> Analyzer {
        let all = self.with("shingle", filters::runs(n, n - 1));
        all.with("edge_ngram", filters::grams(1, 20, true, Some(false)))
    }

    /// Whether one of its filters is of these kinds.
    pub fn marks(&self, kinds: &[&str]) -> bool {
        self.filters.iter().any(|(n, _)| kinds.contains(&n.as_str()) || matches!(n.as_str(), "!" | "stem"))
    }

    /// The words of several texts as those of one field: `start` and `end` go on from one to the next,
    /// counted like Java does. `inc` is the place of each word. None if there are more than `most`.
    pub fn all(&self, texts: &[String], most: usize) -> Option<Vec<Token>> {
        let mut out = Vec::new();
        let all = self.walk(texts, |t, inc, (start, end)| {
            let fits = out.len() < most;
            if fits {
                out.push(Token { start, end, inc, ..t.clone() });
            }
            fits
        });
        all.then_some(out)
    }

    /// Calls `f` for each of them, with its place and where it starts and ends, until `f` has had enough. Returns
    /// whether it was called for all.
    pub fn walk<S: AsRef<str>>(
        &self,
        texts: &[S],
        mut f: impl FnMut(&Token, u32, (usize, usize)) -> bool,
    ) -> bool {
        let (mut place, mut before) = (-1i64, 0);
        for text in texts.iter().map(AsRef::as_ref) {
            // Where the last word was, in bytes and in the units of Java.
            let (mut byte, mut unit) = (0, 0);
            let mut count = |at: usize| {
                let at = at.min(text.len());
                if at >= byte {
                    unit += units(&text[byte..at]);
                } else {
                    unit -= units(&text[at..byte]);
                }
                byte = at;
                before + unit
            };
            let mut more = true;
            self.while_wanted(text, |t| {
                place += i64::from(t.inc);
                if t.kind != END {
                    let range = (count(t.start), count(t.end));
                    more = f(t, place as u32, range);
                }
                more
            });
            if !more {
                return false;
            }
            place += i64::from(self.gap);
            before += units(text) + 1;
        }
        true
    }
}

fn apply(filters: &[Filter], text: String) -> String {
    if filters.is_empty() {
        return text;
    }
    let t = Token { end: text.len(), text, inc: 1, len: 1, kind: "word", ..Token::default() };
    let mut l: Words = Box::new([t, Token { kind: END, ..Token::default() }].into_iter());
    for f in filters {
        l = f(l);
    }
    l.next().map(|t| t.text).unwrap_or_default()
}

/// What happens to the values of a `keyword` field, which stay in one piece.
#[derive(Clone, Default)]
pub struct Normalizer {
    chars: Vec<(String, CharFilter)>,
    filters: Vec<(String, Filter)>,
}

impl std::fmt::Debug for Normalizer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.filters.iter().map(|f| &*f.0).collect();
        write!(f, "Normalizer({names:?})")
    }
}

impl Normalizer {
    pub fn apply(&self, text: &str) -> String {
        let mut s = text.to_string();
        for (_, c) in &self.chars {
            s = c(&s).text;
        }
        self.filters.iter().fold(s, |s, f| apply(std::slice::from_ref(&f.1), s))
    }

    /// As an analyzer that makes one word of each text.
    pub fn analyzer(&self) -> Analyzer {
        Analyzer {
            chars: self.chars.clone(),
            tokenizer: ("keyword".into(), tokenizers::keyword()),
            filters: self.filters.clone(),
            forms: Default::default(),
            gap: 100,
            long: true,
            plain: None,
            custom: true,
            runs: None,
        }
    }
}

/// The analyzers of an index, and what they can be made of.
#[derive(Default)]
pub struct Analysis {
    analyzers: HashMap<String, Arc<Analyzer>>,
    normalizers: HashMap<String, Arc<Normalizer>>,
    similarities: BTreeMap<String, Similarity>,
    plain: Arc<TextField>,
    parts: define::Parts,
    /// Those that are only for searches, with their filters that can change.
    fresh: BTreeMap<String, lists::Fresh>,
}

impl std::fmt::Debug for Analysis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Analysis({:?})", self.analyzers.keys())
    }
}

/// That of an index that says nothing about it.
static NOTHING: LazyLock<Arc<Analysis>> = LazyLock::new(Arc::default);

/// Those that are in use, by what the settings say. Many indices say the same, and their lists of words can be long.
static USED: LazyLock<Mutex<HashMap<[u8; 32], Weak<Analysis>>>> = LazyLock::new(Mutex::default);

/// For texts that nothing is said about. It is not taken for the same as the one of that name.
static STANDARD: LazyLock<Arc<Analyzer>> = LazyLock::new(|| {
    let a = define::builtin("standard").expect("there is a standard analyzer");
    Arc::new((*a).clone())
});

pub fn standard() -> &'static Arc<Analyzer> {
    &STANDARD
}

impl Analysis {
    pub fn none() -> Arc<Analysis> {
        NOTHING.clone()
    }

    /// Reads the `analysis` part of the settings of an index, given as a flat list.
    pub fn new(settings: &Value) -> Result<Arc<Analysis>> {
        let own =
            |k: &&String| k.starts_with("analysis.") || k.starts_with("similarity.") || k.starts_with("max_");
        if !settings.as_object().is_some_and(|o| o.keys().any(|k| own(&k))) {
            return Ok(Analysis::none());
        }
        let mut h = Sha256::new();
        // What is a mistake depends on this, see `define::Params::no_file`.
        h.update([u8::from(crate::entry::level() >= lists::SINCE)]);
        for x in settings.as_object().into_iter().flatten().filter(|(k, _)| own(k) || *k == lists::WORDS) {
            serde_json::to_writer(&mut h, &x)?;
        }
        let key = h.finalize().into();
        if let Some(a) = USED.lock().get(&key).and_then(Weak::upgrade) {
            return Ok(a);
        }
        let fresh = lists::fresh(settings);
        if let Some(f) = fresh.get("default") {
            bail!(
                "analyzer [default] contains filters [{}] that are not allowed to run in all mode.",
                f.filters.join(", ")
            );
        }
        let all = define::analysis(&lists::given(settings))?;
        let new = Arc::new(Analysis { fresh, ..all });
        let mut used = USED.lock();
        used.retain(|_, a| a.strong_count() > 0);
        used.insert(key, Arc::downgrade(&new));
        Ok(new)
    }

    /// The analyzers whose synonyms can change, and what these are.
    pub fn fresh(&self) -> &BTreeMap<String, lists::Fresh> {
        &self.fresh
    }

    pub fn analyzer(&self, name: &str) -> Option<Arc<Analyzer>> {
        self.analyzers.get(name).cloned().or_else(|| match name {
            "default" => Some(STANDARD.clone()),
            n => define::builtin(n),
        })
    }

    /// The analyzer of fields that name none.
    pub fn usual(&self) -> &Arc<Analyzer> {
        self.analyzers.get("default").unwrap_or(&STANDARD)
    }

    /// The one for what is searched in those, if there is another one for that.
    pub fn usual_search(&self) -> Option<&Arc<Analyzer>> {
        self.analyzers.get("default_search")
    }

    pub fn normalizer(&self, name: &str) -> Option<Arc<Normalizer>> {
        static LOWERCASE: LazyLock<Arc<Normalizer>> = LazyLock::new(|| {
            Arc::new(Normalizer { chars: vec![], filters: vec![("lowercase".into(), filters::lower())] })
        });
        self.normalizers.get(name).cloned().or_else(|| (name == "lowercase").then(|| LOWERCASE.clone()))
    }

    /// Whether the index itself says what a name means.
    pub fn defines(&self, name: &str) -> bool {
        self.analyzers.contains_key(name)
    }

    /// An analyzer from a request, whose parts can be names or definitions. Its lists can be elsewhere.
    pub fn custom(
        &self,
        body: &Map<String, Value>,
        global: bool,
        file: lists::File<'_>,
        rules: lists::Rules<'_>,
    ) -> Result<Analyzer> {
        define::adhoc(&self.parts, body, global, &|p| lists::fill(p, file, rules))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn equal_indices_share_their_analyzers() {
        let with = |rules: &str, more: Value| {
            let mut s = json!({
                "number_of_shards": 1, "analysis.analyzer.a.tokenizer": "standard",
                "analysis.analyzer.a.filter": ["f"], "analysis.filter.f.type": "synonym",
                "analysis.filter.f.synonyms_set": "s", "analysis.filter.f.updateable": true,
            });
            s[lists::WORDS] = json!({"files": {}, "fresh": {}, "sets": {"s": rules}});
            s.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            Analysis::new(&s).unwrap()
        };
        let a = with("x, y", json!({}));
        assert!(Arc::ptr_eq(&a, &with("x, y", json!({"number_of_shards": 2}))));
        assert!(!Arc::ptr_eq(&a, &with("x, z", json!({}))));
        assert!(!Arc::ptr_eq(&a, &with("x, y", json!({"analysis.filter.f.expand": false}))));
        let words = |a: &Analysis| a.analyzer("a").unwrap().tokens("x");
        assert_eq!(words(&a), words(&with("x, y", json!({}))));
        assert_ne!(words(&a), words(&with("x, z", json!({}))));
        // Nothing stays of those that nobody uses.
        let w = Arc::downgrade(&a);
        drop(a);
        assert!(w.upgrade().is_none());
    }
}
