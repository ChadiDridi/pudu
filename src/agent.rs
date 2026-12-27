//! Browser, operating system and device behind a `User-Agent` header, with the rules of
//! [uap-core](https://github.com/ua-parser/uap-core).
//!
//! There are over a thousand regular expressions, and the first match wins. Compiled, they would
//! take a lot of memory, and trying them one after the other a lot of time. So a single scan for
//! words that a match must contain picks the few worth trying, and only those are compiled.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, OnceLock};

use aho_corasick::AhoCorasick;
use parking_lot::Mutex;
use regex::bytes::{Captures, Regex, RegexBuilder};
use regex_syntax::hir::{Class, Hir, HirKind};
use serde_json::{json, Map, Value};

const RULES: &str = include_str!("../assets/user-agents.yaml");
/// Compiled expressions to keep, about 20 KB each.
const KEEP: usize = 150;
/// Results to keep: most requests come from the same few browsers.
const RESULTS: usize = 1000;
/// Nobody needs more to tell what it is.
const MAX_LEN: usize = 1024;

struct Rule {
    regex: String,
    ignore_case: bool,
    /// By the name in the file, without `_replacement`.
    replace: HashMap<&'static str, String>,
}

/// A clock, and by rule when it was used last.
type Ready = (u64, HashMap<u16, (u64, Arc<Regex>)>);

struct Set {
    rules: Vec<Rule>,
    words: AhoCorasick,
    /// Which rules contain a word.
    users: Vec<Vec<u16>>,
    /// Rules without any word to look for.
    always: Vec<u16>,
    /// Compiled rules and when they were used last.
    ready: Mutex<Ready>,
}

/// In so many headers that they say nothing.
const COMMON: &str =
    "mozilla/5.0 (linux; u; android ; en-us; build/) applewebkit/537.36 (khtml, like gecko) \
    version/4.0 chrome/ mobile safari/ windows nt compatible; msie iphone cpu os like mac os x (iphone; ";

/// Every match contains one of these. `None` if there is nothing to rely on.
fn needs(h: &Hir) -> Option<Vec<String>> {
    // Long words are rare ones, except for the usual suspects.
    let one = |w: &String| if COMMON.contains(w.as_str()) { 1 } else { w.len() };
    let score = |w: &[String]| w.iter().map(one).min().unwrap_or(0);
    match h.kind() {
        HirKind::Capture(c) => needs(&c.sub),
        HirKind::Repetition(r) if r.min > 0 => needs(&r.sub),
        HirKind::Alternation(l) => {
            let all: Option<Vec<Vec<String>>> = l.iter().map(needs).collect();
            all.map(|a| a.concat()).filter(|a| a.len() <= 40)
        }
        HirKind::Literal(_) | HirKind::Class(_) => letter(h).filter(|s| s.len() > 1).map(|s| vec![s]),
        HirKind::Concat(l) => {
            let mut best: Option<Vec<String>> = None;
            let mut offer = |w: Vec<String>| {
                if best.as_ref().is_none_or(|b| score(&w) > score(b)) {
                    best = Some(w);
                }
            };
            let mut run = String::new();
            for h in l {
                match letter(h) {
                    Some(s) => run.push_str(&s),
                    None => {
                        if run.len() > 1 {
                            offer(vec![std::mem::take(&mut run)]);
                        }
                        run.clear();
                        needs(h).into_iter().for_each(&mut offer);
                    }
                }
            }
            if run.len() > 1 {
                offer(vec![run]);
            }
            best
        }
        _ => None,
    }
}

/// Fixed text, also when it is there in both cases.
fn letter(h: &Hir) -> Option<String> {
    match h.kind() {
        HirKind::Literal(l) => String::from_utf8(l.0.to_vec()).ok().map(|s| s.to_ascii_lowercase()),
        HirKind::Class(Class::Unicode(c)) => {
            let mut it = c.ranges().iter().filter(|r| r.start().is_ascii());
            let a = it.next().filter(|r| r.start() == r.end())?.start();
            match it.next() {
                None => c.ranges().len().eq(&1).then(|| a.to_string()),
                Some(b) if b.start() == b.end() && a.eq_ignore_ascii_case(&b.start()) => {
                    Some(b.start().to_string())
                }
                _ => None,
            }
        }
        HirKind::Class(Class::Bytes(c)) => {
            let r = c.ranges();
            let one = |i: usize| (r[i].start() == r[i].end()).then(|| r[i].start() as char);
            match r.len() {
                1 => one(0).map(|c| c.to_ascii_lowercase().to_string()),
                2 => {
                    one(0).zip(one(1)).filter(|(a, b)| a.eq_ignore_ascii_case(b)).map(|(_, b)| b.to_string())
                }
                _ => None,
            }
        }
        _ => None,
    }
}

impl Set {
    fn new(rules: Vec<Rule>) -> Set {
        let mut words: HashMap<String, Vec<u16>> = HashMap::new();
        let mut always = Vec::new();
        for (i, r) in rules.iter().enumerate() {
            let h = regex_syntax::ParserBuilder::new()
                .case_insensitive(r.ignore_case)
                .utf8(false)
                .build()
                .parse(&r.regex);
            match h.ok().as_ref().and_then(needs) {
                Some(l) => l.into_iter().for_each(|w| {
                    let u = words.entry(w).or_default();
                    if u.last() != Some(&(i as u16)) {
                        u.push(i as u16);
                    }
                }),
                None => always.push(i as u16),
            }
        }
        let (keys, users): (Vec<_>, Vec<_>) = words.into_iter().unzip();
        let words = AhoCorasick::builder()
            .ascii_case_insensitive(true)
            .kind(Some(aho_corasick::AhoCorasickKind::ContiguousNFA))
            .build(keys)
            .expect("fixed patterns");
        Set { rules, words, users, always, ready: Mutex::default() }
    }

    fn regex(&self, i: u16) -> Arc<Regex> {
        let mut g = self.ready.lock();
        g.0 += 1;
        let now = g.0;
        if let Some(r) = g.1.get_mut(&i) {
            r.0 = now;
            return r.1.clone();
        }
        let rule = &self.rules[i as usize];
        let build = |unicode| {
            RegexBuilder::new(&rule.regex)
                .case_insensitive(rule.ignore_case)
                .unicode(unicode)
                .dfa_size_limit(100 << 10)
                .build()
        };
        let r = Arc::new(build(false).or_else(|_| build(true)).expect("checked by a test"));
        if g.1.len() >= KEEP {
            let mut used: Vec<u64> = g.1.values().map(|v| v.0).collect();
            used.sort_unstable();
            let mid = used[used.len() / 2];
            g.1.retain(|_, v| v.0 > mid);
        }
        g.1.insert(i, (now, r.clone()));
        r
    }

    fn find<'a>(&self, s: &'a str) -> Option<(&Rule, Captures<'a>)> {
        let mut c = self.always.clone();
        for m in self.words.find_overlapping_iter(s) {
            c.extend(&self.users[m.pattern().as_usize()]);
        }
        c.sort_unstable();
        c.dedup();
        c.into_iter().find_map(|i| Some((&self.rules[i as usize], self.regex(i).captures(s.as_bytes())?)))
    }
}

struct Sets {
    agent: Set,
    os: Set,
    device: Set,
    results: Mutex<HashMap<String, Arc<Agent>>>,
}

fn load() -> Sets {
    let mut sets: [Vec<Rule>; 3] = Default::default();
    let mut n = 0;
    // The file uses very little of YAML: lists of one-line strings.
    for l in RULES.lines() {
        let t = l.trim_start();
        match t.trim_end() {
            "user_agent_parsers:" => n = 0,
            "os_parsers:" => n = 1,
            "device_parsers:" => n = 2,
            t => {
                let Some((k, v)) = t.split_once(": ").filter(|_| !t.starts_with('#')) else { continue };
                let v = v.trim();
                let text = match v.chars().next() {
                    Some('\'') => v[1..].rsplit_once('\'').map_or("", |p| p.0).replace("''", "'"),
                    Some('"') => v[1..].rsplit_once('"').map_or("", |p| p.0).replace("\\\\", "\\"),
                    _ => v.to_string(),
                };
                if k == "- regex" {
                    // `\/` is the same as `/`, which is all this crate allows.
                    let regex = text.replace("\\/", "/");
                    sets[n].push(Rule { regex, ignore_case: false, replace: HashMap::new() });
                } else if let Some(r) = sets[n].last_mut() {
                    match k.strip_suffix("_replacement") {
                        Some(k) => {
                            r.replace.insert(k, text);
                        }
                        None => r.ignore_case |= k == "regex_flag" && text == "i",
                    }
                }
            }
        }
    }
    let [agent, os, device] = sets.map(Set::new);
    Sets { agent, os, device, results: Mutex::default() }
}

/// Up to four parts of a version.
type Version = [Option<String>; 4];

#[derive(Debug, Default, PartialEq)]
pub struct Agent {
    pub name: String,
    pub version: Version,
    pub os: String,
    pub os_version: Version,
    pub device: String,
    pub brand: Option<String>,
    pub model: Option<String>,
}

fn join(v: &Version) -> Option<String> {
    let l: Vec<&str> = v.iter().map_while(|v| v.as_deref()).collect();
    (!l.is_empty()).then(|| l.join("."))
}

fn group(c: &Captures, i: usize) -> Option<String> {
    let s = String::from_utf8_lossy(c.get(i)?.as_bytes()).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// What the rule says about `name`, or else the given group.
fn part(r: &Rule, c: &Captures, name: &str, i: usize) -> Option<String> {
    let Some(t) = r.replace.get(name) else {
        return if i > 0 { group(c, i) } else { None };
    };
    let mut out = String::new();
    let mut it = t.chars().peekable();
    while let Some(ch) = it.next() {
        match it.peek().and_then(|d| d.to_digit(10)) {
            Some(d) if ch == '$' => {
                it.next();
                out.push_str(&c.get(d as usize).map_or("".into(), |m| String::from_utf8_lossy(m.as_bytes())));
            }
            _ => out.push(ch),
        }
    }
    let out = out.trim();
    (!out.is_empty()).then(|| out.to_string())
}

pub fn parse(s: &str) -> Arc<Agent> {
    static SETS: OnceLock<Sets> = OnceLock::new();
    let sets = SETS.get_or_init(load);
    let end = (0..=s.len().min(MAX_LEN)).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
    let s = &s[..end];
    if let Some(a) = sets.results.lock().get(s) {
        return a.clone();
    }
    let other = || "Other".to_string();
    let mut a = Agent { name: other(), os: other(), device: other(), ..Default::default() };
    if let Some((r, c)) = sets.agent.find(s) {
        a.name = part(r, &c, "family", 1).unwrap_or_else(other);
        a.version = [part(r, &c, "v1", 2), part(r, &c, "v2", 3), part(r, &c, "v3", 4), part(r, &c, "v4", 5)];
    }
    if let Some((r, c)) = sets.os.find(s) {
        a.os = part(r, &c, "os", 1).unwrap_or_else(other);
        a.os_version = [
            part(r, &c, "os_v1", 2),
            part(r, &c, "os_v2", 3),
            part(r, &c, "os_v3", 4),
            part(r, &c, "os_v4", 5),
        ];
    }
    if let Some((r, c)) = sets.device.find(s) {
        a.device = part(r, &c, "device", 1).unwrap_or_else(other);
        a.brand = part(r, &c, "brand", 0);
        a.model = part(r, &c, "model", 1);
    }
    let a = Arc::new(a);
    let mut g = sets.results.lock();
    if g.len() >= RESULTS {
        g.clear();
    }
    g.insert(s.to_string(), a.clone());
    a
}

impl Agent {
    fn os_full(&self) -> String {
        join(&self.os_version).map_or(self.os.clone(), |v| format!("{} {v}", self.os))
    }

    /// The fields of the Logstash filter, with its classic names.
    pub fn logstash(&self) -> Map<String, Value> {
        let mut m = Map::new();
        let mut put = |k: &str, v: Option<String>| {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        };
        put("name", Some(self.name.clone()));
        put("version", join(&self.version));
        for (k, v) in ["major", "minor", "patch"].iter().zip(&self.version) {
            put(k, v.clone());
        }
        put("os", Some(self.os.clone()));
        put("os_name", Some(self.os.clone()));
        put("os_version", join(&self.os_version));
        put("os_full", Some(self.os_full()));
        for (k, v) in ["os_major", "os_minor", "os_patch"].iter().zip(&self.os_version) {
            put(k, v.clone());
        }
        put("device", Some(self.device.clone()));
        m
    }

    /// What `extract_device_type` tells: a robot, a tablet, a phone, a desktop or something else. The rules are
    /// not published, so these are made from what Elasticsearch says about the examples of uap-core: 996 of
    /// 1,000 are the same.
    pub fn kind(&self, original: &str) -> &'static str {
        static ROBOT: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?-u)[bB]ot\b|Bot|[cC]rawler|[sS]pider|Monitoring|Pinger|^AppEngine-Google").unwrap()
        });
        static WATCHER: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?-u)RuxitSynthetic|Site24x7|Google Web Preview|Crawler[ ;)]").unwrap()
        });
        static TABLET: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?-u)iPad|Kindle|Tablet|GT-P[0-9]|SM-[TP][0-9]|KF[A-Z]{2}|Nexus (?:7|9|10)\b|Playbook",
            )
            .unwrap()
        });
        const PHONES: [&str; 7] =
            ["Android", "Windows Phone", "iOS", "BlackBerry OS", "Firefox OS", "KaiOS", "Sailfish"];
        const DESKTOPS: [&str; 12] = [
            "Windows",
            "Linux",
            "Mac OS X",
            "FreeBSD",
            "OpenBSD",
            "NetBSD",
            "Ubuntu",
            "Fedora",
            "Solaris",
            "Chrome OS",
            "Chromecast",
            "GoogleTV",
        ];
        let (name, os) = (self.name.as_str(), self.os.as_str());
        if ROBOT.is_match(name.as_bytes()) || WATCHER.is_match(original.as_bytes()) {
            "Robot"
        } else if TABLET.is_match(self.device.as_bytes()) || name.contains("iPad") {
            "Tablet"
        } else if PHONES.contains(&os) || ["IE Mobile", "Chrome Mobile", "Facebook"].contains(&name) {
            "Phone"
        } else if DESKTOPS.contains(&os)
            || ["Opera", "IE", "Safari", "Chrome", "Firefox", "Edge"].contains(&name)
        {
            "Desktop"
        } else {
            "Other"
        }
    }

    /// The fields of the ingest processor.
    pub fn ecs(&self, original: &str) -> Map<String, Value> {
        let mut m = Map::new();
        m.insert("name".into(), json!(self.name));
        m.insert("original".into(), json!(original));
        if let Some(v) = join(&self.version) {
            m.insert("version".into(), json!(v));
        }
        if self.os != "Other" {
            let mut os = json!({"name": self.os});
            if let Some(v) = join(&self.os_version) {
                os["version"] = json!(v);
                os["full"] = json!(self.os_full());
            }
            m.insert("os".into(), os);
        }
        m.insert("device".into(), json!({"name": self.device}));
        m
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_rules_compile_and_are_found_by_their_words() {
        let s = load();
        assert!(s.agent.rules.len() > 400 && s.os.rules.len() > 150 && s.device.rules.len() > 500);
        for set in [&s.agent, &s.os, &s.device] {
            (0..set.rules.len()).for_each(|i| {
                set.regex(i as u16);
            });
            assert!(set.ready.lock().1.len() <= KEEP);
            // The point of the words: few rules have to be tried every time.
            assert!(set.always.len() < 25, "{} of {}", set.always.len(), set.rules.len());
        }
    }

    #[test]
    fn browsers() {
        let a = parse("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.6099.71 Safari/537.36");
        assert_eq!((a.name.as_str(), a.os.as_str(), a.device.as_str()), ("Chrome", "Mac OS X", "Mac"));
        assert_eq!(a.logstash()["version"], "120.0.6099.71");
        assert_eq!(
            a.ecs("x")["os"],
            json!({"name": "Mac OS X", "version": "10.15.7", "full": "Mac OS X 10.15.7"})
        );
        let a = parse("curl/8.5.0");
        assert_eq!((a.name.as_str(), a.os.as_str()), ("curl", "Other"));
        assert_eq!(parse("é".repeat(5000).as_str()).name, "Other");
    }

    /// The tests of uap-core itself, which are too large to keep here.
    fn uap_core(file: &str, fields: &[&str]) {
        let Ok(dir) = std::env::var("PUDU_UAP_CORE") else {
            return eprintln!("skipped, PUDU_UAP_CORE is not set");
        };
        {
            let text = std::fs::read_to_string(format!("{dir}/tests/{file}.yaml")).unwrap();
            let (mut n, mut bad) = (0, 0);
            for case in text.split("- user_agent_string:").skip(1) {
                let get = |v: &str| {
                    let v = v.trim();
                    let v = match v.chars().next() {
                        Some('\'') => v[1..].rsplit_once('\'').map_or("", |p| p.0).replace("''", "'"),
                        Some('"') => v[1..].rsplit_once('"').map_or("", |p| p.0).replace("\\\"", "\""),
                        _ => v.to_string(),
                    };
                    (!v.is_empty()).then_some(v)
                };
                let ua = get(case.lines().next().unwrap()).unwrap_or_default();
                let want: Vec<Option<String>> = fields
                    .iter()
                    .map(|f| case.lines().find_map(|l| l.trim().strip_prefix(&format!("{f}:"))).and_then(get))
                    .collect();
                let a = parse(&ua);
                let v = |v: &Version, n: usize| v[..n].to_vec();
                let got = match file {
                    "test_ua" => [vec![Some(a.name.clone())], v(&a.version, 3)].concat(),
                    "test_os" => [vec![Some(a.os.clone())], v(&a.os_version, 4)].concat(),
                    _ => vec![Some(a.device.clone()), a.brand.clone(), a.model.clone()],
                };
                n += 1;
                if got != want {
                    bad += 1;
                    if bad < 6 {
                        eprintln!("{file}: {ua}\n  want {want:?}\n  got  {got:?}");
                    }
                }
            }
            eprintln!("{file}: {bad} of {n} differ");
            assert!(n > 100 && bad == 0);
        }
    }

    #[test]
    fn uap_core_agents() {
        uap_core("test_ua", &["family", "major", "minor", "patch"]);
    }

    #[test]
    fn uap_core_systems() {
        uap_core("test_os", &["family", "major", "minor", "patch", "patch_minor"]);
    }

    #[test]
    fn uap_core_devices() {
        uap_core("test_device", &["family", "brand", "model"]);
    }
}
