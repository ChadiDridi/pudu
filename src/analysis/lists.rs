//! Lists of words that are not in the settings of an index: files of the server, and sets of synonyms that can be
//! changed. An index keeps them as they were when it needed them, so it does not matter for it what becomes of them.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

/// The setting with the lists of an index: `files` by their paths, which stay as they are because of what was written
/// with them, `fresh` for those files that are only for searches, and `sets` of synonyms by their names.
pub const WORDS: &str = "pudu.words";

/// What all nodes have to understand before an index can have such lists, see `entry::LEVEL`.
pub const SINCE: u64 = 13;

/// What can be in a file, whose path is then given as `<key>_path`.
const KEYS: [&str; 12] = [
    "articles",
    "common_words",
    "keep_words",
    "keywords",
    "mappings",
    "protected_words",
    "rules",
    "stem_exclusion",
    "stopwords",
    "synonyms",
    "type_table",
    "word_list",
];

/// Those where a list in the settings goes before a file. Of the others, the file does.
const FIRST: [&str; 4] = ["articles", "common_words", "stem_exclusion", "stopwords"];

/// The parameters of a filter, an analyzer and so on.
type Params = Map<String, Value>;
/// Gives the text of a file, or nothing if it is not known.
pub type File<'a> = &'a dyn Fn(&Asked) -> Result<Option<String>>;
/// Gives the rules of a set of synonyms.
pub type Rules<'a> = &'a dyn Fn(&str) -> Result<Option<Vec<String>>>;

/// A file that something in the settings is about.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Asked {
    pub path: String,
    /// Such as `synonyms_path`.
    pub key: String,
    /// Whether it may change, because it is only for searches.
    pub fresh: bool,
}

fn plain(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_string)
}

fn is_synonyms(p: &Params) -> bool {
    p.get("type").is_some_and(|t| t == "synonym" || t == "synonym_graph")
}

/// Whether this is a filter with synonyms that can change, which only searches may use.
fn is_fresh(p: &Params) -> bool {
    is_synonyms(p) && p.get("updateable").is_some_and(|v| plain(v) == "true")
}

/// Whether the file of a list does not matter, because there is something else.
pub fn is_idle(p: &Params, key: &str) -> bool {
    let has = |k: &str| p.get(k).is_some_and(|v| !v.is_null());
    match key {
        "synonyms" => set_of(p).is_some(),
        // Both of them at once are a mistake.
        "keep_words" => has(key) && p[key] != "",
        _ => FIRST.contains(&key) && has(key),
    }
}

fn files(p: &Params) -> Vec<Asked> {
    let fresh = is_fresh(p);
    let one = |key: &&str| {
        let path = p.get(&format!("{key}_path")).filter(|v| !v.is_null() && !is_idle(p, key))?;
        Some(Asked { path: plain(path), key: format!("{key}_path"), fresh })
    };
    KEYS.iter().filter_map(one).collect()
}

/// The set of synonyms that a filter is about.
fn set_of(p: &Params) -> Option<String> {
    p.get("synonyms_set").filter(|v| is_synonyms(p) && !v.is_null()).map(plain)
}

/// Fails if a filter cannot have its synonyms from a set.
pub fn check_set(p: &Params) -> Result<()> {
    if set_of(p).is_some() && !is_fresh(p) {
        bail!("Can't apply [synonyms_set]! Loading synonyms from index is supported only for search time synonyms!");
    }
    Ok(())
}

/// The same for all in the settings of a new index, whether something uses them or not.
pub fn check(settings: &Value) -> Result<()> {
    definitions(settings).values().try_for_each(check_set)
}

/// Puts words in the place of paths and names. What is not known stays as it is. Returns whether something changed.
pub fn fill(p: &mut Params, file: File<'_>, rules: Rules<'_>) -> Result<bool> {
    let mut new = false;
    let fresh = is_fresh(p);
    if fresh && !p.contains_key("lenient") {
        // Whoever changes a list does not see what becomes of it in every index.
        p.insert("lenient".into(), json!(true));
        new = true;
    }
    for a in files(p) {
        let Some(text) = file(&a)? else { continue };
        let key = a.key.trim_end_matches("_path");
        let lines = text.strip_prefix('\u{feff}').unwrap_or(&text).lines();
        let l: Value = match key {
            // These have their own way to leave something out, and say in which line a mistake is.
            "synonyms" => lines.map(|l| json!(l)).collect(),
            _ => lines
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.starts_with('#'))
                .map(|l| json!(l))
                .collect(),
        };
        p.insert(key.into(), l);
        p.shift_remove(&a.key);
        new = true;
    }
    if let Some(name) = set_of(p).filter(|_| fresh) {
        if let Some(l) = rules(&name)? {
            p.insert("synonyms".into(), json!(l));
            ["synonyms_set", "synonyms_path"].iter().for_each(|k| drop(p.shift_remove(*k)));
            new = true;
        }
    }
    Ok(new)
}

/// What the settings of an index define in `analysis`, by what it is and its name.
fn definitions(settings: &Value) -> BTreeMap<(&str, &str), Params> {
    let mut out: BTreeMap<(&str, &str), Params> = BTreeMap::new();
    for (k, v) in settings.as_object().into_iter().flatten() {
        let Some((what, k)) = k.strip_prefix("analysis.").and_then(|k| k.split_once('.')) else { continue };
        if let (Some((name, key)), true) =
            (k.split_once('.'), matches!(what, "analyzer" | "char_filter" | "filter" | "tokenizer"))
        {
            out.entry((what, name)).or_default().insert(key.into(), v.clone());
        }
    }
    out
}

/// The rules of a set as an index keeps them: one text, which needs less memory than a list.
pub fn together(rules: &[String]) -> Value {
    Value::String(rules.join("\n"))
}

/// What an index needs that is not in its settings.
#[derive(Debug, Default, PartialEq)]
pub struct Wishes {
    pub files: BTreeSet<Asked>,
    pub sets: BTreeSet<String>,
    /// Whether it has synonyms that can change, which could also be in the settings.
    pub fresh: bool,
}

impl Wishes {
    /// What flat settings are about.
    pub fn of(settings: &Value) -> Wishes {
        let mut w = Wishes::default();
        for p in definitions(settings).values() {
            w.files.extend(files(p));
            w.fresh |= is_fresh(p);
            w.sets.extend(set_of(p).filter(|_| is_fresh(p)));
        }
        w
    }

    pub fn is_empty(&self) -> bool {
        *self == Wishes::default()
    }

    /// What goes into the setting `WORDS`. A set that is not there has no rules, until there is one.
    pub fn words(&self, file: impl Fn(&str) -> Option<String>, rules: impl Fn(&str) -> Vec<String>) -> Value {
        let text = |fresh: bool| -> Map<String, Value> {
            let l = self.files.iter().filter(|a| a.fresh == fresh);
            l.filter_map(|a| Some((a.path.clone(), json!(file(&a.path)?)))).collect()
        };
        let sets: Map<String, Value> = self.sets.iter().map(|s| (s.clone(), together(&rules(s)))).collect();
        json!({"files": text(false), "fresh": text(true), "sets": sets})
    }
}

/// The settings with all lists in them, as if they had always been there.
pub fn given(settings: &Value) -> Cow<'_, Value> {
    let Some(words) = settings.get(WORDS) else { return Cow::Borrowed(settings) };
    let file = |a: &Asked| {
        let l = &words[if a.fresh { "fresh" } else { "files" }];
        Ok(l.get(&a.path).and_then(Value::as_str).map(str::to_string))
    };
    let rules = |name: &str| {
        let l = words["sets"].get(name).and_then(Value::as_str);
        Ok(l.map(|l| l.lines().map(str::to_string).collect()))
    };
    let mut out: Map<String, Value> = (settings.as_object().into_iter().flatten())
        .filter(|(k, _)| *k != WORDS)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for ((what, name), mut p) in definitions(settings) {
        let old: Vec<String> = p.keys().cloned().collect();
        if !fill(&mut p, &file, &rules).unwrap_or(false) {
            continue;
        }
        for k in old.iter().filter(|k| !p.contains_key(*k)) {
            out.shift_remove(&format!("analysis.{what}.{name}.{k}"));
        }
        for (k, v) in p {
            out.insert(format!("analysis.{what}.{name}.{k}"), v);
        }
    }
    Cow::Owned(Value::Object(out))
}

/// What an analyzer has that can change.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fresh {
    /// Those of its filters.
    pub filters: Vec<String>,
    /// The sets of synonyms in them.
    pub sets: BTreeSet<String>,
}

/// The analyzers that are only for searches, because their synonyms can change.
pub fn fresh(settings: &Value) -> BTreeMap<String, Fresh> {
    let mut out = BTreeMap::new();
    if settings.get(WORDS).is_none() {
        return out;
    }
    let all = definitions(settings);
    let names = |p: &Params, key: &str| -> Vec<String> {
        let l = match p.get(key) {
            Some(Value::Array(l)) => l.iter().map(plain).collect(),
            Some(v) => vec![plain(v)],
            None => vec![],
        };
        l.iter().flat_map(|n| n.split(',')).map(|n| n.trim().to_string()).collect()
    };
    // The sets of a filter, if it can change.
    let of = |name: &str| -> Option<BTreeSet<String>> {
        let p = all.get(&("filter", name))?;
        let inner = match p.get("type") {
            Some(t) if t == "multiplexer" => names(p, "filters"),
            _ => vec![name.to_string()],
        };
        let l: Vec<&Params> = inner.iter().filter_map(|n| all.get(&("filter", n.as_str()))).collect();
        let l: Vec<&Params> = l.into_iter().filter(|p| is_fresh(p)).collect();
        (!l.is_empty()).then(|| l.into_iter().filter_map(set_of).collect())
    };
    for ((_, name), p) in all.iter().filter(|(k, _)| k.0 == "analyzer") {
        let mut f = Fresh::default();
        for n in names(p, "filter") {
            if let Some(sets) = of(&n) {
                f.filters.push(n);
                f.sets.extend(sets);
            }
        }
        if !f.filters.is_empty() {
            out.insert(name.to_string(), f);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Value {
        json!({
            "number_of_shards": 1,
            "analysis.filter.a.type": "synonym_graph", "analysis.filter.a.synonyms_set": "s1",
            "analysis.filter.a.updateable": "true", "analysis.filter.a.synonyms_path": "not/this.txt",
            "analysis.filter.b.type": "synonym", "analysis.filter.b.synonyms_path": "x.txt",
            "analysis.filter.b.updateable": true, "analysis.filter.b.lenient": false,
            "analysis.filter.c.type": "synonym", "analysis.filter.c.synonyms_path": "x.txt",
            "analysis.filter.d.type": "stop", "analysis.filter.d.stopwords_path": "stop.txt",
            "analysis.filter.d.stopwords": ["zz"], "analysis.filter.d.updateable": true,
            "analysis.filter.k.type": "keyword_marker", "analysis.filter.k.keywords_path": "stop.txt",
            "analysis.filter.k.keywords": ["zz"],
            "analysis.filter.e.type": "synonym", "analysis.filter.e.synonyms_set": "s2",
            "analysis.filter.m.type": "multiplexer", "analysis.filter.m.filters": ["lowercase, a", "d"],
            "analysis.char_filter.f.type": "mapping", "analysis.char_filter.f.mappings_path": null,
            "analysis.analyzer.one.tokenizer": "standard", "analysis.analyzer.one.filter": ["d", "a", "b"],
            "analysis.analyzer.two.tokenizer": "standard", "analysis.analyzer.two.filter": "c",
            "analysis.analyzer.three.tokenizer": "standard", "analysis.analyzer.three.filter": ["m"],
            "analysis.analyzer.four.type": "standard", "analysis.analyzer.four.stopwords_path": "stop.txt",
        })
    }

    fn with_words() -> Value {
        let mut s = settings();
        let w = Wishes::of(&s);
        s[WORDS] = w.words(
            |p| (p != "none").then(|| format!("\u{feff}# {p}\n  one, two\n\n #no\r\nthree\r\n")),
            |s| if s == "s1" { vec!["u, v".into()] } else { vec![] },
        );
        s
    }

    #[test]
    fn what_is_needed() {
        let w = Wishes::of(&settings());
        let a = |p: &str, k: &str, fresh| Asked { path: p.into(), key: k.into(), fresh };
        let want = [
            a("stop.txt", "keywords_path", false),
            a("stop.txt", "stopwords_path", false),
            a("x.txt", "synonyms_path", false),
            a("x.txt", "synonyms_path", true),
        ];
        assert_eq!(w.files, want.into());
        assert_eq!((w.sets, w.fresh), (BTreeSet::from(["s1".to_string()]), true));
        assert!(Wishes::of(&json!({"analysis.analyzer.a.type": "standard", "x": 1})).is_empty());
        // Synonyms in the settings can be for searches only as well.
        let s = json!({"analysis.filter.a.type": "synonym", "analysis.filter.a.updateable": "true"});
        assert!(!Wishes::of(&s).is_empty());
    }

    #[test]
    fn lists_in_the_place_of_names() {
        assert!(matches!(given(&settings()), Cow::Borrowed(_)));
        let all = with_words();
        let g = given(&all).into_owned();
        assert!(g.get(WORDS).is_none());
        assert_eq!(g["number_of_shards"], 1);
        assert_eq!(g["analysis.filter.a.synonyms"], json!(["u, v"]));
        assert_eq!(g["analysis.filter.a.lenient"], true);
        assert!(g.get("analysis.filter.a.synonyms_set").is_none());
        assert!(g.get("analysis.filter.a.synonyms_path").is_none());
        let lines = json!(["# x.txt", "  one, two", "", " #no", "three"]);
        assert_eq!(
            (&g["analysis.filter.b.synonyms"], &g["analysis.filter.b.lenient"]),
            (&lines, &json!(false))
        );
        assert_eq!(g["analysis.filter.c.synonyms"], lines);
        assert!(g.get("analysis.filter.c.lenient").is_none());
        // That list goes before the file, others do not.
        assert_eq!(g["analysis.filter.d.stopwords"], json!(["zz"]));
        assert_eq!(g["analysis.filter.k.keywords"], json!(["one, two", "three"]));
        assert_eq!(g["analysis.analyzer.four.stopwords"], json!(["one, two", "three"]));
        // That is refused by the filter.
        assert_eq!(g["analysis.filter.e.synonyms_set"], "s2");
        assert!(Wishes::of(&g).files.is_empty());
    }

    #[test]
    fn what_was_not_read_stays() {
        let mut s = settings();
        s[WORDS] = Wishes::of(&s).words(|_| None, |_| vec![]);
        let g = given(&s).into_owned();
        assert_eq!(g["analysis.filter.c.synonyms_path"], "x.txt");
        assert_eq!(g["analysis.filter.a.synonyms"], json!([]));
    }

    #[test]
    fn analyzers_that_can_change() {
        assert!(fresh(&settings()).is_empty());
        let f = fresh(&with_words());
        assert_eq!(f.keys().collect::<Vec<_>>(), ["one", "three"]);
        assert_eq!((&f["one"].filters, f["one"].sets.len()), (&vec!["a".to_string(), "b".into()], 1));
        assert_eq!((&f["three"].filters, f["three"].sets.len()), (&vec!["m".to_string()], 1));
    }
}
