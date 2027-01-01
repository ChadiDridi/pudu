//! Indices that come back from a snapshot.
//!
//! First they are created, empty, together with their aliases and data streams, so that nobody else
//! takes the names. While they are filled, nobody else can write to them. In the end that is over,
//! or all of it is deleted again. In a cluster, the first and the last step are entries of its log.
//!
//! A closed index makes way for one with its name, for good.

use super::*;
use crate::mapping::FieldType;

/// The setting of an index that is being restored: by whom, and what it must not be told before.
const RESTORING: &str = "pudu.restoring";
/// When an index was restored.
const RESTORED: &str = "pudu.restored";
/// Where the state says what belongs to indices that are being restored.
const SECTION: &str = "restoring";
/// Writes with this before the uuid of an index go to one that is being restored. No index can have
/// such a name.
pub const DIRECT: char = '#';

/// The parts of a data directory of Tantivy that an index is made of.
pub struct Files {
    /// `meta.json` as Tantivy wrote it.
    pub meta: Value,
    pub names: Vec<String>,
}

/// How many documents the segments in a `meta.json` of Tantivy have.
pub fn docs_in(meta: &Value) -> u64 {
    let of = |s: &Value| {
        s["max_doc"].as_u64().unwrap_or(0) - s["deletes"]["num_deleted_docs"].as_u64().unwrap_or(0)
    };
    meta["segments"].as_array().into_iter().flatten().map(of).sum()
}

/// Makes one index of the files of all its parts, which are in `dir` already. It knows nothing of the
/// logs that the parts came from.
pub fn assemble(dir: &Path, parts: &[Files]) -> Result<()> {
    let ours = serde_json::to_value(schema().0)?;
    let (mut segments, mut seq, mut opstamp) = (vec![], 0, 0);
    let mut names: Vec<&str> = vec!["meta.json"];
    for p in parts {
        if p.meta["schema"] != ours {
            bail!("the snapshot was made by a version of Pudu that keeps documents in another way");
        }
        segments.extend(p.meta["segments"].as_array().into_iter().flatten().cloned());
        let payload = p.meta["payload"].as_str().unwrap_or_default();
        let docs = docs_in(&p.meta);
        seq = seq.max(payload.split(':').nth(1).and_then(|n| n.parse().ok()).unwrap_or(docs));
        opstamp = opstamp.max(p.meta["opstamp"].as_u64().unwrap_or(0));
        names.extend(p.names.iter().map(String::as_str));
    }
    let Some(first) = parts.first() else { bail!("an index without parts") };
    let mut meta = first.meta.clone();
    meta["segments"] = Value::Array(segments);
    meta["opstamp"] = json!(opstamp);
    meta["payload"] = json!(format!("0:{seq}:0"));
    write_atomic(&dir.join(".managed.json"), &serde_json::to_vec(&names)?)?;
    write_atomic(&dir.join("meta.json"), &serde_json::to_vec(&meta)?)
}

fn taken(name: &str, what: &str) -> anyhow::Error {
    let m = format!(
        "cannot restore [{name}] because there is {what} with that name already. Close or delete it, or restore \
         under another name with [rename_pattern] and [rename_replacement]"
    );
    EsError::new(500, "snapshot_restore_exception", m).into()
}

impl Idx {
    /// Whether this is still being filled from a snapshot.
    pub fn is_restoring(&self) -> bool {
        setting(&self.settings.read(), RESTORING).is_some()
    }

    /// Whether it came from a snapshot so recently that rules about its age should leave it alone:
    /// somebody wants to look at it.
    pub fn is_spared(&self, now: i64) -> bool {
        const DAY: i64 = 86_400_000;
        let s = self.settings.read();
        setting(&s, RESTORING).is_some()
            || setting(&s, RESTORED).and_then(Value::as_i64).is_some_and(|t| now - t < DAY)
    }

    /// When it was restored, if that is known.
    pub fn restored(&self) -> Option<i64> {
        setting(&self.settings.read(), RESTORED).and_then(Value::as_i64)
    }

    fn restored_by(&self) -> Option<String> {
        setting(&self.settings.read(), RESTORING)?["id"].as_str().map(str::to_string)
    }

    /// The settings that a snapshot keeps, and the mapping.
    pub fn definition(&self) -> (Value, Value) {
        let mut s = self.settings.read().clone();
        if let Some(o) = s.as_object_mut() {
            [PARTS, RESTORED, blocks::CLOSED].iter().for_each(|k| drop(o.shift_remove(*k)));
        }
        (s, self.mapping.read().to_json())
    }

    /// Reads all documents, about in the order they were written, and hands them over in pieces of
    /// about `size` bytes, as writes that keep their versions. Returns how many there are.
    pub fn read_all(&self, size: usize, mut f: impl FnMut(Vec<Op>) -> Result<()>) -> Result<u64> {
        let s = self.reader.searcher();
        let ranks = self.ranks(&s)?;
        let mut order: Vec<u32> = (0..ranks.len() as u32).collect();
        order.sort_by_key(|n| ranks[*n as usize]);
        let (mut ops, mut bytes, mut count) = (Vec::new(), 0, 0);
        for ord in order {
            let r = s.segment_reader(ord);
            let store = r.get_store_reader(2)?;
            for d in r.doc_ids_alive() {
                let mut doc: Row = store.get(d)?;
                let id = doc.id.take();
                // The objects of nested fields have no source of their own.
                let Some(source) = doc.source() else { continue };
                let source = String::from_utf8(source)?;
                let at = DocAddress::new(ord, d);
                let (version, routing) = (self.stamp(&s, at)?.version, self.routing(&s, at)?);
                let check = Check { seq: None, external: Some((version, true)) };
                bytes += source.len() + 100;
                count += 1;
                ops.push(Op::Index { id, source, create: false, check, routing });
                if bytes >= size {
                    f(std::mem::take(&mut ops))?;
                    bytes = 0;
                }
            }
        }
        if !ops.is_empty() {
            f(ops)?;
        }
        Ok(count)
    }
}

impl Engine {
    /// An index that is being restored, for the one who does it.
    pub(super) fn direct(&self, uuid: &str) -> Option<Arc<Idx>> {
        self.all().into_iter().find(|i| i.uuid == uuid && i.is_restoring())
    }

    /// Everything that is being restored, or that nobody finished.
    pub fn restores(&self) -> Vec<String> {
        self.state_list(SECTION).into_keys().collect()
    }

    /// Creates the indices in `what`, which are to be filled. All of them, or none.
    pub fn begin_restore(&self, id: &str, what: &Value) -> Result<Value> {
        guard(&self.cfg)?;
        let _r = self.roll.lock();
        let list = |k: &str| what[k].as_array().cloned().unwrap_or_default();
        let map = |k: &str| what[k].as_object().cloned().unwrap_or_default();
        let (indices, streams, aliases) = (list("indices"), map("streams"), map("aliases"));
        let name = |i: &Value| i["name"].as_str().unwrap_or_default().to_string();
        let mut old = self.aliases();
        // Closed ones that make way, with their aliases.
        let mut gone: Vec<Arc<Idx>> = Vec::new();
        let mut kept = Vec::new();
        for n in indices.iter().map(&name).chain(streams.keys().cloned()) {
            check_name(&n)?;
            match self.index(&n) {
                Some(_) if self.stream_of(&n).is_some() => {
                    return Err(taken(&n, "an index of a data stream"))
                }
                Some(i) if i.is_closed() && !streams.contains_key(&n) => gone.push(i),
                Some(_) => return Err(taken(&n, "an open index")),
                None => {}
            }
            if self.stream(&n).is_some() {
                return Err(taken(&n, "a data stream"));
            }
            if old.contains_key(&n) {
                return Err(taken(&n, "an alias"));
            }
        }
        for n in aliases.keys() {
            if self.index(n).is_some() || self.stream(n).is_some() {
                return Err(taken(n, "an index or data stream"));
            }
        }
        for i in &gone {
            for (a, l) in &mut old {
                kept.extend(l.shift_remove(&i.name).map(|o| AliasAction::Add(a.clone(), i.name.clone(), o)));
            }
        }
        if what["keep_aliases"] != true {
            kept.clear();
        }
        // Before anything else, so that it is known what to delete after a crash.
        let names: Vec<String> = indices.iter().map(&name).collect();
        let about = json!({"indices": names, "streams": streams.keys().collect::<Vec<_>>()});
        self.state_put(SECTION, id, Some(about))?;
        let make = || -> Result<Value> {
            gone.iter().try_for_each(|i| self.delete(&i.name))?;
            let mut uuids = Map::new();
            for i in &indices {
                let _g = self.admin.lock();
                let x = self.create_empty(id, &name(i), i)?;
                uuids.insert(x.name.clone(), json!(x.uuid));
            }
            let mut actions = kept;
            for (alias, l) in &aliases {
                // An alias that is written to somewhere already goes on like that.
                let busy = old.get(alias).is_some_and(|l| l.values().any(|o| o["is_write_index"] == true));
                for (index, o) in l.as_object().into_iter().flatten() {
                    let mut o = o.clone();
                    if busy && o["is_write_index"] == true {
                        o["is_write_index"] = json!(false);
                    }
                    actions.push(AliasAction::Add(alias.clone(), index.clone(), o));
                }
            }
            self.alias_all(&actions)?;
            for (n, d) in &streams {
                self.state_put("data_stream", n, Some(d.clone()))?;
            }
            Ok(Value::Object(uuids))
        };
        let r = make();
        if r.is_err() {
            self.drop_restored(id)?;
        }
        r
    }

    fn create_empty(&self, id: &str, name: &str, i: &Value) -> Result<Arc<Idx>> {
        let mut settings = flat_settings(&i["settings"]);
        let o = settings.as_object_mut().context("settings")?;
        [PARTS, RESTORING, RESTORED, blocks::CLOSED].iter().for_each(|k| drop(o.shift_remove(*k)));
        // They would keep its documents out.
        let blocks: Vec<String> = o.keys().filter(|k| k.starts_with("blocks.")).cloned().collect();
        let blocks: Map<String, Value> =
            blocks.into_iter().filter_map(|k| Some((k.clone(), o.shift_remove(&k)?))).collect();
        if let Some(n) = i["parts"].as_u64().filter(|n| *n > 1) {
            o.insert("number_of_shards".into(), json!(n.to_string()));
        }
        o.insert(RESTORING.into(), json!({"id": id, "blocks": blocks}));
        if let Some(l) = self.divide(name, &settings)? {
            settings[PARTS] = json!(l);
        }
        if settings.get(WORDS).is_some() {
            // It goes on with the words it had. At the end it gets those that are here.
            words::is_known()?;
        }
        let mut mapping = mapping_for(&self.cfg, name, &settings)?;
        mapping.merge_own(&i["mappings"])?;
        // Nodes of older versions would not know what to do with these.
        let news = mapping.fields.values().find_map(|t| match t {
            FieldType::Completion => Some(("completion", 4, "0.13")),
            FieldType::Weights(w) => Some((w.es_name(), 8, "0.16")),
            FieldType::Join => Some(("join", 9, "0.17")),
            FieldType::Percolator => Some(("percolator", 10, "0.18")),
            FieldType::GeoShape => Some(("geo_shape", 11, "0.19")),
            FieldType::Version if mapping.versions => Some(("version", 8, "0.16")),
            _ => None,
        });
        if let Some((what, _, version)) = news.filter(|n| entry::level() < n.1) {
            bail!("[{name}] has fields of the type [{what}], and a node of this cluster may be older than version {version}");
        }
        let created = i["created"].as_i64().unwrap_or_else(dates::now_ms);
        self.add(
            name,
            New { mapping, settings, uuid: new_id(), created, version: entry::index(), part: None },
        )
    }

    /// What was restored is complete, and like any other index from now on.
    pub fn end_restore(&self, id: &str) -> Result<()> {
        guard(&self.cfg)?;
        for i in self.all().iter().filter(|i| i.restored_by().as_deref() == Some(id)) {
            let old = setting(&i.settings.read(), RESTORING).cloned().unwrap_or_default();
            let mut new = old["blocks"].as_object().cloned().unwrap_or_default();
            new.insert(RESTORING.into(), Value::Null);
            new.insert(RESTORED.into(), json!(dates::now_ms()));
            i.put_settings(&Value::Object(new))?;
        }
        self.state_put(SECTION, id, None).map(|_| ())
    }

    /// Deletes what was not restored completely.
    pub fn drop_restore(&self, id: &str) -> Result<()> {
        guard(&self.cfg)?;
        let _r = self.roll.lock();
        self.drop_restored(id)
    }

    fn drop_restored(&self, id: &str) -> Result<()> {
        let Some(about) = self.state_get(SECTION, id) else { return Ok(()) };
        for s in names(&about["streams"]) {
            // It may be another one, if this one was never made.
            let ours = |i: &String| self.index(i).is_none_or(|i| i.restored_by().as_deref() == Some(id));
            if self.stream(&s).is_some_and(|l| l.iter().all(ours)) {
                self.state_put("data_stream", &s, None)?;
            }
        }
        let indices = names(&about["indices"]);
        for n in &indices {
            if self.index(n).is_some_and(|i| i.restored_by().as_deref() == Some(id)) {
                self.delete(n)?;
            }
        }
        // Its files may be gone without it.
        let gone: Vec<AliasAction> = (self.aliases().iter())
            .flat_map(|(a, l)| l.keys().map(move |i| (a, i)))
            .filter(|(_, i)| indices.contains(i) && self.index(i).is_none())
            .map(|(a, i)| AliasAction::Remove(a.clone(), i.clone()))
            .collect();
        self.alias_all(&gone)?;
        self.state_put(SECTION, id, None).map(|_| ())
    }

    /// Puts files in the place of an index that is empty so far. Only on a single server: in a
    /// cluster, the others would not know about them.
    pub fn fill(&self, uuid: &str, from: &Path) -> Result<()> {
        if self.cfg.cluster.is_some() {
            bail!("files cannot be put into a cluster, which is a bug");
        }
        let _g = self.admin.lock();
        let old = self.direct(uuid).context("the index is gone")?;
        let mut w = old.write.lock();
        std::fs::copy(old.dir.join("meta.json"), from.join("meta.json"))?;
        for d in [from.join("meta.json"), from.join("index"), from.to_path_buf()] {
            std::fs::File::open(d)?.sync_all()?;
        }
        w.deleted = true;
        w.writer = None;
        // A crash from here on leaves a restore that nobody finished, and that is deleted.
        let gone = old.dir.with_file_name(format!("{DEL}{}", old.name));
        std::fs::rename(&old.dir, &gone)?;
        std::fs::rename(from, &old.dir)?;
        std::fs::remove_dir_all(&gone)?;
        let new = Idx::open(old.dir.clone(), &old.name, None, self.cfg.clone(), self.crew.clone())?;
        self.indices.write().insert(old.name.clone(), Arc::new(new));
        Ok(())
    }

    /// Opens the files of an index somewhere else, to read them.
    pub fn open_files(&self, dir: &Path, i: &Value) -> Result<Idx> {
        // What its fields are depends on the version that made it, and on its own analyzers.
        let meta = json!({"uuid": "", "created": 0, "settings": i["settings"], "mappings": i["mappings"]});
        std::fs::write(dir.join("meta.json"), meta.to_string())?;
        Idx::open(dir.to_path_buf(), "restored", None, self.cfg.clone(), self.crew.clone())
    }
}
