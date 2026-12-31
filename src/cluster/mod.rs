//! Several nodes that hold the same data.
//!
//! Every change is an entry in a log. The nodes agree on its order (`raft`), and each of them
//! carries it out entry by entry (`apply`). So all nodes have all documents, any of them answers
//! searches, and as long as most of them are there, nothing is lost and writes go on.
//!
//! With `cluster.copies`, some indices are divided into parts, which belong to groups of nodes
//! (see `shards`). Each group is a cluster of its own, with its own log, whose number is not 0.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::api::App;
use crate::config;
use crate::error::EsError;
use crate::net::{never_sent, ClientTls, Http};
use crate::security::Who;
use crate::shards::Shards;
use crate::storage::{write_atomic, Engine};

mod apply;
mod driver;
pub mod http;
mod levels;
pub mod log;
pub mod raft;
pub mod wire;

use levels::Levels;
use log::DiskLog;
use raft::{Copy, Id, Log, Members, Msg, Raft, Reply};
use wire::{Answer, Change, Request, Response};

/// How long a request waits for a leader, and for the others to have it.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Why a write was not taken. It is certain that it will not happen.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    /// This node does not lead, or did not for long enough.
    NotLeader,
    /// Too much is waiting already.
    Busy,
}

type Waiter = Box<dyn FnOnce(Result<(u64, Answer), Refusal>) + Send>;

enum Event {
    /// The answer is `None` when the node does not want to have anything to do with it.
    Msg {
        from: Id,
        msg: Msg,
        answer: oneshot::Sender<Option<Reply>>,
    },
    /// `fresh` if it is about the last message from the driver and not a repeated one.
    Reply {
        from: Id,
        reply: Option<Reply>,
        fresh: bool,
        /// Whether this node is in the configuration of the other one.
        known: bool,
    },
    Propose {
        data: Vec<u8>,
        waiter: Waiter,
    },
    /// The state after this entry can be copied under this name, or could not be made ready.
    Offer {
        index: u64,
        name: Option<String>,
    },
    /// What the plan says about who takes part, read after this node asked.
    Confirm(Members),
    /// The state after this entry is in place.
    Copied {
        last: (u64, u64),
        members: (u64, Members),
    },
    CopyFailed,
}

#[derive(Default)]
struct Shared {
    leader: Option<Id>,
    sure: bool,
    /// What was decided when this node had become sure.
    floor: u64,
    term: u64,
    /// The last entry that is in the log, that is decided, and that is carried out.
    last: u64,
    last_term: u64,
    commit: u64,
    applied: u64,
    /// What is on disk without the log.
    checkpoint: u64,
    waiting: HashMap<u64, (u64, Waiter)>,
    /// For a leader: what each node has, and when it was last heard from.
    progress: Vec<(u64, Option<u64>)>,
    /// Another node wants to copy the state.
    wanted: bool,
    /// The state of another node is here, to be put in place.
    arrived: Option<Arrived>,
    copying: bool,
    /// Who takes part, and whether that is decided.
    members: (Members, bool),
    broken: Option<String>,
    stop: bool,
}

/// Connections to the other nodes, for questions while a client waits, for messages that have to be
/// quick, and for others.
#[derive(Clone)]
pub struct Lines {
    fast: Http,
    quick: Http,
    slow: Http,
}

impl Lines {
    fn new(cfg: &config::Cluster, mine: &config::Tls) -> Result<Lines> {
        let tls = ClientTls {
            ca: cfg.ca.clone(),
            insecure: cfg.insecure,
            identity: mine.client_ca.as_ref().and(mine.cert.clone().zip(mine.key.clone())),
        };
        Ok(Lines {
            fast: Http::new(&tls, Duration::from_millis(cfg.timeout_ms))?,
            quick: Http::new(&tls, Duration::from_millis((cfg.timeout_ms * 4).max(10_000)))?,
            // As many requests as clients have at once.
            slow: Http::keeping(32, &tls, PATIENCE + Duration::from_secs(15))?,
        })
    }
}

/// Whether a node knows all writes that were acknowledged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Fresh {
    Yes,
    /// It is too far behind.
    Late,
    /// There is no leader that could tell.
    Alone,
}

/// What makes one group of nodes differ from another.
pub struct Setup {
    /// 0 for all nodes, with everything that is not divided.
    pub group: u32,
    /// Where it keeps what it has.
    pub data: PathBuf,
    /// `None` for a node that only votes.
    pub engine: Option<Arc<Engine>>,
    /// Who takes part as long as the log says nothing else. `None` if it is always everybody.
    pub first: Option<Members>,
    /// Bytes of the log to keep.
    pub keep: u64,
}

pub struct Cluster {
    cfg: config::Cluster,
    pub group: u32,
    /// In the order of their numbers.
    names: Vec<String>,
    pub me: Id,
    data: PathBuf,
    dir: PathBuf,
    engine: Option<Arc<Engine>>,
    /// Only the group of all nodes answers requests.
    app: Option<Arc<App>>,
    lines: Lines,
    /// The group of all nodes, for another one.
    hub: Weak<Cluster>,
    /// Who should take part.
    target: Mutex<Option<Members>>,
    /// Threads that talk to other nodes.
    senders: Mutex<Vec<std::thread::JoinHandle<()>>>,
    /// For the group of all nodes: the others.
    shards: OnceLock<Arc<Shards>>,
    /// Settings that must be the same everywhere.
    rules: String,
    levels: Arc<Levels>,
    events: mpsc::Sender<Event>,
    shared: Mutex<Shared>,
    changed: Condvar,
    /// The driver leads and did its last round then, in milliseconds. 0 if it does not.
    leading: std::sync::atomic::AtomicU64,
    /// Bytes of writes that are not decided yet.
    room: Arc<AtomicUsize>,
    room_max: usize,
    said: Mutex<HashMap<Id, String>>,
    asked: AtomicBool,
    rounds: Mutex<Rounds>,
    round_over: Condvar,
    began: Instant,
}

/// Questions to the leader about how far it is.
#[derive(Default)]
struct Rounds {
    begun: u64,
    done: u64,
    running: bool,
    index: Option<u64>,
}

/// Gives the room back when a write is done with.
struct Room(Arc<AtomicUsize>, usize);

impl Drop for Room {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::Relaxed);
    }
}

/// Where a copy of the state of another node is put.
pub fn incoming(data: &Path) -> PathBuf {
    data.join("cluster").join("incoming")
}

const ARRIVED: &str = "arrived.json";

/// A copy of the state of another node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Arrived {
    /// The entry after which it was made.
    pub index: u64,
    pub term: u64,
    /// Who took part then, and since which entry.
    #[serde(default)]
    pub members: (u64, Members),
}

/// What was copied, if all of it is here.
pub fn arrived(incoming: &Path) -> Result<Option<Arrived>> {
    let p = incoming.join(ARRIVED);
    if !p.exists() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&std::fs::read(&p)?).with_context(|| p.display().to_string())?))
}

fn unavailable(m: impl Into<String>) -> anyhow::Error {
    EsError::new(503, "master_not_discovered_exception", m).into()
}

fn busy() -> anyhow::Error {
    EsError::new(429, "es_rejected_execution_exception", "too many writes are waiting").into()
}

impl Cluster {
    /// Opens the log and starts to talk to the other nodes. Returns the threads as well.
    pub fn start(app: Arc<App>) -> Result<(Arc<Cluster>, Vec<std::thread::JoinHandle<()>>)> {
        let engine = app.engine.clone();
        let cfg = engine.cfg.cluster.clone().context("no [cluster] in the configuration")?;
        let lines = Lines::new(&cfg, &engine.cfg.tls)?;
        let setup = Setup {
            group: 0,
            data: engine.cfg.data.clone(),
            keep: cfg.log_mb << 20,
            first: None,
            engine: Some(engine.clone()),
        };
        // Settings that must be the same everywhere.
        let rules = format!("4;{}", engine.cfg.storage.dynamic_strings);
        let levels = Levels::open(&setup.data.join("cluster").join("level"), cfg.nodes.len())?;
        Cluster::open(setup, cfg, lines, (rules, Arc::new(levels)), Some(app), Weak::new())
    }

    /// The same for some of the nodes, which decide on parts of indices.
    pub fn start_group(
        self: &Arc<Self>,
        setup: Setup,
    ) -> Result<(Arc<Cluster>, Vec<std::thread::JoinHandle<()>>)> {
        Cluster::open(
            setup,
            self.cfg.clone(),
            self.lines.clone(),
            (self.rules.clone(), self.levels.clone()),
            None,
            Arc::downgrade(self),
        )
    }

    fn open(
        setup: Setup,
        cfg: config::Cluster,
        lines: Lines,
        (rules, levels): (String, Arc<Levels>),
        app: Option<Arc<App>>,
        hub: Weak<Cluster>,
    ) -> Result<(Arc<Cluster>, Vec<std::thread::JoinHandle<()>>)> {
        let Setup { group, data: root, engine, first, keep } = setup;
        let names: Vec<String> = cfg.nodes.keys().cloned().collect();
        let me = names.iter().position(|n| *n == cfg.name).context("cluster.name")?;
        let dir = root.join("cluster");
        let mut raft_log = DiskLog::open(&dir, &names, keep)?;
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with("snap-") {
                std::fs::remove_dir_all(e.path())?;
            }
        }
        let began = Instant::now();
        let data = match &engine {
            Some(e) if group == 0 && !raft_log.vote().joined && raft_log.last() == (0, 0) => e.beginning()?,
            _ => 0,
        };
        if data > 0 && names.len() > 1 {
            eprintln!("cluster: the data of this node is what the cluster will begin with");
        }
        let copied = arrived(&incoming(&root))?;
        if let Some(a) = copied {
            if raft_log.term(a.index) != Some(a.term) {
                raft_log.set_members(a.members.0, &a.members.1)?;
                raft_log.reset(a.index, a.term)?;
                raft_log.sync()?;
            }
            write_checkpoint(&dir, a.index)?;
            std::fs::remove_dir_all(incoming(&root))?;
        }
        let checkpoint = read_checkpoint(&dir)?.max(raft_log.base().0).max(data);
        let applied = checkpoint.max(engine.as_ref().map_or(0, |e| e.applied()));
        let reader = raft_log.reader();
        let mut raft = Raft::new(me, &names, first, raft_log, cfg.timeout_ms, crate::entry::random(), 0);
        raft.data = data;
        raft.witness = engine.is_none();
        let (events, inbox) = mpsc::channel();
        let shared = Shared {
            applied,
            checkpoint,
            last: raft.log.last().0,
            last_term: raft.log.last().1,
            term: raft.term(),
            progress: vec![(0, None); names.len()],
            ..Default::default()
        };
        let c = Arc::new(Cluster {
            rules,
            levels,
            room_max: (config::available_memory() / 16).clamp(16 << 20, 256 << 20) as usize,
            group,
            lines,
            rounds: Default::default(),
            round_over: Condvar::new(),
            data: root,
            dir,
            engine,
            app,
            hub,
            target: Default::default(),
            senders: Default::default(),
            shards: Default::default(),
            names,
            me,
            events,
            shared: Mutex::new(shared),
            changed: Condvar::new(),
            leading: Default::default(),
            room: Default::default(),
            said: Default::default(),
            asked: Default::default(),
            began,
            cfg,
        });
        c.engine.iter().for_each(|e| e.set_cluster(&c));
        let mut threads = Vec::new();
        let mut spawn = |name: String, f: Box<dyn FnOnce(Arc<Cluster>) + Send>| -> Result<()> {
            let c = c.clone();
            threads.push(std::thread::Builder::new().name(name).spawn(move || f(c))?);
            Ok(())
        };
        if c.engine.is_some() {
            spawn("apply".into(), Box::new(move |c| c.apply(reader)))?;
        }
        spawn("raft".into(), Box::new(move |c| c.drive(raft, inbox)))?;
        drop(spawn);
        Ok((c, threads))
    }

    /// Prepares for groups with some of the nodes.
    pub fn divide(&self, s: Arc<Shards>) {
        let _ = self.shards.set(s);
    }

    /// The groups with some of the nodes, if there can be any.
    pub fn shards(&self) -> Option<&Arc<Shards>> {
        self.shards.get()
    }

    /// The threads that talk to other nodes, which end soon after `stop`.
    pub fn senders(&self) -> Vec<std::thread::JoinHandle<()>> {
        std::mem::take(&mut *self.senders.lock())
    }

    /// Only votes, and has no data.
    pub fn is_witness(&self) -> bool {
        self.engine.is_none()
    }

    pub fn engine(&self) -> Option<&Arc<Engine>> {
        self.engine.as_ref()
    }

    /// Says who should take part.
    pub fn aim(&self, to: Members) {
        *self.target.lock() = Some(to);
    }

    /// Who takes part, if this node leads and that is decided.
    pub fn members(&self) -> Option<Members> {
        let s = self.shared.lock();
        (s.sure && s.members.1).then(|| s.members.0.clone())
    }

    /// The last entry that is carried out here.
    pub fn applied(&self) -> u64 {
        self.shared.lock().applied
    }

    pub fn is_stopping(&self) -> bool {
        self.shared.lock().stop
    }

    /// What to call it in messages.
    fn title(&self) -> String {
        match self.group {
            0 => "cluster".into(),
            g => format!("cluster: group {g}"),
        }
    }

    pub fn stop(&self) {
        let mut s = self.shared.lock();
        s.stop = true;
        s.waiting.clear();
        drop(s);
        self.changed.notify_all();
    }

    /// Why this node cannot go on. It has to be started again.
    pub fn broken(&self) -> Option<String> {
        self.shared.lock().broken.clone()
    }

    fn fail(&self, why: String) {
        let mut s = self.shared.lock();
        if s.broken.is_none() && !s.stop {
            eprintln!("error: {}: {why}", self.title());
            s.broken = Some(why);
        }
        s.leader = None;
        s.sure = false;
        s.waiting.clear();
        drop(s);
        self.leading.store(0, Ordering::Relaxed);
        self.changed.notify_all();
    }

    /// Stops this node, because it cannot go on.
    pub fn give_up(&self, why: String) {
        self.fail(why);
    }

    fn now(&self) -> u64 {
        self.began.elapsed().as_millis() as u64
    }

    pub fn name(&self) -> &str {
        &self.names[self.me]
    }

    /// The number of a node.
    pub fn id(&self, name: &str) -> Option<Id> {
        self.names.iter().position(|n| n == name)
    }

    fn url(&self, id: Id) -> &str {
        self.cfg.nodes[&self.names[id]].trim_end_matches('/')
    }

    /// Whether this node leads, and knows everything that was ever decided.
    pub fn leads(&self) -> bool {
        let s = self.shared.lock();
        s.sure && s.applied >= s.commit.min(s.last)
    }

    /// The same, but waits for it if this node was just elected.
    pub fn wait_to_lead(&self, end: Instant) -> bool {
        let mut s = self.shared.lock();
        while !s.sure || s.applied < s.commit.min(s.last) {
            let other = s.leader.is_some_and(|l| l != self.me);
            if other || s.broken.is_some() || s.stop || self.changed.wait_until(&mut s, end).timed_out() {
                return false;
            }
        }
        true
    }

    /// Whether this node leads, even if it has yet to carry out something new.
    pub fn is_sure(&self) -> bool {
        self.shared.lock().sure
    }

    /// Waits until there is a leader.
    pub fn leader(&self, end: Instant) -> Result<Id> {
        let mut s = self.shared.lock();
        loop {
            if let Some(b) = &s.broken {
                return Err(unavailable(format!("this node is out of order: {b}")));
            }
            if s.stop {
                return Err(unavailable("this node is shutting down"));
            }
            if let Some(l) = s.leader {
                return Ok(l);
            }
            if self.changed.wait_until(&mut s, end).timed_out() {
                let who = match self.group {
                    0 => "the cluster".to_string(),
                    g => format!("group {g} of the cluster"),
                };
                return Err(unavailable(format!("{who} has no leader: too few of its nodes are there")));
            }
        }
    }

    /// Waits until an entry is carried out here. Returns whether it is.
    pub fn wait_for(&self, index: u64, end: Instant) -> bool {
        let mut s = self.shared.lock();
        while s.applied < index {
            if s.broken.is_some() || s.stop || self.changed.wait_until(&mut s, end).timed_out() {
                return false;
            }
        }
        true
    }

    /// Hands a change to the driver of this node.
    fn propose(&self, data: Vec<u8>, waiter: Waiter) {
        let n = data.len();
        let before = self.room.fetch_add(n, Ordering::Relaxed);
        let room = Room(self.room.clone(), n);
        if before > 0 && before + n > self.room_max {
            return waiter(Err(Refusal::Busy));
        }
        let waiter: Waiter = Box::new(move |r| {
            drop(room);
            waiter(r);
        });
        // If the driver is gone, the waiter is dropped, which tells enough.
        let _ = self.events.send(Event::Propose { data, waiter });
    }

    /// What all nodes understand, see `entry::LEVEL`.
    pub fn level(&self) -> u64 {
        self.levels.log(self.me)
    }

    /// Whether searches can go on without indices that cannot do what is asked. All nodes have to know how.
    pub fn may_leave_out(&self) -> bool {
        self.levels.now(self.me) >= levels::PARTIAL
    }

    /// Whether all nodes know that roles can hide fields. Those that do not know it show nothing to who has such a role.
    pub fn may_hide(&self) -> bool {
        self.levels.all(self.me) >= levels::HIDES
    }

    /// Whether all nodes know what the routing of a document is.
    pub fn may_route(&self) -> bool {
        self.levels.now(self.me) >= crate::shards::read::ROUTED
    }

    /// Makes all nodes carry out a change. Returns what came of it when most nodes have it, and
    /// it is done here.
    pub fn submit(&self, change: Change) -> Result<Answer> {
        self.submit_until(&change, Instant::now() + PATIENCE)
    }

    /// The same with a time to give up.
    pub fn submit_until(&self, change: &Change, end: Instant) -> Result<Answer> {
        let mut written = (0, vec![]);
        loop {
            let leader = self.leader(end)?;
            // Not any sooner: a node with a new disk hears from the leader what all of them understand. Before that it
            // would leave out what is new, and nobody would know.
            let level = self.level();
            if written.0 != level {
                written = (level, change.encode(level));
            }
            let data = &written.1;
            let done = if leader == self.me {
                let (tx, rx) = mpsc::sync_channel(1);
                self.propose(data.clone(), Box::new(move |r| drop(tx.send(r))));
                match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(r) => r,
                    Err(_) => return Err(self.unknown()),
                }
            } else {
                self.submit_to(self.group, leader, data)?
            };
            match done {
                Ok((index, a)) => {
                    // The next search here should find it.
                    self.wait_for(index, end);
                    return Ok(a);
                }
                Err(Refusal::Busy) => return Err(busy()),
                Err(Refusal::NotLeader) if Instant::now() < end => {
                    // The news will arrive soon.
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(Refusal::NotLeader) => return Err(unavailable("the cluster has no lasting leader")),
            }
        }
    }

    fn unknown(&self) -> anyhow::Error {
        if let Some(b) = self.broken() {
            return unavailable(format!("this node is out of order: {b}"));
        }
        let m = "too few nodes confirmed this in time, it may still happen";
        EsError::new(503, "timeout_exception", m).into()
    }

    fn submit_to(&self, group: u32, to: Id, data: &[u8]) -> Result<Result<(u64, Answer), Refusal>> {
        match self.post_to(group, &self.lines.slow, to, "submit", &[], data) {
            Ok(a) => match a.status {
                200 => {
                    let mut i = wire::In(&a.body);
                    Ok(Ok((i.num()?, Answer::decode(i.0)?)))
                }
                421 | 404 => Ok(Err(Refusal::NotLeader)),
                429 => Ok(Err(Refusal::Busy)),
                409 | 403 | http::UNKNOWN => Err(unavailable(String::from_utf8_lossy(&a.body))),
                _ => Err(self.unknown()),
            },
            Err(e) if never_sent(&e) => {
                // It is gone, and there will be another one.
                std::thread::sleep(Duration::from_millis(100));
                Ok(Err(Refusal::NotLeader))
            }
            Err(_) => Err(self.unknown()),
        }
    }

    /// Lets the leader of a group that this node may not be in carry out a change. `None` if it
    /// does not lead.
    pub fn submit_to_group(&self, group: u32, leader: &str, change: &Change) -> Result<Option<Answer>> {
        let to = self.id(leader).context("unknown node")?;
        match self.submit_to(group, to, &change.encode(self.level()))? {
            Ok((_, a)) => Ok(Some(a)),
            Err(Refusal::NotLeader) => Ok(None),
            Err(Refusal::Busy) => Err(busy()),
        }
    }

    /// Asks a node something about a group. Returns the status and the answer.
    pub fn ask_group(&self, group: u32, node: &str, what: &str, body: &[u8]) -> Result<(u16, Vec<u8>)> {
        let to = self.id(node).context("unknown node")?;
        let a = self.post_to(group, &self.lines.slow, to, what, &[], body)?;
        Ok((a.status, a.body))
    }

    /// Asks a node for something about a group that it knows at once.
    pub fn ask_soon(&self, group: u32, node: &str, what: &str) -> Option<Vec<u8>> {
        let a = self.post_to(group, &self.lines.fast, self.id(node)?, what, &[], b"").ok()?;
        (a.status == 200).then_some(a.body)
    }

    /// Lets a node know something. It does not matter much if it does not hear it.
    pub fn tell(&self, node: &str, what: &str, body: &[u8]) {
        if let Some(to) = self.id(node) {
            let _ = self.post_to(0, &self.lines.fast, to, what, &[], body);
        }
    }

    /// Whether a node answers at all, and soon.
    pub fn is_there(&self, node: &str) -> bool {
        let Some(to) = self.id(node) else { return false };
        self.post(&self.lines.fast, to, "leader", &[], b"").is_ok()
    }

    /// Lets one node answer a request as if it had come to it.
    pub fn ask(&self, node: Id, r: &Request, who: &Arc<Who>) -> Result<Response> {
        if node == self.me {
            return Ok(self.perform(r, who.clone()));
        }
        let gone = || unavailable(format!("node {} does not answer", self.names[node]));
        let old = |role: &str| {
            self.post(&self.lines.slow, node, "ask", &[(http::ROLE, role)], &r.encode()).map_err(|_| gone())
        };
        let a = if who.is_system() {
            old("admin")?
        } else {
            let b = http::signed(who, r);
            let a = self.post(&self.lines.slow, node, "ask-as", &[], &b).map_err(|_| gone())?;
            // Version 0.4 does not know who is who, only what the builtin roles are.
            match who.simple() {
                Some(role) if a.status == 404 => old(role)?,
                _ => a,
            }
        };
        match (a.status, Answer::decode(&a.body)) {
            (200, Ok(Answer::Response(r))) => Ok(r),
            _ => Err(gone()),
        }
    }

    fn perform(&self, r: &Request, who: Arc<Who>) -> Response {
        match &self.app {
            Some(a) => a.perform(r, who),
            None => Response { status: 404, json: true, body: b"{}".to_vec() },
        }
    }

    /// Lets the leader answer. `None` if that is this node. When the old one is gone, this waits
    /// for the next.
    pub fn ask_leader(&self, r: &Request, who: &Arc<Who>, end: Instant) -> Result<Option<Response>> {
        loop {
            let leader = self.leader(end)?;
            if leader == self.me {
                return Ok(None);
            }
            match self.ask(leader, r, who) {
                Ok(r) => return Ok(Some(r)),
                Err(e) if Instant::now() > end => return Err(e),
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
    }

    /// The entry that covers every write anybody was told about. `None` if this node does not lead,
    /// or cannot know yet.
    fn told(&self) -> Option<u64> {
        let s = self.shared.lock();
        // Writes are acknowledged when the leader carried them out. A new one has to do first what
        // earlier leaders did.
        s.sure.then_some(if s.applied >= s.floor { s.applied } else { s.commit })
    }

    /// Asks the leader for the same. Many requests that wait at once share one question, but only
    /// one that is sent after they came.
    fn told_by(&self, leader: Id) -> Option<u64> {
        let mut r = self.rounds.lock();
        let need = r.begun + 1;
        while r.done < need {
            if r.running {
                self.round_over.wait(&mut r);
                continue;
            }
            r.running = true;
            r.begun += 1;
            let this = r.begun;
            drop(r);
            let a = self.post(&self.lines.fast, leader, "told", &[], b"").ok().filter(|a| a.status == 200);
            r = self.rounds.lock();
            (r.running, r.done) = (false, this);
            r.index = a.and_then(|a| String::from_utf8(a.body).ok()?.parse().ok());
            self.round_over.notify_all();
        }
        r.index
    }

    /// Waits until this node knows every write that was acknowledged before, by whichever node.
    /// `false` when it is too far behind, so that the leader should answer. While there is no
    /// leader, what is here has to do.
    pub fn fresh(&self) -> bool {
        self.catch_up() != Fresh::Late
    }

    pub fn catch_up(&self) -> Fresh {
        self.catch_up_within(Duration::from_secs(1))
    }

    /// The same for a write. It can wait for longer, which also keeps clients from sending more than
    /// this node can take.
    pub fn is_fit_to_write(&self) -> bool {
        self.catch_up_within(PATIENCE) != Fresh::Late
    }

    fn catch_up_within(&self, patience: Duration) -> Fresh {
        for _ in 0..10 {
            let leader = self.shared.lock().leader;
            let index = match leader {
                None => return Fresh::Alone,
                Some(l) if l == self.me => self.told(),
                Some(l) => self.told_by(l),
            };
            if let Some(i) = index {
                let there = self.wait_for(i, Instant::now() + patience);
                return if there { Fresh::Yes } else { Fresh::Late };
            }
            // It is just beginning to lead, or gone.
            std::thread::sleep(Duration::from_millis(20));
        }
        Fresh::Alone
    }

    /// Waits until this node knows everything that was decided before. Unlike with `fresh`, a
    /// leader is needed for that. Returns whether it worked.
    pub fn is_up_to_date(&self) -> bool {
        let leader = self.shared.lock().leader;
        let index = match leader {
            None => None,
            Some(l) if l == self.me => self.told(),
            Some(l) => self.told_by(l),
        };
        index.is_some_and(|i| self.wait_for(i, Instant::now() + Duration::from_secs(5)))
    }

    /// What there is to know about the cluster, from its leader if there is one, and about the
    /// groups in it.
    pub fn about(&self) -> Value {
        let mut v = self.about_all();
        if let Some((status, groups)) = self.shards().and_then(|s| s.state()) {
            v["groups"] = groups;
            // Without a leader, or with a node missing, it stays as bad as it is.
            let bad = |s: &str| ["green", "yellow", "red"].iter().position(|x| *x == s);
            if bad(status) > v["status"].as_str().and_then(bad) {
                v["status"] = json!(status);
            }
        }
        v
    }

    fn about_all(&self) -> Value {
        let leader = self.shared.lock().leader;
        if let Some(l) = leader.filter(|l| *l != self.me) {
            let r = Request {
                method: "GET".into(),
                path: vec!["_pudu".into(), "cluster".into()],
                ..http::here()
            };
            if let Ok(r) = self.ask(l, &r, &Who::system()) {
                if let Ok(mut v) = serde_json::from_slice::<Value>(&r.body) {
                    v["asked"] = json!(self.name());
                    return v;
                }
            }
        }
        self.about_here()
    }

    /// Index and term of the last entry in the log here.
    pub fn last(&self) -> (u64, u64) {
        let s = self.shared.lock();
        (s.last, s.last_term)
    }

    pub fn about_here(&self) -> Value {
        let s = self.shared.lock();
        let leads = s.leader == Some(self.me);
        let now = self.now();
        let nodes: Vec<Value> = (0..self.names.len())
            .map(|i| {
                let (matched, heard) = s.progress[i];
                let up = match (i == self.me, leads) {
                    (true, _) => json!(true),
                    (_, true) => json!(heard.is_some_and(|h| now < h + 2 * self.cfg.timeout_ms.max(1000))),
                    _ => Value::Null,
                };
                let has = if i == self.me { s.last } else { matched };
                json!({
                    "name": self.names[i], "url": self.url(i), "leader": s.leader == Some(i), "up": up,
                    "behind": if leads || i == self.me { json!(s.last.saturating_sub(has)) } else { Value::Null },
                })
            })
            .collect();
        let up = nodes.iter().filter(|n| n["up"] == true).count();
        let status = match (s.leader, up == nodes.len()) {
            (None, _) => "red",
            (_, true) => "green",
            _ => "yellow",
        };
        json!({
            "asked": self.name(), "status": status, "leader": s.leader.map(|l| &self.names[l]), "term": s.term,
            "commit": s.commit, "applied": s.applied, "nodes": nodes, "copying": s.copying,
        })
    }

    /// Called every few hundred milliseconds from a background thread.
    pub fn tick(&self) {
        // The nodes began with names of their own for the cluster. One of them wins.
        let Some(e) = &self.engine else { return };
        if self.leads()
            && e.state_get("cluster", "common").is_none()
            && !self.asked.swap(true, Ordering::Relaxed)
        {
            let path = vec!["_pudu".into(), "cluster".into(), "uuid".into(), e.own_uuid()];
            let r = Request { method: "PUT".into(), path, ..Default::default() };
            if let Err(e) = self.submit(Change::Request(r)) {
                eprintln!("error: cluster: {e:#}");
                self.asked.store(false, Ordering::Relaxed);
            }
        }
    }

    /// Called every few seconds. What is carried out then no longer needs the log.
    pub fn checkpoint(&self) {
        let (applied, last) = {
            let s = self.shared.lock();
            (s.applied, s.checkpoint)
        };
        if applied == last || self.broken().is_some() {
            return;
        }
        let Some(e) = &self.engine else { return };
        let r = e.sync().and_then(|()| write_checkpoint(&self.dir, applied));
        match r {
            Ok(()) => {
                let mut s = self.shared.lock();
                s.checkpoint = s.checkpoint.max(applied);
            }
            Err(e) => self.fail(format!("cannot write to disk: {e:#}")),
        }
    }

    /// Says something about a node, but not again and again.
    fn say(&self, id: Id, what: &str) {
        let mut l = self.said.lock();
        let old = l.insert(id, what.to_string());
        if old.as_deref() != Some(what) && !(old.is_none() && what.is_empty()) {
            match what {
                "" => eprintln!("{}: node {} is there again", self.title(), self.names[id]),
                w => eprintln!("{}: node {}: {w}", self.title(), self.names[id]),
            }
        }
    }
}

/// Begins anew in another directory, with nothing but what this node promised.
pub fn leave(from: &Path, to: &Path, names: &[String]) -> Result<()> {
    if to.join("vote.json").exists() || !from.join("vote.json").exists() {
        return Ok(());
    }
    let vote = DiskLog::open(from, names, 0)?.vote();
    DiskLog::open(to, names, 0)?.set_vote(vote.leave())
}

fn read_checkpoint(dir: &Path) -> Result<u64> {
    let p = dir.join("applied");
    if !p.exists() {
        return Ok(0);
    }
    std::fs::read_to_string(&p)?.trim().parse().with_context(|| p.display().to_string())
}

fn write_checkpoint(dir: &Path, n: u64) -> Result<()> {
    write_atomic(&dir.join("applied"), n.to_string().as_bytes())
}
