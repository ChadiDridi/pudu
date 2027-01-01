//! Lists of words for the analyzers of indices that come from elsewhere, see `analysis::lists`.
//!
//! Files are read by the node that is asked for something that needs them. All nodes get to know the words, and an
//! index that is made takes them from there. So it does not matter if another node has other files, or none.

use std::io::Read;

use super::*;
use crate::analysis::lists::{self, fresh, Asked, Wishes, SINCE};
use crate::cluster::wire::{Answer, Change};

/// Where the state has the sets of synonyms: the rules by their ids.
pub const SETS: &str = "synonyms";
/// Where it has what was in files when they were read, by their paths.
const FILES: &str = "word_file";
/// How long a file may be, like a list in the settings.
const MOST: u64 = 16 << 20;
/// How long the words of a file are kept that no template needs, in milliseconds.
const KEPT: i64 = 3_600_000;

/// What became of indices after a list has changed.
#[derive(Default)]
pub struct Renewed {
    /// How many parts they have.
    pub parts: usize,
    /// Of these, how many go on with the old list.
    pub failed: usize,
    /// The indices with those of their analyzers that did.
    pub done: Vec<(String, Vec<String>)>,
}

fn bad(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

/// Why something does not work as long as a node of the cluster may not know what this is.
const OLDER: &str =
    "lists of words that can change need all nodes of the cluster to have version 0.24 of Pudu";

pub fn is_known() -> Result<()> {
    anyhow::ensure!(entry::level() >= SINCE, bad(OLDER));
    Ok(())
}

/// The words in a file, which has to be in the folder for them.
pub fn read(cfg: &Config, a: &Asked) -> Result<String> {
    let (key, path) = (&a.key, &a.path);
    let Some(dir) = &cfg.analysis.files else {
        let list = key.trim_end_matches("_path");
        return Err(bad(format!(
            "[{key}] cannot be used: this server reads no files, see analysis.files in docs/ANALYSIS.md. Give \
             [{list}] instead"
        )));
    };
    let denied = || bad(format!("Access denied trying to read file {key}: {path}"));
    let broken = || bad(format!("IOException while reading {key}: {path}"));
    let dir = dir.canonicalize().with_context(|| format!("analysis.files: {}", dir.display()))?;
    // What there is elsewhere is nobody's business, not even whether it is there.
    let up = Path::new(path).components().any(|c| c == std::path::Component::ParentDir);
    let inside = !up && (Path::new(path).is_relative() || Path::new(path).starts_with(&dir));
    let real = match dir.join(path).canonicalize() {
        Ok(p) if p.starts_with(&dir) => p,
        Err(_) if inside => return Err(broken()),
        _ => return Err(denied()),
    };
    // Opening something else could take forever.
    if !real.metadata().is_ok_and(|m| m.is_file()) {
        return Err(broken());
    }
    let mut out = Vec::new();
    let f = std::fs::File::open(&real).map_err(|_| broken())?;
    f.take(MOST + 1).read_to_end(&mut out).map_err(|_| broken())?;
    if out.len() as u64 > MOST {
        return Err(bad(format!("[{key}] the file [{path}] is longer than [{MOST}] bytes")));
    }
    String::from_utf8(out).map_err(|_| {
        let m = format!(
            "Unsupported character encoding detected while reading {key}: {path} - files must be UTF-8 encoded"
        );
        bad(m)
    })
}

/// The settings of some templates as one, of which the last counts most.
fn merged<'a>(l: impl IntoIterator<Item = &'a Value>) -> Value {
    let mut out = json!({});
    for s in l.into_iter().filter_map(|t| t.get("settings")) {
        deep_merge(&mut out, &flat_settings(s));
    }
    out
}

impl Idx {
    /// From now on, searches use these lists.
    fn renew(&self, words: Value) -> Result<()> {
        guard(&self.cfg)?;
        let mut w = self.write.lock();
        self.prepare(&mut w)?;
        let mut s = self.settings.read().clone();
        s[WORDS] = words;
        let mut m = mapping_for(&self.cfg, &self.title(), &s)?;
        m.merge_saved(&self.mapping.read().to_json())?;
        *self.settings.write() = s;
        *self.mapping.write() = m;
        self.save()
    }
}

impl Engine {
    /// Reads the files that the settings in some templates or requests are about.
    /// With `must`, it is an error if that does not work. Otherwise what was read before is still good.
    pub fn read_files<'a>(&self, l: impl IntoIterator<Item = &'a Value>, must: bool) -> Result<()> {
        let asked: BTreeSet<Asked> = l.into_iter().flat_map(|t| Wishes::of(&merged([t])).files).collect();
        self.read_these(asked, must)
    }

    fn read_these(&self, l: BTreeSet<Asked>, must: bool) -> Result<()> {
        // Somebody did that before this came into the log.
        if entry::index() > 0 {
            return Ok(());
        }
        let mut new = Map::new();
        for a in l {
            if new.contains_key(&a.path) {
                continue;
            }
            match read(&self.cfg, &a) {
                Ok(text) => {
                    let old = self.state_get(FILES, &a.path);
                    let same = |o: &Value| {
                        o["text"] == *text && dates::now_ms() - o["at"].as_i64().unwrap_or(0) < KEPT / 2
                    };
                    if !old.as_ref().is_some_and(same) {
                        new.insert(a.path, json!(text));
                    }
                }
                Err(e) if must => return Err(e),
                Err(e) => eprintln!("error: {e:#}"),
            }
        }
        if new.is_empty() {
            return Ok(());
        }
        let Some(c) = self.cluster() else { return self.keep_files(&new) };
        let r = crate::cluster::wire::Request {
            method: "PUT".into(),
            path: ["_pudu", "cluster", "words"].map(String::from).into(),
            params: BTreeMap::new(),
            body: Value::Object(new).to_string().into_bytes(),
        };
        match c.submit(Change::Request(r))? {
            Answer::Response(r) if r.status < 300 => Ok(()),
            Answer::Response(r) => {
                let v: Value = serde_json::from_slice(&r.body).unwrap_or_default();
                let why = v["error"]["reason"].as_str().unwrap_or("the files with words cannot be used");
                // One with an older version does not know the request.
                Err(bad(if why.starts_with("no handler found") { OLDER } else { why }))
            }
            _ => bail!("the leader gave the wrong kind of answer"),
        }
    }

    /// The same for an index that is about to be made, with its templates.
    pub fn read_files_for(&self, name: &str) -> Result<()> {
        let l = self.matching_templates(&date_name(name)?);
        self.read_these(Wishes::of(&merged(&l)).files, false)
    }

    /// Keeps what was in files.
    pub fn keep_files(&self, new: &Map<String, Value>) -> Result<()> {
        is_known()?;
        let now = dates::now_ms();
        let old: Vec<String> = (self.state_list(FILES).into_iter())
            .filter(|(k, v)| !new.contains_key(k) && now - v["at"].as_i64().unwrap_or(0) > KEPT)
            .map(|x| x.0)
            .collect();
        if !old.is_empty() {
            let list = |s: &str| self.state_list(s).into_values();
            let mut used = BTreeSet::new();
            let mut more =
                |l: &[Value]| used.extend(Wishes::of(&merged(l)).files.into_iter().map(|a| a.path));
            list("index_template").for_each(|t| more(&self.composed(&t)));
            list("component_template").for_each(|t| more(&[t["template"].clone()]));
            list("template").for_each(|t| more(&[t]));
            for k in old.iter().filter(|k| !used.contains(*k)) {
                self.state_put(FILES, k, None)?;
            }
        }
        for (k, text) in new {
            self.state_put(FILES, k, Some(json!({"text": text, "at": now})))?;
        }
        Ok(())
    }

    fn file(&self, path: &str) -> Option<String> {
        let s = self.state.read();
        Some(s.sections.get(FILES)?.get(path)?["text"].as_str()?.to_string())
    }

    /// The rules of a set of synonyms, in the order of their ids.
    pub fn synonyms(&self, name: &str) -> Option<Vec<String>> {
        let s = self.state.read();
        let l = s.sections.get(SETS)?.get(name)?.as_object()?;
        Some(l.values().filter_map(Value::as_str).map(str::to_string).collect())
    }

    /// Adds the lists that a new index needs to its settings.
    pub fn add_words(&self, settings: &mut Value) -> Result<()> {
        self.add_words_to(settings, &Value::Null)
    }

    /// The same for one that had lists before, which are still good where nothing newer is known.
    pub(super) fn add_words_to(&self, settings: &mut Value, old: &Value) -> Result<()> {
        if is_known().is_err() {
            return Ok(());
        }
        lists::check(settings).map_err(|e| bad(e.to_string()))?;
        let w = Wishes::of(settings);
        if w.is_empty() {
            return Ok(());
        }
        let text = |v: &Value| v.as_str().map(str::to_string);
        let rules = |s: &str| {
            let had = || text(&old["sets"][s]).map(|l| l.lines().map(str::to_string).collect());
            self.synonyms(s).or_else(had).unwrap_or_else(|| {
                eprintln!("an index needs the synonyms set [{s}], which is not there yet");
                vec![]
            })
        };
        let had = |p: &str| text(&old["files"][p]).or_else(|| text(&old["fresh"][p]));
        settings[WORDS] = w.words(|p| self.file(p).or_else(|| had(p)), rules);
        Ok(())
    }

    /// The indices that need a set of synonyms.
    pub fn needing(&self, set: &str) -> Vec<String> {
        let all = self.all().into_iter().filter(|i| i.part.is_none());
        all.filter(|i| Wishes::of(&i.settings.read()).sets.contains(set)).map(|i| i.name.clone()).collect()
    }

    /// Puts a set of synonyms in the place of what it was, or deletes it. Returns whether there was one, and what
    /// became of the indices that need it.
    pub fn put_synonyms(
        &self,
        name: &str,
        rules: Option<BTreeMap<String, String>>,
    ) -> Result<(bool, Renewed)> {
        is_known()?;
        // An index that is made at the same time has to get the one or the other.
        let _g = self.admin.lock();
        let gone = rules.is_none();
        let old = self.state_put(SETS, name, rules.map(|r| json!(r)))?;
        Ok((old, if gone { Renewed::default() } else { self.renew(&self.all(), Some(name), false)? }))
    }

    /// Lets the searches of some indices use their lists as they are now.
    pub fn reload(&self, l: &[Arc<Idx>], set: Option<&str>) -> Result<Renewed> {
        is_known()?;
        let _g = self.admin.lock();
        self.renew(l, set, true)
    }

    /// The same for all indices after the sets came from elsewhere.
    pub fn renew_all(&self) -> Result<()> {
        let _g = self.admin.lock();
        self.renew(&self.all(), None, false).map(|_| ())
    }

    /// With `set`, it is only about that, and with `files` also about those.
    fn renew(&self, l: &[Arc<Idx>], set: Option<&str>, files: bool) -> Result<Renewed> {
        let mut out = Renewed::default();
        for i in l.iter().filter(|i| i.part.is_none()) {
            let s = i.settings.read().clone();
            let is_meant = |sets: &BTreeSet<String>| set.is_none_or(|n| sets.contains(n));
            let (Some(old), true) = (s.get(WORDS), set.is_none() || is_meant(&Wishes::of(&s).sets)) else {
                out.parts += if set.is_none() || files { i.spread().0 } else { 0 };
                if set.is_none() {
                    out.done.push((i.name.clone(), vec![]));
                }
                continue;
            };
            out.parts += i.spread().0;
            let (w, mut new) = (Wishes::of(&s), old.clone());
            for n in w.sets.iter().filter(|n| set.is_none_or(|s| s == *n)) {
                // One that is gone came from a snapshot, and is good as it was.
                if let Some(l) = self.synonyms(n) {
                    new["sets"][n] = lists::together(&l);
                }
            }
            for a in w.files.iter().filter(|a| a.fresh && files && set.is_none()) {
                if let Some(t) = self.file(&a.path) {
                    new["fresh"][&a.path] = json!(t);
                }
            }
            if new != *old {
                if let Err(e) = i.renew(new) {
                    entry::check(&e);
                    eprintln!("error: index {}: its synonyms stay as they were: {e:#}", i.name);
                    out.failed += i.spread().0;
                    continue;
                }
            }
            let names = fresh(&s).into_iter().filter(|(_, f)| is_meant(&f.sets)).map(|x| x.0);
            let names: Vec<String> = names.collect();
            if set.is_none() || !names.is_empty() {
                out.done.push((i.name.clone(), names));
            }
        }
        Ok(out)
    }

    /// The files that some indices need after a change of their settings.
    pub fn read_files_with(&self, l: &[Arc<Idx>], new: &Value) -> Result<()> {
        let new = flat_settings(new);
        let Some(new) = new.as_object().filter(|o| o.keys().any(|k| k.starts_with("analysis."))) else {
            return Ok(());
        };
        let mut files = BTreeSet::new();
        for i in l {
            let mut s = i.settings.read().clone();
            blocks::change(&mut s, new);
            files.extend(Wishes::of(&s).files);
        }
        self.read_these(files, true)
    }

    /// The files of some indices that are opened again. What cannot be read now is as it was.
    pub fn read_again(&self, l: &[Arc<Idx>]) -> Result<()> {
        let all = l.iter().filter(|i| i.is_closed() && i.settings.read().get(WORDS).is_some());
        self.read_these(all.flat_map(|i| Wishes::of(&i.settings.read()).files).collect(), false)
    }

    /// The files that only searches of some indices need.
    pub fn read_fresh(&self, l: &[Arc<Idx>]) -> Result<()> {
        let all = l.iter().filter(|i| i.settings.read().get(WORDS).is_some());
        let files = all.flat_map(|i| Wishes::of(&i.settings.read()).files).filter(|a| a.fresh).collect();
        self.read_these(files, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(filter: Value) -> Value {
        json!({"settings": {"analysis": {"filter": {"f": filter}}}})
    }

    /// Nodes of version 0.23 have to come to the same result.
    #[test]
    fn while_others_are_older() {
        let d = std::env::temp_dir().join(format!("pudu-words-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        let at = |level: u64, name: &str, filter: &Value| {
            entry::run(1, 1000, level, || e.create(name, &with(filter.clone())).map(|_| ())).unwrap()
        };
        let both = json!({"type": "stop", "stopwords": ["a"], "stopwords_path": "x.txt"});
        let none = json!({"type": "stop", "stopwords": ["a"], "stopwords_path": null});
        let set = json!({"type": "synonym", "synonyms_set": "s", "updateable": true});
        let fixed = json!({"type": "synonym", "synonyms_set": "s"});
        let fresh = json!({"type": "synonym", "synonyms": ["a, b"], "updateable": true});
        // Who it is for, and whether it is fine before and since then.
        for (n, (f, old, new)) in [
            (&both, false, true),
            (&none, false, true),
            // Nothing uses it, and an older version did not look.
            (&fixed, true, false),
            (&set, true, true),
            (&fresh, true, true),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(at(12, &format!("old{n}"), f).is_ok(), old, "{f}");
            assert_eq!(at(13, &format!("new{n}"), f).is_ok(), new, "{f}");
            // It does not matter that there is one now.
            assert_eq!(at(12, &format!("again{n}"), f).is_ok(), old, "{f}");
        }
        let has = |i: &str| e.index(i).unwrap().settings.read().get(WORDS).is_some();
        assert_eq!(["old3", "old4", "new0", "new3", "new4"].map(has), [false, false, false, true, true]);

        let rules = || Some(BTreeMap::from([("1".to_string(), "a, b".to_string())]));
        let put =
            |level| entry::run(2, 1000, level, || e.put_synonyms("s", rules()).map(|r| r.1.parts)).unwrap();
        assert!(put(12).unwrap_err().to_string().contains("version 0.24"));
        assert!(e.synonyms("s").is_none());
        assert_eq!(put(13).unwrap(), 1);
        let keep = |level| entry::run(3, 1000, level, || e.keep_files(&Map::new())).unwrap();
        assert!(keep(12).is_err() && keep(13).is_ok());

        // Settings can change as long as the others do not know it yet.
        let more = json!({"index": {"refresh_interval": "5s"}});
        entry::run(4, 1000, 12, || e.index("new3").unwrap().put_settings(&more)).unwrap().unwrap();
        drop(e);
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        for i in ["old2", "old3", "new0"] {
            assert!(e.index(i).is_some(), "{i}");
        }
        drop(e);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn files_that_nobody_needs_any_more() {
        let d = std::env::temp_dir().join(format!("pudu-words-kept-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        let put = |now: i64, l: &[&str]| {
            let l = l.iter().map(|n| (n.to_string(), json!(format!("{n} at {now}")))).collect();
            entry::run(now as u64, now, 13, || e.keep_files(&l)).unwrap().unwrap();
        };
        let t = json!({"index_patterns": ["x"], "template": {
            "settings": {"analysis.filter.f.type": "stop", "analysis.filter.f.stopwords_path": "used"}
        }});
        e.state_put("index_template", "t", Some(t)).unwrap();
        put(1000, &["used", "once"]);
        put(2000, &["new"]);
        assert_eq!(e.state_list(FILES).len(), 3);
        put(KEPT + 1500, &["new"]);
        assert_eq!(e.state_list(FILES).into_keys().collect::<Vec<_>>(), ["new", "used"]);
        assert_eq!(e.file("new").unwrap(), format!("new at {}", KEPT + 1500));
        drop(e);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
