//! The words of documents with their places, and how common they are: what `_termvectors` shows.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::schema::OwnedValue;

use super::Snapshot;
use crate::analysis::{units, Analyzer, TextField};
use crate::docs::Failure;
use crate::error::EsError;
use crate::halt;
use crate::mapping::{unfit, Flat, Mapping, IGNORED, ROUTING};
use crate::query::Ctx;
use crate::room::Taken;
use crate::score::Heap;
use crate::storage::glob;

/// After how many words it looks whether somebody still waits for them.
const PART: usize = 1024;

/// Which words of a document are wanted.
#[derive(Clone, Debug, Default)]
pub struct Wanted {
    /// Names and patterns of fields. Without any it is those whose mapping says so, or all of a document that is in no
    /// index.
    pub fields: Vec<String>,
    /// The names of analyzers in place of those of the fields.
    pub analyzers: Map<String, Value>,
}

/// Where a word is: its place among the others, and its first and last character as Java counts them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Spot {
    pub place: u32,
    pub start: u32,
    pub end: u32,
}

/// The words of one field of a document.
#[derive(Debug)]
pub struct Vector {
    pub name: String,
    pub words: BTreeMap<String, Vec<Spot>>,
    /// Whether the places of words are shown, and where they are in the text.
    pub places: bool,
    pub ranges: bool,
    /// Whether these are the words that the index has for the document.
    pub own: bool,
}

/// The values of a field, and what makes words of them unless each is one.
struct Values<'f> {
    texts: Vec<&'f str>,
    cut: Option<Arc<TextField>>,
}

/// The words of a document that has a routing. `alone` if it is in no index.
pub fn vectors(
    m: &Mapping,
    doc: &Value,
    (routing, alone): (Option<&str>, bool),
    w: &Wanted,
    taken: &mut Taken,
) -> Result<Vec<Vector>> {
    let bad = |m: String| EsError::bad("illegal_argument_exception", m);
    let Some(doc) = doc.as_object() else {
        return Err(bad("a document has to be an object".into()).into());
    };
    // It can have fields that the index does not know.
    let (mut own, mut flat) = (m.clone(), Flat::default());
    own.flatten(doc, &mut flat).map_err(unfit)?;
    let kept = |path: &str| {
        let v = m.definition(path).get("term_vector")?.as_str().map(str::to_string);
        v.filter(|v| v != "no")
    };
    let mut found = BTreeMap::new();
    gather(m, &flat, None, &mut found);
    let mut meta = |name: &str, texts: Vec<_>| {
        if !texts.is_empty() {
            found.insert(name.to_string(), (name.to_string(), Values { texts, cut: None }));
        }
    };
    meta(IGNORED, flat.ignored.iter().map(String::as_str).collect());
    meta(ROUTING, routing.into_iter().collect());

    let mut out = Vec::new();
    for (name, (path, values)) in found {
        let kept = kept(&path).filter(|_| values.cut.is_some());
        let asked = match w.fields.is_empty() {
            true => alone || kept.is_some(),
            false => w.fields.iter().any(|f| *f == name || glob(f, &name)),
        };
        if !asked {
            continue;
        }
        let other = match w.analyzers.get(&name).and_then(Value::as_str) {
            None => None,
            Some(a) => {
                let known = m.analysis.analyzer(a);
                Some(known.ok_or_else(|| bad(format!("failed to find analyzer [{a}] for field [{name}]")))?)
            }
        };
        let own = !alone && other.is_none();
        let cut = other.or_else(|| values.cut.as_ref().map(|f| Arc::new(f.index.spaced(f.gap))));
        let words = match cut {
            Some(a) => cut_up(&a, &values.texts, taken)?,
            None => whole(&values.texts),
        };
        if words.is_empty() {
            continue;
        }
        // Of a text with its words beside it, only what was kept there is known.
        let has = |what: &str| kept.as_ref().is_none_or(|k| !own || k.contains(what));
        out.push(Vector { places: has("positions"), ranges: has("offsets"), own, name, words });
    }
    Ok(out)
}

/// Finds the values of the fields that have words, by their names, with the path of the field that each belongs to.
/// `around` is the path of the `nested` object that this is.
fn gather<'f>(
    m: &Mapping,
    flat: &'f Flat,
    around: Option<&str>,
    out: &mut BTreeMap<String, (String, Values<'f>)>,
) {
    let texts = flat.text.iter().map(|(p, v)| (p, v, true));
    for (path, v, cut) in texts.chain(flat.keyword.iter().map(|(p, v)| (p, v, false))) {
        // Some objects give their values to what is around them as well.
        if m.nested_around(path).last().map(String::as_str) != around {
            continue;
        }
        // A text can have its values beside it.
        let (name, ty) = match m.type_name(path) {
            "text" if !cut => (format!("{path}.keyword"), "keyword"),
            ty => (path.clone(), ty),
        };
        let known = matches!(ty, "text" | "keyword" | "match_only_text" | "search_as_you_type");
        if !known || !m.rules(&name).index {
            continue;
        }
        let mut add = |name: String, cut: Option<&Arc<TextField>>| {
            let empty = || (path.clone(), Values { texts: vec![], cut: cut.cloned() });
            let (_, values) = out.entry(name).or_insert_with(empty);
            match v {
                OwnedValue::Array(l) => values.texts.extend(l.iter().filter_map(text)),
                v => values.texts.extend(text(v)),
            }
        };
        let field = cut.then(|| m.text_field(path));
        for (part, field) in field.iter().filter(|_| ty == "search_as_you_type").flat_map(|f| &f.parts) {
            add(format!("{path}.{part}"), Some(field));
        }
        add(name, field);
    }
    for c in &flat.children {
        // The last of its names says which field it is an object of, see `child_of`.
        let path = c.names.last().and_then(|n| n.strip_prefix('\u{1}'));
        if path.is_some() {
            gather(m, c, path, out);
        }
    }
}

fn text(v: &OwnedValue) -> Option<&str> {
    match v {
        OwnedValue::Str(s) => Some(s),
        _ => None,
    }
}

fn cut_up(a: &Analyzer, texts: &[&str], taken: &mut Taken) -> Result<BTreeMap<String, Vec<Spot>>> {
    let (mut out, mut n, mut bytes) = (BTreeMap::<String, Vec<Spot>>::new(), 0, 0);
    let mut failed = Ok(());
    a.walk(texts, |t, place, (start, end)| {
        let spot = Spot { place, start: start as u32, end: end as u32 };
        bytes += size_of::<Spot>();
        match out.get_mut(&t.text) {
            Some(l) => l.push(spot),
            None => {
                bytes += t.text.len() + 100;
                out.insert(t.text.clone(), vec![spot]);
            }
        }
        n += 1;
        if n % PART == 0 {
            failed = halt::check().and_then(|()| taken.add(std::mem::take(&mut bytes)));
        }
        failed.is_ok()
    });
    failed.and_then(|()| taken.add(bytes)).map(|()| out)
}

/// The same where each value is a word.
fn whole(texts: &[&str]) -> BTreeMap<String, Vec<Spot>> {
    let (mut out, mut start) = (BTreeMap::<String, Vec<Spot>>::new(), 0);
    for (place, t) in texts.iter().enumerate() {
        let end = start + units(t) as u32;
        out.entry(t.to_string()).or_default().push(Spot { place: place as u32, start, end });
        start = end + 1;
    }
    out
}

/// What is asked about fields, each with some of its words.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Asking {
    pub fields: Vec<(String, Vec<String>)>,
    /// How many words there are in all documents.
    pub sums: bool,
    /// How often each of the words is in all documents.
    pub times: bool,
}

/// How common the words of a field are.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Common {
    /// How many documents have the field.
    pub docs: u64,
    /// How many different words each of them has, all together, and how many words.
    pub pairs: u64,
    pub times: u64,
    /// In how many documents each of the words is, and how often.
    pub words: Vec<(u64, u64)>,
}

impl Common {
    pub fn add(&mut self, o: Common) {
        self.docs += o.docs;
        self.pairs += o.pairs;
        self.times += o.times;
        self.words.resize(self.words.len().max(o.words.len()), (0, 0));
        self.words.iter_mut().zip(o.words).for_each(|(a, b)| *a = (a.0 + b.0, a.1 + b.1));
    }
}

/// How common words are in all documents.
pub fn everywhere(snap: &Snapshot, a: &Asking) -> Result<Vec<Common>> {
    let mut out = common(snap, a)?;
    if let Some(f) = &snap.far {
        out.iter_mut().zip(f.visit().common(a)?).for_each(|(sum, c)| sum.add(c));
    }
    Ok(out)
}

/// The same for the documents on this node.
pub fn common(snap: &Snapshot, a: &Asking) -> Result<Vec<Common>> {
    let mut out: Vec<_> =
        a.fields.iter().map(|(_, l)| Common { words: vec![(0, 0); l.len()], ..Common::default() }).collect();
    for p in snap.here() {
        let s = &p.searcher;
        let places: Vec<_> = {
            let m = p.idx.mapping.read();
            let ctx = Ctx::new(p.idx.fields, &m, s, &[], 0, Failure::default());
            a.fields.iter().map(|(f, _)| ctx.asked(f).place).collect()
        };
        for ((place, (_, words)), sum) in places.iter().zip(&a.fields).zip(&mut out) {
            let Some(place) = place else { continue };
            sum.docs += place.totals(s)?.docs;
            if a.sums {
                let l = place.vocabulary(s)?;
                sum.pairs += l.iter().map(|v| v.pairs).sum::<u64>();
                sum.times += l.iter().map(|v| v.times).sum::<u64>();
            }
            for (n, (word, sum)) in words.iter().zip(&mut sum.words).enumerate() {
                if n % 64 == 0 {
                    halt::check()?;
                }
                let docs = place.docs(s, word)?;
                sum.0 += docs;
                sum.1 += if a.times && docs > 0 { place.times(s, word)? } else { 0 };
            }
        }
    }
    Ok(out)
}

/// Which words say most about a document.
#[derive(Clone, Debug)]
pub struct Taste {
    pub most: usize,
    /// How often a word is in the document, and in how many documents.
    pub times: (i64, i64),
    pub docs: (i64, i64),
    /// How long it is, where 0 is no limit.
    pub length: (i64, i64),
}

impl Default for Taste {
    fn default() -> Taste {
        let any = (1, i64::MAX);
        Taste { most: 25, times: any, docs: any, length: (0, 0) }
    }
}

impl Taste {
    fn fits(&self, word: &str, n: i64) -> bool {
        let (least, most) = self.length;
        let long = units(word) as i64;
        (self.times.0..=self.times.1).contains(&n)
            && (least <= 0 || long >= least)
            && (most <= 0 || long <= most)
    }

    /// The best words of a field, with what each of them counts.
    pub fn choose(&self, v: &Vector, c: &Common) -> BTreeMap<String, f32> {
        let mut kept: Vec<(&str, f32)> = Vec::new();
        let mut heap = Heap::default();
        for ((word, l), (docs, _)) in v.words.iter().zip(&c.words) {
            let n = l.len() as i64;
            if !(self.docs.0..=self.docs.1).contains(&(*docs as i64)) || !self.fits(word, n) {
                continue;
            }
            let rare = ((c.docs + 1) as f64 / (docs + 1) as f64).ln() + 1.0;
            let one = (word.as_str(), n as f32 * rare as f32);
            if kept.len() < self.most {
                kept.push(one);
                heap.push(kept.len() - 1, |a, b| kept[a].1 < kept[b].1);
            } else if let Some(i) = heap.first().filter(|i| kept[*i].1 < one.1) {
                kept[i] = one;
                heap.settle(|a, b| kept[a].1 < kept[b].1);
            }
        }
        kept.into_iter().map(|(w, s)| (w.to_string(), s)).collect()
    }
}
