//! What a cluster makes the same on every node while it applies an entry of its log: the
//! clock and generated ids. Without a cluster nothing is set and both come from this machine.

use std::cell::Cell;

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub index: u64,
    pub now: i64,
    ids: u64,
}

thread_local! {
    static CURRENT: Cell<Option<Entry>> = const { Cell::new(None) };
}

/// Runs `f` as the application of log entry `index`, written at `now`.
pub fn run<R>(index: u64, now: i64, f: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.set(None);
        }
    }
    CURRENT.set(Some(Entry { index, now, ids: 0 }));
    let _reset = Reset;
    f()
}

/// The number of the entry being applied, 0 when there is none.
pub fn index() -> u64 {
    CURRENT.get().map_or(0, |e| e.index)
}

pub fn now() -> Option<i64> {
    CURRENT.get().map(|e| e.now)
}

/// A number no other call returns, on any node, but the same call on each node does.
pub fn next_id() -> Option<u64> {
    let mut e = CURRENT.get()?;
    e.ids += 1;
    CURRENT.set(Some(e));
    // An entry writes far less than 2^24 documents, and 2^40 entries take a while.
    Some((e.index << 24) | e.ids)
}

/// Random, but the same on every node while an entry is applied.
pub fn random() -> u64 {
    if let Some(n) = next_id() {
        return crate::sketch::mix(n ^ 0x9e37_79b9_7f4a_7c15);
    }
    let mut b = [0; 8];
    let read =
        std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    if read.is_err() {
        return crate::sketch::mix(crate::dates::now_ms() as u64);
    }
    u64::from_le_bytes(b)
}
