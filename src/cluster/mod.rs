//! Several nodes that hold the same data.
//!
//! Every change is an entry in a log. The nodes agree on its order (`raft`), and each of them
//! carries it out entry by entry (`apply`). So all nodes have all documents, any of them answers
//! searches, and as long as most of them are there, nothing is lost and writes go on.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::api::App;
use crate::config::{self, Role};
use crate::error::EsError;
use crate::net::{never_sent, ClientTls, Http};
use crate::storage::write_atomic;

mod apply;
mod driver;
pub mod http;
pub mod log;
pub mod raft;
pub mod wire;

use log::DiskLog;
use raft::{Copy, Id, Log, Members, Msg, Raft, Reply};
use wire::{Answer, Change, Request, Response};

/// How long a request waits for a leader, and for the others to have it.
const PATIENCE: Duration = Duration::from_secs(30);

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
    broken: Option<String>,
    stop: bool,
}

pub struct Cluster {
    cfg: config::Cluster,
    /// In the order of their numbers.
    names: Vec<String>,
    pub me: Id,
    dir: PathBuf,
    app: Arc<App>,
    /// For questions while a client waits, for messages that have to be quick, and for others.
    fast: Http,
    quick: Http,
    slow: Http,
    /// Settings that must be the same everywhere.
    rules: String,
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

impl Cluster {
    /// Opens the log and starts to talk to the other nodes. Returns the threads as well.
    pub fn start(app: Arc<App>) -> Result<(Arc<Cluster>, Vec<std::thread::JoinHandle<()>>)> {
        let engine = app.engine.clone();
        let cfg = engine.cfg.cluster.clone().context("no [cluster] in the configuration")?;
        let names: Vec<String> = cfg.nodes.keys().cloned().collect();
        let me = names.iter().position(|n| *n == cfg.name).context("cluster.name")?;
        let dir = engine.cfg.data.join("cluster");
        let mut raft_log = DiskLog::open(&dir, &names, cfg.log_mb << 20)?;
        for e in std::fs::read_dir(&dir)? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with("snap-") {
                std::fs::remove_dir_all(e.path())?;
            }
        }
        let began = Instant::now();
        let data =
            if !raft_log.vote().joined && raft_log.last() == (0, 0) { engine.beginning()? } else { 0 };
        if data > 0 && names.len() > 1 {
            eprintln!("cluster: the data of this node is what the cluster will begin with");
        }
        let copied = arrived(&incoming(&engine.cfg.data))?;
        if let Some(a) = copied {
            if raft_log.term(a.index) != Some(a.term) {
                raft_log.set_members(a.members.0, &a.members.1)?;
                raft_log.reset(a.index, a.term)?;
                raft_log.sync()?;
            }
            write_checkpoint(&dir, a.index)?;
            std::fs::remove_dir_all(incoming(&engine.cfg.data))?;
        }
        let checkpoint = read_checkpoint(&dir)?.max(raft_log.base().0).max(data);
        let applied = checkpoint.max(engine.applied());
        let reader = raft_log.reader();
        let mut raft = Raft::new(me, &names, None, raft_log, cfg.timeout_ms, crate::entry::random(), 0);
        raft.data = data;
        let mine = &engine.cfg.tls;
        let tls = ClientTls {
            ca: cfg.ca.clone(),
            insecure: cfg.insecure,
            identity: mine.client_ca.as_ref().and(mine.cert.clone().zip(mine.key.clone())),
        };
        let fast = Http::new(&tls, Duration::from_millis(cfg.timeout_ms))?;
        let quick = Http::new(&tls, Duration::from_millis((cfg.timeout_ms * 4).max(10_000)))?;
        let slow = Http::new(&tls, PATIENCE + Duration::from_secs(15))?;
        let (events, inbox) = mpsc::channel();
        let shared = Shared {
            applied,
            checkpoint,
            last: raft.log.last().0,
            term: raft.term(),
            progress: vec![(0, None); names.len()],
            ..Default::default()
        };
        let c = Arc::new(Cluster {
            rules: format!("1;{}", engine.cfg.storage.dynamic_strings),
            room_max: (config::available_memory() / 16).clamp(16 << 20, 256 << 20) as usize,
            fast,
            quick,
            slow,
            rounds: Default::default(),
            round_over: Condvar::new(),
            dir,
            app,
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
        engine.set_cluster(&c);
        let mut threads = Vec::new();
        let mut spawn = |name: String, f: Box<dyn FnOnce(Arc<Cluster>) + Send>| -> Result<()> {
            let c = c.clone();
            threads.push(std::thread::Builder::new().name(name).spawn(move || f(c))?);
            Ok(())
        };
        let mut peers = Vec::new();
        for i in 0..c.names.len() {
            let (tx, rx) = mpsc::channel();
            peers.push(tx);
            if i != me {
                spawn(format!("to-{}", c.names[i]), Box::new(move |c| c.send_to(i, rx)))?;
            }
        }
        spawn("apply".into(), Box::new(move |c| c.apply(reader)))?;
        spawn("raft".into(), Box::new(move |c| c.drive(raft, inbox, peers)))?;
        drop(spawn);
        Ok((c, threads))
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
            eprintln!("error: cluster: {why}");
            s.broken = Some(why);
        }
        s.leader = None;
        s.sure = false;
        s.waiting.clear();
        drop(s);
        self.leading.store(0, Ordering::Relaxed);
        self.changed.notify_all();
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
                return Err(unavailable("the cluster has no leader: too few of its nodes are there"));
            }
        }
    }

    /// Waits until an entry is carried out here. Returns whether it is.
    fn wait_for(&self, index: u64, end: Instant) -> bool {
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

    /// Makes all nodes carry out a change. Returns what came of it when most nodes have it, and
    /// it is done here.
    pub fn submit(&self, change: Change) -> Result<Answer> {
        let data = change.encode();
        let end = Instant::now() + PATIENCE;
        loop {
            let leader = self.leader(end)?;
            let done = if leader == self.me {
                let (tx, rx) = mpsc::sync_channel(1);
                self.propose(data.clone(), Box::new(move |r| drop(tx.send(r))));
                match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
                    Ok(r) => r,
                    Err(_) => return Err(self.unknown()),
                }
            } else {
                self.submit_to(leader, &data)?
            };
            match done {
                Ok((index, a)) => {
                    // The next search here should find it.
                    self.wait_for(index, end);
                    return Ok(a);
                }
                Err(Refusal::Busy) => {
                    let m = "too many writes are waiting";
                    return Err(EsError::new(429, "es_rejected_execution_exception", m).into());
                }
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

    fn submit_to(&self, leader: Id, data: &[u8]) -> Result<Result<(u64, Answer), Refusal>> {
        match self.post(&self.slow, leader, "submit", &[], data) {
            Ok(a) => match a.status {
                200 => {
                    let mut i = wire::In(&a.body);
                    Ok(Ok((i.num()?, Answer::decode(i.0)?)))
                }
                421 => Ok(Err(Refusal::NotLeader)),
                429 => Ok(Err(Refusal::Busy)),
                409 | 403 => Err(unavailable(String::from_utf8_lossy(&a.body))),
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

    /// Lets one node answer a request as if it had come to it.
    pub fn ask(&self, node: Id, r: &Request, role: Role) -> Result<Response> {
        if node == self.me {
            return Ok(self.app.perform(r, role));
        }
        let role = match role {
            Role::Admin => "admin",
            Role::Write => "write",
            Role::Read => "read",
        };
        let gone = || unavailable(format!("node {} does not answer", self.names[node]));
        let a = self.post(&self.slow, node, "ask", &[(http::ROLE, role)], &r.encode()).map_err(|_| gone())?;
        match (a.status, Answer::decode(&a.body)) {
            (200, Ok(Answer::Response(r))) => Ok(r),
            _ => Err(gone()),
        }
    }

    /// Lets the leader answer. `None` if that is this node. When the old one is gone, this waits
    /// for the next.
    pub fn ask_leader(&self, r: &Request, role: Role, end: Instant) -> Result<Option<Response>> {
        loop {
            let leader = self.leader(end)?;
            if leader == self.me {
                return Ok(None);
            }
            match self.ask(leader, r, role) {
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
            let a = self.post(&self.fast, leader, "told", &[], b"").ok().filter(|a| a.status == 200);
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
        for _ in 0..10 {
            let leader = self.shared.lock().leader;
            let index = match leader {
                None => return true,
                Some(l) if l == self.me => self.told(),
                Some(l) => self.told_by(l),
            };
            if let Some(i) = index {
                return self.wait_for(i, Instant::now() + Duration::from_secs(1));
            }
            // It is just beginning to lead, or gone.
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    /// What there is to know about the cluster, from its leader if there is one.
    pub fn about(&self) -> Value {
        let leader = self.shared.lock().leader;
        if let Some(l) = leader.filter(|l| *l != self.me) {
            let r = Request {
                method: "GET".into(),
                path: vec!["_pudu".into(), "cluster".into()],
                ..http::here()
            };
            if let Ok(r) = self.ask(l, &r, Role::Admin) {
                if let Ok(mut v) = serde_json::from_slice::<Value>(&r.body) {
                    v["asked"] = json!(self.name());
                    return v;
                }
            }
        }
        self.about_here()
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
        let e = &self.app.engine;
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
        let r = self.app.engine.sync().and_then(|()| write_checkpoint(&self.dir, applied));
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
                "" => eprintln!("cluster: node {} is there again", self.names[id]),
                w => eprintln!("cluster: node {}: {w}", self.names[id]),
            }
        }
    }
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
