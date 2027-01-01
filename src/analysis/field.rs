//! What the texts of a field go through, in the index and in a search, and how they count.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde_json::{Map, Value};

use super::{standard, Analysis, Analyzer};

/// How much a word in a field counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Similarity {
    Bm25 {
        k1: f32,
        b: f32,
        /// Whether words at the place of another one make a text longer.
        overlaps: bool,
    },
    /// Only whether it is there.
    Boolean,
}

impl Default for Similarity {
    fn default() -> Similarity {
        Similarity::Bm25 { k1: 1.2, b: 0.75, overlaps: false }
    }
}

/// The parts of a text field with what its words start with, and with any two words that follow each other.
pub const STARTS: &str = "_index_prefix";
pub const PAIRS: &str = "_index_phrase";

#[derive(Clone, Debug)]
pub struct TextField {
    pub index: Arc<Analyzer>,
    pub search: Arc<Analyzer>,
    /// For what is in quotes.
    pub quote: Arc<Analyzer>,
    /// The places between the values of a list.
    pub gap: u32,
    /// Whether the length of a text counts.
    pub norms: bool,
    /// Whether the number of times that a word is in a text counts.
    pub freqs: bool,
    /// Whether it is known where words are.
    pub places: bool,
    pub similarity: Similarity,
    /// What else is made of the texts, by what is added to the name of the field: `_2gram` and so on with
    /// that many words that follow each other as one, and what words start with.
    pub parts: Vec<(String, Arc<TextField>)>,
    /// How many characters `index_prefixes` keeps at least and at most.
    pub starts: Option<(usize, usize)>,
}

impl Default for TextField {
    fn default() -> TextField {
        TextField {
            index: standard().clone(),
            search: standard().clone(),
            quote: standard().clone(),
            gap: 100,
            norms: true,
            freqs: true,
            places: true,
            similarity: Similarity::default(),
            parts: vec![],
            starts: None,
        }
    }
}

fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

/// The entries `similarity.<name>.<parameter>` of the settings.
pub fn similarities(settings: &Map<String, Value>) -> Result<BTreeMap<String, Similarity>> {
    let mut found: BTreeMap<&str, Map<String, Value>> = BTreeMap::new();
    for (k, v) in settings {
        let entry = k.strip_prefix("similarity.").and_then(|k| k.split_once('.'));
        if let Some((name, key)) = entry {
            found.entry(name).or_default().insert(key.into(), v.clone());
        }
    }
    let mut out = BTreeMap::new();
    for (name, o) in found {
        if matches!(name, "BM25" | "boolean") {
            bail!("illegal value for [index.similarity.{name}] cannot redefine built-in similarity");
        }
        let Some(kind) = o.get("type").map(plain) else {
            bail!("Similarity [{name}] must have an associated type");
        };
        let known: &[&str] = match kind.as_str() {
            "BM25" => &["type", "k1", "b", "discount_overlaps"],
            "boolean" => &["type"],
            "DFR" | "DFI" | "IB" | "LMDirichlet" | "LMJelinekMercer" | "scripted" => {
                bail!("the similarity type [{kind}] for [{name}] is not supported, only [BM25] and [boolean] are")
            }
            _ => bail!("Unknown Similarity type [{kind}] for [{name}]"),
        };
        let more: Vec<&str> = o.keys().map(String::as_str).filter(|k| !known.contains(k)).collect();
        if !more.is_empty() {
            bail!("Unknown settings for similarity of type [{kind}]: [{}]", more.join(", "));
        }
        let number = |k: &str, usual: f32| -> Result<f32> {
            match o.get(k).map(plain) {
                None => Ok(usual),
                Some(v) => v.parse().map_err(|_| {
                    anyhow::anyhow!("Failed to parse value [{v}] for setting [index.similarity.{name}.{k}]")
                }),
            }
        };
        let s = if kind == "boolean" {
            Similarity::Boolean
        } else {
            let (k1, b) = (number("k1", 1.2)?, number("b", 0.75)?);
            if !k1.is_finite() || k1 < 0.0 {
                bail!("illegal k1 value: {k1:?}, must be a non-negative finite value");
            }
            if !(0.0..=1.0).contains(&b) {
                bail!("illegal b value: {b:?}, must be between 0 and 1");
            }
            let overlaps = o.get("discount_overlaps").is_some_and(|v| plain(v) == "false");
            Similarity::Bm25 { k1, b, overlaps }
        };
        out.insert(name.to_string(), s);
    }
    Ok(out)
}

impl Analysis {
    fn similarity(&self, name: &str) -> Option<Similarity> {
        match name {
            "BM25" => Some(Similarity::default()),
            "boolean" => Some(Similarity::Boolean),
            n => self.similarities.get(n).copied(),
        }
    }

    /// Whether the names in the definition of a field mean something in this index.
    pub fn check(&self, path: &str, def: &Map<String, Value>) -> Result<()> {
        let text = |k: &str| def.get(k).and_then(Value::as_str);
        let off = |k: &str| def.get(k).is_some_and(|v| plain(v) == "false");
        let on = |k: &str| def.get(k).is_some_and(|v| plain(v) == "true");
        for k in ["analyzer", "search_analyzer", "search_quote_analyzer"] {
            let Some(n) = text(k) else { continue };
            if self.analyzer(n).is_none() {
                bail!("analyzer [{n}] has not been configured in mappings");
            }
        }
        // What is in the index would no longer fit to what is searched, after a change. Elasticsearch lets these two.
        let indexes = !matches!(text("type"), Some("completion" | "token_count"));
        if let Some((n, f)) = text("analyzer").filter(|_| indexes).and_then(|n| Some((n, self.fresh.get(n)?)))
        {
            bail!(
                "analyzer [{n}] contains filters [{}] that are not allowed to run in index time mode.",
                f.filters.join(", ")
            );
        }
        if let Some(n) = text("normalizer").filter(|n| self.normalizer(n).is_none()) {
            bail!("normalizer [{n}] not found for field [{path}]");
        }
        // That of vectors is something else.
        let similarity = text("similarity").filter(|_| text("type") != Some("dense_vector"));
        if let Some(n) = similarity.filter(|n| self.similarity(n).is_none()) {
            bail!("Unknown Similarity type [{n}] for field [{path}]");
        }
        let no_places = matches!(text("index_options"), Some("docs" | "freqs")) || off("index");
        if no_places && def.contains_key("position_increment_gap") {
            bail!("Cannot set position_increment_gap on field [{path}] without positions enabled");
        }
        if on("index_phrases") {
            if off("index") {
                bail!("Cannot set index_phrases on unindexed field [{path}]");
            }
            if no_places {
                bail!("Cannot set index_phrases on field [{path}] if positions are not enabled");
            }
        }
        if let Some(o) = def.get("index_prefixes").and_then(Value::as_object) {
            if off("index") {
                bail!("Cannot set index_prefixes on unindexed field [{path}]");
            }
            let number = |k: &str, usual: i64| o.get(k).map_or(Some(usual), |v| plain(v).parse().ok());
            let (Some(min), Some(max)) = (number("min_chars", 2), number("max_chars", 5)) else {
                bail!("[index_prefixes] of field [{path}] has to have numbers");
            };
            if min > max {
                bail!("min_chars [{min}] must be less than max_chars [{max}]");
            }
            if min < 1 {
                bail!("min_chars [{min}] must be greater than zero");
            }
            if max >= 20 {
                bail!("max_chars [{max}] must be less than 20");
            }
        }
        for (name, d) in def.get("fields").and_then(Value::as_object).into_iter().flatten() {
            if let Some(d) = d.as_object() {
                self.check(&format!("{path}.{name}"), d)?;
            }
        }
        Ok(())
    }

    /// What a definition comes down to. Names that mean nothing are left out.
    pub fn field(&self, def: &Map<String, Value>) -> TextField {
        let text = |k: &str| def.get(k).and_then(Value::as_str);
        let named = |k: &str| text(k).and_then(|n| self.analyzer(n));
        let own = named("analyzer");
        let index = own.clone().unwrap_or_else(|| self.usual().clone());
        let usual = || if own.is_none() { self.usual_search().cloned() } else { None };
        let set = named("search_analyzer");
        let quoted = || {
            let none = own.is_none() && set.is_none();
            if none {
                self.analyzers.get("default_search_quoted").cloned()
            } else {
                None
            }
        };
        let search = set.clone().or_else(usual).unwrap_or_else(|| index.clone());
        let quote = named("search_quote_analyzer").or_else(quoted).unwrap_or_else(|| search.clone());
        let ty = text("type").unwrap_or("text");
        let options = text("index_options");
        let gap = def.get("position_increment_gap").and_then(|v| plain(v).parse().ok());
        let other = self.similarities.get("default").copied().unwrap_or_default();
        let mut f = TextField {
            gap: gap.unwrap_or(index.gap),
            norms: !def.get("norms").is_some_and(|v| plain(v) == "false") && ty != "match_only_text",
            freqs: options != Some("docs") && ty != "match_only_text",
            places: !matches!(options, Some("docs" | "freqs")),
            similarity: text("similarity").and_then(|n| self.similarity(n)).unwrap_or(other),
            parts: vec![],
            starts: None,
            index,
            search,
            quote,
        };
        if ty == "search_as_you_type" {
            let most = def.get("max_shingle_size").and_then(|v| plain(v).parse().ok()).unwrap_or(3);
            let runs = |n: usize| TextField {
                index: Arc::new(f.index.shingled(n)),
                search: Arc::new(f.search.shingled(n)),
                quote: Arc::new(f.quote.shingled(n)),
                gap: 0,
                ..f.clone()
            };
            let mut parts: Vec<_> = (2..=most).map(|n| (format!("_{n}gram"), Arc::new(runs(n)))).collect();
            let search = Arc::new(f.search.shingled(most));
            let index = Arc::new(f.index.typed(most));
            let starts = TextField { index, search, gap: 0, norms: false, ..f.clone() };
            parts.push((STARTS.into(), Arc::new(starts)));
            f.parts = parts;
        }
        if let Some(o) = def.get("index_prefixes").and_then(Value::as_object) {
            let number =
                |k: &str, usual: usize| o.get(k).and_then(|v| plain(v).parse().ok()).unwrap_or(usual);
            let index = Arc::new(f.index.starts(number("min_chars", 2), number("max_chars", 5)));
            let starts = TextField { index, norms: false, freqs: f.places, ..f.clone() };
            f.parts.push((STARTS.into(), Arc::new(starts)));
            f.starts = Some((number("min_chars", 2), number("max_chars", 5)));
        }
        if def.get("index_phrases").is_some_and(|v| plain(v) == "true") {
            let index = Arc::new(f.index.shingled(2));
            let pairs = TextField { index, parts: vec![], ..f.clone() };
            f.parts.push((PAIRS.into(), Arc::new(pairs)));
        }
        f
    }

    /// That of texts that are not defined at all.
    pub fn plain_field(&self) -> &Arc<TextField> {
        &self.plain
    }
}
