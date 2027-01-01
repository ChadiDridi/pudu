//! From names and settings to analyzers.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};

use super::chars::{self, CharFilter};
use super::filters::{self, each, Filter, Parts as WordParts, Set, Shingles};
use super::languages::{self, stop_words};
use super::lists;
use super::regexp::{self, Regexp};
use super::synonyms::{self, Style, Synonyms};
use super::tokenizers::{self, Tokenizer};
use super::{java, Analysis, Analyzer, Normalizer, Replacement, Token};

/// The longest list of rules or words that an index may have, in bytes.
const MOST_RULES: usize = 16 << 20;

/// One entry of the settings: the parameters of something that has a name.
#[derive(Clone, Default)]
struct Params {
    /// `filter`, `tokenizer`, ...
    what: &'static str,
    name: String,
    map: Map<String, Value>,
}

impl Params {
    fn get(&self, key: &str) -> Option<&Value> {
        self.map.get(key).filter(|v| !v.is_null())
    }

    fn text(&self, key: &str) -> Option<String> {
        self.get(key).map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Array(l) => l.iter().map(plain).collect::<Vec<_>>().join(","),
            v => v.to_string(),
        })
    }

    fn setting(&self, key: &str) -> String {
        format!("index.analysis.{}.{}.{key}", self.what, self.name)
    }

    fn on(&self, key: &str, usual: bool) -> Result<bool> {
        match self.text(key).as_deref() {
            None => Ok(usual),
            Some("true") => Ok(true),
            Some("false") => Ok(false),
            Some(v) => bail!("Failed to parse value [{v}] as only [true] or [false] are allowed."),
        }
    }

    fn number(&self, key: &str, usual: i64) -> Result<i64> {
        let Some(v) = self.text(key) else { return Ok(usual) };
        let n = v.trim().parse::<i64>().ok().filter(|n| i32::try_from(*n).is_ok());
        n.with_context(|| format!("Failed to parse value [{v}] for setting [{}]", self.setting(key)))
    }

    /// One that has to be at least `least`.
    fn size(&self, key: &str, usual: usize, least: i64) -> Result<usize> {
        let n = self.number(key, usual as i64)?;
        if n < least {
            bail!("[{key}] of [{}] must be at least [{least}] but was [{n}]", self.name);
        }
        Ok(n as usize)
    }

    fn list(&self, key: &str) -> Option<Vec<String>> {
        self.get(key).map(|v| match v {
            Value::Array(l) => l.iter().map(plain).collect(),
            v => {
                let s = plain(v);
                s.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
            }
        })
    }

    /// A list that could also come from a file. Those that were read are in the place of their paths already.
    fn words(&self, key: &str) -> Result<Option<Vec<String>>> {
        self.no_file(key)?;
        let l = self.list(key);
        if l.as_ref().is_some_and(|l| l.iter().map(String::len).sum::<usize>() > MOST_RULES) {
            bail!("[{key}] of [{}] is longer than [{MOST_RULES}] bytes", self.name);
        }
        Ok(l)
    }

    fn no_file(&self, key: &str) -> Result<()> {
        let Some(path) = self.map.get(&format!("{key}_path")) else { return Ok(()) };
        // Nodes before version 0.24 refuse all of them, and none of them may make an index that others do not.
        if crate::entry::level() >= lists::SINCE && (path.is_null() || lists::is_idle(&self.map, key)) {
            return Ok(());
        }
        bail!(
            "[{key}_path] of [{}] cannot be used: the file [{}] was not read, see analysis.files in \
             docs/ANALYSIS.md. Give [{key}] instead",
            self.name,
            plain(path)
        );
    }

    /// Words, where names such as `_english_` stand for lists.
    fn stop_words(&self, key: &str, usual: &str, fold: bool) -> Result<Set> {
        let l = self.words(key)?.unwrap_or_else(|| vec![usual.to_string()]);
        if l == ["_none_"] {
            return Ok(Set::new(Vec::<&str>::new(), fold));
        }
        let mut out: Vec<&str> = Vec::new();
        for w in &l {
            // Elasticsearch has a list for `cjk`, but only its analyzer knows it.
            match stop_words(w).filter(|_| w != "_cjk_" || w == usual) {
                Some(l) => out.extend(l),
                None => out.push(w),
            }
        }
        Ok(Set::new(out, fold))
    }
}

fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

/// The parts that an index defines by itself.
#[derive(Default)]
pub struct Parts {
    tokenizers: BTreeMap<String, Params>,
    chars: BTreeMap<String, Params>,
    filters: BTreeMap<String, Params>,
    limits: Limits,
}

#[derive(Clone, Copy)]
struct Limits {
    grams: i64,
    shingles: i64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { grams: 1, shingles: 3 }
    }
}

/// What went into a filter before `synonym`, whose rules have to be cut in the same way.
struct Chain<'a> {
    chars: &'a [(String, CharFilter)],
    tokenizer: Option<&'a Tokenizer>,
    before: &'a [(String, Filter)],
}

const NOT_FOR_SYNONYMS: &[&str] = &[
    "common_grams",
    "edge_ngram",
    "fingerprint",
    "keyword_repeat",
    "multiplexer",
    "ngram",
    "shingle",
    "word_delimiter",
    "word_delimiter_graph",
];

/// Filters that make sense for a part of a word or a whole value, which a normalizer can have too.
fn is_form(kind: &str) -> bool {
    matches!(
        kind,
        "asciifolding"
            | "cjk_width"
            | "decimal_digit"
            | "elision"
            | "lowercase"
            | "pattern_replace"
            | "trim"
            | "uppercase"
    ) || languages::letters(kind).is_some()
}

/// What there is in Elasticsearch, but not here, and why.
fn missing(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "condition" | "predicate_token_filter" => "scripts can not be used in analyzers",
        "hunspell" | "hyphenation_decompounder" => "files of the server are not read",
        "kstem" | "min_hash" => "it has not been written yet",
        "thai" => "there is no dictionary for it",
        _ => return None,
    })
}

const TOKENIZERS: &[&str] = &[
    "PathHierarchy",
    "char_group",
    "classic",
    "edge_ngram",
    "keyword",
    "letter",
    "lowercase",
    "ngram",
    "path_hierarchy",
    "pattern",
    "simple_pattern",
    "simple_pattern_split",
    "standard",
    "uax_url_email",
    "whitespace",
];

fn class(p: &Params, name: &str) -> Result<fn(char) -> bool> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "letter" => tokenizers::is_letter,
        "digit" => tokenizers::is_digit,
        "whitespace" => tokenizers::is_space,
        "punctuation" => tokenizers::is_punctuation,
        "symbol" => tokenizers::is_symbol,
        _ => bail!(
            "Unknown token type: '{name}', must be one of [custom, digit, letter, punctuation, symbol, whitespace] \
             in [{}]",
            p.name
        ),
    })
}

/// The shortest and the longest piece that `ngram` and `edge_ngram` make.
fn grams(kind: &str, p: &Params, limits: &Limits, usual: usize) -> Result<(usize, usize)> {
    let (min, max) = (p.number("min_gram", 1)?, p.number("max_gram", usual as i64)?);
    let difference = max - min;
    if kind == "ngram" && difference > limits.grams {
        bail!(
            "The difference between max_gram and min_gram in NGram Tokenizer must be less than or equal to: [{}] but \
             was [{difference}]. This limit can be set by changing the [index.max_ngram_diff] index level setting.",
            limits.grams,
        );
    }
    if min < 1 {
        bail!("minGram must be greater than zero");
    }
    if min > max {
        bail!("minGram must not be greater than maxGram");
    }
    Ok((min as usize, max as usize))
}

/// Names that Elasticsearch had once, and what it says about them now.
fn old_name(what: &str, name: &str) -> Option<String> {
    let new = match name {
        "edgeNGram" => "edge_ngram",
        "nGram" => "ngram",
        "standard" if what == "filter" => {
            return Some("The [standard] token filter has been removed.".into())
        }
        _ => return None,
    };
    match what {
        "filter" => Some(format!(
            "The [{name}] token filter name was deprecated in 6.4 and cannot be used in new indices. Please change \
             the filter name to [{new}] instead."
        )),
        "tokenizer" => Some(format!(
            "The [{name}] tokenizer name was deprecated in 7.6. Please use the tokenizer name to [{new}] for indices \
             created in versions 8 or higher instead."
        )),
        _ => None,
    }
}

fn tokenizer(kind: &str, p: &Params, limits: &Limits) -> Result<Tokenizer> {
    let longest = || match p.number("max_token_length", 255)? {
        ..1 => bail!("maxTokenLength must be greater than zero"),
        n @ 1..=1_048_576 => Ok(n as usize),
        _ => bail!("maxTokenLength may not exceed 1048576"),
    };
    Ok(match kind {
        "standard" => tokenizers::standard(longest()?),
        "letter" => tokenizers::runs(255, tokenizers::is_letter),
        "lowercase" => {
            let t = tokenizers::runs(255, tokenizers::is_letter);
            let lower = filters::lower();
            Arc::new(move |s| lower(t(s)))
        }
        "whitespace" => tokenizers::runs(longest()?, |c| !tokenizers::is_space(c)),
        "keyword" => tokenizers::keyword(),
        "ngram" | "edge_ngram" => {
            let (min, max) = grams(kind, p, limits, 2)?;
            let (mut classes, mut own) = (Vec::new(), Vec::new());
            for c in p.list("token_chars").unwrap_or_default() {
                if c.eq_ignore_ascii_case("custom") {
                    let l = p.text("custom_token_chars").with_context(|| {
                        "Token type: 'custom' requires setting `custom_token_chars`".to_string()
                    })?;
                    own.extend(l.chars());
                } else {
                    classes.push(class(p, &c)?);
                }
            }
            let all = classes.is_empty() && own.is_empty();
            tokenizers::grams(min, max, kind == "edge_ngram", move |c| {
                all || classes.iter().any(|f| f(c)) || own.contains(&c)
            })
        }
        "pattern" => {
            let group = p.number("group", -1)?;
            let re = java::regex(
                &p.text("pattern").unwrap_or(r"\W+".into()),
                &p.text("flags").unwrap_or_default(),
            )?;
            if group >= re.groups() as i64 {
                bail!("invalid group specified: pattern only has: {} capturing groups", re.groups() - 1);
            }
            tokenizers::pattern(re, usize::try_from(group).ok())
        }
        "simple_pattern" | "simple_pattern_split" => {
            let re = Regexp::new(&p.text("pattern").unwrap_or_default(), regexp::ALL, false)?;
            tokenizers::simple(re, kind == "simple_pattern_split")
        }
        "char_group" => {
            let (mut classes, mut own) = (Vec::new(), Vec::new());
            for c in p.list("tokenize_on_chars").unwrap_or_default() {
                let mut l = c.chars();
                match (l.next(), l.next()) {
                    (None, _) => bail!("[tokenize_on_chars] cannot contain empty characters"),
                    (Some(c), None) => own.push(c),
                    (Some('\\'), Some(e)) => own.push(match e {
                        'n' => '\n',
                        'r' => '\r',
                        't' => '\t',
                        'b' => '\u{8}',
                        'f' => '\u{c}',
                        'u' => u32::from_str_radix(l.as_str(), 16)
                            .ok()
                            .and_then(char::from_u32)
                            .with_context(|| format!("Invalid escaped char in [{c}]"))?,
                        c => c,
                    }),
                    _ => classes.push(match c.as_str() {
                        "letter" => tokenizers::is_letter as fn(char) -> bool,
                        "digit" => tokenizers::is_digit,
                        "whitespace" => tokenizers::is_space,
                        "punctuation" => tokenizers::is_punctuation,
                        "symbol" => tokenizers::is_symbol,
                        _ => bail!("Invalid escaped char in [{c}]"),
                    }),
                }
            }
            tokenizers::runs(longest()?, move |c| !own.contains(&c) && !classes.iter().any(|f| f(c)))
        }
        "path_hierarchy" | "PathHierarchy" => {
            let one = |key: &str| -> Result<Option<char>> {
                let Some(s) = p.text(key) else { return Ok(None) };
                let mut l = s.chars();
                match (l.next(), l.next()) {
                    (Some(c), None) => Ok(Some(c)),
                    _ => bail!("{key} must be a one char value"),
                }
            };
            let delimiter = one("delimiter")?.unwrap_or('/');
            let replacement = one("replacement")?.unwrap_or(delimiter);
            tokenizers::path(delimiter, replacement, p.size("skip", 0, 0)?, p.on("reverse", false)?)
        }
        "classic" | "uax_url_email" => {
            bail!("the tokenizer [{kind}] is not supported: it has not been written yet")
        }
        _ => {
            if let Some(why) = missing(kind) {
                bail!("the tokenizer [{kind}] is not supported: {why}");
            }
            if let Some(m) = old_name("tokenizer", kind) {
                bail!(m);
            }
            bail!("Unknown tokenizer type [{kind}] for [{}]", p.name)
        }
    })
}

const CHARS: &[&str] = &["html_strip", "mapping", "pattern_replace"];

fn char_filter(kind: &str, p: &Params) -> Result<CharFilter> {
    Ok(match kind {
        "html_strip" => chars::html(p.list("escaped_tags").unwrap_or_default()),
        "mapping" => {
            let l = p.words("mappings")?;
            let l = l.context("mapping requires either `mappings` or `mappings_path` to be configured")?;
            let mut rules: Vec<(String, String)> = Vec::new();
            for rule in l {
                let sides = rule.split_once("=>").filter(|_| rule.matches("=>").count() == 1);
                let (from, to) = sides.with_context(|| format!("Invalid Mapping Rule : [{rule}]"))?;
                let (from, to) = (unescape(from.trim())?, unescape(to.trim())?);
                if from.is_empty() {
                    bail!("Invalid Mapping Rule : [{rule}]");
                }
                if rules.iter().any(|r| r.0 == from) {
                    bail!("match \"{from}\" was already added");
                }
                rules.push((from, to));
            }
            chars::mapping(rules)
        }
        "pattern_replace" => {
            let re = p.text("pattern").filter(|p| !p.is_empty());
            let re = re.with_context(|| {
                format!("pattern is missing for [{}] char filter of type 'pattern_replace'", p.name)
            })?;
            let re = java::regex(&re, &p.text("flags").unwrap_or_default())?;
            let with = Replacement::new(&p.text("replacement").unwrap_or_default(), re.groups() - 1)?;
            chars::pattern(re, with)
        }
        _ => bail!("Unknown char_filter type [{kind}] for [{}]", p.name),
    })
}

fn unescape(s: &str) -> Result<String> {
    let (mut out, mut l) = (String::new(), s.chars());
    while let Some(c) = l.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match l.next().with_context(|| format!("Invalid escaped char in [{s}]"))? {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            'u' => {
                let hex: String = l.by_ref().take(4).collect();
                let n = u32::from_str_radix(&hex, 16).ok().filter(|_| hex.len() == 4);
                out.push(
                    n.and_then(char::from_u32).with_context(|| format!("Invalid escaped char in [{s}]"))?,
                );
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

/// The filters that can be named without a definition, and all types there are.
const FILTERS: &[&str] = &[
    "apostrophe",
    "arabic_stem",
    "asciifolding",
    "brazilian_stem",
    "cjk_bigram",
    "cjk_width",
    "classic",
    "common_grams",
    "czech_stem",
    "decimal_digit",
    "delimited_payload",
    "dictionary_decompounder",
    "dutch_stem",
    "edge_ngram",
    "elision",
    "fingerprint",
    "flatten_graph",
    "french_stem",
    "german_stem",
    "keep",
    "keep_types",
    "keyword_marker",
    "keyword_repeat",
    "length",
    "limit",
    "lowercase",
    "multiplexer",
    "ngram",
    "pattern_capture",
    "pattern_replace",
    "persian_stem",
    "porter_stem",
    "remove_duplicates",
    "reverse",
    "russian_stem",
    "shingle",
    "snowball",
    "stemmer",
    "stemmer_override",
    "stop",
    "synonym",
    "synonym_graph",
    "trim",
    "truncate",
    "unique",
    "uppercase",
    "word_delimiter",
    "word_delimiter_graph",
];

fn is_filter(kind: &str) -> bool {
    FILTERS.contains(&kind) || languages::letters(kind).is_some()
}

fn stemmer(name: &str) -> Result<Filter> {
    let mut l = name.chars();
    let class = l.next().map(|c| c.to_uppercase().chain(l).collect::<String>()).unwrap_or_default();
    match languages::stem(name) {
        Ok(Some(f)) => Ok(f),
        Err(()) => bail!("the stemmer [{name}] is not supported: it has not been written yet"),
        Ok(None) => languages::snowball(&class).with_context(|| match class.as_str() {
            "Greek" | "Hindi" | "Indonesian" | "Kp" | "Nepali" | "Tamil" | "Yiddish" => {
                format!("the stemmer [{class}] is not supported: it has not been written yet")
            }
            _ => format!("Invalid stemmer class specified: {class}"),
        }),
    }
}

/// `named` is whether it is only a name, without settings of its own.
fn filter(kind: &str, p: &Params, named: bool, parts: &Parts, chain: &Chain) -> Result<Filter> {
    if let Some(f) = languages::letters(kind) {
        return Ok(filters::text(f));
    }
    let limits = &parts.limits;
    let excluded = |f: Filter| -> Result<Filter> {
        let l = p.words("stem_exclusion")?.unwrap_or_default();
        if l.is_empty() {
            return Ok(f);
        }
        let mark = languages::mark(Set::new(l, false));
        Ok(Arc::new(move |l| f(mark(l))))
    };
    Ok(match kind {
        "apostrophe" => filters::apostrophe(),
        "asciifolding" => filters::ascii(p.on("preserve_original", false)?),
        "cjk_width" => filters::text(filters::width),
        "classic" => filters::classic(),
        "decimal_digit" => filters::text(filters::digits),
        "keyword_repeat" => filters::repeat(),
        "porter_stem" => stemmer("porter")?,
        "remove_duplicates" => filters::unique(true),
        "reverse" => filters::text(|s| s.chars().rev().collect()),
        "trim" => filters::text(filters::trim),
        "uppercase" => filters::text(filters::uppercase),
        "flatten_graph" => synonyms::flatten(),
        "arabic_stem" => stemmer("arabic")?,
        "brazilian_stem" => excluded(stemmer("brazilian")?)?,
        "czech_stem" => stemmer("czech")?,
        "dutch_stem" => excluded(stemmer("dutch")?)?,
        "french_stem" => excluded(stemmer("french")?)?,
        "german_stem" => excluded(stemmer("old_german")?)?,
        "persian_stem" => stemmer("persian")?,
        "russian_stem" => stemmer("russian")?,
        "lowercase" => match p.text("language").map(|l| l.to_lowercase()).as_deref() {
            None => filters::lower(),
            Some("greek") => filters::text(filters::greek),
            Some("irish") => filters::text(filters::irish),
            Some("turkish") => filters::text(filters::turkish),
            Some(l) => bail!("language [{l}] not support for lower case"),
        },
        "stemmer" => {
            let name = p.text("language").or_else(|| p.text("name")).unwrap_or("porter".into());
            stemmer(&name.to_lowercase())?
        }
        "snowball" => {
            let name = p.text("language").or_else(|| p.text("name")).unwrap_or("English".into());
            let mut l = name.chars();
            let class = l.next().map(|c| c.to_uppercase().chain(l).collect::<String>()).unwrap_or_default();
            languages::snowball(&class).with_context(|| match class.as_str() {
                "Greek" | "Hindi" | "Indonesian" | "Kp" | "Nepali" | "Tamil" | "Yiddish" => {
                    format!("the stemmer [{class}] is not supported: it has not been written yet")
                }
                _ => format!("Invalid stemmer class specified: {class}"),
            })?
        }
        "stop" => {
            let words = p.stop_words("stopwords", "_english_", p.on("ignore_case", false)?)?;
            if p.on("remove_trailing", true)? {
                filters::keep(move |t| !words.has(&t.text))
            } else {
                filters::keep_last(move |t| !words.has(&t.text))
            }
        }
        "keep" => {
            if p.get("enable_position_increments").is_some() {
                bail!("enable_position_increments is not supported anymore. Please fix your analysis chain");
            }
            // Not both of them.
            let one = p.get("keep_words_path").is_none() || !lists::is_idle(&p.map, "keep_words");
            let l = if one { p.words("keep_words")? } else { None };
            let l = l.context("keep requires either `keep_words` or `keep_words_path` to be configured")?;
            let words = Set::new(l, p.on("keep_words_case", false)?);
            filters::keep(move |t| words.has(&t.text))
        }
        "keep_types" => {
            let l = p.list("types");
            let l = l.with_context(|| "keep_types requires `types` to be configured".to_string())?;
            let include = match p.text("mode").unwrap_or("include".into()).to_lowercase().as_str() {
                "include" => true,
                "exclude" => false,
                m => bail!("`keep_types` tokenfilter mode can only be [include] or [exclude] but was [{m}]."),
            };
            filters::keep(move |t| l.iter().any(|k| k == t.kind) == include)
        }
        "keyword_marker" => {
            let l = p.words("keywords")?;
            match (p.text("keywords_pattern"), l) {
                (Some(_), Some(_)) => {
                    bail!("cannot specify both `keywords_pattern` and `keywords` or `keywords_path`")
                }
                (Some(re), None) => {
                    let re = java::regex(&format!(r"\A(?:{re})\z"), "")?;
                    each(move |t| t.keyword |= re.on(&t.text).is_match(&t.text).unwrap_or(false))
                }
                (None, Some(l)) => languages::mark(Set::new(l, p.on("ignore_case", false)?)),
                (None, None) => bail!(
                    "keyword filter requires either `keywords`, `keywords_path`, or `keywords_pattern` to be configured"
                ),
            }
        }
        "stemmer_override" => {
            let l = p.words("rules")?;
            let l = l.context(
                "stemmer override filter requires either `rules` or `rules_path` to be configured",
            )?;
            let mut words: HashMap<String, String> = HashMap::new();
            for rule in l {
                let wrong = || format!("Invalid Keyword override Rule:{rule}");
                let sides: Vec<&str> = rule.split("=>").collect();
                let [from, to] = sides[..] else { bail!(wrong()) };
                let to = to.trim();
                if to.is_empty() || to.contains(',') {
                    bail!(wrong());
                }
                for w in from.split(',').map(str::trim) {
                    if w.is_empty() {
                        bail!(wrong());
                    }
                    words.entry(w.into()).or_insert(to.into());
                }
            }
            each(move |t| {
                if let Some(w) = words.get(&t.text).filter(|_| !t.keyword) {
                    t.text.clone_from(w);
                    t.keyword = true;
                }
            })
        }
        "elision" => {
            let l = p.words("articles")?;
            if l.is_none() && !named {
                bail!("elision filter requires [articles] or [articles_path] setting");
            }
            let fold = p.on("articles_case", false)?;
            match l {
                Some(l) => filters::elision(Set::new(l, fold)),
                None => filters::elision(Set::new(languages::articles("french").split(' '), true)),
            }
        }
        "length" => {
            let (min, max) = (p.size("min", 0, 0)?, p.size("max", i32::MAX as usize, 0)?);
            if max < min {
                bail!("maximum length must not be greater than minimum length");
            }
            filters::keep(move |t| (min..=max).contains(&tokenizers::units(&t.text)))
        }
        "limit" => filters::limit(p.size("max_token_count", 1, 1)?),
        "truncate" => {
            let n = p.number("length", if named { 10 } else { -1 })?;
            if n <= 0 {
                bail!("length parameter must be provided");
            }
            filters::truncate(n as usize)
        }
        "unique" => filters::unique(p.on("only_on_same_position", false)?),
        "fingerprint" => {
            let one = p.text("separator").unwrap_or(" ".into());
            if one.chars().count() != 1 {
                bail!("Setting [separator] must be a single, non-null character. [{one}] was provided.");
            }
            filters::fingerprint(one, p.size("max_output_size", 255, 1)?)
        }
        "ngram" | "edge_ngram" => {
            let usual = if named && kind == "edge_ngram" { 1 } else { 2 };
            let (min, max) = grams(kind, p, limits, usual)?;
            let edge = match (kind, p.text("side").as_deref()) {
                ("ngram", _) => None,
                (_, None | Some("front")) => Some(false),
                (_, Some("back")) => Some(true),
                (_, Some(s)) => bail!("invalid side: {s}"),
            };
            filters::grams(min, max, p.on("preserve_original", false)?, edge)
        }
        "shingle" => {
            let (max, min) = (p.size("max_shingle_size", 2, 2)?, p.size("min_shingle_size", 2, 2)?);
            if min > max {
                bail!("Min shingle size must be <= max shingle size");
            }
            let single = p.on("output_unigrams", true)?;
            let difference = (max - min) as i64 + i64::from(single);
            if difference > limits.shingles {
                bail!(
                    "In Shingle TokenFilter the difference between max_shingle_size and min_shingle_size (and +1 if \
                     outputting unigrams) must be less than or equal to: [{}] but was [{difference}]. This limit can \
                     be set by changing the [index.max_shingle_diff] index level setting.",
                    limits.shingles
                );
            }
            filters::shingles(Shingles {
                min,
                max,
                single,
                single_if_none: p.on("output_unigrams_if_no_shingles", false)?,
                separator: p.text("token_separator").unwrap_or(" ".into()),
                filler: p.text("filler_token").unwrap_or("_".into()),
            })
        }
        "cjk_bigram" => {
            let mut kinds = vec!["<IDEOGRAPHIC>", "<HIRAGANA>", "<KATAKANA>", "<HANGUL>"];
            for s in p.list("ignored_scripts").unwrap_or_default() {
                let not = match s.as_str() {
                    "han" => "<IDEOGRAPHIC>",
                    "hiragana" => "<HIRAGANA>",
                    "katakana" => "<KATAKANA>",
                    "hangul" => "<HANGUL>",
                    _ => continue,
                };
                kinds.retain(|k| *k != not);
            }
            filters::bigrams(kinds, p.on("output_unigrams", false)?)
        }
        "common_grams" => {
            if !named && p.words("common_words")?.is_none() {
                bail!("missing or empty [common_words] or [common_words_path] configuration for common_grams token filter");
            }
            let words = p.stop_words("common_words", "_none_", p.on("ignore_case", false)?)?;
            filters::common(words, p.on("query_mode", false)?)
        }
        "delimited_payload" => {
            let by = p.text("delimiter").and_then(|s| s.chars().next()).unwrap_or('|');
            // What comes after it is for scripts in Java, which there are none of here.
            each(move |t| {
                if let Some(i) = t.text.find(by) {
                    t.text.truncate(i);
                }
            })
        }
        "dictionary_decompounder" => {
            let l = p.words("word_list")?;
            let l = l.with_context(|| {
                format!(
                    "word_list must be provided for [{}], either as a path to a file, or directly",
                    p.name
                )
            })?;
            let (word, min, max) = (
                p.size("min_word_size", 5, 0)?,
                p.size("min_subword_size", 2, 0)?,
                p.size("max_subword_size", 15, 0)?,
            );
            filters::decompound(Set::new(l, false), word, min, max, p.on("only_longest_match", false)?)
        }
        "pattern_capture" => {
            let l = p.list("patterns");
            let l = l.with_context(|| {
                format!("required setting 'patterns' is missing for token filter [{}]", p.name)
            })?;
            let l = l.iter().map(|p| java::regex(p, "")).collect::<Result<Vec<_>>>()?;
            filters::captures(l, p.on("preserve_original", true)?)
        }
        "pattern_replace" => {
            let re = p.text("pattern").with_context(|| {
                format!("pattern is missing for [{}] token filter of type 'pattern_replace'", p.name)
            })?;
            let re = java::regex(&re, &p.text("flags").unwrap_or_default())?;
            let with = Replacement::new(&p.text("replacement").unwrap_or_default(), re.groups() - 1)?;
            filters::pattern(re, with, p.on("all", true)?)
        }
        "word_delimiter" | "word_delimiter_graph" => {
            let graph = kind == "word_delimiter_graph";
            let o = WordParts {
                words: p.on("generate_word_parts", true)?,
                numbers: p.on("generate_number_parts", true)?,
                join_words: p.on("catenate_words", false)?,
                join_numbers: p.on("catenate_numbers", false)?,
                join_all: p.on("catenate_all", false)?,
                original: p.on("preserve_original", false)?,
                cases: p.on("split_on_case_change", true)?,
                numerics: p.on("split_on_numerics", true)?,
                possessive: p.on("stem_english_possessive", true)?,
                ignore_keywords: graph && p.on("ignore_keywords", false)?,
                offsets: !graph || p.on("adjust_offsets", true)?,
                types: match p.words("type_table")? {
                    Some(l) => Some(type_table(&l)?),
                    None => None,
                },
                protected: Set::new(p.words("protected_words")?.unwrap_or_default(), false),
            };
            if graph {
                filters::parts_graph(o)
            } else {
                filters::parts(o)
            }
        }
        "multiplexer" => {
            let mut lists = Vec::new();
            if p.on("preserve_original", true)? {
                lists.push(vec![]);
            }
            for names in p.get("filters").map(|_| p.list("filters").unwrap_or_default()).unwrap_or_default() {
                let mut l: Vec<(String, Filter)> = Vec::new();
                for name in names.split(',').map(str::trim) {
                    if kind_of_filter(parts, name).is_some_and(|k| k == "multiplexer") {
                        bail!("Multiplexing filter [{}] can not have another one in it", p.name);
                    }
                    let all: Vec<_> = chain.before.iter().chain(&l).cloned().collect();
                    let chain = Chain { before: &all, ..*chain };
                    let f = named_filter(parts, name, &chain)?.with_context(|| {
                        format!("Multiplexing filter [{}] refers to undefined tokenfilter [{name}]", p.name)
                    })?;
                    l.push((name.into(), f));
                }
                lists.push(l.into_iter().map(|f| f.1).collect());
            }
            filters::multiplex(lists)
        }
        "synonym" | "synonym_graph" => {
            if let Some(set) = p.text("synonyms_set") {
                lists::check_set(&p.map)?;
                bail!("the synonyms set [{set}] of [{}] cannot be used here", p.name);
            }
            let l = p.words("synonyms")?.with_context(|| {
                "synonym requires either `synonyms`, `synonyms_set` or `synonyms_path` to be configured"
                    .to_string()
            })?;
            let style = Style {
                wordnet: p.text("format").is_some_and(|f| f.eq_ignore_ascii_case("wordnet")),
                expand: p.on("expand", true)?,
                lenient: p.on("lenient", false)?,
            };
            let usual = tokenizers::whitespace();
            let tokenizer = chain.tokenizer.unwrap_or(&usual).clone();
            let before = chain.before.iter().filter(|(n, _)| {
                !matches!(kind_of_filter(parts, n).unwrap_or_default().as_str(), "synonym" | "synonym_graph")
            });
            let cutter = Analyzer {
                chars: chain.chars.to_vec(),
                tokenizer: (String::new(), tokenizer),
                filters: before.cloned().collect(),
                forms: Default::default(),
                gap: 0,
                long: true,
                plain: None,
                custom: true,
                runs: None,
            };
            for (n, _) in chain.before {
                let k = kind_of_filter(parts, n).unwrap_or_default();
                if NOT_FOR_SYNONYMS.contains(&k.as_str()) {
                    bail!("Token filter [{n}] cannot be used to parse synonyms");
                }
            }
            let s = Synonyms::parse(&l, &style, &|t| cutter.tokens(t))
                .with_context(|| format!("failed to build synonyms from ['{}' analyzer settings]", p.name))?;
            let s = Arc::new(s);
            if kind == "synonym" {
                synonyms::flat(s)
            } else {
                synonyms::graph(s)
            }
        }
        _ => {
            if let Some(why) = missing(kind) {
                bail!("the token filter [{kind}] is not supported: {why}");
            }
            if let Some(m) = old_name("filter", kind) {
                bail!(m);
            }
            bail!("Unknown filter type [{kind}] for [{}]", p.name)
        }
    })
}

/// Lines such as `# => ALPHA`.
fn type_table(l: &[String]) -> Result<Vec<(char, u8)>> {
    let mut out = Vec::new();
    for rule in l {
        let (c, kind) = rule.rsplit_once("=>").with_context(|| format!("Invalid Mapping Rule : [{rule}]"))?;
        let c = unescape(c.trim())?;
        let mut l = c.chars();
        let (Some(c), None) = (l.next(), l.next()) else {
            bail!("Invalid Mapping Rule : [{rule}]. Only a single character is allowed.");
        };
        let kind = match kind.trim() {
            "LOWER" => filters::LOWER,
            "UPPER" => filters::UPPER,
            "ALPHA" => filters::ALPHA,
            "DIGIT" => filters::DIGIT,
            "ALPHANUM" => filters::ALPHANUM,
            "SUBWORD_DELIM" => filters::DELIMITER,
            _ => bail!("Invalid Mapping Rule : [{rule}]. Illegal type."),
        };
        out.push((c, kind));
    }
    Ok(out)
}

fn type_of(p: &Params) -> Result<String> {
    p.text("type").with_context(|| {
        format!("{} [{}] must specify either an analyzer type, or a tokenizer", p.what, p.name)
    })
}

fn kind_of_filter(parts: &Parts, name: &str) -> Option<String> {
    match parts.filters.get(name) {
        Some(p) => p.text("type"),
        None => is_filter(name).then(|| name.to_string()),
    }
}

/// The filter with a name, from the index or one that is always there.
fn named_filter(parts: &Parts, name: &str, chain: &Chain) -> Result<Option<Filter>> {
    if let Some(p) = parts.filters.get(name) {
        return filter(&type_of(p)?, p, false, parts, chain).map(Some);
    }
    if !is_filter(name) {
        if let Some(why) = missing(name) {
            bail!("the token filter [{name}] is not supported: {why}");
        }
        if let Some(m) = old_name("filter", name) {
            bail!(m);
        }
        return Ok(None);
    }
    filter(name, &Params { what: "filter", name: name.into(), ..Params::default() }, true, parts, chain)
        .map(Some)
}

fn named_tokenizer(parts: &Parts, name: &str) -> Result<Option<Tokenizer>> {
    if let Some(p) = parts.tokenizers.get(name) {
        return tokenizer(&type_of(p)?, p, &parts.limits).map(Some);
    }
    if !TOKENIZERS.contains(&name) && missing(name).is_none() && old_name("tokenizer", name).is_none() {
        return Ok(None);
    }
    let p = Params { what: "tokenizer", name: name.into(), ..Params::default() };
    tokenizer(name, &p, &parts.limits).map(Some)
}

fn named_chars(parts: &Parts, name: &str) -> Result<Option<CharFilter>> {
    if let Some(p) = parts.chars.get(name) {
        return char_filter(&type_of(p)?, p).map(Some);
    }
    if !CHARS.contains(&name) {
        return Ok(None);
    }
    char_filter(name, &Params { what: "char_filter", name: name.into(), ..Params::default() }).map(Some)
}

/// Puts the pieces together.
fn assemble(
    parts: &Parts,
    chars: Vec<(String, CharFilter)>,
    tokenizer: (String, Tokenizer),
    filters: Vec<(String, Filter)>,
    custom: bool,
) -> Analyzer {
    let kind = |n: &str| kind_of_filter(parts, n).unwrap_or_default();
    let form_chars = chars.iter().filter(|(n, _)| {
        parts.chars.get(n).and_then(|p| p.text("type")).unwrap_or(n.clone()) != "html_strip"
    });
    let forms = filters.iter().filter(|(n, _)| is_form(&kind(n)));
    let small = |n: &str| n == "lowercase" && !parts.filters.contains_key(n);
    let plain = match (tokenizer.0.as_str(), &filters[..]) {
        ("standard", [(n, _)])
            if small(n) && chars.is_empty() && !parts.tokenizers.contains_key("standard") =>
        {
            Some(255)
        }
        _ => None,
    };
    let runs = filters.iter().find(|(n, _)| kind(n) == "shingle").map(|(n, _)| {
        let usual = Params::default();
        let p = parts.filters.get(n).unwrap_or(&usual);
        let size = |k: &str| p.size(k, 2, 2).unwrap_or(2);
        (size("min_shingle_size"), size("max_shingle_size"), p.on("output_unigrams", true).unwrap_or(true))
    });
    let cutter = parts.tokenizers.get(&tokenizer.0);
    let kind = cutter.and_then(|p| p.text("type")).unwrap_or(tokenizer.0.clone());
    let short = matches!(
        &*kind,
        "standard" | "letter" | "lowercase" | "whitespace" | "ngram" | "edge_ngram" | "char_group"
    );
    Analyzer {
        long: !short || cutter.is_some_and(|p| p.get("max_token_length").is_some()),
        forms: (form_chars.map(|c| c.1.clone()).collect(), forms.map(|f| f.1.clone()).collect()),
        chars,
        tokenizer,
        filters,
        gap: 100,
        plain,
        custom,
        runs,
    }
}

fn custom(parts: &Parts, p: &Params) -> Result<Analyzer> {
    let name = p.text("tokenizer");
    let name =
        name.with_context(|| format!("Custom Analyzer [{}] must be configured with a tokenizer", p.name))?;
    let mut chars: Vec<(String, CharFilter)> = Vec::new();
    for n in p.list("char_filter").unwrap_or_default() {
        let f = named_chars(parts, &n)?.with_context(|| {
            format!("Custom Analyzer [{}] failed to find char_filter under name [{n}]", p.name)
        })?;
        chars.push((n, f));
    }
    let tokenizer = named_tokenizer(parts, &name)?.with_context(|| {
        format!("Custom Analyzer [{}] failed to find tokenizer under name [{name}]", p.name)
    })?;
    let mut filters: Vec<(String, Filter)> = Vec::new();
    for n in p.list("filter").unwrap_or_default() {
        let chain = Chain { chars: &chars, tokenizer: Some(&tokenizer), before: &filters };
        let f = named_filter(parts, &n, &chain)?.with_context(|| {
            format!("Custom Analyzer [{}] failed to find filter under name [{n}]", p.name)
        })?;
        filters.push((n, f));
    }
    let mut a = assemble(parts, chars, (name, tokenizer), filters, true);
    a.gap = p.size("position_increment_gap", 100, 0)? as u32;
    Ok(a)
}

/// One of the analyzers that have a type. `None` if there is no such type.
fn typed(kind: &str, p: &Params) -> Result<Option<Analyzer>> {
    let none = Parts::default();
    let lower = || ("lowercase".to_string(), filters::lower());
    let stop = |usual: &str| -> Result<Option<(String, Filter)>> {
        let words = p.stop_words("stopwords", usual, false)?;
        Ok((!words.is_empty()).then(|| ("stop".into(), filters::keep(move |t| !words.has(&t.text)))))
    };
    let of = |tokenizer: &str, t: Tokenizer, f: Vec<(String, Filter)>| {
        Ok(Some(assemble(&none, vec![], (tokenizer.into(), t), f, false)))
    };
    let letters = || tokenizers::runs(255, tokenizers::is_letter);
    match kind {
        "standard" => {
            let most = p.size("max_token_length", 255, 1)?;
            let mut a = assemble(
                &none,
                vec![],
                ("standard".into(), tokenizers::standard(most)),
                [Some(lower()), stop("_none_")?].into_iter().flatten().collect(),
                false,
            );
            a.plain = a.plain.map(|_| most);
            Ok(Some(a))
        }
        "simple" => of("lowercase", letters(), vec![lower()]),
        "stop" => {
            of("lowercase", letters(), [Some(lower()), stop("_english_")?].into_iter().flatten().collect())
        }
        "whitespace" => of("whitespace", tokenizers::whitespace(), vec![]),
        "keyword" => of("keyword", tokenizers::keyword(), vec![]),
        "pattern" => {
            let re = p.text("pattern").unwrap_or(r"\W+".into());
            let re = java::regex(&re, &p.text("flags").unwrap_or_default())?;
            let lower = p.on("lowercase", true)?.then(lower);
            let f = [lower, stop("_none_")?].into_iter().flatten().collect();
            of("pattern", tokenizers::pattern(re, None), f)
        }
        "fingerprint" => {
            let f =
                filter("fingerprint", p, false, &none, &Chain { chars: &[], tokenizer: None, before: &[] })?;
            let fold = ("asciifolding".to_string(), filters::ascii(false));
            let f = [Some(lower()), Some(fold), stop("_none_")?, Some(("fingerprint".into(), f))];
            of("standard", tokenizers::standard(255), f.into_iter().flatten().collect())
        }
        "snowball" => {
            let language = p.text("language").or_else(|| p.text("name")).unwrap_or("English".into());
            let usual = match language.as_str() {
                l @ ("Dutch" | "German" | "German2" | "French") => {
                    format!("_{}_", l.trim_end_matches('2').to_lowercase())
                }
                "English" | "Porter" => "_english_".into(),
                _ => "_none_".into(),
            };
            let stem = languages::snowball(&language)
                .with_context(|| format!("Invalid stemmer class specified: {language}"))?;
            let f = [Some(lower()), stop(&usual)?, Some(("snowball".into(), stem))];
            of("standard", tokenizers::standard(255), f.into_iter().flatten().collect())
        }
        "thai" => bail!("the analyzer [thai] is not supported: there is no dictionary for it"),
        _ => match languages::ANALYZERS.iter().find(|l| l.0 == kind) {
            Some((name, steps)) => language(name, steps, p).map(Some),
            None => Ok(None),
        },
    }
}

fn language(name: &str, steps: &str, p: &Params) -> Result<Analyzer> {
    let none = Parts::default();
    let chain = Chain { chars: &[], tokenizer: None, before: &[] };
    let mut f: Vec<(String, Filter)> = Vec::new();
    for step in steps.split(' ') {
        let (kind, of) = step.split_once(':').unwrap_or((step, ""));
        let filter = match (kind, of) {
            ("!", _) => {
                let l = p.words("stem_exclusion")?.unwrap_or_default();
                if l.is_empty() {
                    continue;
                }
                languages::mark(Set::new(l, false))
            }
            ("stop", "") => {
                let words = p.stop_words("stopwords", &format!("_{name}_"), false)?;
                filters::keep(move |t| !words.has(&t.text))
            }
            ("stop", "_english_") => {
                let words = Set::new(stop_words("_english_").into_iter().flatten(), false);
                filters::keep(move |t| !words.has(&t.text))
            }
            ("stop", l) => {
                let words = Set::new(l.split(','), true);
                filters::keep(move |t| !words.has(&t.text))
            }
            ("elision", l) => filters::elision(Set::new(languages::articles(l).split(' '), true)),
            ("lowercase", "greek") => filters::text(filters::greek),
            ("lowercase", "irish") => filters::text(filters::irish),
            ("lowercase", "turkish") => filters::text(filters::turkish),
            ("possessive", _) => filters::possessive(),
            ("stem", l) => stemmer(l)?,
            ("dutch_exceptions", _) => each(|t| {
                let by = match t.text.as_str() {
                    _ if t.keyword => return,
                    w @ ("fiets" | "bromfiets") => w,
                    "ei" => "eier",
                    "kind" => "kinder",
                    _ => return,
                };
                t.text = by.to_string();
                t.keyword = true;
            }),
            (kind, _) => named_filter(&none, kind, &chain)?.with_context(|| format!("no filter [{kind}]"))?,
        };
        f.push((kind.to_string(), filter));
    }
    // Persian is often written with a character between the parts of a word that is no space.
    let chars = if name == "persian" {
        vec![("persian".into(), chars::mapping(vec![("\u{200c}".into(), " ".into())]))]
    } else {
        vec![]
    };
    let mut a = assemble(&none, chars, ("standard".into(), tokenizers::standard(255)), f, false);
    if name == "serbian" {
        a.forms.1.truncate(1);
    }
    Ok(a)
}

/// The analyzers that are always there, by their names.
pub fn builtin(name: &str) -> Option<Arc<Analyzer>> {
    static MADE: LazyLock<Mutex<HashMap<String, Option<Arc<Analyzer>>>>> = LazyLock::new(Default::default);
    let known = matches!(
        name,
        "standard" | "simple" | "stop" | "whitespace" | "keyword" | "pattern" | "fingerprint" | "snowball"
    );
    if !known && !languages::ANALYZERS.iter().any(|l| l.0 == name) {
        return None;
    }
    let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
    let new = || typed(name, &Params { what: "analyzer", name: name.into(), ..Params::default() });
    made.entry(name.into()).or_insert_with(|| new().ok().flatten().map(Arc::new)).clone()
}

fn normalizer(parts: &Parts, p: &Params, says: &str) -> Result<Normalizer> {
    if p.get("tokenizer").is_some() {
        bail!("{says} cannot configure a tokenizer");
    }
    let (mut chars, mut filters) = (Vec::new(), Vec::new());
    for n in p.list("char_filter").unwrap_or_default() {
        let f = named_chars(parts, &n)?
            .with_context(|| format!("{says} failed to find char_filter under name [{n}]"))?;
        let kind = parts.chars.get(&n).and_then(|p| p.text("type")).unwrap_or(n.clone());
        if kind == "html_strip" {
            bail!("{says} may not use char filter [{n}]");
        }
        chars.push((n, f));
    }
    for n in p.list("filter").unwrap_or_default() {
        let chain = Chain { chars: &[], tokenizer: None, before: &[] };
        let f = named_filter(parts, &n, &chain)?
            .with_context(|| format!("{says} failed to find filter under name [{n}]"))?;
        if !kind_of_filter(parts, &n).is_some_and(|k| is_form(&k)) {
            bail!("{says} may not use filter [{n}]");
        }
        filters.push((n, f));
    }
    Ok(Normalizer { chars, filters })
}

/// The settings `analysis.<what>.<name>.<parameter>` as one entry for each name.
fn entries(settings: &Map<String, Value>, what: &'static str) -> Result<BTreeMap<String, Params>> {
    let mut out: BTreeMap<String, Params> = BTreeMap::new();
    let start = format!("analysis.{what}.");
    for (k, v) in settings {
        let Some(k) = k.strip_prefix(&start) else { continue };
        let Some((name, key)) = k.split_once('.') else {
            bail!(
                "Failed to get setting group for [index.analysis.{what}.] setting prefix and setting [{k}]"
            );
        };
        let p = out.entry(name.into()).or_insert_with(|| Params { what, name: name.into(), map: Map::new() });
        // Lists can also be written with a number for each value.
        match key.split_once('.') {
            Some((key, i)) if i.parse::<usize>().is_ok() => {
                let l = p.map.entry(key).or_insert_with(|| Value::Array(vec![]));
                if let Some(l) = l.as_array_mut() {
                    l.push(v.clone());
                }
            }
            _ => {
                p.map.insert(key.into(), v.clone());
            }
        }
    }
    Ok(out)
}

pub fn analysis(settings: &Value) -> Result<Analysis> {
    let none = Map::new();
    let s = settings.as_object().unwrap_or(&none);
    let limit = |key: &str, usual: i64| s.get(key).and_then(|v| plain(v).parse().ok()).unwrap_or(usual);
    let parts = Parts {
        tokenizers: entries(s, "tokenizer")?,
        chars: entries(s, "char_filter")?,
        filters: entries(s, "filter")?,
        limits: Limits { grams: limit("max_ngram_diff", 1), shingles: limit("max_shingle_diff", 3) },
    };
    // Each has to be right even if nothing uses it. What stands before synonyms is not known here.
    for n in parts.tokenizers.keys() {
        named_tokenizer(&parts, n)?;
    }
    for n in parts.chars.keys() {
        named_chars(&parts, n)?;
    }
    for (n, p) in &parts.filters {
        let kind = type_of(p)?;
        if matches!(kind.as_str(), "multiplexer" | "synonym" | "synonym_graph") {
            p.no_file("synonyms")?;
            continue;
        }
        named_filter(&parts, n, &Chain { chars: &[], tokenizer: None, before: &[] })?;
    }
    let mut out = Analysis::default();
    for (n, p) in entries(s, "analyzer")? {
        if n.starts_with('_') {
            bail!("analyzer name must not start with '_'. got \"{n}\"");
        }
        if n == "default_index" {
            bail!("setting [index.analysis.analyzer.default_index] is not supported anymore, use [index.analysis.analyzer.default] instead for index [_index_]");
        }
        let a = match p.text("type") {
            None if p.get("tokenizer").is_none() => {
                bail!("analyzer [{n}] must specify either an analyzer type, or a tokenizer")
            }
            None => custom(&parts, &p)?,
            Some(k) if k == "custom" => custom(&parts, &p)?,
            Some(k) => typed(&k, &p)?.with_context(|| format!("Unknown analyzer type [{k}] for [{n}]"))?,
        };
        out.analyzers.insert(n, Arc::new(a));
    }
    for (n, p) in entries(s, "normalizer")? {
        match p.text("type").as_deref() {
            None | Some("custom") => {}
            Some("lowercase") => {
                let f = vec![("lowercase".to_string(), filters::lower())];
                out.normalizers.insert(n, Arc::new(Normalizer { chars: vec![], filters: f }));
                continue;
            }
            Some(k) => bail!("Unknown normalizer type [{k}] for [{n}]"),
        }
        let new = normalizer(&parts, &p, &format!("Custom normalizer [{n}]"))?;
        out.normalizers.insert(n, Arc::new(new));
    }
    out.parts = parts;
    out.similarities = super::field::similarities(s)?;
    out.plain = Arc::new(out.field(&Map::new()));
    Ok(out)
}

/// An analyzer whose parts are given in a request, by name or with all they need. `fill` gets lists that are elsewhere.
pub fn adhoc(
    parts: &Parts,
    body: &Map<String, Value>,
    global: bool,
    fill: &dyn Fn(&mut Map<String, Value>) -> Result<bool>,
) -> Result<Analyzer> {
    let word = if global { "global " } else { "" };
    let mut own = Parts {
        tokenizers: parts.tokenizers.clone(),
        chars: parts.chars.clone(),
        filters: parts.filters.clone(),
        limits: parts.limits,
    };
    let list = |key: &str| match body.get(key) {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(l)) => l.clone(),
        Some(v) => vec![v.clone()],
    };
    // Those with a definition get a name of their own, which is the one that is shown.
    let mut name = |what: &'static str, v: &Value| -> Result<String> {
        let mut map = match v {
            Value::String(s) => return Ok(s.clone()),
            Value::Object(o) => o.clone(),
            v => bail!("[{what}] should be a name or an object, but was [{v}]"),
        };
        let kind = map.get("type").map(plain);
        let kind = kind.with_context(|| {
            let texts =
                map.iter().map(|(k, v)| (k.clone(), if v.is_array() { v.clone() } else { plain(v).into() }));
            format!("Missing [type] setting for anonymous {what}: {}", Value::Object(texts.collect()))
        })?;
        let known = match what {
            "tokenizer" => TOKENIZERS.contains(&&*kind),
            "char_filter" => CHARS.contains(&&*kind),
            _ => is_filter(&kind),
        };
        if !known && missing(&kind).is_none() && old_name(what, &kind).is_none() {
            bail!("failed to find {word}{what} under [{kind}]");
        }
        fill(&mut map)?;
        let to = match what {
            "tokenizer" => &mut own.tokenizers,
            "char_filter" => &mut own.chars,
            _ => &mut own.filters,
        };
        let mut n = format!("__anonymous__{kind}");
        while to.contains_key(&n) {
            n.push('_');
        }
        to.insert(n.clone(), Params { what, name: n.clone(), map });
        Ok(n)
    };
    let mut names =
        |what: &'static str| -> Result<Vec<String>> { list(what).iter().map(|v| name(what, v)).collect() };
    let (chars, filters, tokenizer) = (names("char_filter")?, names("filter")?, names("tokenizer")?);
    let shown = |n: &str| n.trim_end_matches('_').to_string();
    let mut c: Vec<(String, CharFilter)> = Vec::new();
    for n in chars {
        let f = named_chars(&own, &n)?
            .with_context(|| format!("failed to find {word}char_filter under [{n}]"))?;
        c.push((n, f));
    }
    let (tokenizer, t) = match tokenizer.first() {
        Some(n) => {
            let t = named_tokenizer(&own, n)?
                .with_context(|| format!("failed to find {word}tokenizer under [{n}]"))?;
            (n.clone(), t)
        }
        None => ("keyword_for_normalizer".into(), tokenizers::keyword()),
    };
    let mut f: Vec<(String, Filter)> = Vec::new();
    for n in filters {
        let chain = Chain { chars: &c, tokenizer: Some(&t), before: &f };
        let new = named_filter(&own, &n, &chain)?
            .with_context(|| format!("failed to find {word}filter under [{n}]"))?;
        f.push((n, new));
    }
    let mut a = assemble(&own, c, (tokenizer, t), f, true);
    for c in &mut a.chars {
        c.0 = shown(&c.0);
    }
    a.tokenizer.0 = shown(&a.tokenizer.0);
    for f in &mut a.filters {
        f.0 = shown(&f.0);
    }
    Ok(a)
}

impl Token {
    /// How the kind of a token is shown.
    pub fn shown(&self) -> &'static str {
        if self.kind.is_empty() {
            "word"
        } else {
            self.kind
        }
    }
}
