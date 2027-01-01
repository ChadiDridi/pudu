//! Threads for searches. Whoever searches does the work itself, and those of the others that have nothing to do help.
//!
//! So a search never waits for one that was there before and takes long: they share the processor, not a queue.

use std::sync::atomic::{AtomicIsize, AtomicUsize, Ordering::Relaxed};
use std::sync::Arc;

use anyhow::Result;
use parking_lot::Mutex;
use tantivy::collector::Collector;
use tantivy::query::{EnableScoring, Query, Weight};
use tantivy::{Searcher, TantivyError};

/// By default there is nobody who helps.
#[derive(Clone, Default)]
pub struct Crew(Option<Arc<Helpers>>);

struct Helpers {
    pool: rayon::ThreadPool,
    /// How many of them have nothing to do. Nobody else is asked, since the end of a search waits for all that were.
    /// Less than 0 for a moment while somebody asks who finds none.
    free: AtomicIsize,
}

/// One that helps. It is free again at the end.
struct Busy<'a>(&'a Helpers);

impl Helpers {
    fn one(&self) -> Option<Busy<'_>> {
        let busy = Busy(self);
        // If there is none, it is given back at once.
        (self.free.fetch_sub(1, Relaxed) > 0).then_some(busy)
    }
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.free.fetch_add(1, Relaxed);
    }
}

impl Crew {
    /// For searches that are done by up to `threads` threads each, with the one that asks.
    pub fn new(threads: usize) -> Result<Crew> {
        let n = threads.saturating_sub(1);
        if n == 0 {
            return Ok(Crew::default());
        }
        let name = |i| format!("search-{i}");
        let pool = rayon::ThreadPoolBuilder::new().num_threads(n).thread_name(name).build()?;
        Ok(Crew(Some(Arc::new(Helpers { pool, free: AtomicIsize::new(n as isize) }))))
    }

    /// Does something for each number below `n`, and gives what comes out in their order.
    pub fn map<R: Send>(
        &self,
        n: usize,
        f: impl Fn(usize) -> tantivy::Result<R> + Sync,
    ) -> tantivy::Result<Vec<R>> {
        let Some(helpers) = self.0.as_ref().filter(|_| n > 1) else { return (0..n).map(f).collect() };
        let next = AtomicUsize::new(0);
        let work = || {
            let mut l = Vec::new();
            loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= n {
                    return Ok::<_, TantivyError>(l);
                }
                // The others need not begin with more if this one is wrong.
                l.push((i, f(i).inspect_err(|_| next.store(n, Relaxed))?));
            }
        };
        let theirs = Mutex::new(Vec::new());
        let own = helpers.pool.in_place_scope(|s| {
            for busy in (1..n).map_while(|_| helpers.one()) {
                let (work, theirs) = (&work, &theirs);
                s.spawn(move |_| {
                    let _busy = busy;
                    let l = work();
                    theirs.lock().push(l);
                });
            }
            work()
        });
        let mut all = own?;
        for l in theirs.into_inner() {
            all.extend(l?);
        }
        all.sort_unstable_by_key(|(i, _)| *i);
        Ok(all.into_iter().map(|(_, r)| r).collect())
    }

    /// The same as `Searcher::search`.
    pub fn search<C: Collector>(&self, s: &Searcher, q: &dyn Query, c: &C) -> tantivy::Result<C::Fruit> {
        self.search_by(s, c, |scoring| q.weight(scoring))
    }

    /// The same where somebody else makes the weight of the query.
    pub fn search_by<C: Collector>(
        &self,
        s: &Searcher,
        c: &C,
        weigh: impl FnOnce(EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>>,
    ) -> tantivy::Result<C::Fruit> {
        let w = weigh(match c.requires_scoring() {
            true => EnableScoring::enabled_from_searcher(s),
            false => EnableScoring::disabled_from_searcher(s),
        })?;
        c.check_schema(s.schema())?;
        let l = s.segment_readers();
        c.merge_fruits(self.map(l.len(), |n| c.collect_segment(&*w, n as u32, &l[n]))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn all_of_it_in_order() {
        for threads in 1..6 {
            let c = Crew::new(threads).unwrap();
            for n in [0, 1, 2, 5, 100] {
                assert_eq!(c.map(n, |i| Ok(i * i)).unwrap(), (0..n).map(|i| i * i).collect::<Vec<_>>());
            }
            let r = c.map(50, |i| match i {
                20 => Err(TantivyError::InvalidArgument("20".into())),
                i => Ok(i),
            });
            assert!(r.unwrap_err().to_string().contains("20"));
            // Nobody is lost, also if something breaks.
            let broken = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                c.map(50, |i| if i % 7 == 3 { panic!("broken") } else { Ok(i) })
            }));
            assert!(broken.is_err());
            if let Some(h) = &c.0 {
                assert_eq!(h.free.load(Relaxed), threads as isize - 1);
            }
        }
    }

    /// All who could help are busy until somebody else is done.
    #[test]
    fn nobody_waits_for_others() {
        let c = Crew::new(3).unwrap();
        let (begun, wait) = mpsc::channel();
        let (end, ends) = mpsc::channel::<()>();
        let ends = Mutex::new(ends);
        std::thread::scope(|s| {
            let long = s.spawn(|| {
                c.map(3, |i| {
                    begun.send(()).unwrap();
                    let _ = ends.lock().recv();
                    Ok(i)
                })
            });
            (0..3).for_each(|_| wait.recv().unwrap());
            assert_eq!(c.map(10, Ok).unwrap().len(), 10);
            drop(end);
            assert_eq!(long.join().unwrap().unwrap(), [0, 1, 2]);
        });
    }
}
