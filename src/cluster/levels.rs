//! What the nodes understand while they get a new version one by one. The log must only ask for what all of
//! them can do, or they would no longer have the same.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;

use super::raft::Id;
use crate::entry::LEVEL;
use crate::storage::write_atomic;

/// Nodes that say nothing are of a version before 0.13.
const SILENT: u64 = 3;

/// What this version understands. That can be more than what the log asks for.
const KNOWS: u64 = LEVEL;
/// From here on (0.15), searches can leave out indices that cannot do what is asked, see `search::partial`. Nodes
/// that understand no more than this cannot read a log of this level, only one of the level before.
pub const PARTIAL: u64 = 6;
/// From here on (0.20), roles can hide fields.
pub const HIDES: u64 = 12;
const _: () = assert!(LEVEL <= KNOWS);

pub struct Levels {
    /// What each node said about itself the last time, or 0.
    own: Vec<AtomicU64>,
    /// What all of them understand, which never gets less.
    all: AtomicU64,
    /// Where that is kept, since after a start some node may be away.
    file: PathBuf,
}

impl Levels {
    pub fn open(file: &Path, nodes: usize) -> Result<Levels> {
        let old = std::fs::read_to_string(file).ok().and_then(|s| s.trim().parse().ok());
        Ok(Levels {
            own: (0..nodes).map(|_| AtomicU64::new(0)).collect(),
            all: AtomicU64::new(old.unwrap_or(SILENT)),
            file: file.to_path_buf(),
        })
    }

    /// What all nodes understand, as far as `me` knows.
    pub fn all(&self, me: Id) -> u64 {
        let others = self.own.iter().enumerate().filter(|(i, _)| *i != me);
        let least = others.map(|(_, n)| n.load(Ordering::Relaxed).max(SILENT)).min().unwrap_or(KNOWS);
        self.raise(least);
        self.all.load(Ordering::Relaxed).min(KNOWS)
    }

    /// For which level the log has to be written.
    pub fn log(&self, me: Id) -> u64 {
        match self.all(me) {
            PARTIAL => PARTIAL - 1,
            n => n,
        }
    }

    /// The same for what is not in the log. A node may have got its old version back, which it can as long as it
    /// understands the log.
    pub fn now(&self, me: Id) -> u64 {
        let all = self.all(me);
        let others = self.own.iter().enumerate().filter(|(i, _)| *i != me);
        others.map(|(_, n)| n.load(Ordering::Relaxed)).filter(|n| *n > 0).fold(all, u64::min)
    }

    /// What `me` says to others: what it understands, and what all do.
    pub fn tell(&self, me: Id) -> String {
        format!("{KNOWS} {}", self.all(me))
    }

    pub fn heard(&self, from: Id, said: &str) {
        let mut l = said.split(' ').map_while(|n| n.parse().ok());
        if let (Some(own), Some(all)) = (l.next(), l.next()) {
            self.own[from].store(own, Ordering::Relaxed);
            self.raise(all);
        }
    }

    fn raise(&self, n: u64) {
        if n > self.all.fetch_max(n, Ordering::Relaxed) {
            // Without it this node hears it again.
            let _ = write_atomic(&self.file, n.to_string().as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_of_all() {
        let d = std::env::temp_dir().join(format!("pudu-levels-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("level");
        let l = Levels::open(&f, 3).unwrap();
        assert_eq!((l.all(0), l.tell(0)), (3, format!("{KNOWS} 3")));
        l.heard(1, "4 3");
        l.heard(2, "");
        l.heard(2, "x 4");
        assert_eq!(l.all(0), 3);
        l.heard(2, "4 3");
        assert_eq!(l.all(0), 4);
        // One of them gets its old version back.
        l.heard(1, "3 3");
        assert_eq!((l.all(0), l.now(0), l.log(0)), (4, 3, 4));
        for (all, log) in [(5, 5), (6, 5), (7, 7)] {
            let l = Levels::open(&d.join(all.to_string()), 2).unwrap();
            l.heard(1, &format!("{all} 3"));
            assert_eq!((l.all(0), l.log(0)), (all, log));
        }
        // Versions that are not written yet.
        l.heard(1, &format!("{0} {0}", KNOWS + 1));
        assert_eq!((l.all(0), l.now(0)), (KNOWS, 4));
        std::fs::write(&f, "4").unwrap();
        // Whoever has heard of all tells the others, also after a start.
        let l = Levels::open(&f, 3).unwrap();
        assert_eq!((l.all(1), l.now(1)), (4, 4));
        let l = Levels::open(&d.join("other"), 3).unwrap();
        l.heard(0, "9 4");
        assert_eq!(l.all(2), 4);
        assert_eq!(Levels::open(&d.join("alone"), 1).unwrap().all(0), KNOWS);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
