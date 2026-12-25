//! Indices on disk: writing, refreshing, reading documents by id, cluster-wide state.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use serde_json::{json, Map, Value};
use tantivy::indexer::{IndexWriterOptions, LogMergePolicy};
use tantivy::schema::{
    Document, Field, IndexRecordOption, JsonObjectOptions, OwnedValue, Schema, TextFieldIndexing, Value as _,
    STORED, STRING,
};
use tantivy::store::{Compressor, ZstdCompressor};
use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
use tantivy::{
    DocAddress, DocSet, Executor, Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Searcher,
    TantivyDocument, Term, TERMINATED,
};

use crate::config::{Config, Durability};
use crate::mapping::{DynamicStrings, Flat, Mapping};
use crate::wal::{Record, Wal, OP_DELETE, OP_FRESH, OP_INDEX};
use crate::{dates, error::EsError};

/// Tantivy fields, the same in every index. See `mapping` for what goes where.
#[derive(Clone, Copy)]
pub struct Fields {
    pub id: Field,
    pub source: Field,
    pub names: Field,
    pub text: Field,
    pub keyword: Field,
    pub number: Field,
}

const TOKENIZER: &str = "pudu";

/// Lowercased runs of letters and digits.
pub fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(256))
        .filter(LowerCaser)
        .build()
}

fn schema() -> (Schema, Fields) {
    let mut b = Schema::builder();
    let raw =
        |opt| TextFieldIndexing::default().set_tokenizer("raw").set_index_option(opt).set_fieldnorms(false);
    let text = TextFieldIndexing::default()
        .set_tokenizer(TOKENIZER)
        .set_index_option(IndexRecordOption::WithFreqsAndPositions);
    let json = || JsonObjectOptions::default().set_expand_dots_enabled();
    let f = Fields {
        id: b.add_text_field("_id", STRING | STORED),
        source: b.add_bytes_field("_source", STORED),
        names: b.add_text_field("f", STRING),
        text: b.add_json_field("t", json().set_indexing_options(text)),
        keyword: b
            .add_json_field("k", json().set_indexing_options(raw(IndexRecordOption::Basic)).set_fast("raw")),
        number: b.add_json_field("n", json().set_fast("raw")),
    };
    (b.build(), f)
}

/// One write to an index.
pub enum Op {
    /// `source` is stored as is. `create` fails if the id exists.
    Index {
        id: Option<String>,
        source: String,
        create: bool,
    },
    Update {
        id: String,
        body: Value,
    },
    Delete {
        id: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Created,
    Updated,
    Deleted,
    NotFound,
    Noop,
}

impl Outcome {
    pub fn name(self) -> &'static str {
        match self {
            Outcome::Created => "created",
            Outcome::Updated => "updated",
            Outcome::Deleted => "deleted",
            Outcome::NotFound => "not_found",
            Outcome::Noop => "noop",
        }
    }
}

/// How much text waits for the indexing thread. Tantivy would queue 10,000 documents.
#[derive(Default)]
struct Queue {
    bytes: Mutex<usize>,
    less: Condvar,
}

const QUEUE: usize = 2 << 20;

impl Queue {
    /// Waits for room. The thread drops what it is given even when it fails, so this ends.
    fn wait(&self) {
        let mut b = self.bytes.lock();
        while *b > QUEUE {
            self.less.wait(&mut b);
        }
    }
}

struct Queued {
    doc: TantivyDocument,
    size: usize,
    queue: Arc<Queue>,
}

impl Queued {
    fn new(doc: TantivyDocument, size: usize, queue: &Arc<Queue>) -> Queued {
        *queue.bytes.lock() += size;
        Queued { doc, size, queue: queue.clone() }
    }
}

impl Drop for Queued {
    fn drop(&mut self) {
        *self.queue.bytes.lock() -= self.size;
        self.queue.less.notify_all();
    }
}

impl Document for Queued {
    type Value<'a> = <TantivyDocument as Document>::Value<'a>;
    type FieldsValuesIter<'a> = <TantivyDocument as Document>::FieldsValuesIter<'a>;

    fn iter_fields_and_values(&self) -> Self::FieldsValuesIter<'_> {
        self.doc.iter_fields_and_values()
    }

    fn into_tantivy_document(mut self) -> TantivyDocument {
        std::mem::take(&mut self.doc)
    }
}

struct WriteState {
    writer: Option<IndexWriter<Queued>>,
    queue: Arc<Queue>,
    wal: Wal,
    /// Set when the log holds writes the writer does not know about.
    replay: bool,
    /// Explicit ids written since the last commit; `None` is a deletion.
    pending: HashMap<String, Option<Arc<str>>>,
    pending_bytes: usize,
    dirty_since: Option<Instant>,
    last_use: Instant,
    meta_dirty: bool,
    deleted: bool,
}

pub struct Idx {
    pub name: String,
    pub uuid: String,
    pub created: i64,
    dir: PathBuf,
    pub fields: Fields,
    index: Index,
    reader: IndexReader,
    pub mapping: RwLock<Mapping>,
    pub settings: RwLock<Value>,
    write: Mutex<WriteState>,
    dirty: AtomicBool,
    last_commit: Mutex<Instant>,
    cfg: Arc<Config>,
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// Increasing ids: neighbours share a long prefix, which the term dictionary compresses well.
pub fn new_id() -> String {
    const CHARS: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";
    let _ = NEXT_ID.compare_exchange(0, (dates::now_ms() as u64) << 20, Ordering::Relaxed, Ordering::Relaxed);
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    (0..13).rev().map(|i| CHARS[(n >> (i * 5)) as usize & 31] as char).collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(d) = path.parent() {
        std::fs::File::open(d)?.sync_all()?;
    }
    Ok(())
}

impl Idx {
    fn open(
        dir: PathBuf,
        name: &str,
        create: Option<(Mapping, Value)>,
        cfg: Arc<Config>,
        exec: Executor,
    ) -> Result<Idx> {
        let (schema, fields) = schema();
        let tdir = dir.join("index");
        let meta_path = dir.join("meta.json");
        let (mut index, mapping, settings, uuid, created);
        if let Some((m, s)) = create {
            // Built aside and renamed, so that a crash cannot leave half an index.
            let tmp = dir.with_file_name(format!(".tmp-{name}"));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("index"))?;
            let ts = IndexSettings {
                docstore_compression: Compressor::Zstd(ZstdCompressor {
                    compression_level: Some(cfg.storage.zstd_level),
                }),
                docstore_compress_dedicated_thread: false,
                docstore_blocksize: 32 * 1024,
                ..Default::default()
            };
            Index::builder().schema(schema).settings(ts).create_in_dir(tmp.join("index"))?;
            (mapping, settings, uuid, created) = (m, s, new_id(), dates::now_ms());
            write_atomic(&tmp.join("meta.json"), &meta_json(&mapping, &settings, &uuid, created))?;
            std::fs::rename(&tmp, &dir)?;
            index = Index::open_in_dir(&tdir)?;
        } else {
            let meta: Value = serde_json::from_slice(&std::fs::read(&meta_path)?)
                .with_context(|| format!("{}", meta_path.display()))?;
            settings = meta["settings"].clone();
            uuid = meta["uuid"].as_str().unwrap_or_default().to_string();
            created = meta["created"].as_i64().unwrap_or(0);
            mapping = {
                let mut m = mapping_for(&cfg, &settings);
                m.merge_json(&meta["mappings"])?;
                m
            };
            index = Index::open_in_dir(&tdir)?;
        }
        index.tokenizers().register(TOKENIZER, analyzer());
        index.set_executor(exec);
        let committed = index.load_metas()?.payload.and_then(|p| p.parse().ok());
        let wal = Wal::open(&dir, committed)?;
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .doc_store_cache_num_blocks(8)
            .try_into()?;
        let replay = wal.len > 0;
        Ok(Idx {
            name: name.to_string(),
            uuid,
            created,
            dir,
            fields,
            index,
            reader,
            mapping: RwLock::new(mapping),
            settings: RwLock::new(settings),
            dirty: AtomicBool::new(replay),
            write: Mutex::new(WriteState {
                writer: None,
                queue: Default::default(),
                wal,
                replay,
                pending: HashMap::new(),
                pending_bytes: 0,
                dirty_since: replay.then(Instant::now),
                last_use: Instant::now(),
                meta_dirty: false,
                deleted: false,
            }),
            last_commit: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            cfg,
        })
    }

    fn save_meta(&self) -> Result<()> {
        let b = meta_json(&self.mapping.read(), &self.settings.read(), &self.uuid, self.created);
        write_atomic(&self.dir.join("meta.json"), &b)
    }

    /// Makes sure a writer is open and knows every write in the log.
    fn ensure_writer(&self, w: &mut WriteState) -> Result<()> {
        if w.deleted {
            return Err(EsError::index_not_found(&self.name).into());
        }
        w.last_use = Instant::now();
        if w.writer.is_none() {
            let opts = IndexWriterOptions::builder()
                .num_worker_threads(1)
                .num_merge_threads(1)
                .memory_budget_per_thread(self.cfg.storage.writer_memory())
                .build();
            let writer: IndexWriter<Queued> = self.index.writer_with_options(opts)?;
            let mut mp = LogMergePolicy::default();
            // The policy merges about ten segments of similar size at a time.
            mp.set_max_docs_before_merge(self.cfg.storage.merge_docs() / 10);
            mp.set_del_docs_ratio_before_merge(0.3);
            writer.set_merge_policy(Box::new(mp));
            w.writer = Some(writer);
            w.replay |= w.dirty_since.is_some();
        }
        if w.replay {
            w.pending.clear();
            w.pending_bytes = 0;
            for r in w.wal.replay()? {
                match r {
                    Record::Index { id, fresh, source } => {
                        let doc = self.build(&id, &source, w)?;
                        self.put(w, &id, fresh, &source, doc)?;
                    }
                    Record::Delete { id } => self.remove(w, &id)?,
                }
            }
            w.replay = false;
            w.dirty_since.get_or_insert_with(Instant::now);
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn build(&self, id: &str, source: &str, w: &mut WriteState) -> Result<TantivyDocument> {
        let parsed: Map<String, Value> = serde_json::from_str(source)
            .map_err(|e| EsError::bad("document_parsing_exception", format!("failed to parse: {e}")))?;
        let mut flat = Flat::default();
        // The mapping rarely changes, but finding out needs a full pass, so take the write lock.
        // Nobody else writes to this index now, and readers only hold the lock briefly.
        let changed = self
            .mapping
            .write()
            .flatten(&parsed, &mut flat)
            .map_err(|e| EsError::bad("document_parsing_exception", e.to_string()))?;
        w.meta_dirty |= changed;
        let f = &self.fields;
        let mut d = TantivyDocument::with_capacity(source.len() * 2);
        d.add_text(f.id, id);
        d.add_bytes(f.source, source.as_bytes());
        for n in flat.names {
            d.add_text(f.names, n);
        }
        for (field, vals) in [(f.text, flat.text), (f.keyword, flat.keyword), (f.number, flat.number)] {
            if !vals.is_empty() {
                d.add_field_value(field, &OwnedValue::Object(vals));
            }
        }
        Ok(d)
    }

    fn put(
        &self,
        w: &mut WriteState,
        id: &str,
        fresh: bool,
        source: &str,
        doc: TantivyDocument,
    ) -> Result<()> {
        let writer = w.writer.as_ref().unwrap();
        if !fresh {
            writer.delete_term(Term::from_field_text(self.fields.id, id));
            w.pending_bytes += source.len() + id.len() + 64;
            w.pending.insert(id.to_string(), Some(source.into()));
        }
        w.queue.wait();
        writer.add_document(Queued::new(doc, source.len(), &w.queue))?;
        Ok(())
    }

    fn remove(&self, w: &mut WriteState, id: &str) -> Result<()> {
        w.writer.as_ref().unwrap().delete_term(Term::from_field_text(self.fields.id, id));
        w.pending_bytes += id.len() + 64;
        w.pending.insert(id.to_string(), None);
        Ok(())
    }

    /// Applies writes in order. Each one succeeds or fails alone; the outer error means that
    /// nothing was acknowledged (disk full, index deleted).
    pub fn apply(&self, ops: Vec<Op>) -> Result<Vec<Result<(String, Outcome)>>> {
        let mut w = self.write.lock();
        let w = &mut *w;
        self.ensure_writer(w)?;
        let r = self.apply_locked(w, ops);
        if r.is_err() {
            // The writer may hold documents the log does not, or be dead: rebuild from the log.
            w.wal.discard();
            w.writer = None;
            w.replay = true;
            return r;
        }
        if w.wal.len > 64 << 20 || w.pending_bytes > 16 << 20 {
            // The writes are safe in the log, so a failure here is not the caller's problem.
            if let Err(e) = self.commit_locked(w, false) {
                eprintln!("error: index {}: commit: {e:#}", self.name);
            }
        }
        r
    }

    fn apply_locked(&self, w: &mut WriteState, ops: Vec<Op>) -> Result<Vec<Result<(String, Outcome)>>> {
        let mut out = Vec::with_capacity(ops.len());
        for op in ops {
            let (id, source, create) = match op {
                Op::Index { id, source, create } => (id, source, create),
                Op::Update { id, body } => match self.merge_update(w, &id, body)? {
                    Ok(Some(source)) => (Some(id), source, false),
                    Ok(None) => {
                        out.push(Ok((id, Outcome::Noop)));
                        continue;
                    }
                    Err(e) => {
                        out.push(Err(e));
                        continue;
                    }
                },
                Op::Delete { id } => {
                    let found = self.exists_locked(w, &id)?;
                    if found {
                        w.wal.buffer(OP_DELETE, &id, b"");
                        self.remove(w, &id)?;
                    }
                    out.push(Ok((id, if found { Outcome::Deleted } else { Outcome::NotFound })));
                    continue;
                }
            };
            let fresh = id.is_none();
            let id = id.unwrap_or_else(new_id);
            if id.is_empty() || id.len() > 512 {
                out.push(Err(
                    EsError::bad("illegal_argument_exception", "id must be 1 to 512 bytes long").into()
                ));
                continue;
            }
            let existed = !fresh && self.exists_locked(w, &id)?;
            if existed && create {
                let msg = format!("[{id}]: version conflict, document already exists");
                out.push(Err(EsError::new(409, "version_conflict_engine_exception", msg).into()));
                continue;
            }
            let doc = match self.build(&id, &source, w) {
                Ok(d) => d,
                Err(e) => {
                    out.push(Err(e));
                    continue;
                }
            };
            w.wal.buffer(if fresh { OP_FRESH } else { OP_INDEX }, &id, source.as_bytes());
            self.put(w, &id, fresh, &source, doc)?;
            out.push(Ok((id, if existed { Outcome::Updated } else { Outcome::Created })));
        }
        w.wal.flush(self.cfg.storage.durability == Durability::Request)?;
        if w.wal.len > 0 {
            w.dirty_since.get_or_insert_with(Instant::now);
            self.dirty.store(true, Ordering::Release);
        }
        Ok(out)
    }

    fn exists_locked(&self, w: &WriteState, id: &str) -> Result<bool> {
        match w.pending.get(id) {
            Some(p) => Ok(p.is_some()),
            None => Ok(find_id(&self.reader.searcher(), self.fields.id, id)?.is_some()),
        }
    }

    /// The new source of a partially updated document, `None` if nothing changes.
    fn merge_update(&self, w: &WriteState, id: &str, body: Value) -> Result<Result<Option<String>>> {
        if body.get("script").is_some() {
            return Ok(Err(EsError::bad("illegal_argument_exception", "scripts are not supported").into()));
        }
        let old = match w.pending.get(id) {
            Some(p) => p.as_deref().map(str::to_string),
            None => match find_id(&self.reader.searcher(), self.fields.id, id)? {
                Some(a) => Some(stored(&self.reader.searcher(), &self.fields, a)?.1),
                None => None,
            },
        };
        let doc = body.get("doc");
        let Some(old) = old else {
            let upsert = match body.get("upsert") {
                Some(u) => Some(u),
                None if body.get("doc_as_upsert") == Some(&Value::Bool(true)) => doc,
                None => None,
            };
            return Ok(match upsert {
                Some(u) => Ok(Some(u.to_string())),
                None => {
                    Err(EsError::new(404, "document_missing_exception", format!("[{id}]: document missing"))
                        .into())
                }
            });
        };
        let Some(doc) = doc else {
            return Ok(Err(
                EsError::bad("action_request_validation_exception", "script or doc is missing").into()
            ));
        };
        let old: Value = serde_json::from_str(&old)?;
        let mut new = old.clone();
        deep_merge(&mut new, doc);
        Ok(Ok((new != old).then(|| new.to_string())))
    }

    fn commit_locked(&self, w: &mut WriteState, force: bool) -> Result<()> {
        if w.dirty_since.is_none() && !force {
            return Ok(());
        }
        self.ensure_writer(w)?;
        if w.meta_dirty {
            self.save_meta()?;
            w.meta_dirty = false;
        }
        let r = (|| -> Result<()> {
            let mut pc = w.writer.as_mut().unwrap().prepare_commit()?;
            pc.set_payload(&w.wal.generation.to_string());
            pc.commit()?;
            Ok(())
        })();
        if let Err(e) = r {
            w.writer = None;
            w.replay = true;
            return Err(e);
        }
        w.wal.rotate()?;
        self.reader.reload()?;
        w.pending = HashMap::new();
        w.pending_bytes = 0;
        w.dirty_since = None;
        self.dirty.store(false, Ordering::Release);
        *self.last_commit.lock() = Instant::now();
        Ok(())
    }

    /// Makes all acknowledged writes visible to searches.
    pub fn refresh(&self) -> Result<()> {
        if self.dirty.load(Ordering::Acquire) {
            self.commit_locked(&mut self.write.lock(), false)?;
        }
        Ok(())
    }

    /// A snapshot to search. Writes are committed lazily, when somebody searches, instead of
    /// every second: ingestion nobody is watching makes fewer and larger segments.
    pub fn searcher(&self) -> Result<Searcher> {
        let max_age = Duration::from_millis(self.cfg.storage.refresh_interval_ms);
        if self.dirty.load(Ordering::Acquire) && self.last_commit.lock().elapsed() >= max_age {
            self.refresh()?;
        }
        Ok(self.reader.searcher())
    }

    /// The current snapshot, without committing anything.
    pub fn snapshot(&self) -> Searcher {
        self.reader.searcher()
    }

    pub fn tantivy(&self) -> &Index {
        &self.index
    }

    /// Reads a document by id, including writes that are not searchable yet.
    pub fn get(&self, id: &str) -> Result<Option<String>> {
        if self.dirty.load(Ordering::Acquire) {
            let mut w = self.write.lock();
            self.ensure_writer(&mut w)?;
            if let Some(p) = w.pending.get(id) {
                return Ok(p.as_deref().map(str::to_string));
            }
            let s = self.reader.searcher();
            if let Some(a) = find_id(&s, self.fields.id, id)? {
                return Ok(Some(stored(&s, &self.fields, a)?.1));
            }
            // It may have a generated id, which only the writer knows.
            self.commit_locked(&mut w, false)?;
        }
        let s = self.reader.searcher();
        find_id(&s, self.fields.id, id)?.map(|a| Ok(stored(&s, &self.fields, a)?.1)).transpose()
    }

    pub fn delete_by_query(
        &self,
        q: impl FnOnce(&Idx) -> Result<Box<dyn tantivy::query::Query>>,
    ) -> Result<usize> {
        let mut w = self.write.lock();
        self.ensure_writer(&mut w)?;
        self.commit_locked(&mut w, false)?;
        let q = q(self)?;
        let n = self.reader.searcher().search(&q, &tantivy::collector::Count)?;
        if n > 0 {
            w.writer.as_ref().unwrap().delete_query(q)?;
            // Not in the log, so it has to be committed before it is acknowledged.
            self.commit_locked(&mut w, true)?;
        }
        Ok(n)
    }

    /// Merges into as few segments as memory allows, usually one.
    pub fn force_merge(&self) -> Result<()> {
        let mut w = self.write.lock();
        self.ensure_writer(&mut w)?;
        self.commit_locked(&mut w, false)?;
        let writer = w.writer.as_mut().unwrap();
        let mut segments = self.index.searchable_segment_metas()?;
        segments.sort_by_key(|s| s.num_docs());
        while !segments.is_empty() {
            let mut docs = 0;
            let fits = segments.iter().take_while(|s| {
                docs += s.num_docs() as usize;
                docs <= self.cfg.storage.merge_docs()
            });
            let n = fits.count().max(1);
            let group: Vec<_> = segments.drain(..n).collect();
            if n > 1 || group[0].has_deletes() {
                writer.merge(&group.iter().map(|s| s.id()).collect::<Vec<_>>()).wait()?;
            }
        }
        writer.garbage_collect_files().wait()?;
        self.reader.reload()?;
        Ok(())
    }

    pub fn put_mapping(&self, m: &Value) -> Result<()> {
        // Same order as in `apply`: the writer lock first.
        let _w = self.write.lock();
        self.mapping
            .write()
            .merge_json(m)
            .map_err(|e| EsError::bad("illegal_argument_exception", e.to_string()))?;
        self.save_meta()
    }

    /// Counts what a search would see now.
    pub fn stats(&self) -> IdxStats {
        let s = self.searcher().unwrap_or_else(|_| self.reader.searcher());
        let segs = s.segment_readers();
        IdxStats {
            docs: s.num_docs(),
            deleted: segs.iter().map(|s| s.num_deleted_docs() as u64).sum(),
            segments: segs.len(),
            bytes: dir_size(&self.dir),
        }
    }

    /// Background upkeep: commits idle writes, syncs the log, closes unused writers.
    /// Returns when the writer was last used, if it is still open.
    fn maintain(&self) -> Option<Instant> {
        let mut w = self.write.try_lock()?;
        if w.deleted {
            return None;
        }
        let idle = Duration::from_secs(self.cfg.storage.idle_commit_secs);
        let r = if w.dirty_since.is_some_and(|t| t.elapsed() >= idle) {
            self.commit_locked(&mut w, false)
        } else {
            w.wal.sync()
        };
        if let Err(e) = r {
            eprintln!("error: index {}: {e:#}", self.name);
        }
        if w.writer.is_some()
            && w.dirty_since.is_none()
            && w.last_use.elapsed() > idle.max(Duration::from_secs(60))
        {
            self.close_writer(&mut w);
        }
        w.writer.as_ref().map(|_| w.last_use)
    }

    fn close_writer(&self, w: &mut WriteState) {
        if let Err(e) = self.commit_locked(w, false) {
            eprintln!("error: index {}: {e:#}", self.name);
        }
        if let Some(writer) = w.writer.take() {
            if let Err(e) = writer.wait_merging_threads() {
                eprintln!("error: index {}: merge: {e}", self.name);
            }
            let _ = self.reader.reload();
        }
    }

    fn close(&self) {
        self.close_writer(&mut self.write.lock());
    }
}

pub struct IdxStats {
    pub docs: u64,
    pub deleted: u64,
    pub segments: usize,
    pub bytes: u64,
}

fn meta_json(m: &Mapping, settings: &Value, uuid: &str, created: i64) -> Vec<u8> {
    json!({"uuid": uuid, "created": created, "settings": settings, "mappings": m.to_json()})
        .to_string()
        .into_bytes()
}

pub fn dir_size(p: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(p) else {
        return 0;
    };
    rd.flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

fn deep_merge(a: &mut Value, b: &Value) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                deep_merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b.clone(),
    }
}

fn find_id(s: &Searcher, field: Field, id: &str) -> Result<Option<DocAddress>> {
    let term = Term::from_field_text(field, id);
    for (ord, seg) in s.segment_readers().iter().enumerate() {
        let Some(mut p) = seg.inverted_index(field)?.read_postings(&term, IndexRecordOption::Basic)? else {
            continue;
        };
        let mut d = p.doc();
        while d != TERMINATED {
            if !seg.is_deleted(d) {
                return Ok(Some(DocAddress::new(ord as u32, d)));
            }
            d = p.advance();
        }
    }
    Ok(None)
}

/// The id and the source of a stored document.
pub fn stored(s: &Searcher, f: &Fields, a: DocAddress) -> Result<(String, String)> {
    let d: TantivyDocument = s.doc(a)?;
    let id = d.get_first(f.id).and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
    let src = d.get_first(f.source).and_then(|v| v.as_bytes().map(<[u8]>::to_vec)).unwrap_or_default();
    Ok((id, String::from_utf8(src)?))
}

/// The setting `name` (such as `mapping.total_fields.limit`) in any of the forms clients send:
/// nested or dotted, with or without the `index.` prefix.
pub fn setting<'a>(s: &'a Value, name: &str) -> Option<&'a Value> {
    fn walk<'a>(v: &'a Value, name: &str) -> Option<&'a Value> {
        if let Some(x) = v.get(name) {
            return Some(x);
        }
        name.match_indices('.').find_map(|(i, _)| walk(v.get(&name[..i])?, &name[i + 1..]))
    }
    walk(s, &format!("index.{name}")).or_else(|| walk(s, name))
}

fn mapping_for(cfg: &Config, settings: &Value) -> Mapping {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    Mapping {
        strings: if cfg.storage.dynamic_strings == "keyword" {
            DynamicStrings::Keyword
        } else {
            DynamicStrings::TextKeyword
        },
        reject_malformed: setting(settings, "mapping.ignore_malformed").is_some_and(|v| text(v) == "false"),
        max_fields: setting(settings, "mapping.total_fields.limit")
            .and_then(|v| text(v).parse().ok())
            .unwrap_or(crate::mapping::DEFAULT_MAX_FIELDS),
        ..Default::default()
    }
}

/// Everything that is not an index: templates, aliases, ingest pipelines, saved UI objects.
#[derive(Default)]
pub struct ClusterState {
    pub sections: BTreeMap<String, BTreeMap<String, Value>>,
}

pub struct Engine {
    pub cfg: Arc<Config>,
    pub started: Instant,
    pub cluster_uuid: String,
    indices: RwLock<BTreeMap<String, Arc<Idx>>>,
    /// Serializes creating and deleting indices.
    admin: Mutex<()>,
    state: RwLock<ClusterState>,
    exec: Executor,
    _lock: std::fs::File,
}

pub fn glob(pat: &str, s: &str) -> bool {
    let mut parts = pat.split('*');
    let first = parts.next().unwrap_or("");
    let Some(mut rest) = s.strip_prefix(first) else {
        return false;
    };
    if !pat.contains('*') {
        return rest.is_empty();
    }
    let parts: Vec<&str> = parts.collect();
    let (last, mid) = parts.split_last().unwrap();
    for p in mid {
        match rest.find(p) {
            Some(i) => rest = &rest[i + p.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

fn check_name(name: &str) -> Result<()> {
    let bad = |c: char| c.is_uppercase() || c.is_control() || " \"*\\<|,>/?#:".contains(c);
    if name.is_empty() || name.len() > 200 || name.starts_with(['-', '_', '+', '.']) || name.contains(bad) {
        let msg = format!("Invalid index name [{name}]");
        return Err(EsError::bad("invalid_index_name_exception", msg).into());
    }
    Ok(())
}

impl Engine {
    pub fn open(cfg: Config) -> Result<Engine> {
        let root = cfg.data.join("indices");
        std::fs::create_dir_all(&root).with_context(|| format!("cannot create {}", root.display()))?;
        let lock = std::fs::File::create(cfg.data.join("lock"))?;
        if lock.try_lock().is_err() {
            bail!("{} is in use by another pudu process", cfg.data.display());
        }
        let threads = match cfg.storage.search_threads {
            0 => std::thread::available_parallelism().map_or(1, |n| n.get()).min(4),
            n => n,
        };
        let exec = if threads == 1 {
            Executor::single_thread()
        } else {
            Executor::multi_thread(threads, "search-")?
        };
        let cfg = Arc::new(cfg);
        let mut indices = BTreeMap::new();
        for e in std::fs::read_dir(&root)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                std::fs::remove_dir_all(e.path())?; // left over from a crash
                continue;
            }
            let idx = Idx::open(e.path(), &name, None, cfg.clone(), exec.clone())
                .with_context(|| format!("cannot open index {name}"))?;
            indices.insert(name, Arc::new(idx));
        }
        let mut state = ClusterState::default();
        let p = cfg.data.join("state.json");
        if p.exists() {
            state.sections =
                serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("{}", p.display()))?;
        }
        let uuid = state.sections.entry("cluster".into()).or_default().entry("uuid".into());
        let cluster_uuid = uuid.or_insert_with(|| json!(new_id())).as_str().unwrap_or_default().to_string();
        let e = Engine {
            cfg,
            started: Instant::now(),
            cluster_uuid,
            indices: RwLock::new(indices),
            admin: Mutex::new(()),
            state: RwLock::new(state),
            exec,
            _lock: lock,
        };
        e.save_state(&e.state.read())?;
        Ok(e)
    }

    fn save_state(&self, s: &ClusterState) -> Result<()> {
        write_atomic(&self.cfg.data.join("state.json"), &serde_json::to_vec(&s.sections)?)
    }

    pub fn state_get(&self, section: &str, name: &str) -> Option<Value> {
        self.state.read().sections.get(section)?.get(name).cloned()
    }

    pub fn state_list(&self, section: &str) -> BTreeMap<String, Value> {
        self.state.read().sections.get(section).cloned().unwrap_or_default()
    }

    /// Stores a value, or removes it with `None`. Returns whether it existed.
    pub fn state_put(&self, section: &str, name: &str, v: Option<Value>) -> Result<bool> {
        let mut s = self.state.write();
        let sec = s.sections.entry(section.to_string()).or_default();
        let existed = match v {
            Some(v) => sec.insert(name.to_string(), v).is_some(),
            None => sec.remove(name).is_some(),
        };
        self.save_state(&s)?;
        Ok(existed)
    }

    pub fn all(&self) -> Vec<Arc<Idx>> {
        self.indices.read().values().cloned().collect()
    }

    pub fn index(&self, name: &str) -> Option<Arc<Idx>> {
        self.indices.read().get(name).cloned()
    }

    /// Indices matching `a,b-*,-c`, aliases included. A missing plain name is an error unless
    /// `ignore_missing`.
    pub fn resolve(&self, expr: &str, ignore_missing: bool) -> Result<Vec<Arc<Idx>>> {
        let map = self.indices.read();
        if expr.is_empty() || expr == "_all" || expr == "*" {
            return Ok(map.values().cloned().collect());
        }
        let aliases = self.state_list("aliases");
        let mut out: BTreeMap<String, Arc<Idx>> = BTreeMap::new();
        for part in expr.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if let Some(ex) = part.strip_prefix('-') {
                out.retain(|n, _| !glob(ex, n));
                continue;
            }
            let mut hit = part.contains('*');
            for (n, i) in map.iter().filter(|(n, _)| glob(part, n)) {
                out.insert(n.clone(), i.clone());
                hit = true;
            }
            for (_, targets) in aliases.iter().filter(|(a, _)| glob(part, a)) {
                for t in targets.as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if let Some(i) = map.get(t) {
                        out.insert(t.to_string(), i.clone());
                        hit = true;
                    }
                }
            }
            if !hit && !ignore_missing {
                return Err(EsError::index_not_found(part).into());
            }
        }
        Ok(out.into_values().collect())
    }

    /// The index to write to, created from the matching template if needed.
    pub fn write_target(&self, name: &str) -> Result<Arc<Idx>> {
        if let Some(i) = self.index(name) {
            return Ok(i);
        }
        if let Some(t) = self.state_get("aliases", name) {
            let t: Vec<&str> = t.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            if let [one] = t[..] {
                return self.index(one).ok_or_else(|| EsError::index_not_found(one).into());
            }
            let msg = format!("alias [{name}] points to {} indices, cannot write to it", t.len());
            return Err(EsError::bad("illegal_argument_exception", msg).into());
        }
        match self.create(name, &json!({})) {
            Err(e)
                if e.downcast_ref::<EsError>()
                    .is_some_and(|e| e.kind == "resource_already_exists_exception") =>
            {
                self.index(name).ok_or_else(|| anyhow!(EsError::index_not_found(name)))
            }
            r => r,
        }
    }

    pub fn create(&self, name: &str, body: &Value) -> Result<Arc<Idx>> {
        check_name(name)?;
        let _g = self.admin.lock();
        if self.index(name).is_some() || self.state_get("aliases", name).is_some() {
            let msg = format!("index [{name}] already exists");
            return Err(EsError::bad("resource_already_exists_exception", msg).into());
        }
        let templates = self.matching_templates(name);
        let mut settings = json!({});
        for t in templates.iter().chain([body]) {
            if let Some(s) = t.get("settings") {
                deep_merge(&mut settings, s);
            }
        }
        let mut mapping = mapping_for(&self.cfg, &settings);
        for t in &templates {
            if let Some(m) = t.get("mappings") {
                mapping.merge_lenient(m)?;
            }
        }
        if let Some(m) = body.get("mappings") {
            mapping.merge_json(m).map_err(|e| EsError::bad("mapper_parsing_exception", e.to_string()))?;
        }
        let dir = self.cfg.data.join("indices").join(name);
        let idx =
            Arc::new(Idx::open(dir, name, Some((mapping, settings)), self.cfg.clone(), self.exec.clone())?);
        self.indices.write().insert(name.to_string(), idx.clone());
        for t in templates.iter().chain([body]) {
            for alias in t.get("aliases").and_then(Value::as_object).into_iter().flat_map(|a| a.keys()) {
                self.alias(alias, name, true)?;
            }
        }
        Ok(idx)
    }

    /// `template` objects that apply to a new index, in the order they have to be merged.
    fn matching_templates(&self, name: &str) -> Vec<Value> {
        let pri = |t: &Value| t["priority"].as_i64().or(t["order"].as_i64()).unwrap_or(0);
        let matches = |t: &Value| match &t["index_patterns"] {
            Value::String(p) => glob(p, name),
            Value::Array(a) => a.iter().filter_map(Value::as_str).any(|p| glob(p, name)),
            _ => false,
        };
        let composable = self.state_list("index_template");
        if let Some(t) = composable.into_values().filter(matches).max_by_key(pri) {
            let mut out: Vec<Value> = t["composed_of"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|c| Some(self.state_get("component_template", c.as_str()?)?["template"].clone()))
                .collect();
            out.push(t["template"].clone());
            return out;
        }
        let mut legacy: Vec<Value> = self.state_list("template").into_values().filter(matches).collect();
        legacy.sort_by_key(pri);
        legacy
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let _g = self.admin.lock();
        let Some(idx) = self.indices.write().remove(name) else {
            return Err(EsError::index_not_found(name).into());
        };
        {
            let mut w = idx.write.lock();
            w.deleted = true;
            w.writer = None;
        }
        // Renamed first, so that a crash cannot leave half an index.
        let tmp = idx.dir.with_file_name(format!(".del-{name}"));
        std::fs::rename(&idx.dir, &tmp)?;
        std::fs::remove_dir_all(&tmp)?;
        let aliases: Vec<String> = self.state_list("aliases").into_keys().collect();
        for a in aliases {
            self.alias(&a, name, false)?;
        }
        Ok(())
    }

    pub fn alias(&self, alias: &str, index: &str, add: bool) -> Result<()> {
        if add {
            check_name(alias)?;
            if self.index(alias).is_some() {
                let msg = format!("an index exists with the same name as the alias [{alias}]");
                return Err(EsError::bad("invalid_alias_name_exception", msg).into());
            }
        }
        let cur = self.state_get("aliases", alias);
        let mut t: Vec<Value> = cur.as_ref().and_then(Value::as_array).cloned().unwrap_or_default();
        t.retain(|i| i != index);
        if add {
            t.push(json!(index));
        }
        let new = (!t.is_empty()).then_some(Value::Array(t));
        if new != cur {
            self.state_put("aliases", alias, new)?;
        }
        Ok(())
    }

    /// Called every few seconds from a background thread.
    pub fn maintain(&self) {
        let mut open: Vec<(Instant, Arc<Idx>)> =
            self.all().into_iter().filter_map(|i| Some((i.maintain()?, i))).collect();
        open.sort_by_key(|(t, _)| *t);
        let extra = open.len().saturating_sub(self.cfg.storage.max_open_writers);
        for (_, idx) in open.into_iter().take(extra) {
            idx.close();
        }
    }

    /// Deletes indices that are past their retention rule. Returns their names.
    pub fn apply_retention(&self) -> Result<Vec<String>> {
        let mut gone = Vec::new();
        for r in &self.cfg.retention {
            let mut list = Vec::new();
            for i in self.all().into_iter().filter(|i| glob(&r.pattern, &i.name)) {
                list.push((crate::search::newest_timestamp(&i)?.unwrap_or(i.created), i));
            }
            list.sort_by_key(|(t, _)| *t);
            if let Some(age) = r.max_age.as_deref().and_then(dates::parse_duration) {
                let limit = dates::now_ms() - age;
                // An index created recently may be about to receive old data: leave it alone.
                let old = |(t, i): &(i64, Arc<Idx>)| {
                    *t < limit && i.created < dates::now_ms() - age.min(86_400_000)
                };
                for (_, i) in list.iter().filter(|x| old(x)) {
                    self.delete(&i.name)?;
                    gone.push(i.name.clone());
                }
                list.retain(|x| !old(x));
            }
            if let Some(max) = r.max_size_mb {
                let mut total: u64 = list.iter().map(|(_, i)| dir_size(&i.dir)).sum();
                let n = list.len();
                // The newest index is being written to and always stays.
                for (_, i) in list.iter().take(n.saturating_sub(1)) {
                    if total <= max << 20 {
                        break;
                    }
                    total -= dir_size(&i.dir);
                    self.delete(&i.name)?;
                    gone.push(i.name.clone());
                }
            }
        }
        Ok(gone)
    }

    pub fn shutdown(&self) {
        for i in self.all() {
            i.close();
        }
    }
}
