//! Tells long work that nobody waits for it any more: whoever asked has hung up, the server stops, or
//! the time that a search was given is over.
//!
//! What a thread works for is known to the thread. Those that take over parts of the work have to be told, see
//! [`during`].

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;

use crate::error::EsError;

type Tell = Box<dyn FnOnce() + Send>;

/// The server that the work is done on.
#[derive(Default)]
pub struct Server {
    pub stops: AtomicBool,
    /// How many requests it works on that only look for something.
    busy: AtomicUsize,
}

impl Server {
    pub fn busy(&self) -> usize {
        self.busy.load(Relaxed)
    }
}

/// What some work is done for.
#[derive(Default)]
pub struct Halt {
    /// The request that this is a part of.
    up: Option<Arc<Halt>>,
    gone: AtomicBool,
    server: Arc<Server>,
    end: Option<Instant>,
    /// How to tell other nodes, by their names, and under what name they know it.
    others: Mutex<BTreeMap<String, Tell>>,
    name: OnceLock<String>,
}

thread_local! {
    static OWN: RefCell<Arc<Halt>> = RefCell::default();
}

/// What this thread works for.
pub fn own() -> Arc<Halt> {
    OWN.with_borrow(Arc::clone)
}

/// Does something for `h`.
pub fn during<T>(h: &Arc<Halt>, f: impl FnOnce() -> T) -> T {
    struct Back(Option<Arc<Halt>>);
    impl Drop for Back {
        fn drop(&mut self) {
            OWN.set(self.0.take().unwrap_or_default());
        }
    }
    let _back = Back(Some(OWN.replace(h.clone())));
    f()
}

/// Fails if nobody waits for what this thread does.
pub fn check() -> Result<()> {
    OWN.with_borrow(|h| h.check())
}

impl Halt {
    /// For a request. `server` knows when it stops.
    pub fn new(server: &Arc<Server>) -> Arc<Halt> {
        Arc::new(Halt { server: server.clone(), ..Default::default() })
    }

    /// A part of this that has to be done in some time.
    pub fn within(self: &Arc<Halt>, time: Option<Duration>) -> Arc<Halt> {
        let Some(end) = time.and_then(|t| Instant::now().checked_add(t)) else { return self.clone() };
        Arc::new(Halt { up: Some(self.clone()), end: Some(end), ..Default::default() })
    }

    /// Nobody waits for it.
    pub fn is_gone(&self) -> bool {
        let up = self.up.as_ref().is_some_and(|u| u.is_gone());
        up || self.gone.load(Relaxed) || self.server.stops.load(Relaxed)
    }

    /// Nobody waits for it, or not any longer. Stays so once it is.
    pub fn is_over(&self) -> bool {
        let late = self.end.is_some_and(|e| Instant::now() >= e);
        late || self.up.as_ref().is_some_and(|u| u.is_over()) || self.is_gone()
    }

    pub fn check(&self) -> Result<()> {
        if self.is_gone() {
            return Err(stopped().into());
        }
        Ok(())
    }

    /// Does all of the work, and counts it as long.
    pub fn work<T>(self: &Arc<Halt>, f: impl FnOnce() -> T) -> T {
        struct Done<'a>(&'a Server);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.busy.fetch_sub(1, Relaxed);
            }
        }
        self.server.busy.fetch_add(1, Relaxed);
        let _done = Done(&self.server);
        during(self, f)
    }

    fn top(&self) -> &Halt {
        self.up.as_ref().map_or(self, |u| u.top())
    }

    /// The name that other nodes know it by.
    pub fn name(&self) -> &str {
        self.top().name.get_or_init(|| format!("{:016x}", crate::entry::random()))
    }

    /// Another node will work for this as well, and `tell` lets it know that it can stop. Fails if it need not begin.
    pub fn with(&self, node: &str, tell: impl FnOnce() + Send + 'static) -> Result<(), EsError> {
        let top = self.top();
        let mut others = top.others.lock();
        // Those who are in the list by now are told, but nobody looks at it again.
        if top.gone.load(Relaxed) {
            return Err(stopped());
        }
        others.entry(node.into()).or_insert_with(|| Box::new(tell));
        Ok(())
    }

    pub fn stop(&self) {
        self.gone.store(true, Relaxed);
        let l = std::mem::take(&mut *self.others.lock());
        if !l.is_empty() {
            let _ = std::thread::Builder::new()
                .name("halt".into())
                .spawn(move || l.into_values().for_each(|tell| tell()));
        }
    }
}

fn stopped() -> EsError {
    let m = "stopped, because nobody waits for the answer or the server is shutting down";
    EsError::new(400, "task_cancelled_exception", m)
}

/// How long it is known that something was stopped, and of how many.
const KNOWN: (Duration, usize) = (Duration::from_secs(60), 1024);

/// What is done here for others, by the names that these gave it.
#[derive(Default)]
pub struct Named(Mutex<Names>);

#[derive(Default)]
struct Names {
    running: Vec<(String, Arc<Halt>)>,
    /// What was stopped lately. A question can take longer to get here than the word that nobody needs the answer.
    stopped: VecDeque<(String, Instant)>,
}

impl Named {
    /// Does something for `h` that can be stopped under this name.
    pub fn during<T>(&self, name: String, h: &Arc<Halt>, f: impl FnOnce() -> T) -> T {
        struct End<'a>(&'a Named, &'a Arc<Halt>);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0 .0.lock().running.retain(|(_, h)| !Arc::ptr_eq(h, self.1));
            }
        }
        let mut l = self.0.lock();
        if l.stopped.iter().any(|(n, t)| *n == name && t.elapsed() < KNOWN.0) {
            h.stop();
        }
        l.running.push((name, h.clone()));
        drop(l);
        let _end = End(self, h);
        f()
    }

    pub fn stop(&self, name: &str) {
        let mut l = self.0.lock();
        l.running.iter().filter(|(n, _)| n == name).for_each(|(_, h)| h.stop());
        l.stopped.retain(|(n, t)| n != name && t.elapsed() < KNOWN.0);
        if l.stopped.len() >= KNOWN.1 {
            l.stopped.pop_front();
        }
        l.stopped.push_back((name.into(), Instant::now()));
    }
}

/// Stops the work unless it is done when this is dropped.
pub struct Waits {
    pub halt: Arc<Halt>,
    pub done: bool,
}

impl Waits {
    pub fn new(server: &Arc<Server>) -> Waits {
        Waits { halt: Halt::new(server), done: false }
    }
}

impl Drop for Waits {
    fn drop(&mut self) {
        if !self.done {
            self.halt.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_told() {
        let server = Arc::new(Server::default());
        let told = Arc::new(AtomicBool::new(false));
        let w = Waits::new(&server);
        let part = w.halt.within(Some(Duration::from_secs(3600)));
        let t = told.clone();
        part.with("b", move || t.store(true, Relaxed)).unwrap();
        assert!(!part.is_over() && part.name() == w.halt.name());
        during(&part, || {
            assert!(check().is_ok());
            during(&Halt::new(&server), || drop(w));
            assert!(check().is_err() && own().is_over());
        });
        assert!(check().is_ok(), "this thread does something else now");
        let end = Instant::now() + Duration::from_secs(5);
        while !told.load(Relaxed) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(told.load(Relaxed));
        assert!(part.with("c", || ()).is_err(), "nobody would tell it");

        let mut w = Waits::new(&server);
        let short = w.halt.within(Some(Duration::ZERO));
        assert!(short.is_over() && !short.is_gone() && !w.halt.is_over());
        w.done = true;
        let h = w.halt.clone();
        drop(w);
        assert!(!h.is_gone());
        server.stops.store(true, Relaxed);
        assert!(h.is_gone() && short.is_gone());
    }

    #[test]
    fn stopped_by_name() {
        let (server, l) = (Arc::new(Server::default()), Named::default());
        let h = || Halt::new(&server);
        let gone = |name: &str| l.during(name.into(), &h(), || own().is_gone());
        let [a, b] = [h(), h()];
        l.during("a".into(), &a, || l.during("b".into(), &b, || l.stop("a")));
        assert!(a.is_gone() && !b.is_gone());
        let late = h();
        l.during("a".into(), &late, || assert!(late.is_gone(), "it came after the word to stop"));
        assert!(!gone("b") && l.0.lock().running.is_empty());
        (0..2 * KNOWN.1).for_each(|n| l.stop(&format!("n{n}")));
        assert_eq!(l.0.lock().stopped.len(), KNOWN.1);
    }
}
