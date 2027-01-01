//! Indices that have a name of another cluster in front of their own.
//!
//! Of an index of another cluster, this one knows what its fields are, which it needs to plan a search and to put the
//! results together. The documents stay where they are. In the same way, other clusters see the indices of this
//! one under names that begin with what they call it.

use std::sync::atomic::Ordering::Relaxed;

use super::*;
use crate::shards::abroad::Open;
use crate::veil::Sees;

/// How an index is mapped, and its settings.
type Look = (Arc<Current>, Arc<RwLock<Value>>);

/// All of these take no more than this, going by their JSON.
const MOST: usize = 16 << 20;
/// Settings that matter for a search, by how they begin.
const TOLD: [&str; 8] =
    ["analysis.", "analyze.", "highlight.", "mapping.", "max_", "query.", "query_string.", READS];

/// What the other cluster understands, as if it was a setting.
const KNOWS: &str = "pudu.knows";

/// Where the documents of an index are, if that is another cluster.
pub struct Abroad {
    pub from: Arc<Open>,
    /// How many places it has there.
    pub places: usize,
}

/// What an index is like, under the name that it has at another cluster.
struct Guise {
    mapping: Arc<Current>,
    settings: Arc<RwLock<Value>>,
    size: usize,
    /// When it was last of use.
    used: u64,
}

/// Some that were needed lately. By the name, and by what says that nothing changed since then.
#[derive(Default)]
pub struct Guises(Mutex<HashMap<(String, String), Guise>>);

static TURN: AtomicU64 = AtomicU64::new(1);

/// A number that nothing else has.
pub(super) fn turn() -> u64 {
    TURN.fetch_add(1, Relaxed)
}

/// How many there were.
pub(super) fn turns() -> u64 {
    TURN.load(Relaxed)
}

impl Guises {
    /// One that is known, or that can be made.
    fn get<E>(
        &self,
        name: &str,
        mark: &str,
        make: impl FnOnce() -> Result<(Mapping, Value, usize), E>,
    ) -> Result<Look, E> {
        let key = (name.to_string(), mark.to_string());
        if let Some(g) = self.0.lock().get_mut(&key) {
            g.used = turn();
            return Ok((g.mapping.clone(), g.settings.clone()));
        }
        let (m, s, size) = make()?;
        let (m, s) = (Arc::new(Current::new(m)), Arc::new(RwLock::new(s)));
        let mut l = self.0.lock();
        // What it was before is of no use any more.
        l.retain(|(n, _), _| n != name);
        while !l.is_empty() && l.values().map(|g| g.size).sum::<usize>() + size > MOST {
            let oldest = l.iter().min_by_key(|(_, g)| g.used).map(|(k, _)| k.clone());
            oldest.map(|k| l.remove(&k));
        }
        l.insert(key, Guise { mapping: m.clone(), settings: s.clone(), size, used: turn() });
        Ok((m, s))
    }
}

/// An index without documents, which all of these share.
pub(super) fn nothing(analyzed: bool) -> Result<(Index, IndexReader, Fields)> {
    static BOTH: [OnceLock<(Index, IndexReader)>; 2] = [const { OnceLock::new() }; 2];
    let (schema, fields) = schema();
    let one = &BOTH[usize::from(analyzed)];
    if one.get().is_none() {
        let i = Index::create_in_ram(schema);
        i.tokenizers().register(TOKENIZER, if analyzed { unpack() } else { analyzer() });
        let r = i.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        let _ = one.set((i, r));
    }
    let (i, r) = one.get().context("there is no empty index")?;
    Ok((i.clone(), r.clone(), fields))
}

impl Idx {
    /// Something in the place of an index whose documents are elsewhere.
    fn hollow(
        name: &str,
        (uuid, created): (&str, i64),
        (mapping, settings): (Arc<Current>, Arc<RwLock<Value>>),
        (abroad, whole): (Option<Abroad>, Option<Arc<Idx>>),
        (cfg, crew): (Arc<Config>, Crew),
    ) -> Result<Idx> {
        let (index, reader, fields) = nothing(mapping.read().analyzed)?;
        Ok(Idx {
            name: name.into(),
            uuid: uuid.into(),
            created,
            part: None,
            abroad,
            whole,
            version: AtomicU64::new(0),
            saved: AtomicU64::new(0),
            before: Mutex::default(),
            turn: AtomicU64::new(0),
            told: Mutex::default(),
            dir: PathBuf::new(),
            fields,
            index,
            reader,
            mapping,
            settings,
            write: Mutex::new(WriteState {
                writer: None,
                queue: Default::default(),
                wal: Wal::nowhere(),
                replay: false,
                pending: HashMap::new(),
                pending_bytes: 0,
                next_seq: 0,
                applied: 0,
                dirty_since: None,
                last_use: Instant::now(),
                meta_dirty: false,
                // Nobody can write to it.
                deleted: true,
                busy: false,
                base: None,
                learned: None,
            }),
            dirty: AtomicBool::new(false),
            last_commit: Mutex::new(Instant::now()),
            begun: Default::default(),
            blocked: AtomicU8::new(blocks::WRITES),
            stamps: Default::default(),
            crew,
            cfg,
        })
    }

    /// What another cluster has to know about this index to search it.
    pub fn tell(&self) -> String {
        let s = flat_settings(&self.settings.read());
        // It may be of an older version, and has other files and sets.
        let s = crate::analysis::lists::given(&s);
        let mut s: Map<String, Value> = s
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(k, _)| TOLD.iter().any(|t| k.starts_with(t)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        s.insert(KNOWS.into(), json!(entry::LEVEL));
        let mut m = self.mapping.read().to_json();
        if let Some(o) = m.as_object_mut() {
            o.shift_remove("_meta");
        }
        json!({"settings": s, "mappings": m}).to_string()
    }

    /// The level of the other cluster that this index is in, see `entry::LEVEL`. 0 before version 0.17.
    pub fn knows(&self) -> u64 {
        setting(&self.settings.read(), KNOWS).and_then(Value::as_u64).unwrap_or(0)
    }

    /// Changes with what `tell` says.
    pub fn mark(&self) -> String {
        let turn = self.turn.load(Ordering::Acquire);
        if let Some((_, m)) = self.told.lock().as_ref().filter(|t| t.0 == turn) {
            return m.clone();
        }
        let m = mark_of(&self.tell());
        *self.told.lock() = Some((turn, m.clone()));
        m
    }

    /// The same index under another name. It has no documents.
    pub fn under(&self, name: &str, e: &Engine) -> Result<Arc<Idx>> {
        let turn = self.whole.as_deref().unwrap_or(self).turn.load(Ordering::Acquire);
        // Another cluster may have something with the same name. Both are kept. So are those with other fields.
        let veil =
            self.mapping.read().veil.as_ref().map(|v| v.sees.to_json().to_string()).unwrap_or_default();
        let own = e.guises.get(&format!("here/{name}/{veil}"), &format!("{}/{turn}", self.uuid), || {
            let mut m = Mapping::clone(&self.mapping.read());
            m.index = name.into();
            // How large it is, more or less.
            let size = 1000 + 300 * m.fields.len();
            Ok::<_, anyhow::Error>((m, self.settings.read().clone(), size))
        })?;
        Ok(Arc::new(Idx::hollow(
            name,
            (&self.uuid, self.created),
            own,
            (None, self.whole.clone()),
            (self.cfg.clone(), self.crew.clone()),
        )?))
    }

    /// The same index for somebody who sees only some of its fields.
    pub fn veiled(self: &Arc<Idx>, sees: &Arc<Sees>, e: &Engine) -> Result<Arc<Idx>> {
        let turn = self.turn.load(Ordering::Acquire);
        let of = format!("veil/{}/{}", self.name, sees.to_json());
        let own = e.guises.get(&of, &format!("{}/{turn}", self.uuid), || {
            let m = self.mapping.read();
            // The other mapping is there anyway, until it changes.
            let size = 1000 + 600 * m.fields.len();
            Ok::<_, anyhow::Error>((m.under(sees.clone()), self.settings.read().clone(), size))
        })?;
        Ok(Arc::new(Idx::hollow(
            &self.name,
            (&self.uuid, self.created),
            own,
            (None, Some(self.clone())),
            (self.cfg.clone(), self.crew.clone()),
        )?))
    }
}

/// Stands for a text.
pub fn mark_of(told: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&security::sha(told)[..18])
}

impl Engine {
    /// An index of another cluster. `tell` gives what `Idx::tell` said there, if it is not known here yet.
    pub fn foreign(
        &self,
        name: &str,
        (uuid, created, mark): (&str, i64, &str),
        abroad: Abroad,
        tell: impl FnOnce() -> Result<String>,
    ) -> Result<Arc<Idx>> {
        let own = self.guises.get(name, &format!("{uuid}/{mark}"), || {
            let told = tell()?;
            let v: Value = serde_json::from_str(&told)?;
            let s = flat_settings(&v["settings"]);
            let mut m = mapping_for(&self.cfg, name, &s)?;
            m.merge_saved(&v["mappings"])?;
            Ok::<_, anyhow::Error>((m, s, 1000 + 3 * told.len()))
        })?;
        Ok(Arc::new(Idx::hollow(
            name,
            (uuid, created),
            own,
            (Some(abroad), None),
            (self.cfg.clone(), self.crew.clone()),
        )?))
    }
}
