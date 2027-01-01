//! What a cluster makes the same on every node while it applies an entry of its log: the
//! clock and generated ids. Without a cluster nothing is set and both come from this machine.

use std::cell::{Cell, RefCell};

#[derive(Clone, Copy, Debug)]
struct Entry {
    index: u64,
    now: i64,
    ids: u64,
    drawn: u64,
    level: u64,
}

thread_local! {
    static CURRENT: Cell<Option<Entry>> = const { Cell::new(None) };
    static FAILED: RefCell<Option<Failure>> = const { RefCell::new(None) };
    static ALTERED: Cell<bool> = const { Cell::new(false) };
}

/// What this version understands. Every entry says what all nodes did when it was written, and is carried
/// out like that everywhere, also by nodes that know more. Up to 3 it was the kind of new indices, see
/// `mapping::READS`; since 4 there is the field type `completion`,
/// since 5 pipelines are checked and run as in Elasticsearch, since 7 it counts whether somebody chose the
/// type `long`, since 8 there are `rank_feature`, `rank_features` and `sparse_vector`, and versions are in
/// their own order, since 9 documents keep their routing, and there is the field type `join`, since 10
/// there is `percolator`, since 11 `geo_shape`, since 12 roles can hide fields, since 13 synonyms can change, see
/// `storage::words`, since 14 indices can be closed, see `storage::blocks`, and since 15 names can have dates in more
/// places, see `storage::dated`, and there are nanoseconds in the index. 6 was only about searches, see
/// `cluster::levels`.
pub const LEVEL: u64 = 15;

/// Runs `f` as the application of log entry `index`, written at `now` for nodes that understand
/// `level`. An error means that this node could not do what the others did.
pub fn run<R>(index: u64, now: i64, level: u64, f: impl FnOnce() -> R) -> Result<R, Failure> {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CURRENT.set(None);
        }
    }
    CURRENT.set(Some(Entry { index, now, ids: 0, drawn: 0, level }));
    FAILED.take();
    let _reset = Reset;
    let r = f();
    FAILED.take().map_or(Ok(r), Err)
}

/// The number of the entry being applied, 0 when there is none.
pub fn index() -> u64 {
    CURRENT.get().map_or(0, |e| e.index)
}

/// What all nodes understand that carry out the same. A node with a new version may carry out what one
/// with an older version wrote, and what others have already done.
pub fn level() -> u64 {
    CURRENT.get().map_or(LEVEL, |e| e.level)
}

/// What new indices are like, see `mapping::READS`.
pub fn reads() -> u64 {
    match level() {
        n @ 0..3 => n,
        3..8 => 3,
        8 => 4,
        9..15 => 5,
        _ => crate::mapping::READS,
    }
}

/// The entry being applied changes the settings or the mapping of an index. They get valid on disk when it is done, see
/// `Engine::finish`.
pub fn alter() {
    ALTERED.set(true);
}

/// Whether one did that since this was asked last.
pub fn altered() -> bool {
    ALTERED.take()
}

pub fn now() -> Option<i64> {
    CURRENT.get().map(|e| e.now)
}

/// How many documents of this entry came before.
pub fn place() -> u64 {
    CURRENT.get().map_or(0, |e| e.ids)
}

/// Goes to a document of this entry, so that its id does not depend on what was done for the
/// ones before it.
pub fn go_to(n: u64) {
    if let Some(e) = CURRENT.get() {
        CURRENT.set(Some(Entry { ids: n, drawn: 0, ..e }));
    }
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
    if let Some(mut e) = CURRENT.get() {
        e.drawn += 1;
        CURRENT.set(Some(e));
        let mix = crate::sketch::mix;
        return mix(mix((e.index << 24 | e.ids) ^ 0x9e37_79b9_7f4a_7c15) ^ e.drawn);
    }
    let mut b = [0; 8];
    let read =
        std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b));
    if read.is_err() {
        return crate::sketch::mix(crate::dates::now_ms() as u64);
    }
    u64::from_le_bytes(b)
}

/// Something that this machine could not do.
#[derive(Clone, Debug)]
pub struct Failure {
    pub text: String,
    /// Surely the disk, and not a mistake in this program that all nodes share.
    pub disk: bool,
}

/// To be told about every error that may be the fault of this machine, such as a full disk. The
/// other nodes do not have it, so this one must not go on as if nothing was.
pub fn check(e: &anyhow::Error) {
    use tantivy::TantivyError::*;
    let disk = e.chain().any(|c| {
        c.is::<std::io::Error>()
            || matches!(
                c.downcast_ref(),
                Some(
                    IoError(_)
                        | OpenDirectoryError(_)
                        | OpenReadError(_)
                        | OpenWriteError(_)
                        | DataCorruption(_)
                )
            )
    });
    let maybe =
        matches!(e.downcast_ref(), Some(ErrorInThread(_) | SystemError(_) | LockFailure(..) | Poisoned));
    if index() > 0 && (disk || maybe) {
        FAILED.set(Some(Failure { text: format!("{e:#}"), disk }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An index is the same on all nodes, and the old ones cannot make the newest kind.
    #[test]
    fn what_indices_are_like() {
        for (level, like) in [(3, 3), (8, 4), (9, 5), (14, 5), (15, 6), (LEVEL, crate::mapping::READS)] {
            assert_eq!(run(1, 0, level, reads).unwrap(), like, "{level}");
        }
        assert_eq!(reads(), crate::mapping::READS);
    }

    #[test]
    fn the_same_on_every_node() {
        let node = |skip: bool| {
            run(7, 1000, 1, || {
                let mut out = vec![now().unwrap() as u64];
                for n in 0..3 {
                    go_to(n);
                    if skip && n == 0 {
                        continue;
                    }
                    out.extend([next_id().unwrap(), random(), random()]);
                }
                out.split_off(out.len() - 6)
            })
            .unwrap()
        };
        let a = node(false);
        assert_eq!(a, node(true));
        assert!(a[1] != a[2] && a[0] != a[3]);
        assert_eq!((index(), now()), (0, None));
        let full = std::io::Error::other("disk full");
        assert!(run(8, 0, 1, || check(&anyhow::Error::from(full).context("x"))).is_err());
        assert!(run(8, 0, 1, || check(&anyhow::anyhow!("a mistake"))).is_ok());
    }
}
