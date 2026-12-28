//! Searches for words in the texts of a field. What is asked for goes through the analyzer of the field, and
//! what comes out of it becomes a query: words, phrases, and any of these where an analyzer gives several.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, LazyLock};

use anyhow::Result;
use levenshtein_automata::{Distance, LevenshteinAutomatonBuilder, DFA, SINK_STATE};
use serde_json::{json, Value};
use tantivy_fst::Automaton;

use super::ask::{refused, Pattern, Rewrite};
use super::{text, Accept, Ctx, MultiTerm, Q};
use crate::analysis::filters::runs;
use crate::analysis::{Analyzer, Token, END, PAIRS, STARTS};
use crate::docs::Type;
use crate::error::EsError;
use crate::mapping::{Target, OWN, VERSION};
use crate::score::{AnyOf, Bool, Boosted, Constant, Every, Kind, Nothing, Phrase, Place, Slot, Span, Spans};

/// How long the starts are that a `search_as_you_type` field keeps.
const TYPED: (usize, usize) = (1, 20);

/// How many parts a query can have.
pub const MOST_CLAUSES: usize = 4096;

/// What is made of the words.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Form {
    /// Any or all of them.
    Words,
    Phrase,
    /// A phrase whose last word is only the start of one.
    PhraseStart,
    /// Words of which the last one is only the start of one.
    WordsStart,
}

impl Form {
    fn quoted(self) -> bool {
        matches!(self, Form::Phrase | Form::PhraseStart)
    }
}

/// How words of a query are looked for.
#[derive(Clone)]
pub struct How {
    pub form: Form,
    /// Whether all words have to match.
    pub and: bool,
    /// What `minimum_should_match` says.
    pub least: Option<String>,
    /// Another analyzer than that of the field.
    pub analyzer: Option<Arc<Analyzer>>,
    pub quote: Option<Arc<Analyzer>>,
    pub slop: u32,
    pub fuzzy: Option<Fuzzy>,
    /// To how many words the start of one is completed.
    pub expansions: usize,
    /// Whether several words that stand for one have to follow each other.
    pub phrases: bool,
    pub blank: Blank,
}

/// What a text without words finds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Blank {
    Nothing,
    All,
    /// It is as if it had not been there.
    Skipped,
}

impl Blank {
    pub fn query(self) -> Option<Q> {
        match self {
            Blank::Nothing => Some(Box::new(Nothing)),
            Blank::All => Some(Box::new(Every)),
            Blank::Skipped => None,
        }
    }
}

impl Default for How {
    fn default() -> How {
        How {
            form: Form::Words,
            and: false,
            least: None,
            analyzer: None,
            quote: None,
            slop: 0,
            fuzzy: None,
            expansions: 50,
            phrases: true,
            blank: Blank::Nothing,
        }
    }
}

/// How different words may be.
#[derive(Clone, Copy, Debug)]
pub struct Fuzzy {
    pub edits: Edits,
    /// How many characters at the start have to be the same.
    pub prefix: usize,
    pub expansions: usize,
    /// Whether two characters in the wrong order are one mistake.
    pub swaps: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Edits {
    Fixed(u8),
    /// None in words shorter than the first number, two from the second one on.
    Auto(usize, usize),
}

impl Edits {
    pub fn parse(v: &Value) -> Result<Edits> {
        let s = text(v);
        let bad = |m: String| Err(EsError::bad("illegal_argument_exception", m).into());
        let upper = s.to_uppercase();
        if upper == "AUTO" {
            return Ok(Edits::Auto(3, 6));
        }
        if let Some(l) = upper.strip_prefix("AUTO:") {
            let l: Vec<_> = l.split(',').map(|n| n.trim().parse::<usize>().ok()).collect();
            return match l[..] {
                [Some(low), Some(high)] if low <= high => Ok(Edits::Auto(low, high)),
                [Some(_), Some(_)] => bad(format!(
                    "fuzziness wrongly configured [{s}]. Must be 0 < lower value <= higher value."
                )),
                _ => bad("failed to find low and high distance values".into()),
            };
        }
        match s.parse::<f64>() {
            Ok(n) if (0.0..=2.0).contains(&n) => Ok(Edits::Fixed(n as u8)),
            Ok(_) => bad(format!("Valid edit distances are [0, 1, 2] but was [{s}]")),
            Err(_) => bad(format!("fuzziness cannot be [{s}].")),
        }
    }

    pub fn of(self, word: &str) -> u8 {
        match self {
            Edits::Fixed(n) => n,
            Edits::Auto(low, high) => match word.chars().count() {
                n if n < low => 0,
                n if n < high => 1,
                _ => 2,
            },
        }
    }
}

/// `1`, `-1`, `75%`, `2<75%` of `n` clauses.
pub fn least_of(s: &str, n: usize) -> Result<usize> {
    let bad = || EsError::bad("number_format_exception", format!("For input string: \"{s}\""));
    let all = n as i64;
    let plain = |s: &str| -> Result<i64> {
        let r = match s.strip_suffix('%') {
            Some(p) => {
                let p: i64 = p.trim().parse().map_err(|_| bad())?;
                // Rounded towards zero, and only then taken from the whole.
                let part = (all * p) / 100;
                if p < 0 {
                    all + part
                } else {
                    part
                }
            }
            None => {
                let c: i64 = s.trim().parse().map_err(|_| bad())?;
                if c < 0 {
                    all + c
                } else {
                    c
                }
            }
        };
        Ok(r.max(0))
    };
    let s = s.trim();
    if !s.contains('<') {
        return Ok(plain(s)? as usize);
    }
    let mut result = all;
    let mut spaced = s.to_string();
    while spaced.contains(" <") || spaced.contains("< ") {
        spaced = spaced.replace(" <", "<").replace("< ", "<");
    }
    for part in spaced.split_whitespace() {
        let Some((upper, spec)) = part.split_once('<') else { return Err(bad().into()) };
        let upper: i64 = upper.parse().map_err(|_| bad())?;
        if all <= upper {
            return Ok(result.max(0) as usize);
        }
        result = plain(spec)?;
    }
    Ok(result.max(0) as usize)
}

/// A field in which words are looked for.
pub struct Asked {
    pub name: String,
    pub of: Target,
    /// Where its words are, if it has any.
    pub place: Option<Arc<Place>>,
    /// Whether all documents count the same.
    pub flat: bool,
}

/// What an analyzer made of a text.
pub struct Cut {
    pub words: Vec<Token>,
    /// How many words were left out at the end.
    after: u32,
    /// Whether the last word goes on until the end of the text, so that it may be only the start of one.
    open: bool,
}

impl Cut {
    pub fn new(a: &Analyzer, text: &str) -> Result<Cut> {
        let mut c = Cut { words: Vec::new(), after: 0, open: false };
        a.each(text, |t| match t.kind {
            END => c.after = t.inc,
            _ if c.words.len() <= MOST_CLAUSES => c.words.push(t.clone()),
            _ => {}
        });
        if c.words.len() > MOST_CLAUSES {
            return Err(too_many(MOST_CLAUSES));
        }
        c.open = c.words.iter().any(|w| w.len > 1) || c.words.last().is_some_and(|w| w.end == text.len());
        Ok(c)
    }
}

/// How different words come out of an analyzer: which one follows which.
pub struct Graph<'t> {
    words: &'t [Token],
    /// The words that start at each place, and where they end.
    next: Vec<Vec<(usize, usize)>>,
    end: usize,
}

impl<'t> Graph<'t> {
    pub fn new(words: &'t [Token]) -> Graph<'t> {
        let (mut pos, mut gap) = (-1i64, 0i64);
        let mut edges = Vec::with_capacity(words.len());
        let mut end = 0;
        for (i, w) in words.iter().enumerate() {
            if w.inc == 0 {
                pos -= gap;
            } else {
                pos += 1;
                gap = i64::from(w.inc) - 1;
            }
            let from = pos.max(0);
            let to = from + i64::from(w.len.max(1)) + gap;
            edges.push((from as usize, to as usize, i));
            end = end.max(to as usize);
            pos += gap;
        }
        // Without those that lead nowhere or that nothing leads to.
        let (mut there, mut back) = (vec![false; end + 1], vec![false; end + 1]);
        there[0] = true;
        edges.sort_unstable();
        for (a, b, _) in &edges {
            there[*b] |= there[*a];
        }
        back[end] = true;
        for (a, b, _) in edges.iter().rev() {
            back[*a] |= back[*b];
        }
        // Going backwards by where a word starts, all that follow it are known.
        let mut next = vec![vec![]; end + 1];
        edges.sort_unstable_by_key(|e| e.2);
        for (a, b, i) in edges {
            if there[a] && back[b] {
                next[a].push((i, b));
            }
        }
        Graph { words, next, end }
    }

    /// The places that every way goes through, with the first and the last one.
    pub fn joints(&self) -> Vec<usize> {
        let mut out = vec![0];
        let mut far = 0;
        for (at, l) in self.next.iter().enumerate() {
            if at > 0 && far == at && at < self.end {
                out.push(at);
            }
            far = l.iter().map(|e| e.1).fold(far, usize::max);
        }
        out.push(self.end);
        out
    }

    /// Whether there are ways that do not come together again at the next place.
    pub fn splits(&self, at: usize) -> bool {
        self.next[at].windows(2).any(|w| w[0].1 != w[1].1)
    }

    /// All ways from one place to another.
    pub fn ways(&self, from: usize, to: usize) -> Result<Vec<Vec<Token>>> {
        let (mut out, mut stack) = (Vec::new(), vec![(from, vec![])]);
        while let Some((at, way)) = stack.pop() {
            if at == to {
                out.push(way);
                if out.len() > 1024 {
                    return Err(too_many(1024));
                }
                continue;
            }
            for (i, end) in self.next[at].iter().rev().filter(|e| e.1 <= to) {
                let mut way: Vec<usize> = way.clone();
                way.push(*i);
                stack.push((*end, way));
            }
        }
        // Those at the same place as another word are as far from the word before as that one.
        let mut far = vec![1; self.words.len()];
        let mut last = 1;
        for (i, w) in self.words.iter().enumerate() {
            if w.inc > 0 {
                last = w.inc;
            }
            far[i] = last;
        }
        let word = |i: usize| Token { inc: far[i], len: 1, ..self.words[i].clone() };
        Ok(out.into_iter().map(|w| w.into_iter().map(word).collect()).collect())
    }
}

pub fn too_many(n: usize) -> anyhow::Error {
    EsError::bad("too_many_clauses", format!("maxClauseCount is set to {n}")).into()
}

fn any_of(l: Vec<Q>) -> Q {
    let mut l = l;
    match l.len() {
        0 => Box::new(Nothing),
        1 => l.remove(0),
        _ => Box::new(Bool { should: l, ..Bool::default() }),
    }
}

/// What one word or pattern stands for.
pub fn whole(l: Vec<Q>) -> Q {
    let mut q = any_of(l);
    if let Some(b) = q.downcast_mut::<Bool>() {
        b.whole = true;
    }
    q
}

pub fn boosted(q: Q, boost: f32) -> Q {
    if boost == 1.0 {
        q
    } else {
        Box::new(Boosted(q, boost))
    }
}

impl Asked {
    /// Whether it is known at which places of the text the words are.
    pub fn placed(&self) -> bool {
        self.place.as_ref().is_some_and(|p| p.text().is_some_and(|t| t.places))
    }
}

impl Ctx<'_> {
    pub fn asked(&self, name: &str) -> Asked {
        let of = self.field(name);
        let place = self.place(&of);
        let flat = self.is_flat(name, &of);
        Asked { name: name.to_string(), of, place, flat }
    }

    /// Where the words of a field are.
    pub fn place(&self, of: &Target) -> Option<Arc<Place>> {
        let fs = &self.fields;
        let (field, path, kind) = match of {
            Target::Text(p) => {
                let named = self.mapping.fields.contains_key(p);
                (fs.text, p, Kind::Text(self.mapping.text_field(p).clone(), named))
            }
            Target::Keyword(p) | Target::Version(p) => (fs.keyword, p, Kind::Whole),
            Target::Bool(p) => (fs.keyword, p, Kind::Truth),
            _ => return None,
        };
        Some(Arc::new(Place { field, names: fs.names, path: path.clone(), kind, alone: self.alone }))
    }

    /// Documents with exactly this word, or None if the field has none. Rare ones count more.
    pub fn exactly(&self, name: &str, of: &Target, word: &str) -> Result<Option<Q>> {
        let Some(place) = self.place(of) else { return Ok(None) };
        let word = match of {
            Target::Bool(_) => if super::truth(word)? { "T" } else { "F" }.to_string(),
            Target::Keyword(p) => self.mapping.keyword_form(p, word.to_string()),
            _ => word.to_string(),
        };
        let q = Box::new(AnyOf { place, words: vec![(word, 1.0)], docs: None });
        Ok(Some(if self.is_flat(name, of) { Box::new(Constant(q)) } else { q }))
    }

    fn is_flat(&self, name: &str, of: &Target) -> bool {
        matches!(of, Target::Text(_)) && self.mapping.type_name(self.mapping.real(name)) == "match_only_text"
    }

    /// A part of a text field, such as what its words start with.
    fn part(&self, a: &Asked, part: &str) -> Option<Arc<Place>> {
        let place = a.place.as_ref()?;
        let text = place.text()?.parts.iter().find(|p| p.0 == part)?.1.clone();
        let path = format!("{}.{part}", place.path);
        Some(Arc::new(Place { path, kind: Kind::Text(text, false), ..**place }))
    }

    /// The parts with several words as one: how many, and where. The one for the starts is not among them.
    fn runs(&self, a: &Asked) -> Vec<(usize, Arc<Place>)> {
        let Some(t) = a.place.as_ref().and_then(|p| p.text()) else { return vec![] };
        let one = |(name, _): &(String, _)| {
            let n = name.strip_prefix('_')?.strip_suffix("gram")?.parse().ok()?;
            Some((n, self.part(a, name)?))
        };
        t.parts.iter().filter_map(one).collect()
    }

    /// For a field that is itself a part of another one: the field, and how many words are one in it.
    fn whole_of(&self, a: &Asked) -> Option<(Asked, usize)> {
        let Target::Text(p) = &a.of else { return None };
        let (parent, part) = p.rsplit_once('.')?;
        if self.mapping.fields.contains_key(p) {
            return None;
        }
        let n = part.strip_prefix('_')?.strip_suffix("gram")?.parse().ok()?;
        Some((self.asked(parent), n))
    }

    pub fn analyzer_named(&self, name: &str, of: &str) -> Result<Arc<Analyzer>> {
        match self.mapping.analysis.analyzer(name) {
            Some(a) => Ok(a),
            None => {
                Err(EsError::bad("query_shard_exception", format!("[{of}] analyzer [{name}] not found"))
                    .into())
            }
        }
    }

    /// What cuts the text of a query into words. None if it is one value.
    pub fn cutter(&self, a: &Asked, how: &How) -> Option<Arc<Analyzer>> {
        let quoted = how.form.quoted();
        if let Some(x) = how.quote.as_ref().filter(|_| quoted).or(how.analyzer.as_ref()) {
            return Some(x.clone());
        }
        match &a.of {
            Target::Text(_) => {
                let t = a.place.as_ref()?.text()?;
                Some(if quoted { t.quote.clone() } else { t.search.clone() })
            }
            _ => {
                let r = self.rules(&a.of);
                if r.split && !quoted {
                    return self.mapping.analysis.analyzer("whitespace");
                }
                None
            }
        }
    }

    /// Looks for a text in one field. None if there are no words in it.
    pub fn search_text(&self, name: &str, v: &Value, how: &How) -> Result<Option<Q>> {
        let a = self.asked(name);
        match (name, how.form) {
            ("_id", Form::PhraseStart) => return self.no_phrases(&a, "phrase prefix"),
            ("_id", _) => return self.term(name, v).map(Some),
            ("_source" | VERSION, _) => {
                return refused(format!("Field [{name}] of type [{name}] does not support match queries"))
            }
            _ => {}
        }
        if matches!(a.of, Target::Unmapped) && self.mapping.type_name(self.mapping.real(name)) != "binary" {
            return Ok(Some(Box::new(Nothing)));
        }
        self.searchable(name, &a.of)?;
        if matches!(a.of, Target::Queries(_)) {
            return refused(format!("Field [{name}] of type [percolator] does not support match queries"));
        }
        let Some(cutter) = self.cutter(&a, how) else {
            return self.search_value(&a, v, how).map(Some);
        };
        let cut = Cut::new(&cutter, &text(v))?;
        if how.form.quoted() {
            return self.phrase_of(&a, &cut.words, cut.after, how);
        }
        made_of(&cut, how, &One { ctx: self, a: &a, how })
    }

    /// The same for a field whose values are not cut.
    fn search_value(&self, a: &Asked, v: &Value, how: &How) -> Result<Q> {
        match how.form {
            Form::PhraseStart => self.no_phrases(a, "phrase prefix"),
            Form::WordsStart if matches!(a.of, Target::Keyword(_)) => self.start(a, &text(v), false),
            Form::Words if how.fuzzy.is_some() => self.word(a, &text(v), how),
            _ => self.term(&a.name, v),
        }
    }

    fn no_phrases<T>(&self, a: &Asked, what: &str) -> Result<T> {
        let which = match a.name.ends_with(STARTS) {
            true => "which is of type [prefix]".into(),
            false => self.which_is(&a.name),
        };
        refused(format!("Can only use {what} queries on text fields - not on [{}] {which}", a.name))
    }

    /// The phrase of the words that an analyzer gave.
    fn phrase_of(&self, a: &Asked, words: &[Token], after: u32, how: &How) -> Result<Option<Q>> {
        let start = how.form == Form::PhraseStart;
        Ok(Some(match words {
            [] => return Ok(None),
            l if l.len() > 1 && l.iter().any(|w| w.len > 1) => self.graph_phrase(a, &Graph::new(l), how)?,
            l if start => self.phrase_start(a, l, after, how)?,
            [w] => self.word(a, &w.text, how)?,
            l if l.iter().skip(1).all(|w| w.inc == 0) => {
                self.same(a, &l.iter().map(|w| &*w.text).collect::<Vec<_>>())?
            }
            l => self.quoted(a, l, after, how.slop)?,
        }))
    }

    /// One word.
    pub fn word(&self, a: &Asked, word: &str, how: &How) -> Result<Q> {
        match &how.fuzzy {
            Some(f) => self.like(a, word, f),
            None => self.term(&a.name, &json!(word)),
        }
    }

    /// Words that stand for the same.
    pub fn same(&self, a: &Asked, words: &[&str]) -> Result<Q> {
        let Some(place) = &a.place else {
            return Ok(any_of(words.iter().map(|w| self.term(&a.name, &json!(w))).collect::<Result<_>>()?));
        };
        let one = |w: &&str| (self.mapping.keyword_form(&place.path, w.to_string()), 1.0);
        let words = match place.kind {
            Kind::Whole => words.iter().map(one).collect(),
            _ => words.iter().map(|w| (w.to_string(), 1.0)).collect(),
        };
        Ok(Box::new(AnyOf { place: place.clone(), words, docs: None }))
    }

    fn graph_phrase(&self, a: &Asked, g: &Graph, how: &How) -> Result<Q> {
        if how.slop > 0 {
            let mut l = Vec::new();
            for way in g.ways(0, g.end)? {
                l.extend(self.phrase_of(a, &way, 0, how)?);
            }
            return Ok(any_of(l));
        }
        let place = self.places(a)?.clone();
        let whole = self.whole_of(a);
        let starts = self.part(whole.as_ref().map_or(a, |p| &p.0), STARTS);
        let (min, max) = place.text().and_then(|t| t.starts).unwrap_or(TYPED);
        let joints = g.joints();
        let mut l = Vec::new();
        for (n, w) in joints.windows(2).enumerate() {
            let last = n + 2 == joints.len() && how.form == Form::PhraseStart;
            let word = |w: &str| -> Result<Span> {
                if !last {
                    return Ok(Span::Word((place.clone(), w.into())));
                }
                if let Some(p) = starts.as_ref().filter(|_| (min..=max).contains(&w.chars().count())) {
                    return Ok(Span::Word((p.clone(), w.into())));
                }
                let l = self.completed(&place, w, how.expansions)?;
                Ok(Span::Or(l.into_iter().map(|w| Span::Word((place.clone(), w))).collect()))
            };
            if g.splits(w[0]) {
                let mut ways = Vec::new();
                for way in g.ways(w[0], w[1])? {
                    let (end, start) = way.split_last().expect("a way has at least one word");
                    let mut l: Vec<_> =
                        start.iter().map(|w| Span::Word((place.clone(), w.text.clone()))).collect();
                    l.push(word(&end.text)?);
                    ways.push(if l.len() == 1 { l.remove(0) } else { Span::Near(l, 0) });
                }
                l.push(Span::Or(ways));
            } else {
                let words: Result<Vec<_>> = g.next[w[0]].iter().map(|e| word(&g.words[e.0].text)).collect();
                let mut words = words?;
                l.push(if words.len() == 1 { words.remove(0) } else { Span::Or(words) });
            }
        }
        let span = if l.len() == 1 { l.remove(0) } else { Span::Near(l, 0) };
        Ok(self.flat(a, Box::new(Spans { place, span })))
    }

    fn flat(&self, a: &Asked, q: Q) -> Q {
        if a.flat {
            Box::new(Constant(q))
        } else {
            q
        }
    }

    /// Where the words are, if it is known at which places.
    fn places<'a>(&self, a: &'a Asked) -> Result<&'a Arc<Place>> {
        let Some(place) = a.place.as_ref().filter(|p| p.text().is_some() && !a.name.ends_with(STARTS)) else {
            return self.no_phrases(a, "phrase");
        };
        if !place.text().is_some_and(|t| t.places) {
            return refused(format!(
                "field:[{}] was indexed without position data; cannot run PhraseQuery",
                a.name
            ));
        }
        Ok(place)
    }

    /// Words that follow each other, after which `after` were left out.
    pub fn quoted(&self, a: &Asked, words: &[Token], after: u32, slop: u32) -> Result<Q> {
        let place = self.places(a)?;
        let mut slots = slots(words);
        let mut place = place.clone();
        if slop == 0 && !has_gaps(words) {
            // Several words that are one in a part of the field are found faster.
            let n = slots.len();
            let several = self.runs(a);
            let part = match self.part(a, PAIRS) {
                Some(p) => Some((2, p)),
                None => several.iter().rfind(|r| r.0 <= n).cloned(),
            };
            if let Some((n, p)) = part.filter(|p| p.0 <= n) {
                (slots, place) = (runs_of(words, after, n), p);
            }
        }
        if let [(_, words)] = &slots[..] {
            let one = |w: &String| Box::new(AnyOf::one(&place, w)) as Q;
            return Ok(self.flat(a, whole(words.iter().map(one).collect())));
        }
        let one = |(at, words): (u32, Vec<String>)| Slot {
            at,
            words: words.into_iter().map(|w| (place.clone(), w)).collect(),
        };
        let slots = slots.into_iter().map(one).collect();
        Ok(self.flat(a, Box::new(Phrase { place, slots, slop })))
    }

    /// A phrase whose last word may go on.
    fn phrase_start(&self, a: &Asked, words: &[Token], after: u32, how: &How) -> Result<Q> {
        let Some(own) = a.place.as_ref().filter(|p| p.text().is_some() && !a.name.ends_with(STARTS)) else {
            return self.no_phrases(a, "phrase prefix");
        };
        let mut place = own.clone();
        let mut slots = slots(words);
        if slots.len() > 1 || slots.iter().any(|s| s.1.len() > 1) {
            self.places(a)?;
        }
        let mut starts = self.part(a, STARTS);
        if how.slop > 0 {
            starts = None;
        }
        // How long a word may be to be found among the starts.
        let mut long = own.text().and_then(|t| t.starts);
        let parent = self.whole_of(a);
        let several = self.runs(a);
        if let Some((p, _)) = &parent {
            (starts, long) = (self.part(p, STARTS).filter(|_| how.slop == 0), Some(TYPED));
        } else if !several.is_empty() {
            long = Some(TYPED);
            if slots.len() == 1 || how.slop > 0 || has_gaps(words) {
                starts = None;
            } else {
                let most = several.iter().map(|r| r.0).max().unwrap_or(2);
                let n = slots.len().min(most);
                if let Some(r) = several.iter().find(|r| r.0 == n) {
                    (slots, place) = (runs_of(words, after, n), r.1.clone());
                }
            }
        }
        let fits = |w: &String| long.is_none_or(|(min, max)| (min..=max).contains(&w.chars().count()));
        let (last, before) = slots.split_last().expect("there is at least one word");
        if let Some(starts) = starts.filter(|_| last.1.iter().all(fits)) {
            if before.is_empty() {
                let words = last.1.iter().map(|w| (w.clone(), 1.0)).collect();
                return Ok(self.flat(a, Box::new(AnyOf { place: starts, words, docs: None })));
            }
            let (mut l, mut at) = (Vec::new(), 0);
            for (place, (i, words)) in before.iter().map(|s| (&place, s)).chain([(&starts, last)]) {
                if *i > at {
                    l.push(Span::Gap((i - at).into()));
                }
                at = i + 1;
                let mut words: Vec<_> =
                    words.iter().map(|w| Span::Word((place.clone(), w.clone()))).collect();
                l.push(if words.len() == 1 { words.remove(0) } else { Span::Or(words) });
            }
            return Ok(self.flat(a, Box::new(Spans { place, span: Span::Near(l, how.slop.into()) })));
        }
        let mut ends: Vec<String> = Vec::new();
        for w in &last.1 {
            // Each adds at least one, even if there are enough. Those that are there already do not count.
            let most = match how.expansions.saturating_sub(ends.len()) {
                0 => 1,
                n => n + ends.iter().filter(|e| e.starts_with(w)).count(),
            };
            let more = self.completed(&place, w, most)?;
            ends.extend(more.into_iter().filter(|w| !ends.contains(w)).collect::<Vec<_>>());
        }
        if ends.is_empty() {
            return Ok(Box::new(Nothing));
        }
        if before.is_empty() {
            let one = |w: String| AnyOf { place: place.clone(), words: vec![(w, 1.0)], docs: None };
            return Ok(self.flat(a, whole(ends.into_iter().map(|w| Box::new(one(w)) as Q).collect())));
        }
        let slot = |at: u32, words: &[String]| Slot {
            at,
            words: words.iter().map(|w| (place.clone(), w.clone())).collect(),
        };
        let mut list: Vec<Slot> = before.iter().map(|(at, w)| slot(*at, w)).collect();
        list.push(slot(last.0, &ends));
        Ok(self.flat(a, Box::new(Phrase { place, slots: list, slop: how.slop })))
    }

    /// Words that start with this one, in their order.
    fn completed(&self, place: &Arc<Place>, start: &str, most: usize) -> Result<Vec<String>> {
        let mut out = BTreeSet::new();
        self.each_word(place, start, most, |w| {
            out.insert(w.to_string());
        })?;
        Ok(out.into_iter().take(most).collect())
    }

    /// Calls `f` for the words of a field that start with something, for up to `most` in each segment.
    pub fn each_word(&self, place: &Place, start: &str, most: usize, mut f: impl FnMut(&str)) -> Result<()> {
        let base = place.term("").serialized_value_bytes().to_vec();
        let from = [&base[..], start.as_bytes()].concat();
        for r in self.searcher.segment_readers() {
            let index = r.inverted_index(place.field)?;
            let mut s = index.terms().range().ge(&from).into_stream()?;
            let mut n = 0;
            while n < most && s.advance() && s.key().starts_with(&from) {
                if let Ok(w) = std::str::from_utf8(&s.key()[base.len()..]) {
                    f(w);
                    n += 1;
                }
            }
        }
        Ok(())
    }

    /// The part with the starts of words is not looked through for starts of its own.
    fn of_starts(&self, a: &Asked, start: &str, fold: bool) -> Option<Result<Q>> {
        let part = |p: &&Arc<Place>| {
            p.text().is_some() && a.name.ends_with(STARTS) && !self.mapping.fields.contains_key(&p.path)
        };
        let own = a.place.as_ref().filter(part).filter(|_| !start.is_empty())?;
        if !fold {
            return Some(Ok(Box::new(AnyOf::one(own, start))));
        }
        let start = start.to_ascii_lowercase();
        let accept: Accept = Arc::new(move |w| w.to_ascii_lowercase() == start);
        Some(self.pattern(a, "", String::new(), accept))
    }

    /// Documents with a word that starts with this, and what that counts.
    pub fn start_as(&self, a: &Asked, start: &str, fold: bool, rewrite: Option<Rewrite>) -> Result<Q> {
        if let Some(q) = self.of_starts(a, start, fold) {
            return q;
        }
        if matches!(rewrite, None | Some(Rewrite::Constant)) {
            return self.start(a, start, fold);
        }
        let start = self.mapping_form(a, start);
        let folded = start.to_ascii_lowercase();
        let own = a.place.as_ref().filter(|p| p.text().is_some());
        let whole = self.whole_of(a);
        let part = self.part(whole.as_ref().map_or(a, |p| &p.0), STARTS);
        if let (Some(own), Some(part)) = (own, part) {
            // What the starts of words count is what counts, not what the words do.
            let (min, max) = own.text().and_then(|t| t.starts).unwrap_or(TYPED);
            let len = start.chars().count();
            if (min..=max).contains(&len) {
                return match fold {
                    true => self.start(a, &start, fold),
                    false => Ok(Box::new(AnyOf::one(&part, &start))),
                };
            }
            if len + 1 == min {
                let of = Target::Text(part.path.clone());
                let longer = Asked { of, name: a.name.clone(), flat: false, place: Some(part) };
                let accept: Accept = Arc::new(move |w| {
                    w.chars().count() == min && (!fold || w.to_ascii_lowercase().starts_with(&folded))
                });
                let from = if fold { "" } else { &start };
                let p = Pattern { start: from.to_string(), shown: format!("{start}*"), accept };
                let l = self.counted(&longer, p, rewrite)?;
                let whole = whole.as_ref().and_then(|p| p.0.place.as_ref()).unwrap_or(own);
                return Ok(any_of(vec![l, Box::new(AnyOf::one(whole, &start))]));
            }
        }
        let accept: Accept = match fold {
            true => Arc::new(move |w| w.to_ascii_lowercase().starts_with(&folded)),
            false => Arc::new(|_| true),
        };
        let shown = format!("{start}*");
        self.counted(a, Pattern { start: if fold { String::new() } else { start }, shown, accept }, rewrite)
    }

    /// The part of a field that has the starts of its words, if one of so many letters is in there.
    pub fn starts_of(&self, a: &Asked, start: &str) -> Option<Arc<Place>> {
        let parent = self.whole_of(a);
        let starts = self.part(parent.as_ref().map_or(a, |p| &p.0), STARTS)?;
        let (min, max) = a.place.as_ref().and_then(|p| p.text()?.starts).unwrap_or(TYPED);
        (min..=max).contains(&start.chars().count()).then_some(starts)
    }

    /// Documents with a word that starts with this. All count the same.
    pub fn start(&self, a: &Asked, start: &str, fold: bool) -> Result<Q> {
        if let Some(q) = self.of_starts(a, start, fold) {
            return q;
        }
        let start = &*self.mapping_form(a, start);
        if let Some(q) = self.same_everywhere(&a.name, &format!("{start}*"), fold) {
            return Ok(q);
        }
        let (all, folded) = (start.is_empty(), start.to_ascii_lowercase());
        if let Some(p) = self.starts_of(a, start) {
            if !fold {
                return Ok(Box::new(Constant(Box::new(AnyOf::one(&p, start)))));
            }
            let a =
                Asked { of: Target::Text(p.path.clone()), name: a.name.clone(), flat: false, place: Some(p) };
            return self.pattern(
                &a,
                "",
                format!("{start}*"),
                Arc::new(move |w| w.to_ascii_lowercase() == folded),
            );
        }
        let accept: Accept = match fold {
            _ if all => Arc::new(|_| true),
            true => Arc::new(move |w| w.to_ascii_lowercase().starts_with(&folded)),
            false => Arc::new(|_| true),
        };
        self.pattern(a, if fold { "" } else { start }, format!("{start}*"), accept)
    }

    pub fn mapping_form(&self, a: &Asked, s: &str) -> String {
        match &a.of {
            Target::Keyword(p) => self.mapping.keyword_form(p, s.to_string()),
            _ => s.to_string(),
        }
    }

    /// Documents with a word that is accepted, among those that start with something.
    pub fn pattern(&self, a: &Asked, start: &str, shown: String, accept: Accept) -> Result<Q> {
        let (field, path) = match (&a.place, &a.of) {
            (Some(p), Target::Text(_) | Target::Keyword(_) | Target::Version(_)) => (p.field, p.path.clone()),
            (_, Target::Ip(p)) => (self.fields.keyword, p.clone()),
            _ => {
                let start = start.to_string();
                return self.matching_other(a, Arc::new(move |w| w.starts_with(&start) && accept(w)));
            }
        };
        let base = Place {
            field,
            names: self.fields.names,
            path: path.clone(),
            kind: Kind::Whole,
            alone: self.alone,
        };
        let base = base.term("").serialized_value_bytes().to_vec();
        let shown = format!("{path}:{shown}");
        Ok(Box::new(MultiTerm { field, base, prefix: start.to_string(), accept, shown }))
    }

    /// Words that are almost the same, those that are closer first and counting more.
    pub fn like(&self, a: &Asked, word: &str, f: &Fuzzy) -> Result<Q> {
        if let Target::Index(name) = &a.of {
            if a.name != "_index" {
                let same = super::edits(name, word) <= f.edits.of(word).into();
                return Ok(if same { Box::new(Every) } else { Box::new(Nothing) });
            }
        }
        let place = match (&a.place, &a.of) {
            (Some(p), Target::Text(_) | Target::Keyword(_) | Target::Version(_)) => p,
            (_, Target::Unmapped) if !OWN.contains(&&*a.name) => return Ok(Box::new(Nothing)),
            (_, Target::Runtime(b)) if b.ty == Type::Text => {
                let (word, most, f) = (word.to_string(), f.edits.of(word).into(), *f);
                let same = move |w: &str| {
                    let start = |s: &str| s.chars().take(f.prefix).collect::<String>();
                    // Long ones need not be compared letter by letter.
                    w.len() <= 4 * (word.len() + 2)
                        && super::edits(w, &word) <= most
                        && start(w) == start(&word)
                };
                return Ok(self.computed(b.clone(), move |c, x| same(&c.text(x))));
            }
            _ => {
                let which = self.which_is(&a.name);
                let m = format!(
                    "Can only use fuzzy queries on keyword and text fields - not on [{}] {which}",
                    a.name
                );
                return refused(m);
            }
        };
        let word = &*self.mapping_form(a, word);
        let found = self.similar(place, word, f)?;
        let mut most = 0;
        for (w, _) in &found {
            most = most.max(place.docs(self.searcher, w)?);
        }
        let one = |(w, boost): (String, f32)| {
            let q = AnyOf { place: place.clone(), words: vec![(w, 1.0)], docs: Some(most) };
            boosted(Box::new(q), boost)
        };
        Ok(self.flat(a, whole(found.into_iter().map(one).collect())))
    }

    /// The same for what is not a list of words.
    fn matching_other(&self, a: &Asked, accept: Accept) -> Result<Q> {
        Ok(match &a.of {
            Target::Index(name) if accept(name) => Box::new(Every),
            Target::Index(_) | Target::Unmapped => Box::new(Nothing),
            Target::Runtime(b) if b.ty == Type::Text => {
                self.computed(b.clone(), move |c, x| accept(&c.text(x)))
            }
            _ => return self.no_patterns(&a.name, "prefix"),
        })
    }

    /// The words of a field that are like another one, and how much.
    pub fn similar(&self, place: &Place, word: &str, f: &Fuzzy) -> Result<Vec<(String, f32)>> {
        let length = word.chars().count();
        let edits = f.edits.of(word);
        if edits == 0 {
            let there = place.docs(self.searcher, word)? > 0;
            return Ok(if there { vec![(word.to_string(), 1.0)] } else { vec![] });
        }
        let boost = |w: &str, n: u8| match n {
            0 => 1.0,
            n => 1.0 - f32::from(n) / w.chars().count().min(length) as f32,
        };
        let found = self.near(place, word, edits, f.swaps, f.prefix)?;
        let mut l: Vec<(String, f32)> = found
            .into_iter()
            .map(|(w, n)| {
                let b = boost(&w, n);
                (w, b)
            })
            .collect();
        l.sort_by(|a, b| b.1.total_cmp(&a.1));
        l.truncate(f.expansions.min(MOST_CLAUSES));
        l.iter_mut().for_each(|w| w.1 = w.1.max(0.0));
        Ok(l)
    }

    /// The words of a field that are up to one or two mistakes away from another one, and how many. The first
    /// `prefix` letters have to be the same. With `swaps`, two letters in the wrong order are one mistake.
    pub fn near(
        &self,
        place: &Place,
        word: &str,
        edits: u8,
        swaps: bool,
        prefix: usize,
    ) -> Result<BTreeMap<String, u8>> {
        let cut = word.char_indices().nth(prefix).map_or(word.len(), |c| c.0);
        let base = place.term("").serialized_value_bytes().to_vec();
        let from = [&base[..], &word.as_bytes()[..cut]].concat();
        let dfa = AUTOMATA[usize::from(edits) - 1][usize::from(swaps)].build_dfa(&word[cut..]);
        let mut found = BTreeMap::new();
        for r in self.searcher.segment_readers() {
            let index = r.inverted_index(place.field)?;
            let near = Near { start: &from, dfa: &dfa };
            let mut s = index.terms().search(near).ge(&from).into_stream()?;
            while s.advance() {
                let Some(w) = s.key().get(base.len()..).and_then(|w| std::str::from_utf8(w).ok()) else {
                    continue;
                };
                if let Distance::Exact(n) = dfa.eval(&w[cut..]) {
                    found.insert(w.to_string(), n);
                }
            }
        }
        Ok(found)
    }
}

/// Finds words that are at most one or two mistakes away, by whether two letters in the wrong order are one.
/// Making these takes some time, so it is done once.
static AUTOMATA: LazyLock<[[LevenshteinAutomatonBuilder; 2]; 2]> =
    LazyLock::new(|| [1, 2].map(|n| [false, true].map(|swaps| LevenshteinAutomatonBuilder::new(n, swaps))));

/// Something exact, and then something that is almost the same.
struct Near<'a> {
    start: &'a [u8],
    dfa: &'a DFA,
}

#[derive(Clone, Copy)]
enum At {
    Start(usize),
    Word(u32),
    Lost,
}

impl Automaton for Near<'_> {
    type State = At;

    fn start(&self) -> At {
        if self.start.is_empty() {
            At::Word(self.dfa.initial_state())
        } else {
            At::Start(0)
        }
    }

    fn is_match(&self, s: &At) -> bool {
        matches!(s, At::Word(s) if matches!(self.dfa.distance(*s), Distance::Exact(_)))
    }

    fn can_match(&self, s: &At) -> bool {
        !matches!(s, At::Lost | At::Word(SINK_STATE))
    }

    fn accept(&self, s: &At, b: u8) -> At {
        match *s {
            At::Start(n) if self.start[n] != b => At::Lost,
            At::Start(n) if n + 1 == self.start.len() => At::Word(self.dfa.initial_state()),
            At::Start(n) => At::Start(n + 1),
            At::Word(s) => At::Word(self.dfa.transition(s, b)),
            At::Lost => At::Lost,
        }
    }
}

/// Makes queries of the words that an analyzer gave.
pub trait Maker {
    /// One word. `last` if it is the end of what was asked for.
    fn word(&self, word: &str, last: bool) -> Result<Q>;
    /// Several that stand for the same.
    fn same(&self, words: &[&str]) -> Result<Q>;
    /// Words that have to follow each other.
    fn phrase(&self, words: &[Token], last: bool) -> Result<Q>;
}

struct One<'c, 'a> {
    ctx: &'c Ctx<'a>,
    a: &'c Asked,
    how: &'c How,
}

impl Maker for One<'_, '_> {
    fn word(&self, word: &str, last: bool) -> Result<Q> {
        match self.how.form {
            Form::WordsStart if last => self.ctx.start(self.a, word, false),
            _ => self.ctx.word(self.a, word, self.how),
        }
    }

    fn same(&self, words: &[&str]) -> Result<Q> {
        self.ctx.same(self.a, words)
    }

    fn phrase(&self, words: &[Token], last: bool) -> Result<Q> {
        let form = match self.how.form {
            Form::WordsStart if last => Form::PhraseStart,
            _ => Form::Phrase,
        };
        let how = How { form, slop: 0, ..self.how.clone() };
        if self.a.flat || !self.a.placed() {
            // Where the words are is not kept in such fields, so it is enough that they are there.
            if let [w] = words {
                return self.word(&w.text, false);
            }
            let must = words.iter().map(|w| self.word(&w.text, false)).collect::<Result<_>>()?;
            return Ok(Box::new(Bool { must, ..Bool::default() }));
        }
        Ok(self.ctx.phrase_of(self.a, words, 0, &how)?.unwrap_or_else(|| Box::new(Nothing)))
    }
}

/// The query for words that do not have to follow each other. None if there are no words.
pub fn made_of(cut: &Cut, how: &How, m: &dyn Maker) -> Result<Option<Q>> {
    query_of(&cut.words, how, cut.open, m)
}

fn query_of(words: &[Token], how: &How, end: bool, m: &dyn Maker) -> Result<Option<Q>> {
    if words.is_empty() {
        return Ok(None);
    }
    if let [w] = words {
        return m.word(&w.text, end).map(Some);
    }
    if words.iter().any(|w| w.len > 1) {
        return graph_words(&Graph::new(words), how, end, m).map(Some);
    }
    let mut groups: Vec<Vec<&str>> = Vec::new();
    for w in words {
        if w.inc > 0 || groups.is_empty() {
            groups.push(vec![]);
        }
        groups.last_mut().expect("one was just added").push(&w.text);
    }
    let last = groups.len() - 1;
    if last == 0 {
        return m.same(&groups[0]).map(Some);
    }
    let one = |(i, g): (usize, &Vec<&str>)| match g[..] {
        [w] => m.word(w, end && i == last),
        _ => m.same(g),
    };
    let l = groups.iter().enumerate().map(one).collect::<Result<_>>()?;
    joined(l, how).map(Some)
}

fn graph_words(g: &Graph, how: &How, end: bool, m: &dyn Maker) -> Result<Q> {
    let joints = g.joints();
    let mut l = Vec::new();
    for (n, w) in joints.windows(2).enumerate() {
        let last = end && n + 2 == joints.len();
        if g.splits(w[0]) {
            let mut ways = Vec::new();
            for way in g.ways(w[0], w[1])? {
                match how.phrases {
                    true => ways.push(m.phrase(&way, last)?),
                    false => {
                        let all = How { and: true, least: None, ..how.clone() };
                        ways.extend(query_of(&way, &all, false, m)?);
                    }
                }
            }
            l.push(any_of(ways));
            continue;
        }
        let words: Vec<&str> = g.next[w[0]].iter().map(|e| &*g.words[e.0].text).collect();
        l.push(match words[..] {
            [w] => m.word(w, last)?,
            _ => m.same(&words)?,
        });
    }
    // One alone counts as a list as well, of which a part has to match.
    joined(l, how)
}

/// All or some of these, as `operator` and `minimum_should_match` say.
fn joined(l: Vec<Q>, how: &How) -> Result<Q> {
    let b = if how.and { Bool { must: l, ..Bool::default() } } else { Bool { should: l, ..Bool::default() } };
    at_least(Box::new(b), how.least.as_deref())
}

/// Applies `minimum_should_match` to a query that has several parts.
pub fn at_least(mut q: Q, least: Option<&str>) -> Result<Q> {
    if let (Some(s), Some(b)) = (least, q.downcast_mut::<Bool>().filter(|b| !b.whole)) {
        b.least = least_of(s, b.should.len()).or_else(|e| refused(EsError::of(&e).reason))?;
    }
    Ok(q)
}

fn has_gaps(words: &[Token]) -> bool {
    words.iter().any(|w| w.inc > 1)
}

/// The words by their places.
fn slots(words: &[Token]) -> Vec<(u32, Vec<String>)> {
    let (mut out, mut at): (Vec<(u32, Vec<String>)>, i64) = (Vec::new(), -1);
    for w in words {
        at += i64::from(w.inc);
        let place = at.max(0) as u32;
        match out.last_mut() {
            Some(l) if l.0 == place => l.1.push(w.text.clone()),
            _ => out.push((place, vec![w.text.clone()])),
        }
    }
    out
}

/// Each `n` words that follow each other as one.
fn runs_of(words: &[Token], after: u32, n: usize) -> Vec<(u32, Vec<String>)> {
    let end = Token { kind: END, inc: after, ..Token::default() };
    let l = runs(n, 0)(Box::new(words.iter().cloned().chain([end])));
    slots(&l.filter(|t| t.kind != END).collect::<Vec<_>>())
}
