//! Carries out what the cluster decided, and copies the state of nodes that are far ahead.

use std::panic::{catch_unwind, AssertUnwindSafe};

use super::log::Reader;
use super::*;
use crate::{entry, shards};

/// Restarts after which an entry is given up that fails for no fault of the disk.
const TRIES: u64 = 3;

enum Job {
    Entry(u64),
    Show,
    Install(Arrived),
}

impl Cluster {
    pub(super) fn apply(self: Arc<Self>, log: Reader) {
        if let Err(e) = self.carry_out(&log) {
            self.fail(format!("{e:#}"));
        }
    }

    /// `None` when the node stops.
    fn next_job(&self) -> Option<Job> {
        let mut s = self.shared.lock();
        loop {
            if s.stop || s.broken.is_some() {
                return None;
            }
            if let Some(a) = s.arrived.take() {
                return Some(Job::Install(a));
            }
            if std::mem::take(&mut s.wanted) {
                return Some(Job::Show);
            }
            if s.applied < s.commit {
                return Some(Job::Entry(s.applied + 1));
            }
            self.changed.wait(&mut s);
        }
    }

    fn carry_out(&self, log: &Reader) -> Result<()> {
        let engine = self.engine.as_ref().context("a node that only votes has nothing to do")?;
        while let Some(job) = self.next_job() {
            match job {
                Job::Entry(index) => {
                    let e = log.get(index)?;
                    let term = e.term;
                    let answer = self.carry_out_one(engine, e).with_context(|| format!("entry {index}"))?;
                    let waiter = {
                        let mut s = self.shared.lock();
                        s.applied = index;
                        s.waiting.remove(&index)
                    };
                    self.changed.notify_all();
                    match waiter {
                        Some((t, w)) if t == term => w(Ok((index, answer))),
                        // Another entry got its place, so this one never happens.
                        Some((_, w)) => w(Err(Refusal::NotLeader)),
                        None => {}
                    }
                }
                Job::Show => {
                    let index = self.shared.lock().applied;
                    let name = format!("snap-{index}-{:08x}", entry::random() as u32);
                    let made = engine.freeze(index, &self.dir.join(&name));
                    if let Err(e) = &made {
                        eprintln!("error: {}: cannot make a copy for another node: {e:#}", self.title());
                        self.discard(&name);
                    }
                    let _ = self.events.send(Event::Offer { index, name: made.is_ok().then_some(name) });
                }
                Job::Install(a) => {
                    engine.replace(&incoming(&self.data)).context("cannot put the copy in place")?;
                    write_checkpoint(&self.dir, a.index)?;
                    {
                        let mut s = self.shared.lock();
                        (s.applied, s.checkpoint) = (a.index, a.index);
                        // Nobody knows what became of these.
                        s.waiting.retain(|i, _| *i > a.index);
                    }
                    self.changed.notify_all();
                    let _ = self.events.send(Event::Copied { last: (a.index, a.term), members: a.members });
                }
            }
        }
        Ok(())
    }

    fn carry_out_one(&self, engine: &Engine, e: raft::Entry) -> Result<Answer> {
        let nothing = |status| Answer::Response(Response { status, json: true, body: b"{}".to_vec() });
        if e.data.is_empty() {
            return Ok(nothing(200));
        }
        // Who takes part is not the business of the data.
        if e.data[0] == raft::MEMBERS {
            return Ok(nothing(200));
        }
        let (change, reads) = Change::decode(&e.data)?;
        let r = entry::run(e.index, e.time, reads, || {
            catch_unwind(AssertUnwindSafe(|| match change {
                Change::Docs(l) => Answer::Docs(crate::ingest::apply(engine, l)),
                Change::Parts(l) => Answer::Parts(l.into_iter().map(|w| shards::work(engine, w)).collect()),
                Change::Learn(l) => {
                    shards::learn(engine, &l);
                    nothing(200)
                }
                Change::Plan(b) => {
                    shards::accept(engine, &b);
                    nothing(200)
                }
                Change::Request(r) => Answer::Response(self.perform(&r, crate::security::Who::system())),
            }))
        });
        let answer = match r {
            Ok(Ok(a)) => a,
            // The other nodes have the same bug.
            Ok(Err(_)) => nothing(500),
            Err(f) => {
                // After a restart it is tried again, but not forever.
                let p = self.dir.join("failed");
                let old = std::fs::read_to_string(&p).unwrap_or_default();
                let old = old.split_once(' ').and_then(|(i, n)| Some((i.parse().ok()?, n.parse().ok()?)));
                let n = old.filter(|(i, _): &(u64, u64)| *i == e.index).map_or(0, |o| o.1) + 1;
                write_atomic(&p, format!("{} {n}", e.index).as_bytes())?;
                if f.disk || n < TRIES || !self.disk_works() {
                    anyhow::bail!(f.text);
                }
                eprintln!("error: cluster: entry {} failed {n} times and is left out: {}", e.index, f.text);
                nothing(500)
            }
        };
        engine.finish(e.index)?;
        Ok(answer)
    }

    /// Whether as much can be written as an index needs at once.
    fn disk_works(&self) -> bool {
        let p = self.dir.join("probe");
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            let mut f = std::fs::File::create(&p)?;
            let part = vec![1; 1 << 20];
            (0..64).try_for_each(|_| f.write_all(&part))?;
            f.sync_all()
        };
        let ok = write().is_ok();
        let _ = std::fs::remove_file(&p);
        ok
    }

    /// Gets the state of the leader, apart from everything else.
    pub(super) fn begin_copy(&self, c: Copy) {
        let Some(me) = self.engine.as_ref().and_then(|e| e.cluster()) else { return };
        let work = move || {
            let from = &me.names[c.from];
            match me.fetch(&c) {
                Ok(()) => {
                    me.shared.lock().arrived = Some(c.arrived());
                    me.changed.notify_all();
                }
                Err(e) => {
                    eprintln!("error: {}: cannot copy from {from}: {e:#}", me.title());
                    for _ in 0..30 {
                        std::thread::sleep(Duration::from_millis(100));
                        if me.shared.lock().stop {
                            return;
                        }
                    }
                    let _ = me.events.send(Event::CopyFailed);
                }
            }
        };
        if let Err(e) = std::thread::Builder::new().name("copy".into()).spawn(work) {
            eprintln!("error: cluster: {e}");
            let _ = self.events.send(Event::CopyFailed);
        }
    }

    fn fetch(&self, c: &Copy) -> Result<()> {
        use std::io::Write;
        let to = incoming(&self.data);
        // What is there of the same copy need not be sent again.
        let mark = to.join("name");
        if std::fs::read_to_string(&mark).ok().as_deref() != Some(&c.name) {
            let _ = std::fs::remove_dir_all(&to);
            std::fs::create_dir_all(to.join("indices"))?;
            std::fs::write(&mark, &c.name)?;
        }
        let list = self.fetch_part(c, "", 0)?;
        let list: Vec<(String, u64)> = serde_json::from_slice(&list)?;
        let size: u64 = list.iter().map(|f| f.1).sum();
        let from = &self.names[c.from];
        eprintln!("{}: this node is far behind, copying {} MB from {from}", self.title(), size >> 20);
        for (name, len) in &list {
            anyhow::ensure!(http::is_plain(name), "bad file name {name:?}");
            let path = to.join(name);
            if path.metadata().is_ok_and(|m| m.len() == *len) {
                continue;
            }
            std::fs::create_dir_all(path.parent().context("no directory")?)?;
            let part = to.join("part");
            let mut f = std::fs::File::create(&part)?;
            let mut at = 0;
            while at < *len {
                let b = self.fetch_part(c, name, at)?;
                anyhow::ensure!(!b.is_empty(), "{name} is shorter than it was");
                f.write_all(&b)?;
                at += b.len() as u64;
                anyhow::ensure!(!self.shared.lock().stop, "stopped");
            }
            f.sync_all()?;
            std::fs::rename(&part, &path)?;
        }
        for d in std::iter::once(to.clone()).chain(directories(&to.join("indices"))?) {
            std::fs::File::open(d)?.sync_all()?;
        }
        write_atomic(&to.join(ARRIVED), &serde_json::to_vec(&c.arrived())?)
    }

    fn fetch_part(&self, c: &Copy, name: &str, at: u64) -> Result<Vec<u8>> {
        let what = json!([c.name, name, at]).to_string();
        let a = self.post(&self.lines.slow, c.from, "copy", &[], what.as_bytes())?;
        anyhow::ensure!(a.status == 200, "{}", String::from_utf8_lossy(&a.body));
        Ok(a.body)
    }
}

impl Copy {
    fn arrived(&self) -> Arrived {
        Arrived { index: self.last.0, term: self.last.1, members: self.members.clone() }
    }
}

fn directories(d: &Path) -> Result<Vec<PathBuf>> {
    let mut out = vec![d.to_path_buf()];
    for e in std::fs::read_dir(d)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            out.extend(directories(&e.path())?);
        }
    }
    Ok(out)
}
