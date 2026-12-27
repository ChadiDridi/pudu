//! `suggest`: words that somebody may have meant instead of what they wrote, and what they may be about to write.
//!
//! What the suggesters do, and in which order, follows OpenSearch 2.11 and Lucene 9.12 (both Apache License 2.0).

use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::{ctx_of, Hit, Place, Request, Snapshot};
use crate::analysis::{Analyzer, Normalizer};
use crate::docs::Failure;
use crate::error::{token, EsError};
use crate::fields::{self, text};
use crate::halt;
use crate::mapping::Target;
use crate::query::Ctx;
use crate::room::Taken;
use complete::{Completion, Done};
use phrase::Phrase;
use spell::Spelling;

mod complete;
mod phrase;
mod spell;

/// How many words of a text are looked at.
const MOST_WORDS: usize = 10_000;

/// All that a search asks for.
#[derive(Default)]
pub struct Suggest {
    list: Vec<Asked>,
}

struct Asked {
    name: String,
    text: String,
    field: String,
    analyzer: Option<String>,
    size: usize,
    /// How many each place gives, of which the best are shown.
    each: usize,
    kind: Kind,
}

enum Kind {
    Term(Spelling),
    Phrase(Box<Phrase>),
    Completion(Box<Completion>),
}

/// What some places found for one suggester.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Got {
    /// Entries of `term` and `phrase`.
    Words(Vec<Entry>),
    /// Documents that `completion` found.
    Completed(Vec<Done>),
}

/// A part of the text, and what could be there instead.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    text: String,
    /// Where it is, counted like Java does.
    offset: usize,
    length: usize,
    options: Vec<Choice>,
    /// What an option has to count more than.
    least: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Choice {
    text: String,
    score: f32,
    /// In how many documents it is. Only for `term`.
    docs: u64,
    marked: Option<String>,
    /// Whether the query of `collate` finds something for it.
    found: Option<bool>,
}

pub(super) fn wrong<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("illegal_argument_exception", m).into())
}

pub(super) fn malformed<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

fn no_parse<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("parse_exception", m).into())
}

/// Whether the parser of Elasticsearch takes something for a plain value. It does not do so with `null`.
fn is_plain(v: &Value) -> bool {
    !matches!(v, Value::Null | Value::Array(_) | Value::Object(_))
}

/// A number, which can also be written as a text.
fn real(v: &Value) -> Result<f64> {
    match v {
        Value::Number(n) => Ok(n.as_f64().unwrap_or(f64::NAN)),
        v => match text(v).trim().parse::<f64>() {
            Ok(n) => Ok(n),
            _ => wrong(format!("For input string: \"{}\"", text(v))),
        },
    }
}

/// The same as a whole number. What comes after the point does not count.
fn int(v: &Value) -> Result<i64> {
    Ok(real(v)? as i64)
}

fn flag(v: &Value) -> Result<bool> {
    match text(v).as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        v => wrong(format!("Failed to parse value [{v}] as only [true] or [false] are allowed.")),
    }
}

/// What all suggesters have.
#[derive(Default)]
struct Common {
    field: Option<String>,
    analyzer: Option<String>,
    size: Option<usize>,
    each: Option<usize>,
}

impl Common {
    /// Whether it is one of these options.
    fn take(&mut self, k: &str, v: &Value) -> Result<bool> {
        match k {
            "field" => self.field = Some(text(v)),
            "analyzer" => self.analyzer = Some(text(v)),
            "size" => match int(v)? {
                n if n > 0 => self.size = Some(n as usize),
                _ => return wrong("size must be positive"),
            },
            "shard_size" => match int(v)? {
                n if n > 0 => self.each = Some(n as usize),
                n => return wrong(format!("ShardSize must be positive but was: {n}")),
            },
            _ => return Ok(false),
        }
        Ok(true)
    }
}

impl Suggest {
    pub fn parse(v: Option<&Value>) -> Result<Suggest> {
        let Some(v) = v else { return Ok(Suggest::default()) };
        let Some(o) = v.as_object() else {
            return malformed(format!("Unknown key for a {} in [suggest].", token(v)));
        };
        let mut all = None;
        let mut list = Vec::new();
        for (name, v) in o {
            match v {
                Value::Object(o) => list.push(Asked::parse(name, o)?),
                v if !is_plain(v) => {
                    return malformed(format!("unexpected token [{}] after [{name}]", token(v)));
                }
                v if name == "text" => all = Some(text(v)),
                _ => return wrong(format!("[suggest] does not support [{name}]")),
            }
        }
        let mut s = Suggest { list: Vec::with_capacity(list.len()) };
        for (own, mut a) in list {
            match own.or(all.clone()) {
                Some(t) => a.text = t,
                None => return wrong("The required text option is missing"),
            }
            s.list.push(a);
        }
        s.list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(s)
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
}

impl Asked {
    /// One of them, with a text if it has one of its own.
    fn parse(name: &str, o: &Map<String, Value>) -> Result<(Option<String>, Asked)> {
        let (mut own, mut prefix, mut regex, mut kind) = (None, None, None, None);
        for (k, v) in o {
            match (k.as_str(), v) {
                (k, Value::Object(o)) => kind = Some((k, o)),
                // Of a list of texts, only the last one counts.
                (_, Value::Array(_) | Value::Null) if o.values().any(Value::is_object) => {
                    let last = v.as_array().and_then(|l| l.iter().rev().find(|v| is_plain(v)));
                    if let (Some(v), "text") = (last, k.as_str()) {
                        own = Some(text(v));
                    }
                }
                (_, Value::Array(_) | Value::Null) => {}
                ("text", v) => own = Some(text(v)),
                ("prefix", v) => prefix = Some(text(v)),
                ("regex", v) => regex = Some(text(v)),
                (k, _) => return malformed(format!("suggestion does not support [{k}]")),
            }
        }
        let Some((kind, o)) = kind else { return no_parse("missing suggestion object") };
        let mut c = Common::default();
        let kind = match kind {
            "term" => Kind::Term(Spelling::parse(o, &mut c)?),
            "phrase" => Kind::Phrase(Box::new(Phrase::parse(o, &mut c)?)),
            "completion" => {
                let start = prefix.clone().or(own.clone());
                Kind::Completion(Box::new(Completion::parse(o, &mut c, start, regex.clone())?))
            }
            k => {
                let m = format!("unknown field [{k}]");
                return Err(EsError::bad("named_object_not_found_exception", m).into());
            }
        };
        let Some(field) = c.field else { return no_parse("the required field option [field] is missing") };
        let size = c.size.unwrap_or(5);
        let each = match kind {
            Kind::Completion(_) => c.each.unwrap_or(size),
            _ => c.each.unwrap_or(size.max(5)),
        };
        let a =
            Asked { name: name.into(), text: String::new(), field, analyzer: c.analyzer, size, each, kind };
        Ok((own.or(prefix).or(regex), a))
    }

    fn type_name(&self) -> &'static str {
        match self.kind {
            Kind::Term(_) => "term",
            Kind::Phrase(_) => "phrase",
            Kind::Completion(_) => "completion",
        }
    }
}

/// A field of one index that words are suggested from.
struct Source<'c, 'a> {
    ctx: &'c Ctx<'a>,
    /// Where its words are, if it has any.
    place: Option<Arc<crate::score::Place>>,
    /// What the text goes through.
    analyzer: Arc<Analyzer>,
}

impl<'c, 'a> Source<'c, 'a> {
    fn open(ctx: &'c Ctx<'a>, a: &Asked) -> Result<Source<'c, 'a>> {
        let of = ctx.asked(&a.field);
        if matches!(of.of, Target::Unmapped) && ctx.mapping.type_name(ctx.mapping.real(&a.field)) != "binary"
        {
            return wrong(format!("no mapping found for field [{}]", a.field));
        }
        let analysis = &ctx.mapping.analysis;
        let analyzer = match (&a.analyzer, &of.of) {
            (Some(n), _) => match analysis.analyzer(n) {
                Some(a) => a,
                None => return wrong(format!("analyzer [{n}] doesn't exists")),
            },
            (None, Target::Text(p)) => ctx.mapping.text_field(p).search.clone(),
            (None, Target::Keyword(_)) => {
                let own = ctx.rules(&of.of).normalizer.as_ref().map(|n| n.analyzer());
                Arc::new(own.unwrap_or_else(|| Normalizer::default().analyzer()))
            }
            _ => analysis.usual_search().unwrap_or(analysis.usual()).clone(),
        };
        let place = of.place.filter(|p| !matches!(p.kind, crate::score::Kind::Truth));
        Ok(Source { ctx, place, analyzer })
    }
}

/// Looks for suggestions in what is on this node. For each of them there is what was found, or nothing if no index
/// here has something for it, and why the first of these has not.
pub(super) fn look(snap: &Snapshot, req: &Request) -> Result<Vec<(Option<Got>, Option<anyhow::Error>)>> {
    let failure = Failure::new(req.hides());
    let mut out = Vec::with_capacity(req.suggest.list.len());
    for a in &req.suggest.list {
        let (mut all, mut why): (Option<Got>, _) = (None, None);
        for p @ Place { at, idx, searcher, .. } in snap.asked(req.only.as_ref()) {
            let m = idx.mapping.read();
            let ctx = ctx_of(idx, &m, searcher, req, &failure);
            // Those with the parts of this index answer for it, but the words of the text are the same everywhere.
            let empty = snap.is_far(*at);
            let source = match &a.kind {
                Kind::Completion(x) => {
                    // It is not used, but a wrong one is told about.
                    if let Some(n) = a.analyzer.as_ref().filter(|n| m.analysis.analyzer(n).is_none()) {
                        why.get_or_insert(wrong::<()>(format!("analyzer [{n}] doesn't exists")).unwrap_err());
                        continue;
                    }
                    match complete::find(&ctx, x, (&a.field, &a.text), a.each, p, empty) {
                        Ok(l) => all.get_or_insert(Got::Completed(vec![])).add(Got::Completed(l), a)?,
                        Err(e) => {
                            halt::check()?;
                            why.get_or_insert(e);
                        }
                    }
                    continue;
                }
                _ => Source::open(&ctx, a),
            };
            let source = match source {
                Ok(s) => s,
                Err(e) => {
                    why.get_or_insert(e);
                    continue;
                }
            };
            if ctx.is_limited() && !req.open.contains(&idx.name) {
                let m = "Suggest isn't supported if document level security is enabled";
                return wrong(m);
            }
            let got = match &a.kind {
                Kind::Term(s) => Got::Words(s.entries(&source, a, empty)?),
                Kind::Phrase(x) => Got::Words(vec![x.entry(&source, a, empty, p)?]),
                Kind::Completion(_) => continue,
            };
            halt::check()?;
            match &mut all {
                Some(all) => all.add(got, a)?,
                None => all = Some(got),
            }
        }
        out.push((all, why));
    }
    failure.check()?;
    Ok(out)
}

impl Got {
    fn add(&mut self, other: Got, a: &Asked) -> Result<()> {
        let (l, more) = match (self, other) {
            (Got::Words(l), Got::Words(more)) => (l, more),
            (Got::Completed(l), Got::Completed(more)) => {
                l.extend(more);
                return Ok(());
            }
            _ => return Err(anyhow::anyhow!("a node found something else than what was asked for")),
        };
        if l.len() != more.len() {
            let m = format!(
                "Can't merge suggest result, this might be caused by suggest calls across multiple indices with \
                 different analysis chains. Suggest entries have different sizes actual [{}] expected [{}]",
                more.len(),
                l.len()
            );
            return Err(EsError::new(500, "illegal_state_exception", m).into());
        }
        for (e, other) in l.iter_mut().zip(more) {
            if e.text != other.text {
                let m = format!(
                    "Can't merge suggest entries, this might be caused by suggest calls across multiple indices with \
                     different analysis chains. Suggest entries have different text actual [{}] expected [{}]",
                    other.text, e.text
                );
                return Err(EsError::new(500, "illegal_state_exception", m).into());
            }
            e.least = e.least.max(other.least);
            for c in other.options {
                match e.options.iter_mut().find(|x| x.text == c.text) {
                    Some(x) => {
                        x.score = x.score.max(c.score);
                        x.docs += c.docs;
                        x.found = match (x.found, c.found) {
                            (Some(a), Some(b)) => Some(a || b),
                            (a, b) => a.or(b),
                        };
                    }
                    None => e.options.push(c),
                }
            }
            let by_docs = matches!(&a.kind, Kind::Term(s) if s.by_docs);
            e.options.sort_by(|a, b| {
                let (score, docs) = (b.score.total_cmp(&a.score), b.docs.cmp(&a.docs));
                let first = if by_docs { docs.then(score) } else { score.then(docs) };
                first.then_with(|| a.text.cmp(&b.text))
            });
        }
        Ok(())
    }
}

impl Entry {
    fn json(&self, a: &Asked) -> Value {
        let l = self.options.iter().filter(|c| f64::from(c.score) > self.least || self.least == 0.0);
        let one = |c: &Choice| {
            let mut o = json!({"text": c.text});
            if let Some(m) = &c.marked {
                o["highlighted"] = json!(m);
            }
            o["score"] = json!(fields::score(c.score));
            if let Some(b) = c.found {
                o["collate_match"] = json!(b);
            }
            if matches!(a.kind, Kind::Term(_)) {
                o["freq"] = json!(c.docs);
            }
            o
        };
        let l: Vec<Value> = l.take(a.size).map(one).collect();
        json!({"text": self.text, "offset": self.offset, "length": self.length, "options": l})
    }
}

/// What is shown: the type and the name of each, and its entries as text.
pub type Suggested = Vec<(&'static str, String, String)>;

/// Puts together what was found here and elsewhere.
pub(super) fn finish(
    req: &Request,
    here: Vec<(Option<Got>, Option<anyhow::Error>)>,
    far: Vec<Vec<Option<Got>>>,
    mut show: impl FnMut(&[Hit], &mut Taken) -> Result<Vec<Option<String>>>,
    taken: &mut Taken,
) -> Result<Suggested> {
    let mut far: Vec<_> = far.into_iter().map(Vec::into_iter).collect();
    let mut out = Vec::with_capacity(here.len());
    for (a, (mut all, why)) in req.suggest.list.iter().zip(here) {
        if let (None, Some(e)) = (&all, why) {
            return Err(e);
        }
        for got in far.iter_mut().filter_map(Iterator::next).flatten() {
            match &mut all {
                Some(all) => all.add(got, a)?,
                None => all = Some(got),
            }
        }
        let l = match (all, &a.kind) {
            (Some(Got::Words(l)), _) => {
                Value::Array(l.iter().map(|e| e.json(a)).collect::<Vec<Value>>()).to_string()
            }
            (Some(Got::Completed(mut l)), Kind::Completion(x)) => {
                complete::merge(x, &mut l, a.size);
                let hits: Vec<Hit> = l.iter().map(|d| d.hit.clone()).collect();
                let shown = show(&hits, taken)?;
                // Those of a node that is gone are left out.
                let l: Vec<String> = l.iter().zip(shown).filter_map(|(d, s)| Some(d.json(&s?))).collect();
                let (text, length) = (json!(a.text), a.text.encode_utf16().count());
                let l = l.join(",");
                format!("[{{\"text\":{text},\"offset\":0,\"length\":{length},\"options\":[{l}]}}]")
            }
            _ => "[]".into(),
        };
        taken.add(l.len())?;
        out.push((a.type_name(), a.name.clone(), l));
    }
    Ok(out)
}
