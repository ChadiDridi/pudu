//! Snapshots are made, deleted and restored one after the other, by threads of their own.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::{Condvar, Mutex};
use serde_json::{json, Value};

use super::repo::Cache;
use super::PATIENCE;
use crate::api::App;
use crate::dates::now_ms;
use crate::error::EsError;
use crate::storage::new_id;

/// Results that are remembered.
const KEEP: usize = 20;

/// How much was looked at, and how much of that had to be sent.
#[derive(Default)]
pub struct Moved {
    pub total: AtomicU64,
    files: AtomicU64,
    bytes: AtomicU64,
    sent_files: AtomicU64,
    sent_bytes: AtomicU64,
}

impl Moved {
    pub fn bytes(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
    }

    /// One file more, with the bytes that were not counted yet.
    pub fn file(&self, bytes: u64, sent: u64) {
        self.bytes(bytes);
        self.files.fetch_add(1, Ordering::Relaxed);
        self.sent_files.fetch_add(u64::from(sent > 0), Ordering::Relaxed);
        self.sent_bytes.fetch_add(sent, Ordering::Relaxed);
    }

    pub fn show(&self) -> Value {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        json!({
            "files": get(&self.files), "bytes": get(&self.bytes), "sent_files": get(&self.sent_files),
            "sent_bytes": get(&self.sent_bytes), "total_bytes": get(&self.total),
        })
    }

    /// Adds what another node did.
    pub fn add(&self, v: &Value) {
        for (n, k) in [
            (&self.files, "files"),
            (&self.bytes, "bytes"),
            (&self.sent_files, "sent_files"),
            (&self.sent_bytes, "sent_bytes"),
        ] {
            n.fetch_add(v[k].as_u64().unwrap_or(0), Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
struct State {
    /// Nothing is wrong with the request, and the rest takes a while.
    ready: bool,
    end: i64,
    result: Option<Result<Value, EsError>>,
}

pub struct Job {
    pub id: String,
    /// `create`, `delete`, `restore` and so on.
    pub kind: &'static str,
    pub repository: String,
    pub snapshot: String,
    pub begin: i64,
    pub moved: Moved,
    stop: AtomicBool,
    state: Mutex<State>,
    changed: Condvar,
}

impl Job {
    pub fn cancel(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// Fails when this should not go on: somebody deletes the snapshot, the server stops, or another
    /// node leads the cluster.
    pub fn go_on(&self, app: &App) -> Result<()> {
        let leads = app.engine.cluster().is_none_or(|c| c.is_sure());
        if self.stop.load(Ordering::Relaxed) || !leads {
            let m = format!("[{}:{}] was aborted", self.repository, self.snapshot);
            return Err(EsError::new(500, "snapshot_exception", m).into());
        }
        Ok(())
    }

    pub fn ready(&self) {
        self.state.lock().ready = true;
        self.changed.notify_all();
    }

    pub fn is_ready(&self) -> bool {
        self.state.lock().ready
    }

    /// Waits until the request turned out to be fine, or for the result.
    pub fn wait(&self, for_result: bool) -> Option<Result<Value, EsError>> {
        let mut s = self.state.lock();
        while s.result.is_none() && (for_result || !s.ready) {
            self.changed.wait(&mut s);
        }
        s.result.clone()
    }

    pub fn result(&self) -> Option<Result<Value, EsError>> {
        self.state.lock().result.clone()
    }

    pub fn show(&self) -> Value {
        let s = self.state.lock();
        let end = if s.result.is_some() { s.end } else { now_ms() };
        let mut v = json!({
            "id": self.id, "kind": self.kind, "repository": self.repository, "snapshot": self.snapshot,
            "start_time_in_millis": self.begin, "duration_in_millis": end - self.begin,
            "running": s.result.is_none(), "moved": self.moved.show(),
        });
        if let Some(Err(e)) = &s.result {
            v["error"] = json!(e.reason);
        }
        v
    }
}

#[derive(Default)]
struct Slot {
    running: Option<Arc<Job>>,
    /// The server stops.
    closed: bool,
    done: VecDeque<Arc<Job>>,
}

#[derive(Default)]
pub struct Jobs {
    slot: Mutex<Slot>,
    free: Condvar,
    pub cache: Cache,
    /// What this node does for the leader.
    pub helpers: Mutex<std::collections::HashMap<String, Arc<super::make::Helper>>>,
}

impl Jobs {
    pub fn running(&self) -> Option<Arc<Job>> {
        self.slot.lock().running.clone()
    }

    /// The one that runs, if there is one, and those that are done, the last one first.
    pub fn all(&self) -> Vec<Arc<Job>> {
        let s = self.slot.lock();
        s.running.iter().chain(s.done.iter().rev()).cloned().collect()
    }

    pub fn get(&self, id: &str) -> Option<Arc<Job>> {
        self.all().into_iter().find(|j| j.id == id)
    }

    fn enter(&self, job: &Arc<Job>, patience: Duration) -> Result<(), EsError> {
        let end = Instant::now() + patience;
        let mut s = self.slot.lock();
        while let Some(r) = s.running.clone().filter(|_| !s.closed) {
            if self.free.wait_until(&mut s, end).timed_out() {
                let m = format!(
                    "[{}:{}] cannot begin, because [{}] of [{}:{}] is still running",
                    job.repository, job.snapshot, r.kind, r.repository, r.snapshot
                );
                return Err(EsError::new(503, "concurrent_snapshot_execution_exception", m));
            }
        }
        if s.closed {
            return Err(EsError::new(503, "node_closed_exception", "the server is stopping"));
        }
        s.running = Some(job.clone());
        Ok(())
    }

    fn leave(&self, job: &Arc<Job>) {
        let mut s = self.slot.lock();
        s.running = None;
        s.done.push_back(job.clone());
        if s.done.len() > KEEP {
            s.done.pop_front();
        }
        self.free.notify_all();
    }

    /// Aborts what is running, and waits until it has ended.
    pub fn stop(&self) {
        let end = Instant::now() + Duration::from_secs(20);
        self.helpers.lock().values().for_each(|h| h.cancel());
        let mut s = self.slot.lock();
        s.closed = true;
        while let Some(r) = s.running.clone() {
            r.cancel();
            if self.free.wait_until(&mut s, end).timed_out() {
                break;
            }
        }
    }
}

impl App {
    /// Begins something, as soon as nothing else is running. It says itself when its request is
    /// known to be fine.
    pub fn begin(
        &self,
        kind: &'static str,
        repository: &str,
        snapshot: &str,
        patience: Duration,
        f: impl FnOnce(&App, &Job) -> Result<Value> + Send + 'static,
    ) -> Result<Arc<Job>> {
        let app = self.me().ok_or_else(|| anyhow::anyhow!("the server is starting"))?;
        let job = Arc::new(Job {
            id: self.own_id(),
            kind,
            repository: repository.into(),
            snapshot: snapshot.into(),
            begin: now_ms(),
            moved: Default::default(),
            stop: Default::default(),
            state: Default::default(),
            changed: Condvar::new(),
        });
        self.jobs.enter(&job, patience)?;
        let j = job.clone();
        let run = move || {
            // A new leader may not know yet of everything that was written.
            if let Some(c) = app.engine.cluster() {
                c.wait_to_lead(Instant::now() + PATIENCE);
            }
            let r = catch_unwind(AssertUnwindSafe(|| f(&app, &j)));
            let r = r.unwrap_or_else(|_| Err(anyhow::anyhow!("a bug made this fail, see the server log")));
            let r = r.map_err(|e| {
                let e = EsError::of(&e);
                // Nobody may be waiting for it.
                eprintln!("error: {} [{}:{}]: {}", j.kind, j.repository, j.snapshot, e.reason);
                e
            });
            // Whoever waits for it may be about to open the same data again.
            let jobs = app.jobs.clone();
            drop(app);
            jobs.leave(&j);
            let mut s = j.state.lock();
            (s.end, s.result) = (now_ms(), Some(r));
            j.changed.notify_all();
        };
        if let Err(e) = std::thread::Builder::new().name("snapshot".into()).spawn(run) {
            self.jobs.leave(&job);
            return Err(e.into());
        }
        Ok(job)
    }

    /// An id that no other server has either.
    pub(super) fn fresh_id() -> String {
        format!("{}{:08x}", new_id(), crate::entry::random() as u32)
    }
}
