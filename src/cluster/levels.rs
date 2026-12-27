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

pub struct Levels {
    /// What each node said about itself.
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
            own: (0..nodes).map(|_| AtomicU64::new(SILENT)).collect(),
            all: AtomicU64::new(old.unwrap_or(SILENT)),
            file: file.to_path_buf(),
        })
    }

    /// What all nodes understand, as far as `me` knows.
    pub fn all(&self, me: Id) -> u64 {
        let others = self.own.iter().enumerate().filter(|(i, _)| *i != me);
        let least = others.map(|(_, n)| n.load(Ordering::Relaxed)).min().unwrap_or(LEVEL);
        self.raise(least);
        self.all.load(Ordering::Relaxed).min(LEVEL)
    }

    /// What `me` says to others: what it understands, and what all do.
    pub fn tell(&self, me: Id) -> String {
        format!("{LEVEL} {}", self.all(me))
    }

    pub fn heard(&self, from: Id, said: &str) {
        let mut l = said.split(' ').map_while(|n| n.parse().ok());
        if let (Some(own), Some(all)) = (l.next(), l.next()) {
            self.own[from].fetch_max(own, Ordering::Relaxed);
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
        assert_eq!((l.all(0), l.tell(0)), (3, format!("{LEVEL} 3")));
        l.heard(1, "4 3");
        l.heard(2, "");
        l.heard(2, "x 4");
        assert_eq!(l.all(0), 3);
        l.heard(2, "4 3");
        assert_eq!(l.all(0), 4);
        // Whoever has heard of all tells the others, also after a start.
        let l = Levels::open(&f, 3).unwrap();
        assert_eq!(l.all(1), 4);
        let l = Levels::open(&d.join("other"), 3).unwrap();
        l.heard(0, "9 4");
        assert_eq!(l.all(2), 4);
        assert_eq!(Levels::open(&d.join("alone"), 1).unwrap().all(0), LEVEL);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
