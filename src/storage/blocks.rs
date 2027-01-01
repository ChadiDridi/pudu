//! What may not be done with an index for now: somebody has closed it, or blocked something.
//!
//! A closed index keeps its documents, but nobody can read or change them. Only then, what words are made with can
//! change, because there are no searches that still do it in the old way.

use super::*;

/// What a request does with the indices it is about: it reads their documents,
pub const READ: u8 = 1;
/// it changes them,
pub const WRITE: u8 = 2;
/// it tells about settings, mappings and sizes,
pub const SEE: u8 = 4;
/// or it changes these.
pub const CHANGE: u8 = 8;
/// And it cannot do that with a closed one.
pub const OPEN: u8 = 16;

/// The `entry::LEVEL` since which there are closed indices, and blocks other than that of writes.
pub const SINCE: u64 = 14;
/// The setting of a closed index. Older versions would take any other name from everybody.
pub const CLOSED: &str = "pudu.closed";
/// What it is called for others.
pub const VERIFIED: &str = "verified_before_close";

struct Block {
    name: &'static str,
    stops: u8,
    status: u16,
    text: &'static str,
}

/// In the order that errors name them.
const BLOCKS: [Block; 5] = [
    Block { name: "read_only", stops: WRITE | CHANGE, status: 403, text: "FORBIDDEN/5/index read-only (api)" },
    Block { name: "read", stops: READ, status: 403, text: "FORBIDDEN/7/index read (api)" },
    Block { name: "write", stops: WRITE, status: 403, text: "FORBIDDEN/8/index write (api)" },
    Block { name: "metadata", stops: SEE | CHANGE, status: 403, text: "FORBIDDEN/9/index metadata (api)" },
    Block {
        name: "read_only_allow_delete",
        stops: WRITE,
        status: 429,
        text: "TOO_MANY_REQUESTS/12/disk usage exceeded flood-stage watermark, index has read-only-allow-delete block",
    },
];

/// For those that nobody here can write to.
pub(super) const WRITES: u8 = 1 << 2;
/// The bit of a closed index, next to one for each of the `BLOCKS`.
const SHUT: u8 = 1 << 7;

/// How an expression is meant that stands for indices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scope {
    /// It may name what there is not.
    pub lenient: bool,
    /// Patterns stand for hidden indices too.
    pub hidden: bool,
    /// Patterns stand for these. If for neither, they are names like any other.
    pub open: bool,
    pub closed: bool,
    /// Aliases do not stand for their indices.
    pub own: bool,
    /// What for, as bits.
    pub does: u8,
}

impl Scope {
    /// For what this server does by itself, whatever somebody has blocked.
    pub fn all(lenient: bool, hidden: bool) -> Scope {
        Scope { lenient, hidden, open: true, closed: true, own: false, does: 0 }
    }

    /// For documents.
    pub fn docs(lenient: bool, hidden: bool) -> Scope {
        Scope { closed: false, does: READ | OPEN, ..Scope::all(lenient, hidden) }
    }

    /// Whether a pattern stands for this one.
    pub(super) fn means(&self, i: &Idx) -> bool {
        if i.is_closed() {
            self.closed
        } else {
            self.open
        }
    }
}

/// What settings keep from an index, as bits.
pub(super) fn of(settings: &Value) -> u8 {
    let on = |k: &str| is_on(setting(settings, k));
    let blocks = BLOCKS.iter().enumerate().filter(|(_, b)| on(&format!("blocks.{}", b.name)));
    blocks.fold(if on(CLOSED) { SHUT } else { 0 }, |all, (n, _)| all | 1 << n)
}

fn bad(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

/// Why something does not work as long as a node of the cluster may not know what this is.
const OLDER: &str = "closing indices needs all nodes of the cluster to have version 0.25 of Pudu";

/// Whether all nodes of a cluster know this.
pub fn are_known() -> bool {
    entry::level() >= SINCE
}

/// What somebody who has blocked an index can still do is to lift that again.
pub fn lifts(settings: &Value) -> bool {
    let s = flat_settings(settings);
    let has = |k: &str| s.get(format!("blocks.{k}")).is_some();
    let one = s.as_object().is_some_and(|o| o.len() == 1);
    has("read_only") || has("read_only_allow_delete") || one && has("metadata")
}

/// A block can be set with a request of its own. Whether it can be set even if nothing else may be changed.
pub fn block(name: &str) -> Result<bool, EsError> {
    match BLOCKS.iter().find(|b| b.name == name) {
        Some(b) if b.status == 429 => {
            let m = format!("Validation Failed: 1: {name} block is for internal use only;");
            Err(EsError::bad("action_request_validation_exception", m))
        }
        Some(b) => Ok(b.stops & CHANGE > 0),
        None => Err(bad(format!("No block found with name {name}"))),
    }
}

/// Fails if somebody has blocked what a request does with some indices.
pub fn check<'a>(l: impl IntoIterator<Item = &'a Idx>, does: u8) -> Result<(), EsError> {
    blocked(l, does, false)
}

/// The same for those who are told about closed indices in this way as well.
pub fn check_closed<'a>(l: impl IntoIterator<Item = &'a Idx>, does: u8) -> Result<(), EsError> {
    blocked(l, does, true)
}

fn blocked<'a>(l: impl IntoIterator<Item = &'a Idx>, does: u8, closed: bool) -> Result<(), EsError> {
    let (mut text, mut status) = (String::new(), 429);
    for i in l {
        let mut why: Vec<&str> = Vec::new();
        for b in i.blocks(does) {
            why.push(b.text);
            status = status.min(b.status);
        }
        if closed && i.is_closed() {
            why.push("FORBIDDEN/4/index closed");
            status = 403;
        }
        if !why.is_empty() {
            text += &format!("index [{}] blocked by: [{}];", i.title(), why.join(", "));
        }
    }
    if text.is_empty() {
        return Ok(());
    }
    Err(EsError::new(status, "cluster_block_exception", text))
}

/// The settings that say whether something is blocked have to be true or false.
pub(super) fn check_values(settings: &Value) -> Result<(), EsError> {
    if !are_known() {
        return Ok(());
    }
    for (k, v) in settings.as_object().into_iter().flatten() {
        let is_block = k.strip_prefix("blocks.").is_some_and(|k| BLOCKS.iter().any(|b| b.name == k));
        if is_block && !matches!(v, Value::Null | Value::Bool(_)) && v != "true" && v != "false" {
            let v = crate::event::display(v);
            return Err(bad(format!("Failed to parse value [{v}] as only [true] or [false] are allowed.")));
        }
    }
    Ok(())
}

/// Settings that are as they were when the index was made, for good.
fn is_final(k: &str) -> bool {
    matches!(k, "number_of_shards" | "routing_partition_size" | "mode")
        || k.starts_with("sort.")
        || k.starts_with("soft_deletes.")
}

/// Settings that only a closed index can change.
fn is_fixed(k: &str) -> bool {
    matches!(k, "codec" | "number_of_routing_shards" | "load_fixed_bitset_filters_eagerly")
        || ["analysis.", "similarity.", "store.", "shard."].iter().any(|p| k.starts_with(p))
}

impl Idx {
    pub fn is_closed(&self) -> bool {
        self.data().blocked.load(Ordering::Relaxed) & SHUT > 0
    }

    pub fn has_block(&self, name: &str) -> bool {
        let on = self.data().blocked.load(Ordering::Relaxed);
        BLOCKS.iter().enumerate().any(|(n, b)| b.name == name && on & 1 << n > 0)
    }

    /// What somebody has blocked of this.
    fn blocks(&self, does: u8) -> impl Iterator<Item = &'static Block> + use<> {
        let on = self.data().blocked.load(Ordering::Relaxed);
        // Older nodes only know one of them, and do the same.
        let older = !are_known();
        let l = BLOCKS.iter().enumerate().filter(move |(n, _)| on & 1 << n > 0).map(|(_, b)| b);
        l.filter(move |b| b.stops & does > 0 && (!older || b.name == "write"))
    }

    /// Everything that is blocked, as the state of a cluster shows it: by the numbers that the texts of errors have.
    pub fn shown_blocks(&self) -> Map<String, Value> {
        const LEVELS: [(u8, &str); 4] =
            [(READ, "read"), (WRITE, "write"), (SEE, "metadata_read"), (CHANGE, "metadata_write")];
        let one = |id: &str, text: &str, stops: u8| {
            let l: Vec<&str> = LEVELS.iter().filter(|l| stops & l.0 > 0).map(|l| l.1).collect();
            (id.to_string(), json!({"description": text, "retryable": false, "levels": l}))
        };
        let shut = self.is_closed().then(|| one("4", "index closed", READ | WRITE));
        let l = self.blocks(READ | WRITE | SEE | CHANGE).filter_map(|b| {
            let mut t = b.text.splitn(3, '/').skip(1);
            Some(one(t.next()?, t.next()?, b.stops))
        });
        shut.into_iter().chain(l).collect()
    }

    /// Why nothing can be done with its documents.
    pub fn closed(&self) -> EsError {
        let uuid = if self.part.is_some() { &self.name } else { &self.uuid };
        let more = json!({"index_uuid": uuid, "index": self.title()});
        EsError::bad("index_closed_exception", "closed").with(more.as_object().cloned().unwrap_or_default())
    }

    /// Whether this may be done with it.
    pub fn check(&self, does: u8) -> Result<(), EsError> {
        if does & OPEN > 0 && self.is_closed() {
            return Err(self.closed());
        }
        check([self], does)
    }

    /// Closes the index, or opens it again. Returns whether it was not like that before.
    pub fn shut(&self, on: bool) -> Result<bool> {
        if let Some(w) = &self.whole {
            return w.shut(on);
        }
        ensure!(are_known(), bad(OLDER));
        guard(&self.cfg)?;
        let mut w = self.write.lock();
        if w.deleted {
            return Err(EsError::index_not_found(&self.name).into());
        }
        if self.is_closed() == on {
            return Ok(false);
        }
        // What was written before this has to be on disk first. The writer goes when it was idle for a while.
        self.commit_locked(&mut w, false)?;
        self.prepare(&mut w)?;
        self.forget()?;
        {
            let mut s = self.settings.write();
            let Some(o) = s.as_object_mut() else { return Ok(false) };
            match on {
                true => drop(o.insert(CLOSED.into(), json!(true))),
                false => drop(o.shift_remove(CLOSED)),
            }
            self.blocked.store(of(&s), Ordering::Relaxed);
        }
        self.save()?;
        Ok(true)
    }

    /// Goes on with other settings and another mapping, which may cut the texts of new documents in another way.
    fn remake(&self, make: impl FnOnce(&Idx) -> Result<(Value, Mapping)>) -> Result<()> {
        guard(&self.cfg)?;
        // Nobody else can add a field meanwhile.
        let mut w = self.write.lock();
        self.commit_locked(&mut w, false)?;
        self.prepare(&mut w)?;
        let (s, m) = make(self)?;
        self.blocked.store(of(&s), Ordering::Relaxed);
        *self.settings.write() = s;
        *self.mapping.write() = m;
        self.save()
    }
}

impl Engine {
    /// Changes the settings of some indices, or of none of them. With `reopen`, also what cannot change as long as
    /// they are open. With `keep`, what they have already stays like that.
    pub fn put_settings(&self, l: &[Arc<Idx>], new: &Value, reopen: bool, keep: bool) -> Result<()> {
        let mut new = flat_settings(new);
        let empty = new.as_object().is_none_or(Map::is_empty);
        // What `GET /i/_settings` shows can be sent back, but this cannot change.
        if let Some(o) = new.as_object_mut().filter(|_| entry::level() >= dated::SINCE) {
            o.shift_remove(dated::PROVIDED);
        }
        if !are_known() {
            return l.iter().try_for_each(|i| i.put_settings(&new));
        }
        if empty {
            let m = "Validation Failed: 1: no settings to update;";
            return Err(EsError::bad("action_request_validation_exception", m).into());
        }
        check_values(&new)?;
        let _g = self.admin.lock();
        let mut all = Vec::new();
        // The settings that stand in the way, and the indices that are open.
        let (mut fixed, mut open) = (BTreeSet::new(), Vec::new());
        let mut never = None;
        for i in l {
            let now = i.settings.read().clone();
            let now = now.as_object().context("settings")?;
            let mut want = Map::new();
            for (k, v) in new.as_object().into_iter().flatten() {
                if v.is_null() && k.contains('*') {
                    let stays = |n: &str| {
                        n.starts_with("pudu.") || n == dated::PROVIDED && entry::level() >= dated::SINCE
                    };
                    let gone = now.keys().filter(|n| glob(k, n) && !stays(n));
                    want.extend(gone.map(|k| (k.clone(), Value::Null)));
                } else if !(keep && now.contains_key(k)) && now.get(k).unwrap_or(&Value::Null) != v {
                    want.insert(k.clone(), v.clone());
                }
            }
            if new.get(VERIFIED).is_some() {
                let m = format!("can not update private setting [index.{VERIFIED}]; this setting is managed by Elasticsearch");
                return Err(bad(m).into());
            }
            let parts = i.spread().0.to_string();
            want.retain(|k, v| k != "number_of_shards" || crate::event::display(v) != parts);
            // Without that, analyzers in the settings are only text.
            let text = !i.mapping.read().analyzed;
            let is_text = |k: &str| text && (k.starts_with("analysis.") || k.starts_with("similarity."));
            let hard: Vec<&String> =
                want.keys().filter(|k| (is_final(k) || is_fixed(k)) && !is_text(k)).collect();
            if let Some(k) = hard.iter().find(|k| is_final(k)).filter(|_| reopen || i.is_closed()) {
                never = never.or(Some(bad(format!("final {} setting [index.{k}], not updateable", i.name))));
                continue;
            }
            if !(reopen || i.is_closed() || hard.is_empty()) {
                fixed.extend(hard.iter().map(|k| format!("index.{k}")));
                open.push(format!("[{}/{}]", i.name, i.uuid));
                continue;
            }
            if !hard.is_empty() {
                // All of them change, or none.
                self.remade(i, &want, false)?;
            }
            all.push((i, !hard.is_empty(), want));
        }
        if !open.is_empty() {
            let m = format!(
                "Can't update non dynamic settings [[{}]] for open indices [{}] unless the `reopen` query parameter \
                 is set to true. Alternatively, close the indices, apply the settings changes, and reopen the indices",
                Vec::from_iter(fixed).join(", "),
                open.join(", ")
            );
            return Err(bad(m).into());
        }
        if let Some(e) = never {
            return Err(e.into());
        }
        for (i, hard, want) in all.into_iter().filter(|x| !x.2.is_empty()) {
            match hard {
                true => i.remake(|i| self.remade(i, &want, false))?,
                false => i.put_settings(&Value::Object(want))?,
            }
        }
        Ok(())
    }

    /// Opens an index that was closed. It gets what its files and sets with words have now.
    pub fn open_again(&self, i: &Idx) -> Result<()> {
        let _g = self.admin.lock();
        let old = i.settings.read().get(WORDS).cloned();
        if let Some(old) = old.filter(|_| i.is_closed()) {
            let words = |i: &Idx| self.remade(i, &Map::new(), true);
            let other = words(i).map(|(s, _)| s[WORDS] != old);
            if let Err(e) = other.and_then(|new| if new { i.remake(words) } else { Ok(()) }) {
                entry::check(&e);
                eprintln!("error: index {}: its words stay as they were: {e:#}", i.name);
            }
        }
        i.shut(false).map(|_| ())
    }

    /// What an index is like with other settings for its analyzers, or with the words that there are now.
    fn remade(&self, i: &Idx, new: &Map<String, Value>, words: bool) -> Result<(Value, Mapping)> {
        let old = i.settings.read().clone();
        let mut s = old.clone();
        change(&mut s, new);
        if words || new.keys().any(|k| k.starts_with("analysis.")) {
            let had = s.as_object_mut().and_then(|o| o.shift_remove(WORDS)).unwrap_or_default();
            self.add_words_to(&mut s, &had)?;
        }
        let (now, title) = (i.mapping.read().to_json(), i.title());
        let mut m = mapping_for(&self.cfg, &title, &s)?;
        let Err(e) = m.merge_own(&now) else { return Ok((s, m)) };
        // A field that made no sense before is no reason to change nothing.
        if mapping_for(&self.cfg, &title, &old)?.merge_own(&now).is_err() {
            m.merge_saved(&now)?;
            return Ok((s, m));
        }
        Err(match e.is::<EsError>() {
            true => e,
            false => EsError::bad("mapper_parsing_exception", format!("Failed to parse mapping: {e}")).into(),
        })
    }
}

/// Changes settings; `null` removes one.
pub(super) fn change(settings: &mut Value, new: &Map<String, Value>) {
    let Some(o) = settings.as_object_mut() else { return };
    for (k, v) in new.iter().filter(|(k, _)| !OWN.contains(&String::as_str(k))) {
        if v.is_null() {
            o.shift_remove(k);
        } else {
            o.insert(k.clone(), v.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(data: &Path) -> Config {
        let nodes = "[cluster]\nname = \"a\"\nsecret = \"0123456789abcdef\"\n[cluster.nodes]\na = \"http://127.0.0.1:1\"\n";
        Config { data: data.to_path_buf(), ..toml::from_str(nodes).unwrap() }
    }

    /// As entries of a log, which say what all nodes of a cluster know.
    #[test]
    fn nodes_that_know_it_or_not() {
        let d = std::env::temp_dir().join(format!("pudu-blocks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        let i = entry::run(1, 1000, SINCE, || e.create("i", &json!({})).unwrap()).unwrap();
        let at = |n, level, f: &dyn Fn() -> Result<()>| entry::run(n, 1000, level, f).unwrap();
        let set = |s: Value| {
            let (e, i) = (&e, &i);
            move || e.put_settings(std::slice::from_ref(i), &s, true, false)
        };
        let cut = |f: &str| json!({"analysis.analyzer.default": {"type": "custom", "tokenizer": f}});

        // Older nodes would go on with it, so nobody may do it.
        let r = at(2, SINCE - 1, &|| i.shut(true).map(|_| ()));
        assert!(r.unwrap_err().to_string().contains("version 0.25") && !i.is_closed());
        // They take every setting, and only know one that blocks something.
        at(3, SINCE - 1, &set(json!({"blocks.write": "maybe"}))).unwrap();
        at(4, SINCE - 1, &set(json!({"blocks.write": true, "blocks.read": true}))).unwrap();
        for (level, does, free) in
            [(SINCE - 1, READ, true), (SINCE - 1, WRITE, false), (SINCE, READ, false), (SINCE, WRITE, false)]
        {
            assert_eq!(at(5, level, &|| Ok(i.check(does)?)).is_ok(), free, "{level} {does}");
        }
        assert!(at(6, SINCE, &set(json!({"blocks.write": "maybe"}))).is_err());
        at(7, SINCE, &set(json!({"blocks.write": null, "blocks.read": null}))).unwrap();
        assert_eq!(i.version(), 7);

        // Parts on other nodes get to know that something is not as it was, and other clusters, how words are made.
        let mut marks = vec![i.mark()];
        at(8, SINCE, &|| i.shut(true).map(|_| ())).unwrap();
        assert_eq!((i.is_closed(), i.version()), (true, 8));
        at(9, SINCE, &|| i.shut(true).map(|_| ())).unwrap();
        assert_eq!(i.version(), 8);
        at(10, SINCE, &set(cut("whitespace"))).unwrap();
        assert_eq!(i.version(), 10);
        marks.push(i.mark());
        at(11, SINCE, &|| e.open_again(&i)).unwrap();
        assert_eq!((i.is_closed(), i.version()), (false, 11));
        at(12, SINCE, &set(cut("keyword"))).unwrap();
        marks.push(i.mark());
        assert!((1..marks.len()).all(|n| marks[n] != marks[n - 1]), "{marks:?}");
        e.finish(12).unwrap();
        drop((i, e));

        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        let i = e.index("i").unwrap();
        assert_eq!(
            (i.version(), i.settings.read()["analysis.analyzer.default.tokenizer"].clone()),
            (12, json!("keyword"))
        );
        drop((i, e));
        std::fs::remove_dir_all(&d).unwrap();
    }
    /// A part of an index on another node does not take what its index does not.
    #[test]
    fn parts_are_closed_too() {
        let d = std::env::temp_dir().join(format!("pudu-parts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(node(&d)).unwrap();
        let about = |s: Value| json!({"name": "i", "created": 1, "settings": s, "mappings": {}});
        let write = |e: &Engine, n: u64, version, s: Value| {
            let op = Op::Index {
                id: Some(format!("{n}")),
                source: "{}".into(),
                create: false,
                check: Check::default(),
                routing: None,
            };
            let part = || e.part("uuid", 0, version, Some(&about(s))).unwrap().unwrap();
            let r = entry::run(n, 1000, SINCE, || part().apply_part(vec![op], true).map(|_| ())).unwrap();
            if n < 5 {
                e.finish(n).unwrap();
            }
            r.map_err(|e| e.to_string())
        };
        assert!(write(&e, 1, 1, json!({})).is_ok());
        assert!(write(&e, 2, 2, json!({CLOSED: true})).unwrap_err().contains("closed"));
        // One that did not hear of it is behind.
        assert!(write(&e, 3, 1, json!({})).unwrap_err().contains("closed"));
        assert!(write(&e, 4, 3, json!({"blocks.write": true})).unwrap_err().contains("index write (api)"));
        assert!(write(&e, 5, 4, json!({})).is_ok());
        // It goes down before the last one is done. Then the others must not get in when they come again.
        drop(e);
        let e = Engine::open(node(&d)).unwrap();
        assert_eq!(e.applied(), 4);
        assert!(write(&e, 5, 4, json!({})).is_ok());
        e.finish(5).unwrap();
        let i = e.index("uuid").unwrap();
        i.refresh().unwrap();
        assert_eq!(i.stats().docs, 2);
        drop(i);
        drop(e);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Once they were told, a write from a node that did not hear of it does not get in, even if it is the first one.
    #[test]
    fn parts_are_told() {
        use crate::cluster::wire::{PartAnswer, PartWork, Work};
        let d = std::env::temp_dir().join(format!("pudu-told-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let e = Engine::open(node(&d)).unwrap();
        let about = |s: Value| Some(json!({"name": "i", "created": 1, "settings": s, "mappings": {}}));
        let mut n = 0;
        let mut go = |part, version, about, work| {
            n += 1;
            let w = PartWork { uuid: format!("uuid{part}"), part, version, about, work };
            let a = entry::run(n, 1000, SINCE, || crate::shards::work(&e, w)).unwrap();
            e.finish(n).unwrap();
            a
        };
        let write = || {
            let (source, check) = ("{}".into(), Check::default());
            let op = Op::Index { id: Some("1".into()), source, create: false, check, routing: None };
            Work::Write { ops: vec![op], refresh: false, last: true }
        };
        let refused = |a: PartAnswer| match a {
            PartAnswer::Failed(e) => e.kind == "index_closed_exception",
            PartAnswer::Wrote { done, .. } => {
                done.iter().all(|d| d.as_ref().is_err_and(|e| e.kind == "index_closed_exception"))
            }
            a => panic!("{a:?}"),
        };
        // One has documents, the other one is not there yet.
        assert!(!refused(go(0, 1, about(json!({})), write())));
        for part in [0, 1] {
            assert_eq!(go(part, 2, None, Work::Know), PartAnswer::Stale);
            assert_eq!(go(part, 2, about(json!({CLOSED: true})), Work::Know), PartAnswer::Count(1));
            assert!(refused(go(part, 1, about(json!({})), write())), "{part}");
            assert!(refused(go(part, 1, None, write())), "{part}");
            // It is open again for those who know it.
            assert!(!refused(go(part, 3, about(json!({})), write())), "{part}");
        }
        drop(e);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// What is carried out again after a crash finds everything as it was the first time. Otherwise a write that was
    /// refused gets in, and only on one node.
    #[test]
    fn a_crash_between_changes() {
        let d = std::env::temp_dir().join(format!("pudu-crash-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let open = || Engine::open(node(&d)).unwrap();
        let file = d.join("indices/i/meta.json");
        let meta = || std::fs::read(&file).unwrap();
        // Entry by entry, as the log has them. The answer says whether it was done.
        let write = |e: &Engine, id: &str| {
            let op = Op::Index {
                id: Some(id.into()),
                source: json!({"n": 1, id: id}).to_string(),
                create: false,
                check: Check::default(),
                routing: None,
            };
            e.index("i").unwrap().apply(vec![op]).is_ok()
        };
        let set = |e: &Engine, s: Value| e.put_settings(&[e.index("i").unwrap()], &s, true, false).is_ok();
        let shut = |e: &Engine, on| e.index("i").unwrap().shut(on).is_ok();
        let map = |e: &Engine, m: Value| e.index("i").unwrap().put_mapping(&m).is_ok();
        type Step<'a> = (&'a dyn Fn(&Engine) -> bool, bool);
        let log: [Step; 14] = [
            (&|e| e.create("i", &json!({"mappings": {"dynamic": "strict"}})).is_ok(), true),
            (&|e| map(e, json!({"dynamic": true})), true),
            (&|e| write(e, "first"), true),
            (&|e| set(e, json!({"blocks.write": true})), true),
            (&|e| write(e, "blocked"), false),
            (&|e| set(e, json!({"blocks.write": null})), true),
            (&|e| write(e, "second"), true),
            (&|e| shut(e, true), true),
            (&|e| write(e, "closed"), false),
            (&|e| set(e, json!({"analysis.analyzer.a.type": "standard"})), true),
            (&|e| shut(e, false), true),
            (&|e| write(e, "third"), true),
            (&|e| map(e, json!({"dynamic": "false"})), true),
            (&|e| write(e, "last"), true),
        ];
        let run = |e: &Engine, n: usize| {
            let (step, right) = log[n - 1];
            assert_eq!(entry::run(n as u64, 1000, SINCE, || step(e)).unwrap(), right, "{n}");
        };
        // It goes down after each of them: before it is done, and when only the state knows it.
        for (stop, done) in (1..=log.len()).flat_map(|n| [(n, false), (n, true)]) {
            let _ = std::fs::remove_dir_all(&d);
            let e = open();
            for n in 1..stop {
                run(&e, n);
                e.finish(n as u64).unwrap();
            }
            let old = (stop > 1).then(meta);
            run(&e, stop);
            // A search comes in between, and wants to see what is new.
            if let Some(i) = e.index("i") {
                i.refresh().unwrap();
            }
            if done {
                e.finish(stop as u64).unwrap();
            }
            // A commit brings fields that documents added. Without one, the log has them.
            let writes = [3, 5, 7, 9, 12, 14].contains(&stop);
            if let Some(old) = old.filter(|_| done && !writes) {
                std::fs::write(&file, old).unwrap();
            }
            drop(e);
            let e = open();
            for n in e.applied() as usize + 1..=log.len() {
                let (step, right) = log[n - 1];
                let r = entry::run(n as u64, 1000, SINCE, || step(&e)).unwrap();
                assert_eq!(r, right, "{n} after {stop} {done}");
                e.finish(n as u64).unwrap();
            }
            let i = e.index("i").unwrap();
            i.refresh().unwrap();
            let m = i.mapping.read().to_json();
            let fields: Vec<&String> = m["properties"].as_object().unwrap().keys().collect();
            assert_eq!(fields, ["first", "n", "second", "third"], "after {stop} {done}");
            assert_eq!(
                (i.stats().docs, i.is_closed(), m["dynamic"].clone()),
                (4, false, json!("false")),
                "{stop} {done}"
            );
            assert_eq!(i.settings.read()["analysis.analyzer.a.type"], "standard");
            drop((i, e));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
