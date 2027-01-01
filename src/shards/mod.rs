//! Indices that are divided over the nodes.
//!
//! A cluster keeps everything on every node. That is simple and quick to read, but it cannot hold
//! more than its smallest node, and more nodes do not make writing faster. With `cluster.copies`,
//! new indices are divided into parts, and each part is only on as many nodes.
//!
//! The parts belong to groups of nodes, a fixed number of them, however many indices there are.
//! Every group is a cluster of its own, with its own log. What an index is called, its settings,
//! its mapping, and which groups have its parts is still known to all nodes, through the log of all
//! of them. So any node can take any request: it sends documents to the groups of their parts, and
//! asks one node of each group when something is searched.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use parking_lot::lock_api::ArcRwLockReadGuard;
use parking_lot::{Mutex, RawRwLock, RwLock};
use serde_json::{json, Value};

use crate::cluster::raft::Members;
use crate::cluster::wire::{Change, Learn, PartAnswer, PartWork, Work};
use crate::cluster::{leave, Cluster, Setup};
use crate::config;
use crate::entry;
use crate::error::EsError;
use crate::halt::Named;
use crate::storage::{glob, Engine};

pub mod abroad;
pub mod plan;
pub mod read;
mod rescue;
mod state;
pub mod write;

use plan::Plan;
pub use write::parallel;

/// A group that this node takes part in.
pub struct Local {
    pub cluster: Arc<Cluster>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Held by requests, so that a group is not left in the middle of one.
    used: Arc<RwLock<()>>,
}

/// A group on this node that stays as long as this is held.
pub(super) struct Used {
    pub cluster: Arc<Cluster>,
    _guard: ArcRwLockReadGuard<RawRwLock, ()>,
}

pub struct Shards {
    hub: Weak<Cluster>,
    engine: Arc<Engine>,
    cfg: config::Cluster,
    root: PathBuf,
    here: RwLock<BTreeMap<u32, Local>>,
    /// Who led a group when it was last asked.
    leaders: Mutex<HashMap<u32, String>>,
    /// Groups without a leader.
    down: Mutex<HashSet<u32>>,
    /// What the parts of a group know about their index, as far as this node knows.
    known: Mutex<HashMap<(u32, String), u64>>,
    /// Where the next documents go that can go anywhere.
    turn: AtomicUsize,
    /// Groups that had no leader when they were last asked something.
    alone: Mutex<HashMap<u32, Instant>>,
    /// When a node last answered, or last did not.
    seen: Mutex<HashMap<String, Result<Instant, Instant>>>,
    /// What other nodes will ask about again.
    kept: Mutex<HashMap<String, read::Kept>>,
    /// What this node does for others, by the names they have for it.
    running: Named,
    said: Mutex<HashMap<u32, String>>,
    /// How all groups were doing a moment ago.
    state: Mutex<Option<(Instant, &'static str, Value)>>,
}

/// Where the state says which nodes should have no parts, because they are to leave.
pub const EXCLUDE: (&str, &str) = ("settings", "cluster.routing.allocation.exclude._name");

/// Says in the directory of a group what this node does there.
const ROLE: &str = "role";

impl Shards {
    pub fn new(hub: &Arc<Cluster>, engine: Arc<Engine>, cfg: config::Cluster) -> Result<Arc<Shards>> {
        let root = engine.cfg.data.join("shards");
        std::fs::create_dir_all(&root)?;
        let s = Arc::new(Shards {
            hub: Arc::downgrade(hub),
            engine,
            cfg,
            root,
            here: Default::default(),
            leaders: Default::default(),
            down: Default::default(),
            known: Default::default(),
            turn: AtomicUsize::new(entry::random() as usize >> 1),
            alone: Default::default(),
            seen: Default::default(),
            kept: Default::default(),
            running: Default::default(),
            said: Default::default(),
            state: Default::default(),
        });
        for (g, dir) in s.directories()? {
            // It was about to be deleted.
            if let Some(g) = g.strip_prefix("gone-").and_then(|g| g.parse().ok()) {
                s.clear(g, &dir)?;
            }
        }
        for (g, dir) in s.directories()? {
            if let (Ok(g), Ok(role)) = (g.parse(), std::fs::read_to_string(dir.join(ROLE))) {
                s.start(g, role == "witness")?;
            }
        }
        Ok(s)
    }

    fn directories(&self) -> Result<Vec<(String, PathBuf)>> {
        let l = std::fs::read_dir(&self.root)?.map(|e| {
            let e = e?;
            Ok((e.file_name().to_string_lossy().into_owned(), e.path()))
        });
        l.collect()
    }

    /// Whether new indices are divided.
    pub fn is_on(&self) -> bool {
        self.cfg.copies.is_some()
    }

    pub fn plan(&self) -> Option<Arc<Plan>> {
        self.engine.plan()
    }

    pub fn local(&self, group: u32) -> Option<Arc<Cluster>> {
        self.here.read().get(&group).map(|l| l.cluster.clone())
    }

    /// The same for a request that needs it for a while. Not if this node is to leave the group, or
    /// has left it without having noticed.
    fn used(&self, group: u32) -> Option<Used> {
        let me = &self.cfg.name;
        self.plan().filter(|p| p.groups.get(&group).is_some_and(|g| g.target.has(me)))?;
        let l = self.here.read();
        let l = l.get(&group)?;
        Some(Used { cluster: l.cluster.clone(), _guard: l.used.try_read_arc()? })
    }

    /// The groups this node has data of.
    pub fn engines(&self) -> Vec<(u32, Arc<Engine>)> {
        let l = self.here.read();
        l.iter().filter_map(|(g, l)| Some((*g, l.cluster.engine()?.clone()))).collect()
    }

    /// Waits until the groups can get data, if there are to be any. Without one, there is nowhere
    /// to put a new index. Others may be missing for long, if some node is.
    pub fn wait(&self) -> Result<(), EsError> {
        let begin = Instant::now();
        while self.is_on() {
            let plan = self.plan().unwrap_or_default();
            let some = plan.ready().next().is_some();
            if plan.is_ready() || some && begin.elapsed() > Duration::from_secs(3) {
                break;
            }
            if begin.elapsed() > Duration::from_secs(30) {
                return Err(write::unavailable(
                    "the nodes that get the parts of new indices have not met yet, see their logs",
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    /// How the configuration of this node wants the groups to be. It must be the same on all.
    pub fn shape(&self) -> Value {
        let nodes: Vec<&String> = self.cfg.nodes.keys().collect();
        json!({"nodes": nodes, "copies": self.cfg.copies, "shards": self.cfg.parts()})
    }

    /// Looks after the groups until the node stops.
    pub fn run(&self) {
        let mut ticks = 0u64;
        while let Some(hub) = self.hub.upgrade().filter(|h| !h.is_stopping() && h.broken().is_none()) {
            std::thread::sleep(Duration::from_millis(100));
            ticks += 1;
            if let Err(e) = self.settle(&hub, ticks) {
                self.say(0, &format!("{e:#}"));
            }
            let l: Vec<(u32, Arc<Cluster>)> =
                self.here.read().iter().map(|(g, l)| (*g, l.cluster.clone())).collect();
            if ticks.is_multiple_of(5) {
                self.look_again(&hub);
            }
            if let Some((g, why)) = l.iter().find_map(|(g, c)| Some((g, c.broken()?))) {
                hub.give_up(format!("group {g}: {why}"));
            }
            if ticks.is_multiple_of(50) {
                let now = Instant::now();
                self.kept.lock().retain(|_, k| k.until > now);
                for (_, c) in &l {
                    c.checkpoint();
                    c.engine().iter().for_each(|e| e.maintain());
                }
                for (g, c) in l.iter().filter(|(_, c)| c.leads() && !c.is_witness()) {
                    if let Err(e) = self.sweep(&hub, c) {
                        self.say(*g, &format!("{e:#}"));
                    }
                }
            }
        }
        for (_, l) in std::mem::take(&mut *self.here.write()) {
            l.end();
            l.cluster.engine().iter().for_each(|e| e.shutdown());
            l.cluster.checkpoint();
        }
    }

    fn say(&self, group: u32, what: &str) {
        let old = self.said.lock().insert(group, what.to_string());
        if old.as_deref() != Some(what) {
            match group {
                0 => eprintln!("cluster: {what}"),
                g => eprintln!("cluster: group {g}: {what}"),
            }
        }
    }

    /// Does what the plan says, and makes one.
    fn settle(&self, hub: &Arc<Cluster>, ticks: u64) -> Result<()> {
        let me = hub.name().to_string();
        let plan = self.plan().unwrap_or_default();
        for (g, group) in &plan.groups {
            let wanted = group.target.has(&me);
            let witness = group.target.witness.contains(&me);
            let Some(c) = self.local(*g) else {
                // Before it begins, only those matter that begin it. After it has begun, nobody may do
                // that again, so a node whose disk is new has to know the plan of today: on the way
                // there it also sees the older ones, and would begin a group without its data.
                let same = |p: Arc<Plan>| p.groups.get(g).is_some_and(|x| x == group);
                if !group.founded && group.first.has(&me) {
                    if !hub.is_up_to_date() || !self.plan().is_some_and(same) {
                        continue;
                    }
                    self.take_over(*g, group)?;
                    self.start(*g, group.first.witness.contains(&me))?;
                } else if group.founded && wanted {
                    self.start(*g, witness)?;
                }
                continue;
            };
            c.aim(group.target.clone());
            if !group.founded && c.leads() {
                hub.submit(Change::Plan(json!({ "founded": g }).to_string().into_bytes()))?;
            }
            let fits = wanted && witness == c.is_witness();
            if !fits && ticks.is_multiple_of(10) && self.is_out(hub, *g, &group.target, &me) {
                self.retire(*g)?;
            }
        }
        // One that never began was replaced by another one, or one that lost too many nodes. What
        // this node has of that may still be needed until the other one has begun.
        let needed = |g: &u32| plan.groups.values().any(|x| !x.founded && x.was.contains(g));
        let gone = |g: &&u32| !plan.groups.contains_key(g) && !needed(g);
        let old: Vec<u32> = self.here.read().keys().filter(gone).copied().collect();
        for g in old {
            if plan.version > 0
                && hub.is_up_to_date()
                && self.plan().is_some_and(|p| !p.groups.contains_key(&g))
            {
                self.retire(g)?;
            }
        }
        let often = if plan.is_ready() { 100 } else { 10 };
        if hub.leads() && ticks.is_multiple_of(often) {
            self.make_plan(hub, &plan)?;
        }
        Ok(())
    }

    /// Whether a group goes on without this node, or at least does so until it begins anew.
    fn is_out(&self, hub: &Cluster, g: u32, target: &Members, me: &str) -> bool {
        let others = target.data.iter().chain(&target.witness).filter(|n| *n != me);
        others.filter_map(|n| hub.ask_group(g, n, "members", b"").ok()).any(|(status, b)| {
            status == 200 && serde_json::from_slice::<Members>(&b).is_ok_and(|m| !m.has(me))
        })
    }

    /// The nodes that can have parts, if `without` should have none. An error if they are too few.
    pub fn nodes_without(&self, without: &str) -> Result<Vec<String>, EsError> {
        let patterns: Vec<&str> = without.split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
        let all = self.cfg.nodes.keys();
        let l: Vec<String> = all.filter(|n| !patterns.iter().any(|p| glob(p, n))).cloned().collect();
        let copies = self.cfg.copies.unwrap_or(1);
        if l.len() < copies {
            let m = format!("without [{without}] there are not enough nodes for {copies} copies");
            return Err(EsError::bad("illegal_argument_exception", m));
        }
        Ok(l)
    }

    /// The leader changes the plan when all nodes are there and want the same.
    fn make_plan(&self, hub: &Cluster, old: &Plan) -> Result<()> {
        let nodes: Vec<String> = self.cfg.nodes.keys().cloned().collect();
        let without = self.engine.state_get(EXCLUDE.0, EXCLUDE.1);
        let some = self.nodes_without(without.as_ref().and_then(Value::as_str).unwrap_or(""));
        let new = match self.cfg.copies {
            Some(n) => plan::place(&some.map_err(|e| anyhow!(e.reason))?, self.cfg.parts(), n, old),
            None if old.copies == 0 => return Ok(()),
            None => Plan { copies: 0, version: old.version + 1, ..old.clone() },
        };
        if new == *old {
            return Ok(());
        }
        let shape = self.shape().to_string().into_bytes();
        let differs = |n: &&String| {
            *n != hub.name() && !hub.ask_group(0, n, "shape", b"").is_ok_and(|a| a.0 == 200 && a.1 == shape)
        };
        if let Some(n) = nodes.iter().find(differs) {
            self.say(
                0,
                &format!(
                    "the parts of indices are given to nodes as soon as {n} is there and has the same \
                     cluster.nodes, cluster.copies and cluster.shards"
                ),
            );
            return Ok(());
        }
        hub.submit(Change::Plan(json!({ "plan": new }).to_string().into_bytes()))?;
        Ok(())
    }

    fn dir(&self, g: u32) -> PathBuf {
        self.root.join(g.to_string())
    }

    /// Begins to take part in a group.
    fn start(&self, g: u32, witness: bool) -> Result<()> {
        let hub = self.hub.upgrade().context("stopping")?;
        let dir = self.dir(g);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join(ROLE), if witness { "witness" } else { "data" })?;
        let plan = self.plan().unwrap_or_default();
        let group = plan.groups.get(&g);
        // Those who come later have to be told who takes part.
        let first = group.filter(|g| !g.founded).map(|g| g.first.clone()).unwrap_or_default();
        let engine = if witness { None } else { Some(Arc::new(self.open(&dir, &plan)?)) };
        engine.iter().for_each(|e| e.register());
        let keep = ((self.cfg.log_mb << 20) / plan.groups.len().max(1) as u64).max(8 << 20);
        let setup = Setup { group: g, data: dir, engine, first: Some(first), keep };
        let (cluster, threads) = hub.start_group(setup)?;
        if let Some(g) = group {
            cluster.aim(g.target.clone());
        }
        let l = Local { cluster, threads: Mutex::new(threads), used: Default::default() };
        self.here.write().insert(g, l);
        Ok(())
    }

    fn open(&self, dir: &Path, plan: &Plan) -> Result<Engine> {
        let mut cfg = (*self.engine.cfg).clone();
        cfg.data = dir.to_path_buf();
        cfg.pipelines.clear();
        cfg.retention.clear();
        // An index that is written to has a part in each group, and so a writer in each.
        let me = &self.cfg.name;
        let n = plan.groups.values().filter(|g| g.target.data.contains(me)).count().max(1);
        cfg.storage.max_open_writers = (cfg.storage.max_open_writers / n).max(1);
        if cfg.storage.writer_memory_mb == 0 {
            cfg.storage.writer_memory_mb = ((cfg.storage.writer_memory() >> 20) * 2 / (n + 1)).max(20);
        }
        self.engine.open_beside(cfg)
    }

    /// Stops to take part in a group.
    fn leave_alone(&self, g: u32) -> Option<Local> {
        let l = self.here.write().remove(&g)?;
        // Requests that began before this was decided. They do not take long, or fail.
        drop(l.used.try_write_for(Duration::from_secs(5)));
        l.end();
        self.known.lock().retain(|k, _| k.0 != g);
        Some(l)
    }

    /// Stops to take part in a group, and forgets what it had. What it promised to others stays.
    fn retire(&self, g: u32) -> Result<()> {
        let Some(l) = self.leave_alone(g) else { return Ok(()) };
        l.cluster.engine().iter().for_each(|e| e.abandon());
        let gone = self.root.join(format!("gone-{g}"));
        std::fs::rename(self.dir(g), &gone)?;
        self.clear(g, &gone)?;
        eprintln!("cluster: group {g} is not on this node any more");
        Ok(())
    }

    fn clear(&self, g: u32, gone: &Path) -> Result<()> {
        let nodes: Vec<String> = self.cfg.nodes.keys().cloned().collect();
        leave(&gone.join("cluster"), &self.dir(g).join("cluster"), &nodes)?;
        std::fs::remove_dir_all(gone)?;
        Ok(())
    }

    /// Deletes the parts of indices that are gone.
    fn sweep(&self, hub: &Cluster, c: &Arc<Cluster>) -> Result<()> {
        let Some(e) = c.engine() else { return Ok(()) };
        let parts: Vec<_> = e.all().iter().map(|i| (i.uuid.clone(), i.part.unwrap_or(0))).collect();
        let gone = |l: &[(String, u32)]| {
            let all: HashSet<String> = self.engine.all().iter().map(|i| i.uuid.clone()).collect();
            l.iter().filter(|p| !all.contains(&p.0)).cloned().collect::<Vec<_>>()
        };
        // An index is known before it has parts, but maybe not here.
        if gone(&parts).is_empty() || !hub.is_up_to_date() {
            return Ok(());
        }
        let work = gone(&parts).into_iter().map(|(uuid, part)| PartWork {
            uuid,
            part,
            version: 0,
            about: None,
            work: Work::Drop,
        });
        let work: Vec<PartWork> = work.collect();
        if !work.is_empty() {
            self.known.lock().retain(|k, _| !work.iter().any(|w| w.uuid == k.1));
            c.submit(Change::Parts(work))?;
        }
        Ok(())
    }

    /// The nodes that have the data of a group, those first that should answer.
    pub fn nodes_of(&self, g: u32) -> Vec<String> {
        let plan = self.plan().unwrap_or_default();
        plan.groups.get(&g).map(|g| g.target.data.clone()).unwrap_or_default()
    }
}

impl Local {
    /// Stops it, and waits until it did.
    fn end(&self) {
        self.cluster.stop();
        for t in std::mem::take(&mut *self.threads.lock()) {
            let _ = t.join();
        }
        // A message may still wait for an answer.
        let end = Instant::now() + Duration::from_secs(2);
        for t in self.cluster.senders() {
            while !t.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// Carries out what a group decided about a part.
pub fn work(engine: &Engine, w: PartWork) -> PartAnswer {
    let fail = |e: anyhow::Error| {
        entry::check(&e);
        PartAnswer::Failed(EsError::of(&e))
    };
    let there = engine.index(&w.uuid);
    let r = match (w.work, there) {
        (Work::Write { ops, refresh, last }, _) => {
            let part = match engine.part(&w.uuid, w.part, w.version, w.about.as_ref()) {
                Ok(Some(p)) => p,
                Ok(None) => return PartAnswer::Stale,
                Err(e) => return fail(e),
            };
            part.apply_part(ops, last).and_then(|r| {
                if refresh {
                    part.refresh()?;
                }
                let done = r.done.into_iter().map(|d| {
                    d.map_err(|e| {
                        entry::check(&e);
                        EsError::of(&e)
                    })
                });
                Ok(PartAnswer::Wrote { done: done.collect(), news: r.news })
            })
        }
        // One that is not there yet has to be made for that. Otherwise a write that is behind would make it, and get in.
        (Work::Know, _) => match engine.part(&w.uuid, w.part, w.version, w.about.as_ref()) {
            Ok(Some(_)) => Ok(PartAnswer::Count(1)),
            Ok(None) => return PartAnswer::Stale,
            Err(e) => Err(e),
        },
        (_, None) => return PartAnswer::Count(0),
        (Work::Delete(q), Some(_)) => match engine.part(&w.uuid, w.part, w.version, w.about.as_ref()) {
            Ok(Some(p)) => p.delete_by_query(&q).map(|n| PartAnswer::Count(n as u64)),
            Ok(None) => return PartAnswer::Stale,
            Err(e) => Err(e),
        },
        (Work::Refresh, Some(i)) => i.refresh().map(|_| PartAnswer::Count(1)),
        (Work::Drop, Some(_)) => engine.delete(&w.uuid).map(|_| PartAnswer::Count(1)),
        (Work::Merge, Some(i)) => {
            // Nothing else in the log could go on meanwhile.
            let merge = move || {
                if let Err(e) = i.force_merge() {
                    eprintln!("error: index {}: merge: {e:#}", i.name);
                }
            };
            let t = std::thread::Builder::new().name("merge".into()).spawn(merge);
            t.map(|_| PartAnswer::Count(1)).map_err(Into::into)
        }
    };
    r.unwrap_or_else(fail)
}

/// An index gets the fields that its parts found.
pub fn learn(engine: &Engine, l: &[Learn]) {
    for n in l {
        if let Some(i) = engine.index(&n.index).filter(|i| i.uuid == n.uuid) {
            if let Err(e) = i.learn(&n.fields) {
                entry::check(&e);
                eprintln!("error: index {}: {e:#}", n.index);
            }
        }
    }
}

/// Changes the plan, if nobody else was faster.
pub fn accept(engine: &Engine, change: &[u8]) {
    let change: Value = serde_json::from_slice(change).unwrap_or_default();
    let mut plan = (*engine.plan().unwrap_or_default()).clone();
    if let Some(g) = change["founded"].as_u64() {
        match plan.groups.get_mut(&(g as u32)) {
            Some(g) if !g.founded => (g.founded, g.was) = (true, vec![]),
            _ => return,
        }
        plan.version += 1;
    } else if let Some(node) = change["renew"]["node"].as_str() {
        let number = |k: &str| change["renew"][k].as_u64().unwrap_or(0) as u32;
        let (old, new) = (number("group"), number("as"));
        if new != plan.last + 1 || !plan.groups.contains_key(&old) {
            return;
        }
        // First the indices. If this ends halfway, all of it is done again.
        for i in engine.all() {
            if let Err(e) = i.move_part(old, new) {
                entry::check(&e);
                eprintln!("error: index {}: {e:#}", i.name);
            }
        }
        plan.renew(old, node);
    } else {
        match serde_json::from_value::<Plan>(change["plan"].clone()) {
            Ok(new) if new.version == plan.version + 1 => plan = new,
            _ => return,
        }
    }
    if let Err(e) = engine.state_put("shards", "plan", Some(json!(plan))) {
        entry::check(&e);
        eprintln!("error: cluster: {e:#}");
    }
}
