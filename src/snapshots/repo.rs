//! What a repository consists of.
//!
//! ```text
//! pudu-repository.json              says that this is one, and which
//! data/ab/ab12...                   pieces of files, named after the SHA-256 of what is in them
//! manifests/<uuid>.json.zst         everything about a snapshot: its indices and their files
//! snapshots/<name>.<uuid>.json      what is shown about it. Written last: without it, there is none
//! ```
//!
//! The files of an index never change, so most of a snapshot is there already when the next one is
//! made. A piece belongs to every snapshot that names it, and is deleted with the last of them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::jobs::Moved;
use super::store::{digest, Dir, Item, Store, S3};
use crate::cluster::wire::{pack, unpack};
use crate::config::Config;
use crate::error::EsError;
use crate::lifecycle::parse_size;
use crate::storage::{flat_settings, is_on, new_id};

/// Files are cut into pieces of this size. That is also about the memory that a snapshot takes.
const PIECE: usize = 8 << 20;
/// How what is described above is written down.
const FORMAT: u64 = 1;
const MARKER: &str = "pudu-repository.json";
/// Things nobody needs are deleted when they are older than this. Newer ones may belong to a
/// snapshot that another server is making.
const OLD: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub name: String,
    pub size: u64,
    pub pieces: Vec<String>,
}

/// The files of a part of an index.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub docs: u64,
    /// `meta.json` of Tantivy, nothing for a part that never got a document.
    pub meta: Value,
    pub files: Vec<File>,
    /// Who sent it. If the same node does it again the next time, most files are there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexData {
    pub name: String,
    pub uuid: String,
    pub created: i64,
    pub settings: Value,
    pub mappings: Value,
    /// Names, with their options.
    pub aliases: Map<String, Value>,
    /// `None` for one that could not be saved.
    pub parts: Vec<Option<Part>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u64,
    pub indices: Vec<IndexData>,
    /// Data streams of which all indices are in here.
    pub streams: BTreeMap<String, Value>,
    /// Templates, pipelines, dashboards and so on.
    pub state: Option<BTreeMap<String, BTreeMap<String, Value>>>,
}

impl Manifest {
    pub fn new() -> Manifest {
        Manifest { format: FORMAT, ..Default::default() }
    }

    pub fn files(&self) -> impl Iterator<Item = &File> {
        self.indices.iter().flat_map(|i| i.parts.iter().flatten()).flat_map(|p| &p.files)
    }

    fn pieces(&self) -> impl Iterator<Item = &String> {
        self.files().flat_map(|f| &f.pieces)
    }
}

/// Keeps to a number of bytes per second.
struct Pace {
    per_second: Option<u64>,
    state: Mutex<(Instant, u64)>,
}

impl Pace {
    fn new(per_second: Option<u64>) -> Pace {
        Pace { per_second, state: Mutex::new((Instant::now(), 0)) }
    }

    fn add(&self, n: usize) {
        let Some(max) = self.per_second else { return };
        let mut s = self.state.lock();
        s.1 += n as u64;
        let due = Duration::from_secs_f64(s.1 as f64 / max as f64);
        std::thread::sleep(due.saturating_sub(s.0.elapsed()).min(Duration::from_secs(60)));
    }
}

pub struct Repo {
    pub name: String,
    /// Which one was registered.
    uuid: Option<String>,
    readonly: bool,
    store: Store,
    out: Pace,
    back: Pace,
}

/// Summaries that were read before, by the uuid of their snapshot. They never change.
pub type Cache = Mutex<HashMap<String, Arc<Value>>>;

/// What is in a repository already.
pub struct Known {
    pieces: Mutex<HashSet<String>>,
    /// Files by name and size.
    files: HashMap<(String, u64), Vec<String>>,
}

pub fn broken(name: &str, why: impl std::fmt::Display) -> anyhow::Error {
    EsError::new(500, "repository_exception", format!("[{name}] {why}")).into()
}

fn bad(name: &str, why: impl std::fmt::Display) -> EsError {
    EsError::bad("repository_exception", format!("[{name}] {why}"))
}

/// A path as it is without symbolic links, as far as it exists.
fn real(p: &Path) -> PathBuf {
    let there = p.ancestors().find_map(|a| Some((a, a.canonicalize().ok()?)));
    there.map_or(p.to_path_buf(), |(a, r)| match p.strip_prefix(a) {
        Ok(rest) if !rest.as_os_str().is_empty() => r.join(rest),
        _ => r,
    })
}

/// The directory of a repository, if the configuration allows it.
fn place(cfg: &Config, name: &str, location: &str) -> Result<PathBuf, EsError> {
    let all = &cfg.snapshots.paths;
    let Some(first) = all.first() else {
        let m = "snapshots.paths in pudu.toml has to say in which directories repositories may be, such as \
                 paths = [\"/mnt/backup\"]";
        return Err(bad(name, m));
    };
    let p = first.join(location);
    let inside = |p: &Path| all.iter().any(|a| real(p).starts_with(real(a)));
    if p.components().any(|c| c == Component::ParentDir) || !inside(&p) {
        let l = all.iter().map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        return Err(bad(name, format!("location [{location}] is not in one of snapshots.paths: {l}")));
    }
    if real(&p).starts_with(real(&cfg.data)) {
        return Err(bad(name, "the location is in the data directory, and would be lost with it"));
    }
    Ok(p)
}

impl Repo {
    /// Checks the definition of a repository, as in a request that registers it.
    pub fn open(cfg: &Config, name: &str, def: &Value) -> Result<Repo> {
        let mut s = flat_settings(&def["settings"]).as_object().cloned().unwrap_or_default();
        let mut text = |k: &str| s.shift_remove(k).map(|v| crate::event::display(&v));
        let size = |k: &str, v: Option<String>| match v {
            None => Ok(None),
            Some(v) => match parse_size(&v) {
                Some(0) => Ok(None),
                Some(n) => Ok(Some(n)),
                None => Err(bad(name, format!("[{k}] is not a size: [{v}]"))),
            },
        };
        let (out, back) = ("max_snapshot_bytes_per_sec", "max_restore_bytes_per_sec");
        let (out, back) = (size(out, text(out))?, size(back, text(back))?);
        let readonly = text("readonly").is_some_and(|v| is_on(Some(&json!(v))));
        // It always is.
        text("compress");
        let store = match def["type"].as_str() {
            Some("fs") => {
                let l = text("location").ok_or_else(|| bad(name, "missing location"))?;
                Store::Dir(Dir::new(place(cfg, name, &l)?))
            }
            Some("s3") => {
                let bucket =
                    text("bucket").ok_or_else(|| bad(name, "no bucket defined for s3 repository"))?;
                let good = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_');
                if bucket.is_empty() || !bucket.chars().all(good) {
                    return Err(bad(name, format!("bad bucket name [{bucket}]")).into());
                }
                let client = text("client").unwrap_or("default".into());
                let access = cfg.snapshots.s3.get(&client).ok_or_else(|| {
                    bad(
                        name,
                        format!(
                            "there is no [snapshots.s3.{client}] in pudu.toml, which says how to get there"
                        ),
                    )
                })?;
                Store::S3(Box::new(S3::new(access, &bucket, &text("base_path").unwrap_or_default())?))
            }
            Some(t) => {
                let m = format!("repository type [{t}] does not exist, only [fs] and [s3]");
                return Err(bad(name, m).into());
            }
            None => return Err(bad(name, "[type] is missing").into()),
        };
        if let Some(k) = s.keys().next() {
            return Err(bad(name, format!("unknown setting [{k}]")).into());
        }
        let uuid = def["uuid"].as_str().map(str::to_string);
        Ok(Repo { name: name.into(), uuid, readonly, store, out: Pace::new(out), back: Pace::new(back) })
    }

    fn marker(&self) -> Result<Option<String>> {
        let Some(b) = self.store.get(MARKER)? else { return Ok(None) };
        let v: Value = serde_json::from_slice(&b).with_context(|| MARKER)?;
        if v["format"].as_u64().is_none_or(|f| f > FORMAT) {
            bail!("this repository was made by a newer version of Pudu");
        }
        Ok(Some(v["uuid"].as_str().context(MARKER)?.to_string()))
    }

    /// Makes sure that there is a repository, and says which one it is.
    pub fn found(&self) -> Result<String> {
        let there = self.marker().map_err(|e| broken(&self.name, format!("{e:#}")))?;
        if let Some(u) = there {
            return Ok(u);
        }
        if self.readonly {
            return Err(broken(&self.name, "there is no repository, and with [readonly] none is made"));
        }
        let uuid = new_id();
        let v = json!({"format": FORMAT, "uuid": uuid, "by": concat!("pudu ", env!("CARGO_PKG_VERSION"))});
        self.store.put(MARKER, v.to_string().as_bytes()).map_err(|e| broken(&self.name, format!("{e:#}")))?;
        self.store.settle();
        Ok(uuid)
    }

    /// Fails if this is not the repository that was registered: its disk may not be mounted, and then
    /// everything would go to the one below.
    pub fn check(&self) -> Result<()> {
        match self.marker().map_err(|e| broken(&self.name, format!("{e:#}")))? {
            Some(u) if self.uuid.as_ref() == Some(&u) => Ok(()),
            Some(_) => Err(broken(&self.name, "there is another repository in its place, register it again")),
            None => Err(broken(&self.name, "the repository is gone. Is its disk or directory mounted?")),
        }
    }

    pub fn check_writable(&self) -> Result<()> {
        if self.readonly {
            let m = format!("[{}] cannot be changed in a readonly repository", self.name);
            return Err(EsError::new(500, "repository_exception", m).into());
        }
        self.check()
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// For a test whether all nodes see the same.
    pub fn leave(&self, id: &str, node: &str) -> Result<()> {
        self.store.put(&format!("tests/{id}/{node}"), node.as_bytes())
    }

    pub fn sees(&self, id: &str, node: &str) -> Result<bool> {
        Ok(self.store.get(&format!("tests/{id}/{node}"))?.is_some())
    }

    pub fn forget(&self, id: &str, nodes: &[String]) {
        let l: Vec<String> = nodes.iter().map(|n| format!("tests/{id}/{n}")).collect();
        let _ = self.store.delete(&l);
        if let Store::Dir(d) = &self.store {
            d.remove(&format!("tests/{id}"));
            d.remove("tests");
        }
    }

    /// What there is to say about each snapshot, the oldest first.
    pub fn summaries(&self, cache: &Cache) -> Result<Vec<Arc<Value>>> {
        let l = self.store.list("snapshots/")?;
        let uuid = |i: &Item| Some(i.name.strip_suffix(".json")?.rsplit_once('.')?.1.to_string());
        let l: Vec<(String, String)> = l.iter().filter_map(|i| Some((uuid(i)?, i.name.clone()))).collect();
        let new: Vec<(String, String)> = {
            let c = cache.lock();
            l.iter().filter(|(u, _)| !c.contains_key(u)).cloned().collect()
        };
        let names: Vec<String> = new.iter().map(|n| n.1.clone()).collect();
        for ((u, name), b) in new.iter().zip(self.store.get_all(&names)?) {
            // Deleted just now, if it is not there.
            if let Some(b) = b {
                let mut v: Value =
                    serde_json::from_slice(&b).with_context(|| format!("cannot read {name}"))?;
                v["uuid"] = json!(u);
                cache.lock().insert(u.clone(), Arc::new(v));
            }
        }
        let c = cache.lock();
        let mut out: Vec<Arc<Value>> = l.iter().filter_map(|(u, _)| c.get(u).cloned()).collect();
        out.sort_by_key(|v| (v["start_time_in_millis"].as_i64(), v["uuid"].as_str().map(str::to_string)));
        Ok(out)
    }

    pub fn manifest(&self, uuid: &str) -> Result<Manifest> {
        let name = format!("manifests/{uuid}.json.zst");
        let b = self.store.get(&name)?.with_context(|| format!("{name} is missing"))?;
        let b = zstd::decode_all(&b[..]).with_context(|| format!("{name} is damaged"))?;
        let m: Manifest = serde_json::from_slice(&b).with_context(|| format!("{name} is damaged"))?;
        if m.format > FORMAT {
            bail!("the snapshot was made by a newer version of Pudu");
        }
        Ok(m)
    }

    /// The last step of a snapshot, after which there is one.
    pub fn finish(&self, uuid: &str, name: &str, m: &Manifest, about: &Value) -> Result<()> {
        // Nothing of it may have been lost or deleted meanwhile.
        let there: HashSet<String> = self.pieces()?.into_iter().map(|p| p.0).collect();
        if let Some(p) = m.pieces().find(|p| !there.contains(*p)) {
            bail!("piece {p} is gone. Does another server clean up this repository?");
        }
        self.store
            .put(&format!("manifests/{uuid}.json.zst"), &zstd::encode_all(&serde_json::to_vec(m)?[..], 3)?)?;
        self.store.settle();
        self.store.put(&format!("snapshots/{name}.{uuid}.json"), &serde_json::to_vec_pretty(about)?)?;
        self.store.settle();
        Ok(())
    }

    fn pieces(&self) -> Result<Vec<(String, Item)>> {
        let l = self.store.list("data/")?.into_iter().filter(|i| i.size > 0);
        Ok(l.filter_map(|i| Some((i.name.rsplit_once('/')?.1.to_string(), i))).collect())
    }

    /// Finds out what need not be sent, with the manifests of some snapshots.
    pub fn known(&self, before: &[String]) -> Result<Known> {
        let pieces: HashSet<String> = self.pieces()?.into_iter().map(|p| p.0).collect();
        let mut files = HashMap::new();
        for m in before {
            // Without it, a bit more has to be read.
            let Ok(m) = self.manifest(m) else { continue };
            for f in m.indices.into_iter().flat_map(|i| i.parts).flatten().flat_map(|p| p.files) {
                // Deletions have the number of a commit in their name, which can come twice.
                if !f.name.ends_with(".del") && f.pieces.iter().all(|p| pieces.contains(p)) {
                    files.insert((f.name, f.size), f.pieces);
                }
            }
        }
        Ok(Known { pieces: Mutex::new(pieces), files })
    }

    /// Sends what is new in a directory of Tantivy that does not change any more.
    pub fn send(
        &self,
        dir: &Path,
        known: &Known,
        moved: &Moved,
        go_on: &dyn Fn() -> Result<()>,
    ) -> Result<Part> {
        let meta: Value = serde_json::from_slice(&std::fs::read(dir.join("meta.json"))?)?;
        let mut names = Vec::new();
        for e in std::fs::read_dir(dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if name != "meta.json" && !name.starts_with('.') {
                names.push((name, e.metadata()?.len()));
            }
        }
        names.sort();
        let mut files = Vec::with_capacity(names.len());
        for (name, size) in names {
            go_on()?;
            if let Some(l) = known.files.get(&(name.clone(), size)) {
                moved.file(size, 0);
                files.push(File { name, size, pieces: l.clone() });
                continue;
            }
            let mut f = std::fs::File::open(dir.join(&name))?;
            let (mut pieces, mut sent, mut left) = (Vec::new(), 0, size);
            while left > 0 {
                go_on()?;
                let mut b = Vec::with_capacity(left.min(PIECE as u64) as usize);
                Read::take(&mut f, PIECE as u64).read_to_end(&mut b)?;
                if b.is_empty() {
                    bail!("{name} is shorter than it was");
                }
                left -= b.len() as u64;
                moved.bytes(b.len() as u64);
                let sum = digest(&b);
                if known.pieces.lock().insert(sum.clone()) {
                    let b = pack(b);
                    let r = self.store.put(&at(&sum), &b);
                    if r.is_err() {
                        known.pieces.lock().remove(&sum);
                    }
                    r?;
                    sent += b.len() as u64;
                    self.out.add(b.len());
                }
                pieces.push(sum);
            }
            moved.file(0, sent);
            files.push(File { name, size, pieces });
        }
        Ok(Part { docs: crate::storage::restore::docs_in(&meta), meta, files, node: None })
    }

    /// Gets the files of a part, and checks that they are what they were.
    pub fn fetch(&self, p: &Part, dir: &Path, moved: &Moved, go_on: &dyn Fn() -> Result<()>) -> Result<()> {
        std::fs::create_dir_all(dir)?;
        for f in &p.files {
            if f.name.contains(['/', '\\']) || f.name.starts_with('.') {
                bail!("bad file name {:?} in the snapshot", f.name);
            }
            let mut out = std::fs::File::create(dir.join(&f.name))?;
            let mut size = 0;
            for p in &f.pieces {
                go_on()?;
                let b =
                    self.store.get(&at(p))?.with_context(|| format!("piece {p} of {} is missing", f.name))?;
                self.back.add(b.len());
                let b = open(&b, p).with_context(|| format!("piece {p} of {} is damaged", f.name))?;
                out.write_all(&b)?;
                size += b.len() as u64;
                moved.bytes(b.len() as u64);
            }
            if size != f.size {
                bail!("{} is not complete", f.name);
            }
            out.sync_all()?;
            moved.file(0, 0);
        }
        Ok(())
    }

    /// Deletes some snapshots, and everything that no other one needs.
    pub fn remove(&self, all: &[Arc<Value>], gone: &[Arc<Value>], now: i64) -> Result<(u64, u64)> {
        let id = |v: &Arc<Value>| v["uuid"].as_str().unwrap_or_default().to_string();
        let dead: HashSet<String> = gone.iter().map(id).collect();
        let keep: HashSet<String> = all.iter().map(id).filter(|u| !dead.contains(u)).collect();
        // If one of these cannot be read, nobody knows what it needs, and nothing may be deleted.
        let mut needed = HashSet::new();
        for u in &keep {
            needed.extend(self.manifest(u)?.pieces().cloned());
        }
        let mut free = HashSet::new();
        for u in &dead {
            // If it is damaged, its pieces are deleted when they are old.
            free.extend(self.manifest(u).iter().flat_map(|m| m.pieces()).cloned());
        }
        let name =
            |v: &Arc<Value>| format!("snapshots/{}.{}.json", v["snapshot"].as_str().unwrap_or(""), id(v));
        self.store.delete(&gone.iter().map(name).collect::<Vec<_>>())?;
        self.store.settle();
        let of = |i: &Item| Some(i.name.strip_prefix("manifests/")?.strip_suffix(".json.zst")?.to_string());
        let mut l: Vec<Item> = self.store.list("manifests/")?;
        l.retain(|i| of(i).is_some_and(|u| dead.contains(&u) || !keep.contains(&u) && i.time < now - OLD));
        let old = |sum: &String, i: &Item| free.contains(sum) || i.time < now - OLD;
        l.extend(self.pieces()?.into_iter().filter(|(s, i)| !needed.contains(s) && old(s, i)).map(|p| p.1));
        self.store.delete(&l.iter().map(|i| i.name.clone()).collect::<Vec<_>>())?;
        Ok((l.len() as u64, l.iter().map(|i| i.size).sum()))
    }
}

/// Where a piece is.
fn at(sum: &str) -> String {
    format!("data/{}/{sum}", sum.get(..2).unwrap_or("xx"))
}

/// Unpacks a piece.
fn open(b: &[u8], sum: &str) -> Result<Vec<u8>> {
    // How long it was is written at the end, and memory is set aside for that.
    let long = b.last_chunk::<4>().is_some_and(|n| u32::from_le_bytes(*n) as usize > PIECE);
    if b.first() == Some(&1) && long {
        bail!("its size is wrong");
    }
    let b = unpack(b)?;
    if digest(&b) != sum {
        bail!("its checksum is wrong");
    }
    Ok(b.into_owned())
}
