//! Indices on disk: writing, refreshing, reading documents by id, cluster-wide state.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use parking_lot::{Condvar, Mutex, RwLock};
use serde_json::{json, Map, Value};
use tantivy::columnar::{Column, StrColumn};
use tantivy::index::SegmentId;
use tantivy::indexer::{IndexWriterOptions, LogMergePolicy, NoMergePolicy, UserOperation};
use tantivy::schema::document::{ReferenceValue, ReferenceValueLeaf};
use tantivy::schema::{
    Document, Field, IndexRecordOption, JsonObjectOptions, OwnedValue, Schema, TextFieldIndexing, STORED,
    STRING,
};
use tantivy::store::{Compressor, ZstdCompressor};
use tantivy::tokenizer::{LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer};
use tantivy::{
    DocAddress, DocSet, Index, IndexReader, IndexSettings, IndexWriter, ReloadPolicy, Searcher,
    TantivyDocument, Term, TERMINATED,
};

use crate::analysis::lists::WORDS;
use crate::analysis::pack::{unpack, Cut, Cuts, Texts};
pub use crate::analysis::pack::{LENGTH, MORE};
use crate::analysis::Analysis;
use crate::cluster::Cluster;
use crate::columns::Col;
use crate::config::{Config, Durability};
use crate::crew::Crew;
use crate::mapping::{
    self, Current, DynamicStrings, Flat, Mapping, Target, IGNORED, ROUTING, SEQ_NO, VERSION,
};
use crate::remote::{Clusters, Remote};
use crate::room::Room;
use crate::search::SourceFilter;
use crate::security::rights::{self, Sight};
use crate::shards::plan::Plan;
use crate::wal::{Record, Stamp, Wal, OP_DELETE, OP_FRESH, OP_INDEX};
use crate::{dates, enrich, entry, error::EsError, security};
pub use blocks::Scope;
pub use dated::{check_start, date_name};
use dated::{following, is_dated, PROVIDED, SINCE};
pub use routes::Routes;
use row::Row;

pub mod abroad;
pub mod blocks;
pub mod dated;
pub mod loose;
pub mod restore;
mod routes;
pub mod row;
pub mod words;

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

/// Whether a query could be used on an index, whatever fields that has.
pub fn check_query(q: &Value) -> Result<()> {
    let (schema, fields) = schema();
    let i = Index::create_in_ram(schema);
    let s = i.reader()?.searcher();
    let m = Mapping::default();
    let ctx = crate::query::Ctx::new(fields, &m, &s, &[], dates::now_ms(), Default::default());
    ctx.parse(q).map(|_| ())
}

/// Those of every index.
pub fn fields() -> Fields {
    schema().1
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

/// What the current version of a document has to be for a write to happen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Check {
    /// `if_seq_no`: nobody may have written since this was read.
    pub seq: Option<u64>,
    /// `version_type=external`: the version to give it, and whether the same one is fine.
    pub external: Option<(u64, bool)>,
}

/// One write to an index.
pub enum Op {
    /// `source` is stored as is. `create` fails if the id exists.
    Index {
        id: Option<String>,
        source: String,
        create: bool,
        check: Check,
        routing: Option<String>,
    },
    Update {
        id: String,
        body: Value,
        check: Check,
        /// Where the document is, and what a new one gets.
        routing: Option<String>,
        /// Whether one that is there gets this routing too.
        moves: bool,
    },
    Delete {
        id: String,
        check: Check,
        routing: Option<String>,
    },
}

/// What became of a write.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub id: String,
    pub outcome: Outcome,
    pub stamp: Stamp,
    /// The index, if a pipeline chose another one than the request.
    pub place: Option<Arc<str>>,
}

/// A document read by id.
pub struct Doc {
    pub source: String,
    pub stamp: Stamp,
    pub routing: Option<String>,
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

/// A document for Tantivy, whose texts are only cut into words when one of its threads gets to it.
struct Built {
    doc: OnceLock<TantivyDocument>,
    raw: Mutex<Option<Raw>>,
}

/// What a document is made of.
struct Raw {
    fields: Fields,
    /// All but its texts.
    doc: TantivyDocument,
    texts: Texts,
}

impl Raw {
    fn finish(mut self) -> TantivyDocument {
        let cuts = self.texts.cut();
        if !cuts.list.is_empty() {
            self.doc.add_field_value(self.fields.text, Cutting::Texts(&cuts));
        }
        if cuts.list.iter().any(|c| c.length.is_some() || c.more.is_some()) {
            self.doc.add_field_value(self.fields.number, Cutting::Lengths(&cuts));
        }
        drop(cuts);
        self.doc
    }
}

/// What there is to index of a document: one for each object of its `nested` fields, and itself as the last.
fn raws(f: &Fields, m: &Mapping, id: &str, mut flat: Flat, size: usize) -> Result<Vec<Raw>> {
    for p in std::mem::take(&mut flat.ignored) {
        mapping::push(&mut flat.keyword, IGNORED, OwnedValue::Str(p));
    }
    if flat.children.len() > MAX_NESTED {
        let m = format!("The number of nested documents has exceeded the allowed limit of [{MAX_NESTED}].");
        return Err(EsError::bad("document_parsing_exception", m).into());
    }
    let make = |mut flat: Flat, size| -> Result<Raw> {
        let mut texts =
            if m.analyzed { m.texts(std::mem::take(&mut flat.text), size / 2) } else { Texts::default() };
        flat.weights.drain(..).for_each(|(path, l)| texts.place(&path, l));
        texts.check().map_err(|m| EsError::bad("illegal_argument_exception", m))?;
        let mut d = TantivyDocument::with_capacity(size);
        // The objects have the id too, so that they are deleted together.
        d.add_text(f.id, id);
        for n in flat.names {
            d.add_text(f.names, n);
        }
        for (field, vals) in [(f.text, flat.text), (f.keyword, flat.keyword), (f.number, flat.number)] {
            if !vals.is_empty() {
                d.add_field_value(field, &OwnedValue::Object(vals));
            }
        }
        Ok(Raw { fields: *f, doc: d, texts })
    };
    let children = std::mem::take(&mut flat.children);
    let mut out = children.into_iter().map(|c| make(c, 256)).collect::<Result<Vec<_>>>()?;
    out.push(make(flat, size)?);
    Ok(out)
}

type Members<'a> = Box<dyn Iterator<Item = (&'a str, Cutting<'a>)> + 'a>;

/// How Tantivy reads what texts were cut into.
#[derive(Clone, Copy, Debug)]
enum Cutting<'a> {
    Texts(&'a Cuts<'a>),
    Lengths(&'a Cuts<'a>),
    Text(&'a str),
    Length(u32),
}

impl<'a> tantivy::schema::Value<'a> for Cutting<'a> {
    type ArrayIter = std::iter::Empty<Self>;
    type ObjectIter = Members<'a>;

    fn as_value(&self) -> ReferenceValue<'a, Self> {
        match *self {
            Cutting::Texts(c) => {
                let one = |x: &'a Cut| (x.path(), Cutting::Text(&c.text[x.from..x.to]));
                let all: Members = Box::new(c.list.iter().map(one));
                ReferenceValue::Object(all)
            }
            Cutting::Lengths(c) => {
                let one = |x: &'a Cut| {
                    let length = x.length.map(|n| (x.length_name(), Cutting::Length(n)));
                    length.into_iter().chain(x.more.as_ref().map(|(name, n)| (&**name, Cutting::Length(*n))))
                };
                let all: Members = Box::new(c.list.iter().flat_map(one));
                ReferenceValue::Object(all)
            }
            Cutting::Text(s) => ReferenceValue::Leaf(ReferenceValueLeaf::Str(s)),
            Cutting::Length(n) => ReferenceValue::Leaf(ReferenceValueLeaf::I64(n.into())),
        }
    }
}

impl Built {
    fn get(&self) -> &TantivyDocument {
        self.doc.get_or_init(|| self.raw.lock().take().map(Raw::finish).unwrap_or_default())
    }
}

impl From<Raw> for Built {
    fn from(r: Raw) -> Built {
        Built { doc: OnceLock::new(), raw: Mutex::new(Some(r)) }
    }
}

struct Queued {
    doc: Built,
    size: usize,
    queue: Arc<Queue>,
}

impl Queued {
    fn new(doc: Built, size: usize, queue: &Arc<Queue>) -> Queued {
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
        self.doc.get().iter_fields_and_values()
    }

    fn into_tantivy_document(mut self) -> TantivyDocument {
        self.doc.get();
        self.doc.doc.take().unwrap_or_default()
    }
}

/// What documents have besides their fields.
struct Stamps {
    seq: Option<Column<i64>>,
    version: Option<Column<i64>>,
    routing: Option<StrColumn>,
}

/// A document that was written since the last commit.
#[derive(Clone)]
struct Fresh {
    source: Arc<str>,
    routing: Option<Arc<str>>,
}

struct WriteState {
    writer: Option<IndexWriter<Queued>>,
    queue: Arc<Queue>,
    wal: Wal,
    /// Set when the log holds writes the writer does not know about.
    replay: bool,
    /// Explicit ids written since the last commit; without a source it is a deletion.
    pending: HashMap<String, (Option<Fresh>, Stamp)>,
    pending_bytes: usize,
    next_seq: u64,
    /// The last entry of the cluster log that is in here.
    applied: u64,
    dirty_since: Option<Instant>,
    last_use: Instant,
    meta_dirty: bool,
    deleted: bool,
    /// A batch is being written.
    busy: bool,
    /// For a part: what its index knows. Fields that are not in here have to be learned there
    /// first, so that all parts see them alike.
    base: Option<Arc<Mapping>>,
    /// The same with the fields of documents that are waiting for that.
    learned: Option<Mapping>,
}

/// The setting with the groups that have the parts of an index.
const PARTS: &str = "pudu.parts";
/// The setting that says how fields are read, see `mapping::READS`. Indices of version 0.8 and older
/// do not have it, and go on as they were.
const READS: &str = "pudu.reads";
/// The alias that an index was made for by a rollover.
const ROLLS: &str = "pudu.rolls";
/// Settings that nobody can change from outside.
const OWN: [&str; 5] = [PARTS, READS, WORDS, blocks::CLOSED, ROLLS];

/// What is known about an index when it is created.
struct New {
    mapping: Mapping,
    settings: Value,
    uuid: String,
    created: i64,
    version: u64,
    part: Option<u32>,
}

/// What became of the writes to a part.
#[derive(Default)]
pub struct Wrote {
    /// The first of them. If there are less than there were writes, the others have to come again,
    /// after their index learned about the fields.
    pub done: Vec<Result<Done>>,
    pub news: Vec<(String, Value)>,
}

pub struct Idx {
    pub name: String,
    pub uuid: String,
    pub created: i64,
    /// Which part of an index this is. It then has the uuid of the index as its name.
    pub part: Option<u32>,
    /// If it is in another cluster. Then this only knows what its fields are.
    pub abroad: Option<abroad::Abroad>,
    /// The index itself, if this is what is left of it for somebody who does not see all fields. Then only the mapping
    /// is its own, and nothing can be read past that: it is asked for each field and for each document.
    pub whole: Option<Arc<Idx>>,
    /// The last entry of the cluster log that changed the settings or the mapping.
    version: AtomicU64,
    /// The last entry of the log with changes of the settings or the mapping that `meta.json` has, see `Engine::stamp`.
    saved: AtomicU64,
    /// What `meta.json` has to say as long as an entry that changes them is not done. After a crash it is carried out again,
    /// and those before it may be as well. They must not meet what came after them: somebody who was told that
    /// an index is blocked would have changed it.
    before: Mutex<Option<Value>>,
    /// Another one whenever the settings or the mapping change, see `abroad::turn`.
    turn: AtomicU64,
    /// What `mark` said, and when.
    told: Mutex<Option<(u64, String)>>,
    dir: PathBuf,
    pub fields: Fields,
    index: Index,
    reader: IndexReader,
    pub mapping: Arc<Current>,
    pub settings: Arc<RwLock<Value>>,
    write: Mutex<WriteState>,
    dirty: AtomicBool,
    last_commit: Mutex<Instant>,
    /// Whether it is closed, and what is blocked, see `blocks::of`.
    blocked: AtomicU8,
    /// Sequence numbers and versions, by segment.
    stamps: Mutex<HashMap<SegmentId, Arc<Stamps>>>,
    /// Who searches it.
    pub crew: Crew,
    pub begun: Begun,
    cfg: Arc<Config>,
}

/// How an index came to be open here.
#[derive(Clone, Default, Debug)]
pub struct Begun {
    /// When, in milliseconds since 1970, and how many it took.
    pub at: i64,
    pub took: u64,
    /// Whether it was made then, and not read from its files. These were as many, and as large.
    pub made: bool,
    pub files: usize,
    pub bytes: u64,
    /// How many writes came from its log. Nobody has counted those of parts.
    pub writes: Option<usize>,
}

/// Two merges wanted the same segments, and the other one was faster. Nothing is lost.
fn merged_already(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref(), Some(tantivy::TantivyError::InvalidArgument(_)))
}

/// Same default as `index.mapping.nested_objects.limit`.
const MAX_NESTED: usize = 10_000;

fn missing(id: &str) -> anyhow::Error {
    EsError::new(404, "document_missing_exception", format!("[{id}]: document missing")).into()
}

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

const CHARS: &[u8; 32] = b"0123456789abcdefghijklmnopqrstuv";

/// The part of an index with `n` of them that a document belongs to, by its routing or its id.
pub fn part_of(id: &str, n: u32) -> u32 {
    // Those that a part made up say which one it was.
    let b = id.as_bytes();
    if b.len() == 16 && b[0] == b's' {
        let digit = |b: u8| CHARS.iter().position(|c| *c == b).map(|n| n as u32);
        if let (Some(a), Some(b)) = (digit(b[1]), digit(b[2])) {
            return (a * 32 + b) % n;
        }
    }
    (crate::sketch::hash_bytes(b) >> 32) as u32 % n
}

/// Increasing ids: neighbours share a long prefix, which the term dictionary compresses well.
pub fn new_id() -> String {
    if let Some(n) = entry::next_id() {
        // Starts with a letter the ids of a single server do not reach before the year 2500.
        return format!(
            "o{}",
            (0..13).rev().map(|i| CHARS[(n >> (i * 5)) as usize & 31] as char).collect::<String>()
        );
    }
    let _ = NEXT_ID.compare_exchange(0, (dates::now_ms() as u64) << 20, Ordering::Relaxed, Ordering::Relaxed);
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    (0..13).rev().map(|i| CHARS[(n >> (i * 5)) as usize & 31] as char).collect()
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    // Hashes of passwords are among this.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(&tmp)?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    if let Some(d) = path.parent() {
        std::fs::File::open(d)?.sync_all()?;
    }
    Ok(())
}

/// Makes a directory that only its owner can look into.
pub(crate) fn private_dir(p: &Path) -> Result<()> {
    std::fs::create_dir_all(p)?;
    #[cfg(unix)]
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

impl Idx {
    fn open(dir: PathBuf, name: &str, create: Option<New>, cfg: Arc<Config>, crew: Crew) -> Result<Idx> {
        let mut begun = Begun { at: crate::dates::now_ms(), made: create.is_some(), ..Begun::default() };
        let t = Instant::now();
        let (schema, fields) = schema();
        let tdir = dir.join("index");
        let meta_path = dir.join("meta.json");
        let (index, mut mapping, settings, uuid, created, version, part);
        let mut saved = 0;
        if let Some(n) = create {
            // Built aside and renamed, so that a crash cannot leave half an index.
            let tmp = dir.with_file_name(format!("{TMP}{name}"));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(tmp.join("index"))?;
            let ts = IndexSettings {
                docstore_compression: Compressor::Zstd(ZstdCompressor {
                    compression_level: Some(cfg.storage.zstd_level),
                }),
                docstore_compress_dedicated_thread: std::thread::available_parallelism()
                    .is_ok_and(|n| n.get() > 1),
                docstore_blocksize: 32 * 1024,
                ..Default::default()
            };
            Index::builder().schema(schema).settings(ts).create_in_dir(tmp.join("index"))?;
            (mapping, settings, uuid, created) = (n.mapping, n.settings, n.uuid, n.created);
            (version, part) = (n.version, n.part);
            let meta = meta_json(&mapping, &settings, &uuid, created, version, part);
            write_atomic(&tmp.join("meta.json"), meta.to_string().as_bytes())?;
            std::fs::rename(&tmp, &dir)?;
            index = Index::open_in_dir(&tdir)?;
        } else {
            let meta: Value = serde_json::from_slice(&std::fs::read(&meta_path)?)
                .with_context(|| format!("{}", meta_path.display()))?;
            settings = flat_settings(&meta["settings"]);
            uuid = meta["uuid"].as_str().unwrap_or_default().to_string();
            created = meta["created"].as_i64().unwrap_or(0);
            version = meta["version"].as_u64().unwrap_or(0);
            saved = meta["saved"].as_u64().unwrap_or(0);
            part = meta["part"].as_u64().map(|p| p as u32);
            mapping = {
                let mut m = mapping_for(&cfg, meta["name"].as_str().unwrap_or(name), &settings)?;
                m.merge_saved(&meta["mappings"])?;
                m
            };
            index = Index::open_in_dir(&tdir)?;
        }
        index.tokenizers().register(TOKENIZER, if mapping.analyzed { unpack() } else { analyzer() });
        // Log generation, next sequence number, last cluster entry. Version 0.1 had only the first.
        let payload = index.load_metas()?.payload.unwrap_or_default();
        let mut numbers = payload.split(':').map(|p| p.parse::<u64>().ok());
        let mut next = || numbers.next().flatten();
        let (committed, next_seq, applied) = (next(), next(), next().unwrap_or(0));
        let mut wal = Wal::open(&dir, committed)?;
        // Documents in the log are read when something needs them. But what they added to the mapping can be asked
        // without them, and decides what may be added now. A part has all of it, see `WriteState::learned`.
        let mut learned = false;
        begun.writes = (wal.len == 0 || part.is_none()).then_some(0);
        if wal.len > 0 && part.is_none() {
            let records = wal.replay()?;
            begun.writes = Some(records.iter().filter(|r| !matches!(r, Record::Mark(_))).count());
            for r in records {
                let Record::Index { id, source, routing, .. } = r else { continue };
                let doc: Map<String, Value> = serde_json::from_str(&source).unwrap_or_default();
                // If one does not fit, that is said when it is read for good.
                learned |= mapping.flatten(&doc, &mut Flat::of(&id, routing.as_deref())).unwrap_or(false);
            }
        }
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .doc_store_cache_num_blocks(8)
            .try_into()?;
        let replay = wal.len > 0;
        let next_seq = next_seq
            .unwrap_or_else(|| reader.searcher().segment_readers().iter().map(|s| s.max_doc() as u64).sum());
        let base = part.map(|_| Arc::new(mapping.clone()));
        if !begun.made {
            let sizes = std::fs::read_dir(&tdir)?.flatten().map(|f| f.metadata().map_or(0, |m| m.len()));
            (begun.files, begun.bytes) = sizes.fold((0, 0), |a, b| (a.0 + 1, a.1 + b));
        }
        begun.took = t.elapsed().as_millis() as u64;
        Ok(Idx {
            part,
            abroad: None,
            whole: None,
            turn: AtomicU64::new(abroad::turn()),
            told: Mutex::default(),
            version: AtomicU64::new(version),
            saved: AtomicU64::new(saved),
            before: Mutex::default(),
            blocked: AtomicU8::new(blocks::of(&settings)),
            stamps: Default::default(),
            name: name.to_string(),
            uuid,
            created,
            dir,
            fields,
            index,
            reader,
            mapping: Arc::new(Current::new(mapping)),
            settings: Arc::new(RwLock::new(settings)),
            dirty: AtomicBool::new(replay),
            write: Mutex::new(WriteState {
                writer: None,
                queue: Default::default(),
                wal,
                replay,
                pending: HashMap::new(),
                pending_bytes: 0,
                next_seq,
                applied,
                dirty_since: replay.then(Instant::now),
                last_use: Instant::now(),
                meta_dirty: learned,
                deleted: false,
                busy: false,
                base,
                learned: None,
            }),
            last_commit: Mutex::new(Instant::now() - Duration::from_secs(3600)),
            crew,
            begun,
            cfg,
        })
    }

    /// The one that has the data.
    fn data(&self) -> &Idx {
        self.whole.as_deref().unwrap_or(self)
    }

    /// What `meta.json` says about it.
    fn meta(&self) -> Value {
        let (m, s) = (self.mapping.read(), self.settings.read());
        let mut b = meta_json(&m, &s, &self.uuid, self.created, self.version(), self.part);
        match self.saved.load(Ordering::Acquire) {
            0 => {}
            n => b["saved"] = json!(n),
        }
        b
    }

    fn save_meta(&self) -> Result<()> {
        let before = self.before.lock();
        let b = before.as_ref().map_or_else(|| self.meta(), Value::clone);
        write_atomic(&self.dir.join("meta.json"), b.to_string().as_bytes())
    }

    /// To be called before a request changes the settings or the mapping, and `save` after that.
    fn prepare(&self, w: &mut WriteState) -> Result<()> {
        // What was written before this has to be on disk first.
        w.wal.sync()?;
        if entry::index() > 0 {
            self.before.lock().get_or_insert_with(|| self.meta());
            entry::alter();
        }
        Ok(())
    }

    /// Saves what somebody changed, or leaves that to `Engine::stamp`.
    fn save(&self) -> Result<()> {
        self.changed();
        if entry::index() > 0 {
            return Ok(());
        }
        self.save_meta()
    }

    /// To be called when the state has on disk what an entry changed.
    fn settle(&self) -> Result<()> {
        let mut before = self.before.lock();
        *before = None;
        write_atomic(&self.dir.join("meta.json"), self.meta().to_string().as_bytes())
    }

    /// Brings `meta.json` to where the state is, if a crash came between them.
    fn repair(dir: &Path, new: &Value) -> Result<()> {
        let p = dir.join("meta.json");
        let old: Value =
            serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("{}", p.display()))?;
        if old["saved"] == new["saved"] {
            // What documents added to the mapping since then is only there.
            return Ok(());
        }
        write_atomic(&p, new.to_string().as_bytes())
    }

    /// Changes with the settings and the mapping.
    pub fn version(&self) -> u64 {
        self.data().version.load(Ordering::Acquire)
    }

    fn changed(&self) {
        self.version.fetch_max(entry::index(), Ordering::AcqRel);
        self.turned();
    }

    /// To be called after a change to the settings or the mapping.
    fn turned(&self) {
        self.turn.store(abroad::turn(), Ordering::Release);
    }

    /// Everything a part has to know about its index.
    pub fn about(&self) -> (u64, Value) {
        // It may be newer than it says, but not older.
        let (v, s, m) = (self.version(), self.settings.read().clone(), self.mapping.read().to_json());
        (v, json!({"name": self.name, "created": self.created, "settings": s, "mappings": m}))
    }

    /// The groups that have the parts of this index. `None` if it is not divided.
    pub fn groups(&self) -> Option<Vec<u32>> {
        let s = self.settings.read();
        let l = setting(&s, PARTS)?.as_array()?;
        Some(l.iter().filter_map(|g| g.as_u64().map(|g| g as u32)).collect())
    }

    /// Another group has a part from now on.
    pub fn move_part(&self, from: u32, to: u32) -> Result<()> {
        let Some(mut l) = self.groups().filter(|l| l.contains(&from)) else { return Ok(()) };
        guard(&self.cfg)?;
        let mut w = self.write.lock();
        self.prepare(&mut w)?;
        l.iter_mut().filter(|g| **g == from).for_each(|g| *g = to);
        if let Some(o) = self.settings.write().as_object_mut() {
            o.insert(PARTS.into(), json!(l));
        }
        self.save()
    }

    /// How many parts the index has, and on how many nodes each of them is. One that is not divided
    /// counts as one part, however many nodes have it.
    pub fn spread(&self) -> (usize, usize) {
        if let Some(a) = &self.abroad {
            return (a.places, 1);
        }
        let copies = self.cfg.cluster.as_ref().and_then(|c| c.copies);
        self.groups().map_or((1, 1), |g| (g.len(), copies.unwrap_or(1)))
    }

    /// The name that clients know, also for a part.
    fn title(&self) -> String {
        self.mapping.read().index.clone()
    }

    /// An id for a document that came without one.
    fn new_id(&self) -> String {
        match self.part {
            // The others count for themselves.
            Some(p) => {
                let digit = |n: u32| CHARS[n as usize & 31] as char;
                format!("s{}{}{}", digit(p >> 5), digit(p), &new_id()[1..])
            }
            None => new_id(),
        }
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
            if enrich::origin(&self.name).is_some() {
                // All of them are merged at the end, in their order.
                writer.set_merge_policy(Box::new(NoMergePolicy));
            } else {
                let mut mp = LogMergePolicy::default();
                // The policy merges about ten segments of similar size at a time.
                mp.set_max_docs_before_merge(self.cfg.storage.merge_docs() / 10);
                mp.set_del_docs_ratio_before_merge(0.3);
                writer.set_merge_policy(Box::new(mp));
            }
            w.writer = Some(writer);
            w.replay |= w.dirty_since.is_some();
        }
        if w.replay {
            // These were taken already.
            let base = w.base.take();
            let r = self.replay(w);
            w.base = base;
            r?;
            w.replay = false;
            w.dirty_since.get_or_insert_with(Instant::now);
            self.dirty.store(true, Ordering::Release);
        }
        Ok(())
    }

    fn replay(&self, w: &mut WriteState) -> Result<()> {
        w.pending.clear();
        w.pending_bytes = 0;
        for r in w.wal.replay()? {
            match r {
                Record::Index { id, fresh, source, stamp, routing } => {
                    let stamp = stamp.unwrap_or(Stamp { seq: w.next_seq, version: 1 });
                    w.next_seq = w.next_seq.max(stamp.seq + 1);
                    let routing = routing.as_deref();
                    let doc = self.build(&id, &source, stamp, routing, w)?;
                    self.put(w, (&id, fresh), (&source, routing), stamp, doc)?;
                }
                Record::Delete { id, stamp } => {
                    let stamp = stamp.unwrap_or(Stamp { seq: w.next_seq, version: 1 });
                    w.next_seq = w.next_seq.max(stamp.seq + 1);
                    self.remove(w, &id, stamp)?;
                }
                Record::Mark(n) => w.applied = w.applied.max(n),
            }
        }
        Ok(())
    }

    /// The document to index, after the objects of its `nested` fields. Nothing if the index has to
    /// learn about it first, see `WriteState::learned`.
    fn build(
        &self,
        id: &str,
        source: &str,
        stamp: Stamp,
        routing: Option<&str>,
        w: &mut WriteState,
    ) -> Result<Vec<Built>> {
        let parsed: Map<String, Value> = serde_json::from_str(source)
            .map_err(|e| EsError::bad("document_parsing_exception", format!("failed to parse: {e}")))?;
        let mut flat = Flat::of(id, routing);
        // The mapping rarely changes, but finding out needs a full pass, so take the write lock.
        // Nobody else writes to this index now, and those who read it hold up nobody, see `Current`.
        let changed = {
            let mut m = self.mapping.write();
            let r = m.flatten(&parsed, &mut flat);
            match &w.base {
                Some(b) if !matches!(r, Ok(false)) => {
                    let new = std::mem::replace(&mut *m, (**b).clone());
                    if r.is_ok() {
                        w.learned = Some(new);
                        return Ok(vec![]);
                    }
                }
                _ => {}
            }
            r.map_err(mapping::unfit)?
        };
        w.meta_dirty |= changed;
        if changed {
            self.turned();
        }
        if let Some(r) = routing {
            mapping::push(&mut flat.keyword, ROUTING, OwnedValue::Str(r.into()));
        }
        flat.number.push((SEQ_NO.into(), OwnedValue::I64(stamp.seq as i64)));
        if stamp.version != 1 {
            flat.number.push((VERSION.into(), OwnedValue::I64(stamp.version as i64)));
        }
        let f = &self.fields;
        let m = self.mapping.read();
        let mut out = raws(f, &m, id, flat, source.len() * 3 + 256)?;
        let d = &mut out.last_mut().context("a document is at least one")?.doc;
        match &m.source {
            None => d.add_bytes(f.source, source.as_bytes()),
            Some(s) => {
                let all = Value::Object(parsed);
                d.add_bytes(f.source, source_part(s, &all).as_bytes());
                if m.keeps() {
                    let mut own = Map::new();
                    crate::search::flat(&all, "", &mut |p, v| {
                        if m.is_stored(p) {
                            let l = own.entry(p).or_insert_with(|| json!([]));
                            l.as_array_mut().into_iter().for_each(|l| l.push(v.clone()));
                        }
                    });
                    d.add_bytes(f.source, Value::Object(own).to_string().as_bytes());
                }
            }
        }
        drop(m);
        Ok(out.into_iter().map(Built::from).collect())
    }

    fn put(
        &self,
        w: &mut WriteState,
        (id, fresh): (&str, bool),
        (source, routing): (&str, Option<&str>),
        stamp: Stamp,
        mut docs: Vec<Built>,
    ) -> Result<()> {
        let writer = w.writer.as_ref().unwrap();
        if !fresh {
            writer.delete_term(Term::from_field_text(self.fields.id, id));
            w.pending_bytes += source.len() + id.len() + 64;
            let seen = match &self.mapping.read().source {
                None => source.into(),
                Some(s) => serde_json::from_str(source).map(|v| source_part(s, &v))?.into(),
            };
            w.pending.insert(
                id.to_string(),
                (Some(Fresh { source: seen, routing: routing.map(Into::into) }), stamp),
            );
        }
        w.queue.wait();
        let last = docs.pop().map(|d| Queued::new(d, source.len(), &w.queue));
        if docs.is_empty() {
            last.map(|d| writer.add_document(d)).transpose()?;
        } else {
            // One batch, so that they end up next to each other.
            let parts = docs.into_iter().map(|d| Queued::new(d, 0, &w.queue)).chain(last);
            writer.run(parts.map(UserOperation::Add).collect::<Vec<_>>())?;
        }
        Ok(())
    }

    fn remove(&self, w: &mut WriteState, id: &str, stamp: Stamp) -> Result<()> {
        w.writer.as_ref().unwrap().delete_term(Term::from_field_text(self.fields.id, id));
        w.pending_bytes += id.len() + 64;
        w.pending.insert(id.to_string(), (None, stamp));
        Ok(())
    }

    /// Whether documents can be shown.
    pub fn keeps_source(&self) -> bool {
        self.mapping.read().source != Some(SourceFilter::None)
    }

    /// Whether writes are allowed.
    pub fn check_blocks(&self) -> Result<()> {
        Ok(self.check(blocks::WRITE | blocks::OPEN)?)
    }

    /// The same as `apply` for a part. With `last` it learns about new fields by itself, because
    /// the index will not.
    pub fn apply_part(&self, ops: Vec<Op>, last: bool) -> Result<Wrote> {
        let base = {
            let mut w = self.write.lock();
            w.learned = None;
            if last {
                w.base.take()
            } else {
                None
            }
        };
        let r = self.apply(ops);
        let mut w = self.write.lock();
        w.base = base.or(w.base.take());
        let news = match (w.learned.take(), &w.base) {
            (Some(l), Some(b)) => l.news(b),
            _ => vec![],
        };
        Ok(Wrote { done: r?, news })
    }

    /// A part gets to know what is new about its index.
    fn update(&self, version: u64, about: &Value) -> Result<()> {
        let mut w = self.write.lock();
        // What was written before this has to be on disk first.
        w.wal.sync()?;
        let s = flat_settings(&about["settings"]);
        let m = part_mapping(&self.cfg, about)?;
        self.blocked.store(blocks::of(&s), Ordering::Relaxed);
        w.base = Some(Arc::new(m.clone()));
        *self.settings.write() = s;
        *self.mapping.write() = m;
        self.turned();
        self.version.store(version, Ordering::Release);
        self.save_meta()
    }

    /// Fields that came with documents of a part.
    pub fn learn(&self, fields: &[(String, Value)]) -> Result<()> {
        guard(&self.cfg)?;
        let mut w = self.write.lock();
        w.wal.sync()?;
        let mut m = self.mapping.write();
        if fields.iter().fold(false, |any, (p, d)| m.learn(p, d) | any) {
            drop(m);
            self.changed();
            self.save_meta()?;
        }
        Ok(())
    }

    /// Applies writes in order. Each one succeeds or fails alone; the outer error means that
    /// nothing was acknowledged (disk full, index deleted).
    pub fn apply(&self, ops: Vec<Op>) -> Result<Vec<Result<Done>>> {
        guard(&self.cfg)?;
        self.check_blocks()?;
        let mut w = self.write.lock();
        let w = &mut *w;
        if std::mem::take(&mut w.busy) {
            // The last batch ended in a panic, halfway through.
            w.wal.discard();
            w.writer = None;
            w.replay = true;
        }
        self.ensure_writer(w)?;
        if entry::index() > 0 && entry::index() <= w.applied {
            // Seen before a restart. Nobody waits for the answer.
            entry::go_to(entry::place() + ops.len() as u64);
            let done = |id| Done { id, outcome: Outcome::Noop, stamp: Stamp::default(), place: None };
            return Ok(ops.iter().map(|_| Ok(done(String::new()))).collect());
        }
        w.busy = true;
        let r = self.apply_locked(w, ops);
        w.busy = false;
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

    fn apply_locked(&self, w: &mut WriteState, ops: Vec<Op>) -> Result<Vec<Result<Done>>> {
        let mut out = Vec::with_capacity(ops.len());
        let (place, n) = (entry::place(), ops.len() as u64);
        for (i, op) in ops.into_iter().enumerate() {
            if w.learned.is_some() {
                self.look_at(w, op)?;
                continue;
            }
            entry::go_to(place + i as u64);
            let (id, source, create, check, routing) = match op {
                Op::Index { id, source, create, check, routing } => (id, source, create, check, routing),
                Op::Update { id, body, check, routing, moves } => {
                    if let Err(e) = self.current(w, &id).and_then(|c| check.test(&id, c)) {
                        out.push(Err(e));
                        continue;
                    }
                    let (old, merged) = self.merge_update(w, &id, body)?;
                    match merged {
                        Ok(Merged::Write(source)) => {
                            let r = old.map_or(routing.clone(), |d| d.routing_after(&routing, moves));
                            (Some(id), source, false, Check::default(), r)
                        }
                        Ok(Merged::Delete) => {
                            let d = self.delete_one(w, id)?;
                            out.push(Ok(d));
                            continue;
                        }
                        Ok(Merged::None) => {
                            let stamp = self.current(w, &id)?.unwrap_or_default();
                            out.push(Ok(Done { id, outcome: Outcome::Noop, stamp, place: None }));
                            continue;
                        }
                        Err(e) => {
                            out.push(Err(e));
                            continue;
                        }
                    }
                }
                Op::Delete { id, check, .. } => {
                    let r = self.current(w, &id).and_then(|c| check.test(&id, c));
                    out.push(match r {
                        Ok(()) => Ok(self.delete_one(w, id)?),
                        Err(e) => Err(e),
                    });
                    continue;
                }
            };
            let fresh = id.is_none();
            let id = id.unwrap_or_else(|| self.new_id());
            if id.is_empty() || id.len() > 512 {
                out.push(Err(
                    EsError::bad("illegal_argument_exception", "id must be 1 to 512 bytes long").into()
                ));
                continue;
            }
            let current = if fresh { None } else { self.current(w, &id)? };
            if let (Some(c), true) = (current, create) {
                let msg = format!(
                    "[{id}]: version conflict, document already exists (current version [{}])",
                    c.version
                );
                out.push(Err(conflict(msg)));
                continue;
            }
            if let Err(e) = check.test(&id, current) {
                out.push(Err(e));
                continue;
            }
            let version = check.external.map_or(current.map_or(1, |c| c.version + 1), |e| e.0);
            let stamp = Stamp { seq: w.next_seq, version };
            if routing.as_ref().is_some_and(|r| r.len() > routes::MAX_ROUTING) {
                let m = format!("[routing] must not be longer than {} bytes", routes::MAX_ROUTING);
                out.push(Err(EsError::bad("illegal_argument_exception", m).into()));
                continue;
            }
            let routing = routing.as_deref();
            let doc = match self.build(&id, &source, stamp, routing, w) {
                Ok(d) => d,
                Err(e) => {
                    out.push(Err(e));
                    continue;
                }
            };
            if w.learned.is_some() {
                continue;
            }
            w.next_seq += 1;
            w.wal.buffer(if fresh { OP_FRESH } else { OP_INDEX }, &id, stamp, routing, source.as_bytes());
            self.put(w, (&id, fresh), (&source, routing), stamp, doc)?;
            let outcome = if current.is_some() { Outcome::Updated } else { Outcome::Created };
            out.push(Ok(Done { id, outcome, stamp, place: None }));
        }
        entry::go_to(place + n);
        w.wal.mark(entry::index());
        w.applied = w.applied.max(entry::index());
        // The log of the cluster has it on disk already.
        w.wal.flush(self.cfg.storage.durability == Durability::Request && entry::index() == 0)?;
        if w.wal.len > 0 {
            w.dirty_since.get_or_insert_with(Instant::now);
            self.dirty.store(true, Ordering::Release);
        }
        Ok(out)
    }

    /// Finds out about the fields of a write that has to wait.
    fn look_at(&self, w: &mut WriteState, op: Op) -> Result<()> {
        let source = match op {
            Op::Index { source, .. } => source,
            Op::Update { id, body, .. } => match self.merge_update(w, &id, body)?.1 {
                Ok(Merged::Write(s)) => s,
                _ => return Ok(()),
            },
            Op::Delete { .. } => return Ok(()),
        };
        if let (Some(m), Ok(doc)) = (&mut w.learned, serde_json::from_str(&source)) {
            // It will fail again when its turn comes.
            let _ = m.flatten(&doc, &mut Flat::default());
        }
        Ok(())
    }

    fn delete_one(&self, w: &mut WriteState, id: String) -> Result<Done> {
        let current = self.current(w, &id)?;
        let stamp = Stamp { seq: w.next_seq, version: current.map_or(1, |c| c.version + 1) };
        let outcome = if current.is_some() { Outcome::Deleted } else { Outcome::NotFound };
        if current.is_some() {
            w.next_seq += 1;
            w.wal.buffer(OP_DELETE, &id, stamp, None, b"");
            self.remove(w, &id, stamp)?;
        }
        Ok(Done { id, outcome, stamp, place: None })
    }

    /// The last write of a document, `None` if there is none or it was a deletion.
    fn current(&self, w: &WriteState, id: &str) -> Result<Option<Stamp>> {
        if let Some((doc, stamp)) = w.pending.get(id) {
            return Ok(doc.as_ref().map(|_| *stamp));
        }
        let s = self.reader.searcher();
        find_id(&s, self.fields.id, id)?.map(|a| self.stamp(&s, a)).transpose()
    }

    fn stamp_columns(&self, r: &tantivy::SegmentReader) -> tantivy::Result<Arc<Stamps>> {
        let open = |f: &str| {
            Ok::<_, tantivy::TantivyError>(match Col::open(r, &Target::Long(f.into()))? {
                Col::I(c) => Some(c),
                _ => None,
            })
        };
        let mut m = self.data().stamps.lock();
        if let Some(c) = m.get(&r.segment_id()) {
            return Ok(c.clone());
        }
        let routing = match Col::open(r, &Target::Keyword(ROUTING.into()))? {
            Col::S(_, c) => Some(c),
            _ => None,
        };
        let c = Arc::new(Stamps { seq: open(SEQ_NO)?, version: open(VERSION)?, routing });
        m.insert(r.segment_id(), c.clone());
        Ok(c)
    }

    /// The sequence number and version of a stored document.
    pub fn stamp(&self, s: &Searcher, a: DocAddress) -> Result<Stamp> {
        let cols = self.stamp_columns(s.segment_reader(a.segment_ord))?;
        let get =
            |c: &Option<Column<i64>>, or| c.as_ref().and_then(|c| c.first(a.doc_id)).map_or(or, |v| v as u64);
        Ok(Stamp { seq: get(&cols.seq, 0), version: get(&cols.version, 1) })
    }

    fn doc(&self, s: &Searcher, a: DocAddress) -> Result<Doc> {
        let (source, stamp) = (stored(s, &self.mapping.read(), a)?.1, self.stamp(s, a)?);
        Ok(Doc { source, stamp, routing: self.routing(s, a)? })
    }

    /// The place of every segment when they are put in the order they were written, so that
    /// documents that are sorted alike come in that order. Tantivy puts the largest first.
    pub fn ranks(&self, s: &Searcher) -> tantivy::Result<Vec<u32>> {
        let first = |r| Ok(self.stamp_columns(r)?.seq.as_ref().map_or(0, |c| c.min_value()));
        Ok(in_order(s.segment_readers().iter().map(first).collect::<tantivy::Result<_>>()?))
    }

    /// What a partial update makes of a document, and what it was before.
    fn merge_update(&self, w: &WriteState, id: &str, body: Value) -> Result<(Option<Doc>, Result<Merged>)> {
        let old = match w.pending.get(id) {
            Some((d, stamp)) => d.as_ref().map(|d| d.doc(*stamp)),
            None => {
                let s = self.reader.searcher();
                find_id(&s, self.fields.id, id)?.map(|a| self.doc(&s, a)).transpose()?
            }
        };
        let new = merged(&self.title(), id, old.as_ref(), &body)?;
        Ok((old, new))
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
            pc.set_payload(&format!("{}:{}:{}", w.wal.generation, w.next_seq, w.applied));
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
        self.stamps.lock().clear();
        w.pending = HashMap::new();
        w.pending_bytes = 0;
        w.dirty_since = None;
        self.dirty.store(false, Ordering::Release);
        *self.last_commit.lock() = Instant::now();
        Ok(())
    }

    /// Drops what is only kept to be faster.
    pub fn forget(&self) -> Result<()> {
        self.data().stamps.lock().clear();
        Ok(())
    }

    /// Makes all acknowledged writes visible to searches.
    pub fn refresh(&self) -> Result<()> {
        if let Some(w) = &self.whole {
            return w.refresh();
        }
        if self.dirty.load(Ordering::Acquire) {
            self.commit_locked(&mut self.write.lock(), false)?;
        }
        Ok(())
    }

    /// A snapshot to search. Writes are committed lazily, when somebody searches, instead of
    /// every second: ingestion nobody is watching makes fewer and larger segments.
    pub fn searcher(&self) -> Result<Searcher> {
        if let Some(w) = &self.whole {
            return w.searcher();
        }
        let max_age = Duration::from_millis(self.cfg.storage.refresh_interval_ms);
        if self.dirty.load(Ordering::Acquire) && self.last_commit.lock().elapsed() >= max_age {
            self.refresh()?;
        }
        Ok(self.reader.searcher())
    }

    /// The current snapshot, without committing anything.
    pub fn snapshot(&self) -> Searcher {
        if let Some(w) = &self.whole {
            return w.snapshot();
        }
        self.reader.searcher()
    }

    pub fn tantivy(&self) -> &Index {
        &self.data().index
    }

    /// Reads a document by id, including writes that are not searchable yet.
    pub fn get(&self, id: &str) -> Result<Option<Doc>> {
        if let Some(w) = &self.whole {
            let shown = |d: Doc| Doc { source: self.mapping.read().source_seen(d.source), ..d };
            return Ok(w.get(id)?.map(shown));
        }
        if self.dirty.load(Ordering::Acquire) {
            let mut w = self.write.lock();
            self.ensure_writer(&mut w)?;
            if let Some((d, stamp)) = w.pending.get(id) {
                return Ok(d.as_ref().map(|d| d.doc(*stamp)));
            }
            let s = self.reader.searcher();
            if let Some(a) = find_id(&s, self.fields.id, id)? {
                return Ok(Some(self.doc(&s, a)?));
            }
            // It may have a generated id, which only the writer knows.
            self.commit_locked(&mut w, false)?;
        }
        let s = self.reader.searcher();
        find_id(&s, self.fields.id, id)?.map(|a| self.doc(&s, a)).transpose()
    }

    pub fn delete_by_query(&self, q: &Value) -> Result<usize> {
        // This finds whatever is there, also by fields that somebody may not see.
        ensure!(self.whole.is_none(), "[{}] is only a part of an index", self.name);
        guard(&self.cfg)?;
        if blocks::are_known() {
            self.check_blocks()?;
        }
        let mut w = self.write.lock();
        self.ensure_writer(&mut w)?;
        if entry::index() > 0 && entry::index() <= w.applied {
            return Ok(0);
        }
        self.commit_locked(&mut w, false)?;
        let s = self.reader.searcher();
        let (q, failure) = crate::search::query_for(self, &s, q)?;
        // Scripts and the objects of nested fields need more than what a deletion can do.
        let by_id = self.mapping.read().has_nested() || !simple(&*q);
        let found = if by_id {
            self.crew.search(&s, &q, &tantivy::collector::DocSetCollector)?
        } else {
            Default::default()
        };
        let n = if by_id { found.len() } else { self.crew.search(&s, &q, &tantivy::collector::Count)? };
        failure.check()?;
        if n > 0 {
            let writer = w.writer.as_ref().unwrap();
            for a in found {
                let id = stored_id(&s, a)?;
                writer.delete_term(Term::from_field_text(self.fields.id, &id));
            }
            if !by_id {
                writer.delete_query(q)?;
            }
            w.next_seq += n as u64;
            w.applied = w.applied.max(entry::index());
            // Not in the log, so it has to be committed before it is acknowledged.
            self.commit_locked(&mut w, true)?;
        } else if entry::index() > 0 {
            // Doing it again after a restart might find something written later.
            w.wal.mark(entry::index());
            w.applied = entry::index();
            w.wal.flush(false)?;
        }
        Ok(n)
    }

    /// Merges into as few segments as memory allows, usually one. Writes go on meanwhile.
    pub fn force_merge(&self) -> Result<()> {
        if let Some(w) = &self.whole {
            return w.force_merge();
        }
        for left in (0..100).rev() {
            match self.merge_all() {
                // One that the server had begun by itself took some of the segments. It is done now,
                // or about to write down which ones there are.
                Err(e) if left > 0 && merged_already(&e) => std::thread::sleep(Duration::from_millis(50)),
                // What it made of them is still to be merged.
                Ok(false) => {}
                r => return r.map(|_| ()),
            }
        }
        Ok(())
    }

    /// False if others merged some of the segments meanwhile.
    fn merge_all(&self) -> Result<bool> {
        let mut own = true;
        let mut segments = {
            let mut w = self.write.lock();
            self.ensure_writer(&mut w)?;
            self.commit_locked(&mut w, false)?;
            self.index.searchable_segment_metas()?
        };
        if enrich::origin(&self.name).is_some() {
            self.reader.reload()?;
            let s = self.reader.searcher();
            let l: HashMap<_, _> =
                s.segment_readers().iter().map(|r| r.segment_id()).zip(self.ranks(&s)?).collect();
            segments.sort_by_key(|s| l.get(&s.id()).copied());
        } else {
            segments.sort_by_key(|s| s.num_docs());
        }
        while !segments.is_empty() {
            let mut docs = 0;
            let fits = segments.iter().take_while(|s| {
                docs += s.num_docs() as usize;
                docs <= self.cfg.storage.merge_docs()
            });
            let n = fits.count().max(1);
            let group: Vec<_> = segments.drain(..n).collect();
            if n > 1 || group[0].has_deletes() {
                let mut w = self.write.lock();
                self.ensure_writer(&mut w)?;
                // The merge policy may have been faster.
                let there: Vec<SegmentId> = self.index.searchable_segment_ids()?;
                let group: Vec<SegmentId> =
                    group.iter().map(|s| s.id()).filter(|s| there.contains(s)).collect();
                own &= group.len() == n;
                if group.is_empty() {
                    continue;
                }
                let merge = w.writer.as_mut().unwrap().merge(&group);
                drop(w);
                merge.wait()?;
            }
        }
        let mut w = self.write.lock();
        self.ensure_writer(&mut w)?;
        w.writer.as_ref().unwrap().garbage_collect_files().wait()?;
        self.reader.reload()?;
        Ok(own)
    }

    /// Not part of what a wildcard means.
    pub fn hidden(&self) -> bool {
        if self.is_restoring() {
            return true;
        }
        match setting(&self.settings.read(), "hidden") {
            Some(v) => is_on(Some(v)),
            None => self.name.starts_with('.'),
        }
    }

    /// Changes settings; `null` removes one.
    pub fn put_settings(&self, new: &Value) -> Result<()> {
        if let Some(w) = &self.whole {
            return w.put_settings(new);
        }
        guard(&self.cfg)?;
        let mut w = self.write.lock();
        self.prepare(&mut w)?;
        let new = flat_settings(new);
        if self.mapping.read().analyzed {
            // The words that are in the index already were made with these.
            let now = self.settings.read();
            let fixed = |k: &str| k.starts_with("analysis.") || k.starts_with("similarity.");
            let l = new.as_object().into_iter().flatten();
            let l: Vec<String> = l
                .filter(|(k, v)| fixed(k) && now.get(k).unwrap_or(&Value::Null) != *v)
                .map(|(k, _)| format!("index.{k}"))
                .collect();
            if !l.is_empty() {
                let m = format!(
                    "Can't update non dynamic settings [[{}]] for open indices [[{}/{}]]",
                    l.join(", "),
                    self.name,
                    self.uuid
                );
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        {
            let mut s = self.settings.write();
            blocks::change(&mut s, new.as_object().unwrap_or(&Map::new()));
            self.blocked.store(blocks::of(&s), Ordering::Relaxed);
            let m = mapping_for(&self.cfg, &self.name, &s)?;
            let mut cur = self.mapping.write();
            cur.max_fields = m.max_fields;
            cur.reject_malformed = m.reject_malformed;
            cur.ignore_beyond = m.ignore_beyond;
            cur.coerce = m.coerce;
            (cur.usual, cur.lenient) = (m.usual, m.lenient);
        }
        self.save()
    }

    pub fn put_mapping(&self, m: &Value) -> Result<()> {
        if let Some(w) = &self.whole {
            return w.put_mapping(m);
        }
        guard(&self.cfg)?;
        // Same order as in `apply`: the writer lock first.
        let mut w = self.write.lock();
        self.prepare(&mut w)?;
        self.mapping.write().merge_json(m).map_err(|e| {
            e.downcast().unwrap_or_else(|e| EsError::bad("illegal_argument_exception", e.to_string()))
        })?;
        self.save()
    }

    /// Size on disk.
    pub fn bytes(&self) -> u64 {
        dir_size(&self.data().dir)
    }

    /// Counts what a search would see now.
    pub fn stats(&self) -> IdxStats {
        let s = self.searcher().unwrap_or_else(|_| self.snapshot());
        let segs = s.segment_readers();
        IdxStats {
            docs: s.num_docs(),
            deleted: segs.iter().map(|s| s.num_deleted_docs() as u64).sum(),
            segments: segs.len(),
            bytes: self.bytes(),
        }
    }

    /// How large each segment is. The names of its files begin with its id.
    pub fn sizes(&self) -> BTreeMap<String, u64> {
        let mut out = BTreeMap::new();
        for f in std::fs::read_dir(self.data().dir.join("index")).into_iter().flatten().flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let id = name.split('.').next().unwrap_or_default().to_string();
            *out.entry(id).or_insert(0) += f.metadata().map_or(0, |m| m.len());
        }
        out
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

    /// Links what belongs to the current state into another directory.
    pub fn freeze(&self, to: &Path) -> Result<()> {
        let mut w = self.write.lock();
        if w.deleted {
            return Err(EsError::index_not_found(&self.name).into());
        }
        if w.dirty_since.is_some() {
            self.commit_locked(&mut w, true)?;
        }
        std::fs::create_dir_all(to)?;
        std::fs::copy(self.dir.join("meta.json"), to.join("meta.json"))?;
        let (from, into) = (self.dir.join("index"), to.join("index"));
        // Merges go on. As long as the list of segments is the same, its files are there.
        for _ in 0..100 {
            let meta = std::fs::read(from.join("meta.json"))?;
            let mut files: Vec<PathBuf> = Vec::new();
            for s in &self.index.load_metas()?.segments {
                use tantivy::index::SegmentComponent::*;
                files.extend(
                    [Postings, Positions, FastFields, FieldNorms, Terms, Store].map(|c| s.relative_path(c)),
                );
                files.extend(s.has_deletes().then(|| s.relative_path(Delete)));
            }
            let _ = std::fs::remove_dir_all(&into);
            std::fs::create_dir_all(&into)?;
            let linked = files.iter().try_for_each(|f| std::fs::hard_link(from.join(f), into.join(f)));
            if linked.is_ok() && std::fs::read(from.join("meta.json"))? == meta {
                std::fs::write(into.join("meta.json"), &meta)?;
                // What Tantivy may delete one day.
                files.push("meta.json".into());
                std::fs::write(into.join(".managed.json"), serde_json::to_vec(&files)?)?;
                return Ok(());
            }
        }
        bail!("the segments keep changing")
    }

    fn close_writer(&self, w: &mut WriteState) {
        if let Err(e) = self.commit_locked(w, false) {
            eprintln!("error: index {}: {e:#}", self.name);
        }
        if let Some(writer) = w.writer.take() {
            match writer.wait_merging_threads().map_err(Into::into) {
                Err(e) if !merged_already(&e) => eprintln!("error: index {}: merge: {e}", self.name),
                _ => {}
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

/// Whether an index is for what enrich policies copy. Templates are not about them, and they do not come into
/// being because somebody writes to them.
fn is_copy(name: &str) -> bool {
    name.starts_with(enrich::PREFIX) && enrich::is_known()
}

/// Whether a new index is not divided: those of Kibana and the like are small, and are read all
/// the time.
pub fn is_whole(name: &str, settings: &Value) -> bool {
    let expands = setting(settings, "auto_expand_replicas").is_some_and(|v| *v != false && v != "false");
    expands || name.starts_with('.') && !name.starts_with(".ds-")
}

fn meta_json(
    m: &Mapping,
    settings: &Value,
    uuid: &str,
    created: i64,
    version: u64,
    part: Option<u32>,
) -> Value {
    let mut o = json!({"uuid": uuid, "created": created, "settings": settings, "mappings": m.to_json()});
    if version > 0 {
        o["version"] = json!(version);
    }
    if let Some(p) = part {
        o["part"] = json!(p);
        o["name"] = json!(m.index);
    }
    o
}

/// The mapping of a part, from what its index says.
fn part_mapping(cfg: &Config, about: &Value) -> Result<Mapping> {
    let name = about["name"].as_str().unwrap_or_default();
    let mut m = mapping_for(cfg, name, &flat_settings(&about["settings"]))?;
    m.merge_saved(&about["mappings"])?;
    Ok(m)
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

pub fn deep_merge(a: &mut Value, b: &Value) {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                deep_merge(a.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (a, b) => *a = b.clone(),
    }
}

/// The place of each of some numbers when they are sorted.
fn in_order(l: Vec<i64>) -> Vec<u32> {
    let mut first: Vec<_> = l.into_iter().zip(0..).collect();
    first.sort_unstable();
    let mut ranks = vec![0; first.len()];
    first.iter().enumerate().for_each(|(rank, (_, n))| ranks[*n as usize] = rank as u32);
    ranks
}

/// The same as `Idx::ranks` for those who only have a searcher.
pub fn ranks(s: &Searcher) -> tantivy::Result<Vec<u32>> {
    let first = |r| match Col::open(r, &Target::Long(SEQ_NO.into()))? {
        Col::I(c) => Ok(c.min_value()),
        _ => Ok(0),
    };
    Ok(in_order(s.segment_readers().iter().map(first).collect::<tantivy::Result<_>>()?))
}

fn find_id(s: &Searcher, field: Field, id: &str) -> Result<Option<DocAddress>> {
    let term = Term::from_field_text(field, id);
    for (ord, seg) in s.segment_readers().iter().enumerate() {
        let Some(mut p) = seg.inverted_index(field)?.read_postings(&term, IndexRecordOption::Basic)? else {
            continue;
        };
        // The objects of nested fields have the same id, and the document comes after them.
        let (mut d, mut last) = (p.doc(), None);
        while d != TERMINATED {
            if !seg.is_deleted(d) {
                last = Some(DocAddress::new(ord as u32, d));
            }
            d = p.advance();
        }
        if last.is_some() {
            return Ok(last);
        }
    }
    Ok(None)
}

fn stored_id(s: &Searcher, a: DocAddress) -> Result<String> {
    Ok(s.doc::<Row>(a)?.id.unwrap_or_default())
}

/// Whether a query only uses the inverted index and the columns, not a script.
fn simple(q: &dyn tantivy::query::Query) -> bool {
    let s = format!("{q:?}");
    !["Scan(", "Rescore(", "Nested(", "Found(", "LateParsingQuery"].iter().any(|k| s.contains(k))
}

/// The fields that are kept beside the source, if that does not have everything. Only those that `m` has.
pub fn kept(s: &Searcher, m: &Mapping, a: DocAddress) -> Result<Option<String>> {
    let own = s.doc::<Row>(a)?.sources.into_iter().nth(1);
    Ok(own.map(String::from_utf8).transpose()?.map(|s| m.source_seen(s)))
}

/// The id and the source of a stored document, as whoever has this mapping may see it.
pub fn stored(s: &Searcher, m: &Mapping, a: DocAddress) -> Result<(String, String)> {
    let mut d: Row = s.doc(a)?;
    let id = d.id.take().unwrap_or_default();
    Ok((id, m.source_seen(String::from_utf8(d.source().unwrap_or_default())?)))
}

impl Fresh {
    fn doc(&self, stamp: Stamp) -> Doc {
        Doc { source: self.source.to_string(), stamp, routing: self.routing.as_deref().map(str::to_string) }
    }
}

/// In the body of an update that `_update_by_query` makes.
pub const BY_QUERY: &str = "pudu_by_query";

/// What a partial update makes of the source of a document, if there is one.
pub fn merged(title: &str, id: &str, old: Option<&Doc>, body: &Value) -> Result<Result<Merged>> {
    let source = old.map(|d| &*d.source);
    // Without its other fields a document would come back with only the new ones.
    if source == Some("") {
        return Ok(Err(EsError::bad(
            "document_source_missing_exception",
            format!("[{id}]: document source missing"),
        )
        .into()));
    }
    if let Some(script) = body.get("script") {
        let bad =
            |m: String| EsError::bad("illegal_argument_exception", format!("failed to execute script: {m}"));
        let empty = json!({});
        let (op, source) = match (source, body.get("upsert")) {
            (Some(s), _) => ("index", serde_json::from_str(s)?),
            (None, u) if body.get("scripted_upsert") == Some(&Value::Bool(true)) => {
                ("create", u.unwrap_or(&empty).clone())
            }
            (None, Some(u)) => return Ok(Ok(Merged::Write(u.to_string()))),
            (None, None) => return Ok(Err(missing(id))),
        };
        let version = old.map(|d| d.stamp.version);
        let mut meta =
            json!({"_index": title, "_id": id, "_version": version, "_now": dates::now_ms(), "op": op});
        if let (Some(d), 9..) = (old, entry::level()) {
            meta["_routing"] = json!(d.routing);
        }
        let meta = meta.as_object().cloned().unwrap_or_default();
        return Ok(
            match crate::script::event::change(script, meta, &source, &[], body.get(BY_QUERY).is_some()) {
                Err(m) => Err(bad(m).into()),
                Ok(c) => Ok(match c.op.as_str() {
                    "none" => Merged::None,
                    "delete" if old.is_none() => Merged::None,
                    "delete" => Merged::Delete,
                    _ => Merged::Write(c.source.to_string()),
                }),
            },
        );
    }
    let doc = body.get("doc");
    let Some(old) = source else {
        let upsert = match body.get("upsert") {
            Some(u) => Some(u),
            None if body.get("doc_as_upsert") == Some(&Value::Bool(true)) => doc,
            None => None,
        };
        return Ok(match upsert {
            Some(u) => Ok(Merged::Write(u.to_string())),
            None => Err(missing(id)),
        });
    };
    let Some(doc) = doc else {
        return Ok(Err(
            EsError::bad("action_request_validation_exception", "script or doc is missing").into()
        ));
    };
    let old: Value = serde_json::from_str(old)?;
    let mut new = old.clone();
    deep_merge(&mut new, doc);
    let detect = body.get("detect_noop") != Some(&Value::Bool(false));
    Ok(Ok(if new == old && detect { Merged::None } else { Merged::Write(new.to_string()) }))
}

/// What a partial update comes down to.
pub enum Merged {
    None,
    Write(String),
    Delete,
}

fn conflict(msg: String) -> anyhow::Error {
    EsError::new(409, "version_conflict_engine_exception", msg).into()
}

impl Check {
    /// From a function that looks up `if_seq_no` and the like in a request.
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Result<Check> {
        let num = |k: &str| -> Result<Option<u64>> {
            get(k)
                .map(|v| {
                    v.parse().map_err(|_| {
                        EsError::bad("illegal_argument_exception", format!("[{k}] must be a number"))
                    })
                })
                .transpose()
                .map_err(Into::into)
        };
        let external = match (num("version")?, get("version_type").as_deref()) {
            (None, _) => None,
            (Some(v), Some("external" | "external_gt")) => Some((v, false)),
            (Some(v), Some("external_gte")) => Some((v, true)),
            _ => {
                let m = "internal versioning can not be used for optimistic concurrency control. Please use `if_seq_no` and `if_primary_term` instead";
                return Err(EsError::bad("action_request_validation_exception", m).into());
            }
        };
        Ok(Check { seq: num("if_seq_no")?, external })
    }

    fn test(&self, id: &str, current: Option<Stamp>) -> Result<()> {
        if let Some(want) = self.seq {
            if current.map(|c| c.seq) != Some(want) {
                let has = match current {
                    Some(c) => format!("current document has seqNo [{}] and primary term [1]", c.seq),
                    None => "but no document was found".into(),
                };
                let m = format!("[{id}]: version conflict, required seqNo [{want}], primary term [1]. {has}");
                return Err(conflict(m));
            }
        }
        if let (Some((new, same)), Some(c)) = (self.external, current) {
            if new < c.version || (new == c.version && !same) {
                let m = format!("[{id}]: version conflict, current version [{}] is higher or equal to the one provided [{new}]", c.version);
                return Err(conflict(m));
            }
        }
        Ok(())
    }
}

pub fn is_on(v: Option<&Value>) -> bool {
    v.is_some_and(|v| *v == true || v == "true")
}

/// Settings as `{"lifecycle.name": "x"}`, from any of the forms clients send.
pub fn flat_settings(v: &Value) -> Value {
    fn walk(v: &Value, path: &str, out: &mut Map<String, Value>) {
        match v {
            Value::Object(o) if !path.starts_with("pudu.") => {
                for (k, v) in o {
                    walk(v, &if path.is_empty() { k.clone() } else { format!("{path}.{k}") }, out);
                }
            }
            v => {
                out.insert(path.strip_prefix("index.").unwrap_or(path).to_string(), v.clone());
            }
        }
    }
    let mut out = Map::new();
    walk(v, "", &mut out);
    Value::Object(out)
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

pub fn mapping_for(cfg: &Config, name: &str, settings: &Value) -> Result<Mapping> {
    let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), str::to_string);
    let mut m = Mapping::default();
    m.index = name.into();
    if cfg.storage.dynamic_strings == "keyword" {
        m.strings = DynamicStrings::Keyword;
    }
    let is = |k: &str, b: &str| setting(settings, k).is_some_and(|v| text(v) == b);
    m.reject_malformed = is("mapping.ignore_malformed", "false");
    m.coerce = !is("mapping.coerce", "false");
    m.ignore_beyond = is("mapping.total_fields.ignore_dynamic_beyond_limit", "true");
    let reads = settings.get(READS).and_then(Value::as_u64).unwrap_or(1);
    (m.modern, m.analyzed, m.versions, m.routed) = (reads >= 2, reads >= 3, reads >= 4, reads >= 5);
    m.fine = reads >= 6;
    match setting(settings, "query.default_field") {
        None | Some(Value::Null) => {}
        Some(Value::Array(l)) => m.usual = l.iter().map(text).collect(),
        Some(v) => m.usual = text(v).split(',').map(|f| f.trim().to_string()).collect(),
    }
    m.lenient = is("query_string.lenient", "true");
    if m.analyzed {
        let a = Analysis::new(settings);
        m.analysis = a.map_err(|e| EsError::bad("illegal_argument_exception", format!("{e:#}")))?;
    }
    if let Some(n) = setting(settings, "mapping.total_fields.limit").and_then(|v| text(v).parse().ok()) {
        m.max_fields = n;
    }
    Ok(m)
}

/// What is kept of a document, which is empty if that is nothing.
fn source_part(s: &SourceFilter, doc: &Value) -> String {
    match s {
        SourceFilter::None => String::new(),
        s => s.apply(doc).to_string(),
    }
}

/// In a cluster everything has to come from its log, or the nodes would no longer be the same.
fn guard(cfg: &Config) -> Result<()> {
    if cfg.cluster.is_some() && entry::index() == 0 {
        bail!("this change did not go through the log of the cluster, which is a bug");
    }
    Ok(())
}

/// The indices that an expression stands for.
pub struct Resolved {
    pub list: Vec<Arc<Idx>>,
    /// What may be seen of each of them, for `query::limited`. `None` if that is everything.
    pub sights: Option<Value>,
    /// The other clusters that it is about.
    pub clusters: Option<Clusters>,
    pub routes: Routes,
}

/// Everything that is not an index: templates, aliases, ingest pipelines, saved UI objects.
#[derive(Default)]
pub struct ClusterState {
    pub sections: BTreeMap<String, BTreeMap<String, Value>>,
}

pub struct Engine {
    pub cfg: Arc<Config>,
    /// What it works on, and whether it should go on.
    pub server: Arc<crate::halt::Server>,
    pub started: Instant,
    /// The same in seconds since 1970.
    since: u64,
    indices: RwLock<BTreeMap<String, Arc<Idx>>>,
    /// Serializes creating and deleting indices.
    admin: Mutex<()>,
    /// Serializes giving a data stream or alias its next index. Taken before `admin`.
    roll: Mutex<()>,
    /// Held while aliases change, because all of them are written at once. Taken last.
    naming: Mutex<()>,
    state: RwLock<ClusterState>,
    /// What the state says about the groups of nodes, as it was last looked at.
    plan: Mutex<Option<Arc<Plan>>>,
    crew: Crew,
    /// For the documents of answers.
    pub room: Arc<Room>,
    /// What enrich policies copied, as far as it was looked into here.
    pub copies: enrich::Copies,
    pub guises: abroad::Guises,
    /// The other clusters that can be searched from here.
    pub remotes: Vec<Arc<Remote>>,
    pub pipelines: crate::ingest::Known,
    /// In a cluster, the state is written once for each entry of the log, when all of it is done.
    changed: AtomicBool,
    /// Goes up whenever users, roles or API keys change.
    pub access: AtomicU64,
    /// Directories to delete after that.
    doomed: Mutex<Vec<PathBuf>>,
    cluster: OnceLock<Weak<Cluster>>,
    /// For things that outlive a request and need to come back here.
    me: std::sync::OnceLock<std::sync::Weak<Engine>>,
    _lock: std::fs::File,
}

impl Engine {
    /// To be called once, when the engine has its final place.
    pub fn register(self: &Arc<Self>) {
        let _ = self.me.set(Arc::downgrade(self));
    }

    pub fn env(&self) -> crate::filters::Env {
        crate::filters::Env {
            geoip: self.cfg.data.join("geoip"),
            engine: self.me.get().cloned().unwrap_or_default(),
        }
    }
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

fn uuids(l: &BTreeMap<String, Arc<Idx>>) -> Value {
    l.iter().map(|(n, i)| (n.clone(), json!(i.uuid))).collect::<Map<_, _>>().into()
}

/// The indices that the last entry changed, in the state on disk.
const ALTERED: &str = "altered";
/// Directories of indices being created or deleted.
const TMP: &str = ".tmp-";
const DEL: &str = ".del-";

pub fn check_name(name: &str) -> Result<()> {
    let Some(why) = fault(name, false) else { return Ok(()) };
    let e = EsError::bad("invalid_index_name_exception", format!("Invalid index name [{name}], {why}"));
    let mut more = Map::new();
    more.insert("index".into(), json!(name));
    Err(e.with(more).into())
}

/// Why nothing can have a name. Those of aliases are not those of directories, and can have capital letters.
fn fault(name: &str, alias: bool) -> Option<&'static str> {
    const NOT: &str = "\"<*?>|,/\\ ";
    Some(match name {
        "" => "must not be empty",
        "." | ".." => "must not be '.' or '..'",
        n if n.contains('#') => "must not contain '#'",
        n if n.contains(':') => "must not contain ':'",
        n if n.starts_with(['-', '_', '+']) => "must not start with '_', '-', or '+'",
        n if n.contains(|c| NOT.contains(c)) => {
            "must not contain the following characters ['\"','<','*','?','>','|',',','/','\\',' ']"
        }
        n if n.contains(char::is_control) => "must not contain control characters",
        n if n.contains(char::is_uppercase) && !alias => "must be lowercase",
        n if n.len() > 200 && !alias => "index name is too long, more than 200 bytes",
        n if n.len() > 255 => "is too long, more than 255 bytes",
        n if n.starts_with(TMP) || n.starts_with(DEL) => "is reserved",
        _ => return None,
    })
}

/// The names and patterns of a list like `a*,-ab`, and whether each is to be left out of what those before it stand
/// for. Only something that follows a pattern can be.
pub fn parts(list: &str) -> impl Iterator<Item = (bool, &str)> {
    let mut patterns = false;
    list.split(',').map(str::trim).filter(|p| !p.is_empty()).map(move |p| {
        let out = p.strip_prefix('-').filter(|_| patterns);
        patterns |= is_pattern(p);
        (out.is_some(), out.unwrap_or(p))
    })
}

pub fn is_pattern(name: &str) -> bool {
    name.contains('*') || name == "_all"
}

/// Whether such a list stands for a name.
pub fn has_name(list: &str, name: &str) -> bool {
    parts(list).fold(false, |found, (out, p)| match p == "_all" || glob(p, name) {
        true => !out,
        false => found,
    })
}

/// What `Engine::look` refuses, but does not when it carries out a log. So this has to be asked before something gets
/// into that.
pub fn check_list(expr: &str, scope: Scope) -> Result<(), EsError> {
    let mut patterns = false;
    for part in expr.split(',').map(str::trim).filter(|_| expr != "_all") {
        check_start(part)?;
        let wild = part.contains('*') && (scope.open || scope.closed);
        if part.starts_with('-') && !patterns && !wild && !scope.lenient {
            return Err(EsError::index_not_found(part));
        }
        patterns |= wild;
    }
    Ok(())
}

fn names(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_string).collect()
}

fn priority(t: &Value) -> i64 {
    t["priority"].as_i64().or(t["order"].as_i64()).unwrap_or(0)
}

fn matches_template(t: &Value, name: &str) -> bool {
    match &t["index_patterns"] {
        Value::String(p) => glob(p, name),
        Value::Array(a) => a.iter().filter_map(Value::as_str).any(|p| glob(p, name)),
        _ => false,
    }
}

/// All aliases as they are kept.
fn alias_section(all: BTreeMap<String, Map<String, Value>>) -> BTreeMap<String, Value> {
    all.into_iter().map(|(a, t)| (a, Value::Object(t))).collect()
}

/// One step of an `_aliases` request.
pub enum AliasAction {
    /// Alias, index, options.
    Add(String, String, Value),
    Remove(String, String),
}

impl Engine {
    pub fn open(cfg: Config) -> Result<Engine> {
        let threads = match cfg.storage.search_threads {
            0 => std::thread::available_parallelism().map_or(1, |n| n.get()).min(4),
            n => n,
        };
        Self::open_with(cfg, Crew::new(threads)?)
    }

    /// Another one for data somewhere else, with the same threads.
    pub fn open_beside(&self, cfg: Config) -> Result<Engine> {
        Self::open_with(cfg, self.crew.clone())
    }

    fn open_with(cfg: Config, crew: Crew) -> Result<Engine> {
        let root = cfg.data.join("indices");
        if !cfg.data.exists() {
            private_dir(&cfg.data).with_context(|| format!("cannot create {}", cfg.data.display()))?;
        }
        std::fs::create_dir_all(&root).with_context(|| format!("cannot create {}", root.display()))?;
        let lock = std::fs::File::create(cfg.data.join("lock"))?;
        if lock.try_lock().is_err() {
            bail!("{} is in use by another pudu process", cfg.data.display());
        }
        if cfg.cluster.is_none() && cfg.data.join("cluster").exists() {
            bail!(
                "{} belongs to a node of a cluster, but there is no [cluster] in the configuration.\n\
                 To go on without the others, delete {}",
                cfg.data.display(),
                cfg.data.join("cluster").display()
            );
        }
        let incoming = crate::cluster::incoming(&cfg.data);
        if cfg.cluster.is_some() && crate::cluster::arrived(&incoming)?.is_some() {
            Self::adopt(&cfg.data, &incoming)?;
        }
        let cfg = Arc::new(cfg);
        let mut state = Self::load_state(&cfg)?;
        let indices = Self::load_indices(&cfg, &mut state, &crew)?;
        if cfg.cluster.is_some() {
            // So that a crash in the very first entry can be told from what was there before it.
            let about = state.sections.entry("cluster".into()).or_default();
            about.entry("indices".into()).or_insert_with(|| uuids(&indices));
        }
        let remotes = Remote::all(&cfg);
        for r in &remotes {
            r.check().with_context(|| format!("remote cluster [{}]", r.name))?;
        }
        let e = Engine {
            room: Room::new(cfg.storage.search_memory()),
            copies: Default::default(),
            guises: Default::default(),
            remotes,
            pipelines: Default::default(),
            cfg,
            server: Default::default(),
            started: Instant::now(),
            since: crate::dates::now_ms() as u64 / 1000,
            indices: RwLock::new(indices),
            admin: Mutex::new(()),
            roll: Mutex::new(()),
            naming: Mutex::new(()),
            state: RwLock::new(state),
            plan: Default::default(),
            crew,
            changed: Default::default(),
            access: Default::default(),
            doomed: Default::default(),
            cluster: Default::default(),
            me: Default::default(),
            _lock: lock,
        };
        e.save_state(&e.state.read())?;
        if e.cfg.cluster.is_none() {
            // A crash may have come between a set of synonyms and the indices that need it.
            e.renew_all()?;
            if e.aliases().values().any(|t| t.keys().any(|i| is_dated(i))) {
                let all = e.aliases_now();
                let mut s = e.state.write();
                s.sections.insert("aliases".into(), alias_section(all));
                e.save_state(&s)?;
            }
        }
        Ok(e)
    }

    fn load_state(cfg: &Config) -> Result<ClusterState> {
        let mut state = ClusterState::default();
        let p = cfg.data.join("state.json");
        if p.exists() {
            state.sections =
                serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("{}", p.display()))?;
        }
        let about = state.sections.entry("cluster".into()).or_default();
        about.entry("uuid".into()).or_insert_with(|| json!(new_id()));
        if cfg.cluster.is_none() {
            about.remove("indices");
            about.remove("applied");
        }
        Ok(state)
    }

    fn load_indices(
        cfg: &Arc<Config>,
        state: &mut ClusterState,
        crew: &Crew,
    ) -> Result<BTreeMap<String, Arc<Idx>>> {
        let altered = state.sections.get_mut("cluster").and_then(|a| a.remove(ALTERED)).unwrap_or_default();
        let known = state.sections["cluster"].get("indices");
        let mut indices = BTreeMap::new();
        for e in std::fs::read_dir(cfg.data.join("indices"))? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let half = known.is_some_and(|l| l.get(&name).is_none());
            if name.starts_with(TMP) || name.starts_with(DEL) || half {
                std::fs::remove_dir_all(e.path())?; // left over from a crash
                continue;
            }
            if let Some(m) = altered.get(&name) {
                Idx::repair(&e.path(), m)?;
            }
            let idx = Idx::open(e.path(), &name, None, cfg.clone(), crew.clone())
                .with_context(|| format!("cannot open index {name}"))?;
            indices.insert(name, Arc::new(idx));
        }
        let lost =
            known.and_then(Value::as_object).into_iter().flatten().find(|(n, _)| !indices.contains_key(*n));
        if let Some((n, _)) = lost {
            bail!("the files of index {n} are gone, see docs/CLUSTER.md on replacing a node");
        }
        Ok(indices)
    }

    pub fn set_cluster(&self, c: &Arc<Cluster>) {
        let _ = self.cluster.set(Arc::downgrade(c));
    }

    /// The cluster that changes have to go to, `None` while one that came from it is carried out.
    pub fn cluster(&self) -> Option<Arc<Cluster>> {
        if entry::index() > 0 {
            return None;
        }
        self.cluster.get()?.upgrade()
    }

    /// Nodes of a cluster agree on one soon after they first meet.
    pub fn cluster_uuid(&self) -> String {
        if self.cfg.cluster.is_some() && self.state_get("cluster", "common").is_none() {
            return "_na_".into();
        }
        self.own_uuid()
    }

    /// What this server is called in answers.
    pub fn node_id(&self) -> String {
        self.cfg.cluster.as_ref().map_or_else(|| self.cluster_uuid(), |c| c.name.clone())
    }

    pub fn own_uuid(&self) -> String {
        self.state_get("cluster", "uuid").and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
    }

    /// The last entry of the cluster log after which the state was written.
    pub fn applied(&self) -> u64 {
        self.state_get("cluster", "applied").and_then(|v| v.as_u64()).unwrap_or(0)
    }

    /// An index in a log that is after everything any index here has seen, 0 if there is no data
    /// at all.
    pub fn beginning(&self) -> Result<u64> {
        let blank = self.state.read().sections.iter().all(|(n, s)| n == "cluster" || s.is_empty());
        let mut last = u64::from(!blank).max(self.applied());
        for i in self.all() {
            i.refresh()?;
            last = last.max(i.write.lock().applied).max(1);
        }
        Ok(last)
    }

    fn save_state(&self, s: &ClusterState) -> Result<()> {
        abroad::turn();
        if entry::index() > 0 {
            self.changed.store(true, Ordering::Relaxed);
            return Ok(());
        }
        write_atomic(&self.cfg.data.join("state.json"), &serde_json::to_vec(&s.sections)?)
    }

    /// A number that is larger after each change of anything but documents.
    pub fn version(&self) -> u64 {
        match self.cluster() {
            Some(c) => c.applied(),
            // After a restart it goes on with a larger one: nobody makes more than one change per second all the time.
            None => self.since + abroad::turns(),
        }
    }

    /// The same for the settings and the mapping of one index.
    pub fn version_of(&self, i: &Idx) -> u64 {
        match self.cluster() {
            Some(_) => i.version().max(1),
            None => self.since + i.turn.load(Ordering::Acquire),
        }
    }

    /// An entry of the cluster log is applied. What it changed besides documents gets valid on disk
    /// in one step, so a crash leaves all of it or nothing.
    pub fn finish(&self, index: u64) -> Result<()> {
        if entry::altered() | self.changed.swap(false, Ordering::Relaxed) {
            self.stamp(index)?;
        }
        for d in std::mem::take(&mut *self.doomed.lock()) {
            std::fs::remove_dir_all(&d)?;
        }
        Ok(())
    }

    /// Writes the state as the one after entry `index`, which nothing before it has to be read
    /// again for.
    fn stamp(&self, index: u64) -> Result<()> {
        self.sync()?;
        let list = uuids(&self.indices.read());
        let altered: Vec<_> = self.all().into_iter().filter(|i| i.before.lock().is_some()).collect();
        let of = |i: &Arc<Idx>| {
            i.saved.store(index, Ordering::Release);
            (i.name.clone(), i.meta())
        };
        let new: Map<String, Value> = altered.iter().map(of).collect();
        let mut s = self.state.write();
        let about = s.sections.entry("cluster".into()).or_default();
        about.insert("indices".into(), list);
        about.insert("applied".into(), json!(index));
        if !new.is_empty() {
            about.insert(ALTERED.into(), new.into());
        }
        let all = serde_json::to_vec(&s.sections)?;
        // As soon as the indices have it, it does not matter here.
        s.sections.get_mut("cluster").map(|a| a.remove(ALTERED));
        write_atomic(&self.cfg.data.join("state.json"), &all)?;
        drop(s);
        altered.iter().try_for_each(|i| i.settle())
    }

    /// Makes a copy of everything as it is after entry `index`. The files are shared, so this
    /// takes neither time nor space.
    pub fn freeze(&self, index: u64, to: &Path) -> Result<()> {
        let _ = std::fs::remove_dir_all(to);
        std::fs::create_dir_all(to.join("indices"))?;
        self.stamp(index)?;
        for i in self.all() {
            i.freeze(&to.join("indices").join(&i.name)).with_context(|| format!("index {}", i.name))?;
        }
        std::fs::copy(self.cfg.data.join("state.json"), to.join("state.json"))?;
        Ok(())
    }

    /// Puts the files of a copy in the place of what is in the data directory. After a crash in
    /// between, it can be repeated.
    fn adopt(data: &Path, from: &Path) -> Result<()> {
        let (new, root) = (from.join("indices"), data.join("indices"));
        if new.exists() {
            if root.exists() {
                std::fs::remove_dir_all(&root)?;
            }
            std::fs::rename(&new, &root)?;
        }
        write_atomic(&data.join("state.json"), &std::fs::read(from.join("state.json"))?)
    }

    /// Goes on with a copy of the state of another node.
    pub fn replace(&self, from: &Path) -> Result<()> {
        let _r = self.roll.lock();
        let _g = self.admin.lock();
        self.abandon();
        Self::adopt(&self.cfg.data, from)?;
        let mut state = Self::load_state(&self.cfg)?;
        *self.indices.write() = Self::load_indices(&self.cfg, &mut state, &self.crew)?;
        *self.state.write() = state;
        self.access.fetch_add(1, Ordering::Release);
        self.changed.store(false, Ordering::Relaxed);
        self.doomed.lock().clear();
        crate::ingest::forget(self);
        self.copies.clear();
        Ok(())
    }

    pub fn state_get(&self, section: &str, name: &str) -> Option<Value> {
        self.state.read().sections.get(section)?.get(name).cloned()
    }

    pub fn state_list(&self, section: &str) -> BTreeMap<String, Value> {
        self.state.read().sections.get(section).cloned().unwrap_or_default()
    }

    /// Stores a value, or removes it with `None`. Returns whether it existed.
    pub fn state_put(&self, section: &str, name: &str, v: Option<Value>) -> Result<bool> {
        guard(&self.cfg)?;
        let mut s = self.state.write();
        let sec = s.sections.entry(section.to_string()).or_default();
        let existed = match v {
            Some(v) => sec.insert(name.to_string(), v).is_some(),
            None => sec.remove(name).is_some(),
        };
        if security::SECTIONS.contains(&section) {
            self.access.fetch_add(1, Ordering::Release);
        }
        self.save_state(&s)?;
        Ok(existed)
    }

    /// Changes something in the state if it is there. Nobody else can change it meanwhile.
    pub fn state_edit(&self, section: &str, name: &str, f: impl FnOnce(&mut Value)) -> Result<()> {
        guard(&self.cfg)?;
        let mut s = self.state.write();
        let Some(v) = s.sections.get_mut(section).and_then(|s| s.get_mut(name)) else { return Ok(()) };
        f(v);
        self.save_state(&s)
    }

    pub fn all(&self) -> Vec<Arc<Idx>> {
        self.indices.read().values().cloned().collect()
    }

    pub fn index(&self, name: &str) -> Option<Arc<Idx>> {
        self.indices.read().get(name).cloned()
    }

    /// The names of the indices behind one alias.
    pub fn behind(&self, alias: &str) -> Vec<String> {
        let st = self.state.read();
        let a = st.sections.get("aliases").and_then(|s| s.get(alias)?.as_object());
        a.map(|o| o.keys().cloned().collect()).unwrap_or_default()
    }

    /// Every alias with its indices and their options.
    pub fn aliases(&self) -> BTreeMap<String, Map<String, Value>> {
        // Version 0.1 kept plain lists of names.
        let old = |l: &Vec<Value>| {
            l.iter().filter_map(Value::as_str).map(|n| (n.to_string(), json!({}))).collect::<Map<_, _>>()
        };
        let st = self.state.read();
        let all = st.sections.get("aliases").into_iter().flatten();
        all.map(|(a, v)| {
            (a.clone(), v.as_object().cloned().or_else(|| v.as_array().map(old)).unwrap_or_default())
        })
        .collect()
    }

    /// Backing indices of a data stream, the one being written to last.
    pub fn stream(&self, name: &str) -> Option<Vec<String>> {
        let st = self.state.read();
        Some(names(&st.sections.get("data_stream")?.get(name)?["indices"]))
    }

    /// The data stream an index belongs to.
    pub fn stream_of(&self, index: &str) -> Option<String> {
        let st = self.state.read();
        let mut all = st.sections.get("data_stream")?.iter();
        all.find(|(_, d)| names(&d["indices"]).iter().any(|i| i == index)).map(|(n, _)| n.clone())
    }

    /// Indices matching `a,b-*,-c`, aliases and data streams included. A missing plain name is
    /// an error unless `ignore_missing`.
    pub fn resolve(&self, expr: &str, ignore_missing: bool) -> Result<Vec<Arc<Idx>>> {
        self.resolve_with(expr, ignore_missing, false)
    }

    /// Wildcards leave out what is hidden, unless they start with a dot or `hidden` is set.
    pub fn resolve_with(&self, expr: &str, ignore_missing: bool, hidden: bool) -> Result<Vec<Arc<Idx>>> {
        Ok(self.look(expr, Scope::all(ignore_missing, hidden), &|_| Some(Sight::default()))?.list)
    }

    /// The same for somebody who may not do everything. Wildcards leave out what they may not use,
    /// other names of that are an error. What is behind an alias or a data stream needs no
    /// permission of its own.
    pub fn look(&self, expr: &str, scope: Scope, may: &dyn Fn(&str) -> Option<Sight>) -> Result<Resolved> {
        let map = self.indices.read();
        let hidden = scope.hidden;
        let shown = |i: &Idx| hidden || !i.hidden();
        // Everything that there is of no kind is nothing. Other patterns are names then.
        let (every, expands) = (expr.is_empty() || expr == "_all", scope.open || scope.closed);
        if every && !expands {
            return Ok(Resolved::new(vec![], None));
        }
        let expr = if every { "*" } else { expr };
        // What enrich policies copied is not meant by a role about all indices.
        let all = |n: &str| may(n).is_some_and(|s| s.is_all());
        let sees_all = || all("*") && (!hidden || all(enrich::PREFIX));
        if expr == "*" && expands && sees_all() {
            // The indices behind a data stream are hidden, the stream is not.
            let behind = self.shown_streams("*", hidden);
            let meant = |i: &&Arc<Idx>| scope.means(i) && (shown(i) || behind.contains(&i.name));
            let mut list: Vec<Arc<Idx>> = map.values().filter(meant).cloned().collect();
            if scope.does & blocks::OPEN > 0 {
                match list.iter().find(|i| i.is_closed()) {
                    Some(i) if !scope.lenient => return Err(i.closed().into()),
                    _ => list.retain(|i| !i.is_closed()),
                }
            }
            blocks::check(list.iter().map(|i| &**i), scope.does)?;
            return Ok(Resolved::new(list, None));
        }
        let aliases = self.aliases();
        let streams = self.streams();
        // An index can be found in several ways. What is seen in one of them is seen.
        let mut out: BTreeMap<String, (Arc<Idx>, Vec<Sight>)> = BTreeMap::new();
        // The routing that each of these ways has.
        let mut ways: BTreeMap<String, Vec<Option<String>>> = BTreeMap::new();
        // Something can only be left out of what a pattern stands for. The log means it like older versions.
        let logged = entry::index() > 0;
        let mut patterns = logged;
        for part in expr.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            if !logged {
                check_start(part)?;
            }
            if let Some(ex) = part.strip_prefix('-').filter(|_| patterns) {
                let ex = &*date_name(ex)?;
                let behind = self.shown_streams(ex, true);
                out.retain(|n, _| !glob(ex, n) && !behind.contains(n));
                continue;
            }
            let part = &*date_name(part)?;
            let wild = part.contains('*') && expands;
            patterns |= wild;
            if scope.own
                && !wild
                && aliases.contains_key(part)
                && !map.contains_key(part)
                && may(part).is_some()
            {
                let m = format!("The provided expression [{part}] matches an alias, specify the corresponding concrete indices instead.");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            // A change of aliases is about something, others can be about nothing.
            let (mut hit, mut denied, mut closed) = (wild && !scope.own, false, None);
            let mut add = |n: &str, sight: Option<Sight>, routing: Option<&str>| match (map.get(n), sight) {
                (Some(i), Some(_)) if wild && !scope.means(i) => {}
                (Some(i), Some(_)) if scope.does & blocks::OPEN > 0 && i.is_closed() => {
                    hit = true;
                    closed = closed.take().or(Some(i.closed()));
                }
                (Some(i), Some(s)) => {
                    ways.entry(n.to_string()).or_default().push(routing.map(str::to_string));
                    out.entry(n.to_string()).or_insert_with(|| (i.clone(), vec![])).1.push(s);
                    hit = true;
                }
                (Some(_), None) => denied = true,
                (None, _) => {}
            };
            let fits = |n: &str| if wild { glob(part, n) } else { part == n };
            for (n, i) in map.iter().filter(|(n, _)| fits(n)) {
                if !wild || part.starts_with('.') || shown(i) {
                    let own = streams.iter().filter(|(_, d)| d.0.contains(n)).map(|(s, _)| may(s));
                    let ways: Vec<Sight> = own.chain([may(n)]).flatten().collect();
                    add(n, rights::any(ways), None);
                }
            }
            for (a, t) in aliases.iter().filter(|(a, _)| !scope.own && fits(a)) {
                let way = may(a);
                for (n, o) in t {
                    if !wild || hidden || part.starts_with('.') || o["is_hidden"] != true {
                        let routing = o.get("search_routing").and_then(Value::as_str);
                        add(
                            n,
                            way.clone().map(|s| {
                                let docs = o.get("filter").filter(|f| **f != json!({})).cloned();
                                rights::both(s, Sight { docs, fields: None })
                            }),
                            routing,
                        );
                    }
                }
            }
            for (s, (l, hide)) in streams.iter().filter(|(s, _)| fits(s)) {
                let shown = hidden || !wild || part.starts_with('.') || !hide && !s.starts_with('.');
                if shown {
                    let way = may(s);
                    l.iter().for_each(|n| add(n, way.clone(), None));
                }
            }
            if let Some(e) = closed.filter(|_| !scope.lenient) {
                return Err(e.into());
            }
            if !hit && !scope.lenient {
                // Nor is it said whether something is there.
                if denied || may(part).is_none() {
                    return Err(security::forbidden(part).into());
                }
                return Err(EsError::index_not_found(part).into());
            }
        }
        blocks::check(out.values().map(|(i, _)| &**i), scope.does)?;
        let (mut list, mut sights) = (Vec::with_capacity(out.len()), Map::new());
        for (n, (i, ways)) in out {
            let sight = rights::any(ways).unwrap_or_default();
            sights.insert(n, sight.docs.unwrap_or(Value::Null));
            list.push(match sight.fields {
                Some(f) => i.veiled(&f, self)?,
                None => i,
            });
        }
        let limited = sights.values().any(|s| !s.is_null());
        let routes = Routes::by_ways(ways.into_iter());
        Ok(Resolved { routes, ..Resolved::new(list, limited.then(|| sights.into())) })
    }

    /// The indices behind each data stream, and whether it is hidden.
    pub fn streams(&self) -> BTreeMap<String, (Vec<String>, bool)> {
        let st = self.state.read();
        let all = st.sections.get("data_stream").into_iter().flatten();
        all.map(|(n, d)| (n.clone(), (names(&d["indices"]), d["hidden"] == true))).collect()
    }

    /// Indices behind the data streams matching a pattern.
    fn shown_streams(&self, pattern: &str, hidden: bool) -> Vec<String> {
        let st = self.state.read();
        let all = st.sections.get("data_stream").into_iter().flatten();
        all.filter(|(n, d)| glob(pattern, n) && (hidden || (d["hidden"] != true && !n.starts_with('.'))))
            .flat_map(|(_, d)| names(&d["indices"]))
            .collect()
    }

    /// The index to write to, created from the matching template if needed.
    pub fn write_target(&self, given: &str) -> Result<Arc<Idx>> {
        let name = &*date_name(given)?;
        if let Some(i) = self.existing_target(name)? {
            return Ok(i);
        }
        if is_copy(name) {
            return Err(EsError::index_not_found(name).into());
        }
        let made = if self.template_for(name).is_some_and(|t| t["data_stream"].is_object()) {
            self.create_stream(name).map(|_| ())
        } else {
            self.create(if entry::level() >= SINCE { given } else { name }, &json!({})).map(|_| ())
        };
        match made {
            // Somebody else was faster.
            Err(e)
                if e.downcast_ref::<EsError>()
                    .is_none_or(|e| e.kind != "resource_already_exists_exception") =>
            {
                Err(e)
            }
            _ => self.existing_target(name)?.ok_or_else(|| anyhow!(EsError::index_not_found(name))),
        }
    }

    /// The index that a write goes to, if there is one yet. Dates in the name are filled in.
    pub fn find_target(&self, name: &str) -> Result<Option<Arc<Idx>>> {
        self.existing_target(&date_name(name)?)
    }

    /// Like `write_target`, without creating anything.
    pub fn existing_target(&self, name: &str) -> Result<Option<Arc<Idx>>> {
        if let Some(uuid) = name.strip_prefix(restore::DIRECT) {
            return self.direct(uuid).map(Some).ok_or_else(|| EsError::index_not_found(uuid).into());
        }
        let i = self.target(name)?;
        if i.as_ref().is_some_and(|i| i.is_restoring()) {
            let m = format!("[{name}] is being restored from a snapshot");
            return Err(EsError::new(503, "unavailable_shards_exception", m).into());
        }
        Ok(i)
    }

    fn target(&self, name: &str) -> Result<Option<Arc<Idx>>> {
        if let Some(i) = self.index(name) {
            return Ok(Some(i));
        }
        let one = if let Some(s) = self.stream(name) {
            s.last().cloned()
        } else if let Some(t) = self.aliases().remove(name) {
            let writes = t.iter().find(|(_, o)| o["is_write_index"] == true);
            match (writes, t.len()) {
                (Some((i, _)), _) => Some(i.clone()),
                (None, 1) => t.keys().next().cloned(),
                (None, _) => {
                    let msg = format!(
                        "no write index is defined for alias [{name}]. The write index may be explicitly disabled \
                         using is_write_index=false or the alias points to multiple indices without one being \
                         designated as a write index"
                    );
                    return Err(EsError::bad("illegal_argument_exception", msg).into());
                }
            }
        } else {
            return Ok(None);
        };
        let one = one.unwrap_or_default();
        self.index(&one).map(Some).ok_or_else(|| EsError::index_not_found(&one).into())
    }

    /// The data stream or alias `name` gets a new index to write to.
    pub fn create_stream(&self, name: &str) -> Result<Arc<Idx>> {
        let _r = self.roll.lock();
        check_name(name)?;
        if self.index(name).is_some() || self.stream(name).is_some() || self.aliases().contains_key(name) {
            let msg = format!("data_stream [{name}] already exists");
            return Err(EsError::bad("resource_already_exists_exception", msg).into());
        }
        let t = self.template_for(name).unwrap_or_default();
        let def = json!({
            "indices": [], "generation": 0, "hidden": t["data_stream"]["hidden"] == true,
            "template": t["_name"], "lifecycle": t["template"]["lifecycle"], "meta": t["_meta"],
        });
        // Others see the stream when it has an index, not before.
        self.next_backing(name, def)
    }

    /// Adds the next backing index to a data stream, given its definition so far.
    fn next_backing(&self, name: &str, mut d: Value) -> Result<Arc<Idx>> {
        let generation = d["generation"].as_u64().unwrap_or(0) + 1;
        let day = dates::to_utc(dates::now_ms()).format("%Y.%m.%d");
        let index = format!(".ds-{name}-{day}-{generation:06}");
        let time = json!({"mappings": {"properties": {"@timestamp": {"type": "date"}}}});
        let i = self.create_from(&index, &time, name, json!({"hidden": true}))?;
        let add = |d: &mut Value| {
            d["generation"] = json!(generation);
            if let Some(l) = d["indices"].as_array_mut() {
                l.push(json!(index));
            }
        };
        if self.stream(name).is_some() {
            // Something else about it may have changed meanwhile.
            self.state_edit("data_stream", name, add)?;
        } else {
            add(&mut d);
            self.state_put("data_stream", name, Some(d))?;
        }
        Ok(i)
    }

    /// The name that the index after `old` gets, which may have a date in it. `logs-000001` is followed by
    /// `logs-000002`.
    pub fn next_name(&self, old: &Idx) -> Result<String> {
        let given = setting(&old.settings.read(), PROVIDED).and_then(Value::as_str).map(str::to_string);
        following(
            &given.filter(|n| entry::level() >= SINCE && is_dated(n)).unwrap_or_else(|| old.name.clone()),
        )
    }

    /// The machine may have stopped in the middle of a rollover. Then the next index is there, but nobody knows it, and
    /// it would be in the way of all that follow. A cluster does all of it or nothing.
    fn forget_rollover(&self, alias: &str, next: &str) -> Result<()> {
        let Some(i) = self.index(next).filter(|_| entry::index() == 0) else { return Ok(()) };
        let made = setting(&i.settings.read(), ROLLS) == Some(&json!(alias));
        if !made || self.aliases().get(alias).is_some_and(|t| t.contains_key(next)) {
            return Ok(());
        }
        i.refresh()?;
        if i.snapshot().num_docs() > 0 {
            return Ok(());
        }
        eprintln!("warning: a rollover of {alias} was not finished, {next} is made again");
        self.delete(next)
    }

    /// Makes an alias or data stream write to a new index. Returns the old and the new one.
    pub fn rollover(&self, target: &str, new: Option<&str>, body: &Value) -> Result<(String, String)> {
        let _r = self.roll.lock();
        let old = self.existing_target(target)?.ok_or_else(|| EsError::index_not_found(target))?;
        if self.stream(target).is_some() {
            let d = self.state_get("data_stream", target).unwrap_or_default();
            let new = self.next_backing(target, d)?;
            self.mark_rolled(&old)?;
            return Ok((old.name.clone(), new.name.clone()));
        }
        if !self.aliases().contains_key(target) {
            let m = format!("rollover target [{target}] is not an alias or data stream");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let next = new.map_or_else(|| self.next_name(&old), |n| Ok(n.to_string()))?;
        let name = if entry::level() >= SINCE {
            self.forget_rollover(target, &date_name(&next)?)?;
            self.create_from(&next, body, &next, json!({ROLLS: target}))?.name.clone()
        } else {
            self.create(&next, body)?;
            next
        };
        let named = self.naming.lock();
        let mut t = self.aliases().remove(target).unwrap_or_default();
        let keeps = t.get(&old.name).is_some_and(|o| o.get("is_write_index").is_some());
        if keeps {
            t[&old.name]["is_write_index"] = json!(false);
            t.insert(name.clone(), json!({"is_write_index": true}));
        } else {
            t.remove(&old.name);
            t.insert(name.clone(), json!({}));
        }
        self.state_put("aliases", target, Some(Value::Object(t)))?;
        drop(named);
        self.mark_rolled(&old)?;
        Ok((old.name.clone(), name))
    }

    fn mark_rolled(&self, i: &Idx) -> Result<()> {
        let mut ilm = setting(&i.settings.read(), "pudu.ilm").cloned().unwrap_or_else(|| json!({}));
        ilm["rolled"] = json!(dates::now_ms());
        i.put_settings(&json!({"pudu.ilm": ilm}))
    }

    /// Deletes a data stream with its indices.
    pub fn delete_stream(&self, name: &str) -> Result<()> {
        let _r = self.roll.lock();
        let Some(l) = self.stream(name) else {
            return Err(EsError::index_not_found(name).into());
        };
        self.state_put("data_stream", name, None)?;
        l.iter().filter(|i| self.index(i).is_some()).try_for_each(|i| self.delete(i))
    }

    pub fn create(&self, name: &str, body: &Value) -> Result<Arc<Idx>> {
        self.create_from(name, body, name, json!({}))
    }

    /// Creates an index with the templates for `like`, and with some settings that nobody can choose.
    fn create_from(&self, given: &str, body: &Value, like: &str, own: Value) -> Result<Arc<Idx>> {
        let name = &*date_name(given)?;
        let like = if like == given && entry::level() >= SINCE { name } else { like };
        check_name(name)?;
        let _g = self.admin.lock();
        if let Some(i) = self.index(name) {
            i.check(blocks::CHANGE)?;
            let msg = format!("index [{name}/{}] already exists", i.uuid);
            let more = json!({"index_uuid": i.uuid, "index": name}).as_object().cloned().unwrap_or_default();
            return Err(EsError::bad("resource_already_exists_exception", msg).with(more).into());
        }
        if self.aliases().contains_key(name) || self.stream(name).is_some() {
            let msg = format!("index [{name}] already exists as alias or data stream");
            return Err(EsError::bad("resource_already_exists_exception", msg).into());
        }
        guard(&self.cfg)?;
        let templates = if is_copy(like) { vec![] } else { self.matching_templates(like) };
        let mut settings = json!({});
        for t in templates.iter().chain([body]) {
            if let Some(s) = t.get("settings") {
                deep_merge(&mut settings, &flat_settings(s));
            }
        }
        if let Some(o) = settings.as_object_mut() {
            OWN.iter().for_each(|k| drop(o.shift_remove(*k)));
            if entry::level() >= SINCE {
                o.shift_remove(PROVIDED);
                if is_dated(given) {
                    o.insert(PROVIDED.into(), json!(given));
                }
            }
            o.extend(own.as_object().cloned().unwrap_or_default());
            if entry::reads() > 1 {
                o.insert(READS.into(), json!(entry::reads()));
            }
        }
        if let Some(l) = self.divide(name, &settings)? {
            settings[PARTS] = json!(l);
        }
        let asked = body.get("settings").map(flat_settings).unwrap_or_default();
        blocks::check_values(&asked)?;
        let is_analysis = |k: &String| k == "analysis" || k == WORDS || k.starts_with("analysis.");
        let first = self.add_words(&mut settings).and_then(|_| mapping_for(&self.cfg, name, &settings));
        let mut mapping = match first {
            Err(e) if !asked.as_object().is_some_and(|o| o.keys().any(is_analysis)) => {
                // Older versions took any template, and did nothing with this. Documents that come are worth
                // more than how their texts are cut.
                eprintln!("error: index {name}: the analyzers of its templates cannot be used: {e:#}");
                if let Some(o) = settings.as_object_mut() {
                    o.retain(|k, _| !is_analysis(k));
                }
                mapping_for(&self.cfg, name, &settings)?
            }
            m => m?,
        };
        for t in &templates {
            if let Some(m) = t.get("mappings") {
                mapping.merge_lenient(m)?;
            }
        }
        if let Some(m) = body.get("mappings") {
            mapping.merge_new(m).map_err(|e| match e.is::<EsError>() {
                true => e,
                false => {
                    let m = format!("Failed to parse mapping: {e}");
                    EsError::bad("mapper_parsing_exception", m).into()
                }
            })?;
        }
        // Nothing is sorted in advance here, but a name that is wrong is wrong.
        let own = body.get("settings").map(flat_settings);
        let by: Vec<String> = match own.as_ref().and_then(|s| setting(s, "sort.field")) {
            Some(Value::Array(a)) => a.iter().map(crate::event::display).collect(),
            Some(v) => crate::event::display(v).split(',').map(|f| f.trim().to_string()).collect(),
            None => vec![],
        };
        for f in by {
            let why = match mapping.type_name(mapping.real(&f)) {
                "" | "object" => Some("unknown index sort field"),
                _ => mapping.sorts(&f).err().map(|_| "docvalues not found for index sort field"),
            };
            if let Some(m) = why {
                return Err(EsError::bad("illegal_argument_exception", format!("{m}:[{f}]")).into());
            }
        }
        let idx = self.add(
            name,
            New {
                mapping,
                settings,
                uuid: new_id(),
                created: dates::now_ms(),
                version: entry::index(),
                part: None,
            },
        )?;
        let mut actions = Vec::new();
        for t in templates.iter().chain([body]) {
            for (alias, o) in t.get("aliases").and_then(Value::as_object).into_iter().flatten() {
                actions.push(AliasAction::Add(alias.clone(), name.to_string(), o.clone()));
            }
        }
        if let Err(e) = self.alias_all(&actions) {
            // It is not what somebody asked for, and its name would be in the way of the next one.
            if entry::level() >= SINCE {
                self.remove(name)?;
            }
            return Err(e);
        }
        Ok(idx)
    }

    /// Which groups of nodes there are, if there are any.
    pub fn plan(&self) -> Option<Arc<Plan>> {
        let s = self.state.read();
        let v = s.sections.get("shards")?.get("plan")?;
        let mut last = self.plan.lock();
        if last.as_ref().is_none_or(|p| v["version"] != p.version) {
            *last = Some(Arc::new(serde_json::from_value(v.clone()).ok()?));
        }
        last.clone()
    }

    /// The groups that get the parts of a new index, or `None` if all nodes should have all of it.
    fn divide(&self, name: &str, settings: &Value) -> Result<Option<Vec<u32>>> {
        let Some(plan) = self.plan().filter(|p| p.copies > 0) else { return Ok(None) };
        if is_whole(name, settings) {
            return Ok(None);
        }
        let mut used: BTreeMap<u32, usize> = plan.ready().map(|g| (g, 0)).collect();
        if used.is_empty() {
            let m = "the groups of nodes that get the parts of indices have not met yet";
            return Err(EsError::new(503, "unavailable_shards_exception", m).into());
        }
        for g in self.all().iter().filter_map(|i| i.groups()).flatten() {
            used.entry(g).and_modify(|n| *n += 1);
        }
        let n = setting(settings, "number_of_shards").map(crate::event::display).and_then(|s| s.parse().ok());
        let n: usize = n.unwrap_or(usize::MAX).clamp(1, used.len());
        let mut l: Vec<(usize, u32)> = used.into_iter().map(|(g, n)| (n, g)).collect();
        l.sort_unstable();
        Ok(Some(l.into_iter().take(n).map(|(_, g)| g).collect()))
    }

    fn add(&self, name: &str, new: New) -> Result<Arc<Idx>> {
        let dir = self.cfg.data.join("indices").join(name);
        let idx = Arc::new(Idx::open(dir, name, Some(new), self.cfg.clone(), self.crew.clone())?);
        self.indices.write().insert(name.to_string(), idx.clone());
        self.changed.store(entry::index() > 0, Ordering::Relaxed);
        Ok(idx)
    }

    /// A part of an index, with what is known about that. `None` if this is not enough: it is not
    /// here, or older than `version`.
    pub fn part(&self, uuid: &str, n: u32, version: u64, about: Option<&Value>) -> Result<Option<Arc<Idx>>> {
        guard(&self.cfg)?;
        let _g = self.admin.lock();
        let Some(i) = self.index(uuid) else {
            let Some(a) = about else { return Ok(None) };
            let new = New {
                mapping: part_mapping(&self.cfg, a)?,
                settings: flat_settings(&a["settings"]),
                uuid: uuid.to_string(),
                created: a["created"].as_i64().unwrap_or(0),
                version,
                part: Some(n),
            };
            return self.add(uuid, new).map(Some);
        };
        match about {
            _ if i.version() >= version => {}
            Some(a) => {
                // It has to be on disk before documents are that need it. What came before this entry must not meet it
                // after a crash, and if only this one is carried out again, it finds all as it was.
                let n = entry::index().saturating_sub(1);
                if n > self.applied() {
                    self.stamp(n)?;
                }
                i.update(version, a)?
            }
            None => return Ok(None),
        }
        Ok(Some(i))
    }

    /// Lets go of all files, because the directory is about to be deleted.
    pub fn abandon(&self) {
        for (_, i) in std::mem::take(&mut *self.indices.write()) {
            let mut w = i.write.lock();
            w.deleted = true;
            w.writer = None;
        }
    }

    /// The composable index template for a name, with its own name as `_name`.
    pub fn template_for(&self, name: &str) -> Option<Value> {
        let all = self.state_list("index_template").into_iter().filter(|(_, t)| matches_template(t, name));
        let (n, mut t) = all.max_by_key(|(_, t)| priority(t))?;
        t["_name"] = json!(n);
        Some(t)
    }

    /// The `template` objects a composable template consists of, in the order they have to be merged.
    pub fn composed(&self, t: &Value) -> Vec<Value> {
        let parts = t["composed_of"].as_array().into_iter().flatten();
        let mut out: Vec<Value> = parts
            .filter_map(|c| Some(self.state_get("component_template", c.as_str()?)?["template"].clone()))
            .collect();
        out.push(t["template"].clone());
        out
    }

    /// Fails if no index can be made with a template, `section` being the kind of it.
    pub fn check_template(&self, section: &str, name: &str, t: &Value) -> Result<()> {
        let parts = match section {
            "index_template" => self.composed(t),
            "component_template" => vec![t["template"].clone()],
            _ => vec![t.clone()],
        };
        let mut settings = json!({ READS: entry::reads() });
        for s in parts.iter().filter_map(|t| t.get("settings")) {
            deep_merge(&mut settings, &flat_settings(s));
        }
        let mut all = || {
            self.add_words(&mut settings)?;
            let mut m = mapping_for(&self.cfg, "", &settings)?;
            for x in parts.iter().filter_map(|t| t.get("mappings")) {
                m.check_analyzers(x)?;
                m.merge_lenient(x)?;
            }
            Ok(())
        };
        all().map_err(|e: anyhow::Error| {
            let mut e = match e.is::<EsError>() {
                true => EsError::of(&e),
                false => EsError::bad("mapper_parsing_exception", format!("Failed to parse mapping: {e:#}")),
            };
            if section == "index_template" {
                e.reason = format!(
                    "composable template [{name}] template after composition is invalid: {}",
                    e.reason
                );
            }
            e.into()
        })
    }

    /// `template` objects that apply to a new index, in the order they have to be merged.
    pub fn matching_templates(&self, name: &str) -> Vec<Value> {
        if let Some(t) = self.template_for(name) {
            return self.composed(&t);
        }
        let mut legacy: Vec<Value> =
            self.state_list("template").into_values().filter(|t| matches_template(t, name)).collect();
        legacy.sort_by_key(priority);
        legacy
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        guard(&self.cfg)?;
        let _g = self.admin.lock();
        self.remove(name)
    }

    /// The same for who holds `admin`.
    fn remove(&self, name: &str) -> Result<()> {
        if self.index(name).is_none() {
            return Err(EsError::index_not_found(name).into());
        }
        let stream = self.stream_of(name);
        if let Some(s) = &stream {
            if self.stream(s).is_some_and(|l| l.last().is_some_and(|l| l == name)) {
                let m =
                    format!("index [{name}] is the write index for data stream [{s}] and cannot be deleted");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        // The names go first: an index nobody refers to is better than a name for nothing. It gets no new ones until it
        // is gone.
        let named = self.naming.lock();
        let mut actions = Vec::new();
        for (a, t) in self.aliases_now() {
            if t.contains_key(name) {
                actions.push(AliasAction::Remove(a, name.to_string()));
            }
        }
        self.rename(&actions)?;
        if let Some(s) = stream {
            self.state_edit("data_stream", &s, |d| {
                if let Some(l) = d["indices"].as_array_mut() {
                    l.retain(|i| i != name);
                }
            })?;
        }
        let Some(idx) = self.indices.write().remove(name) else {
            return Err(EsError::index_not_found(name).into());
        };
        abroad::turn();
        drop(named);
        {
            let mut w = idx.write.lock();
            w.deleted = true;
            w.writer = None;
        }
        if entry::index() > 0 {
            // The state still says it is there.
            self.changed.store(true, Ordering::Relaxed);
            self.doomed.lock().push(idx.dir.clone());
            return Ok(());
        }
        // Renamed first, so that a crash cannot leave half an index.
        let tmp = idx.dir.with_file_name(format!("{DEL}{name}"));
        std::fs::rename(&idx.dir, &tmp)?;
        std::fs::remove_dir_all(&tmp)?;
        Ok(())
    }

    /// The aliases for who changes them, with those repaired that lead nowhere.
    fn aliases_now(&self) -> BTreeMap<String, Map<String, Value>> {
        let mut all = self.aliases();
        if entry::level() >= SINCE {
            dated::fill_in(&mut all, &self.all());
        }
        all
    }

    /// Changes aliases: all of them, or none if one is wrong.
    pub fn alias_all(&self, actions: &[AliasAction]) -> Result<()> {
        let _n = self.naming.lock();
        self.rename(actions)
    }

    /// The same for who holds `naming`.
    fn rename(&self, actions: &[AliasAction]) -> Result<()> {
        if actions.is_empty() {
            return Ok(());
        }
        let mut all = self.aliases_now();
        for a in actions {
            match a {
                AliasAction::Add(alias, index, o) => {
                    if entry::index() == 0 && self.index(index).is_none() {
                        // Somebody was faster to delete it.
                        return Err(EsError::index_not_found(index).into());
                    }
                    let alias =
                        &if entry::level() < SINCE { alias.clone() } else { date_name(alias)?.into() };
                    self.check_alias(alias, index)?;
                    let mut opts = Map::new();
                    for (k, v) in o.as_object().into_iter().flatten() {
                        match k.as_str() {
                            "is_write_index" | "is_hidden" => {
                                opts.insert(k.clone(), v.clone());
                            }
                            "filter" if v.is_null() => {}
                            "filter" if v == &json!({}) && entry::level() >= 9 => {}
                            "filter" => {
                                if let Some(i) = self.index(index) {
                                    crate::search::query_for(&i, &i.snapshot(), v)?;
                                }
                                opts.insert(k.clone(), v.clone());
                            }
                            // Documents are found without these. Clients that set them want to see them.
                            // Versions that do not keep them must keep the same.
                            "routing" | "index_routing" | "search_routing" if entry::level() < 5 => {}
                            "routing" | "index_routing" | "search_routing" if v.is_null() => {}
                            "routing" => {
                                for k in ["index_routing", "search_routing"] {
                                    opts.entry(k).or_insert_with(|| json!(crate::event::display(v)));
                                }
                            }
                            "index_routing" | "search_routing" => {
                                opts.insert(k.clone(), json!(crate::event::display(v)));
                            }
                            k => {
                                let msg = format!("alias [{alias}]: option [{k}] is not supported");
                                return Err(EsError::bad("illegal_argument_exception", msg).into());
                            }
                        }
                    }
                    let t = all.entry(alias.clone()).or_default();
                    let one = opts.get("index_routing").and_then(Value::as_str).unwrap_or_default();
                    if one.contains(',') {
                        let m =
                            format!("alias [{alias}] has several index routing values associated with it");
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                    if opts.get("is_write_index") == Some(&Value::Bool(true)) {
                        if let Some((i, _)) =
                            t.iter().find(|(i, o)| *i != index && o["is_write_index"] == true)
                        {
                            let msg = format!("alias [{alias}] has more than one write index [{i},{index}]");
                            return Err(EsError::bad("illegal_state_exception", msg).into());
                        }
                    }
                    t.insert(index.clone(), Value::Object(opts));
                }
                AliasAction::Remove(alias, index) => {
                    if let Some(t) = all.get_mut(alias) {
                        t.shift_remove(index);
                    }
                }
            }
        }
        all.retain(|_, t| !t.is_empty());
        guard(&self.cfg)?;
        let mut s = self.state.write();
        s.sections.insert("aliases".into(), alias_section(all));
        self.save_state(&s)
    }

    /// Whether an index can have an alias with this name.
    fn check_alias(&self, alias: &str, index: &str) -> Result<()> {
        let bad = |why: &str| {
            let m = format!("Invalid alias name [{alias}]: {why}");
            Err(EsError::bad("invalid_alias_name_exception", m).into())
        };
        if let Some(why) = fault(alias, entry::level() >= SINCE) {
            return bad(why);
        }
        if alias == index {
            let m = format!("alias name [{alias}] self-conflicts with index name");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        if self.index(alias).is_some() || self.stream(alias).is_some() {
            return bad("an index or data stream exists with the same name as the alias");
        }
        Ok(())
    }

    /// Puts the logs of all indices on disk.
    pub fn sync(&self) -> Result<()> {
        self.all().iter().try_for_each(|i| i.write.lock().wal.sync())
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
        crate::score::numbers::tidy();
    }

    pub fn shutdown(&self) {
        for i in self.all() {
            i.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_of_the_first_entry_is_dropped() {
        let dir = std::env::temp_dir().join(format!("pudu-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg = |cluster: bool| {
            let nodes = "[cluster]\nname = \"a\"\nsecret = \"0123456789abcdef\"\n[cluster.nodes]\na = \"http://127.0.0.1:1\"\n";
            let mut c: Config = toml::from_str(if cluster { nodes } else { "" }).unwrap();
            c.data = dir.clone();
            c
        };
        let names = |e: &Engine| e.all().iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        // What a single server had stays when it becomes a node.
        let e = Engine::open(cfg(false)).unwrap();
        e.create("before", &json!({})).unwrap();
        drop(e);
        // Killed in the middle of the first entry, so `finish` is never called.
        let e = Engine::open(cfg(true)).unwrap();
        let uuid = entry::run(1, 1000, 1, || e.create("half", &json!({})).unwrap().uuid.clone()).unwrap();
        assert_eq!(names(&e), ["before", "half"]);
        drop(e);
        let e = Engine::open(cfg(true)).unwrap();
        assert_eq!(names(&e), ["before"]);
        // The second time it gets done.
        let i = entry::run(1, 1000, 1, || e.create("half", &json!({})).unwrap()).unwrap();
        assert_eq!(i.uuid, uuid);
        e.finish(1).unwrap();
        // An index is what the version made that wrote the entry, on nodes with a newer one as well.
        let new = entry::run(2, 1000, 2, || e.create("new", &json!({})).unwrap()).unwrap();
        assert!(!i.mapping.read().modern && new.mapping.read().modern);
        e.finish(2).unwrap();
        drop((i, new, e));
        assert_eq!(names(&Engine::open(cfg(true)).unwrap()), ["before", "half", "new"]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
