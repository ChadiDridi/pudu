//! The log of the cluster on disk: files of entries, and what this node voted.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use flate2::Crc;
use parking_lot::RwLock;
use serde_json::{json, Value};

use super::raft::{Entry, Log, Members, Vote};
use crate::storage::write_atomic;

/// Length, checksum, index, term and time in front of the data.
const HEAD: usize = 32;

struct Part {
    path: PathBuf,
    file: Arc<File>,
    /// Index of the first entry, whether or not it is there.
    first: u64,
    /// Term of the entry before it.
    before: u64,
    /// Where each entry begins.
    at: Vec<u32>,
    len: u64,
}

type Parts = Arc<RwLock<Vec<Part>>>;

/// Reads entries while others are written.
#[derive(Clone)]
pub struct Reader(Parts);

impl Reader {
    /// An entry that was committed, or that nobody else is replacing now.
    pub fn get(&self, index: u64) -> Result<Entry> {
        let l = self.0.read();
        let p = l.iter().rev().find(|p| p.first <= index).context("an entry is not in the log any more")?;
        let at = *p.at.get((index - p.first) as usize).context("an entry is not in the log")?;
        let file = p.file.clone();
        drop(l);
        let mut head = [0; HEAD];
        file.read_exact_at(&mut head, at as u64)?;
        let (len, crc, mut e) = parse(&head);
        e.data = vec![0; len];
        file.read_exact_at(&mut e.data, at as u64 + HEAD as u64)?;
        if e.index != index || crc != sum(&head[8..], &e.data) {
            bail!("entry {index} of the log is damaged");
        }
        Ok(e)
    }
}

fn sum(head: &[u8], data: &[u8]) -> u32 {
    let mut c = Crc::new();
    c.update(head);
    c.update(data);
    c.sum()
}

fn parse(h: &[u8; HEAD]) -> (usize, u32, Entry) {
    let u32_at = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
    let u64_at = |i: usize| u64::from_le_bytes(h[i..i + 8].try_into().unwrap());
    let e = Entry { index: u64_at(8), term: u64_at(16), time: u64_at(24) as i64, data: vec![] };
    (u32_at(0) as usize, u32_at(4), e)
}

pub struct DiskLog {
    dir: PathBuf,
    parts: Parts,
    /// Counts how often the log began anew.
    generation: u64,
    /// The first index of each term.
    terms: Vec<(u64, u64)>,
    base: (u64, u64),
    last: (u64, u64),
    vote: Vote,
    names: Vec<String>,
    /// Who takes part: before the first entry, and as the entries change it.
    members: Option<(u64, Members)>,
    changes: Vec<(u64, Members)>,
    unsynced: bool,
    /// Entries are kept up to this size, for nodes that come back.
    keep: u64,
    /// A new file is begun after this much.
    file: u64,
}

fn part_path(dir: &Path, generation: u64, first: u64, before: u64) -> PathBuf {
    dir.join(format!("log-{generation:06}-{first:020}-{before}.bin"))
}

fn sync_dir(d: &Path) -> Result<()> {
    Ok(File::open(d)?.sync_all()?)
}

impl DiskLog {
    /// `names` are the nodes in the order of their numbers.
    pub fn open(dir: &Path, names: &[String], keep: u64) -> Result<DiskLog> {
        // What changes is in here, users too.
        crate::storage::private_dir(dir)?;
        let mut vote = Vote::default();
        let p = dir.join("vote.json");
        if p.exists() {
            let v: Value = serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("{p:?}"))?;
            vote.term = v["term"].as_u64().context("vote.json has no term")?;
            vote.joined = v["joined"] == true;
            vote.left = v["left"] == true;
            // A vote for a node that is not here any more was still a vote.
            let find = |n: &str| names.iter().position(|x| x == n).unwrap_or(usize::MAX);
            vote.vote = v["vote"].as_str().map(find);
        }
        let p = dir.join("members.json");
        let members = match p.exists() {
            true => serde_json::from_slice(&std::fs::read(&p)?).with_context(|| format!("{p:?}"))?,
            false => None,
        };
        let mut found: Vec<(u64, u64, u64, PathBuf)> = Vec::new();
        for e in std::fs::read_dir(dir)? {
            let path = e?.path();
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let Some(n) = name.strip_prefix("log-").and_then(|n| n.strip_suffix(".bin")) else { continue };
            let n: Vec<u64> = n.split('-').filter_map(|x| x.parse().ok()).collect();
            let [generation, first, before] = n[..] else { bail!("{path:?} is not a log file") };
            found.push((generation, first, before, path));
        }
        found.sort();
        let generation = found.last().map_or(0, |f| f.0);
        for f in found.iter().filter(|f| f.0 != generation) {
            std::fs::remove_file(&f.3)?;
        }
        found.retain(|f| f.0 == generation);
        let mut log = DiskLog {
            dir: dir.to_path_buf(),
            parts: Default::default(),
            generation,
            terms: vec![],
            base: (0, 0),
            last: (0, 0),
            vote,
            names: names.to_vec(),
            members,
            changes: vec![],
            unsynced: false,
            keep,
            file: (keep / 8).clamp(64 << 10, 32 << 20),
        };
        if found.is_empty() {
            log.begin(1, 0)?;
        } else {
            log.base = (found[0].1 - 1, found[0].2);
            log.last = log.base;
        }
        let n = found.len();
        for (i, (_, first, before, path)) in found.into_iter().enumerate() {
            log.load(path, first, before, i + 1 == n)?;
        }
        Ok(log)
    }

    pub fn reader(&self) -> Reader {
        Reader(self.parts.clone())
    }

    fn note(&mut self, index: u64, term: u64, data: &[u8]) {
        if let Some(m) = Members::parse(data) {
            self.changes.push((index, m));
        }
        self.last = (index, term);
        if self.terms.last().is_none_or(|t| t.1 != term) {
            self.terms.push((index, term));
        }
    }

    /// Reads a file that is there. The end of the newest one may be cut off by a crash.
    fn load(&mut self, path: PathBuf, first: u64, before: u64, newest: bool) -> Result<()> {
        let file = OpenOptions::new().read(true).append(true).open(&path)?;
        if (first - 1, before) != self.last {
            bail!("{path:?} does not follow the one before, see docs/CLUSTER.md on replacing a node");
        }
        let size = file.metadata()?.len();
        let mut r = BufReader::with_capacity(1 << 20, &file);
        let (mut at, mut pos, mut data) = (Vec::new(), 0u64, Vec::new());
        loop {
            let mut head = [0; HEAD];
            if r.read_exact(&mut head).is_err() {
                break;
            }
            let (len, crc, e) = parse(&head);
            if pos + (HEAD + len) as u64 > size {
                break;
            }
            data.resize(len, 0);
            r.read_exact(&mut data)?;
            if crc != sum(&head[8..], &data) || e.index != first + at.len() as u64 || e.term < self.last.1 {
                break;
            }
            at.push(pos as u32);
            pos += (HEAD + len) as u64;
            self.note(e.index, e.term, &data);
        }
        if pos < size {
            if !newest {
                bail!("{path:?} is damaged, see docs/CLUSTER.md on replacing a node");
            }
            eprintln!("warning: {path:?}: dropped {} bytes of an incomplete write", size - pos);
            file.set_len(pos)?;
            file.sync_all()?;
        }
        self.parts.write().push(Part { path, file: Arc::new(file), first, before, at, len: pos });
        Ok(())
    }

    /// Starts a file whose first entry will be `first`.
    fn begin(&mut self, first: u64, before: u64) -> Result<()> {
        let path = part_path(&self.dir, self.generation, first, before);
        let file = OpenOptions::new().read(true).append(true).create(true).open(&path)?;
        file.set_len(0)?;
        sync_dir(&self.dir)?;
        self.parts.write().push(Part { path, file: Arc::new(file), first, before, at: vec![], len: 0 });
        Ok(())
    }

    /// Bytes on disk.
    pub fn size(&self) -> u64 {
        self.parts.read().iter().map(|p| p.len).sum()
    }
}

impl Log for DiskLog {
    fn base(&self) -> (u64, u64) {
        self.base
    }

    fn last(&self) -> (u64, u64) {
        self.last
    }

    fn term(&self, index: u64) -> Option<u64> {
        if index == self.base.0 {
            return Some(self.base.1);
        }
        if index < self.base.0 || index > self.last.0 {
            return None;
        }
        let i = self.terms.partition_point(|t| t.0 <= index);
        Some(self.terms[i.checked_sub(1)?].1)
    }

    fn append(&mut self, l: Vec<Entry>) -> Result<()> {
        for e in l {
            anyhow::ensure!(e.index == self.last.0 + 1, "the log has a gap at {}", e.index);
            if self.parts.read().last().is_none_or(|p| p.len > self.file) {
                self.sync()?;
                self.begin(e.index, self.last.1)?;
            }
            let mut b = Vec::with_capacity(HEAD + e.data.len());
            b.extend_from_slice(&(e.data.len() as u32).to_le_bytes());
            b.extend_from_slice(&[0; 4]);
            b.extend_from_slice(&e.index.to_le_bytes());
            b.extend_from_slice(&e.term.to_le_bytes());
            b.extend_from_slice(&(e.time as u64).to_le_bytes());
            let crc = sum(&b[8..], &e.data);
            b[4..8].copy_from_slice(&crc.to_le_bytes());
            b.extend_from_slice(&e.data);
            let mut parts = self.parts.write();
            let p = parts.last_mut().context("no log file")?;
            self.unsynced = true;
            if let Err(e) = (&*p.file).write_all(&b) {
                let _ = p.file.set_len(p.len);
                return Err(e).context("cannot write to the log of the cluster");
            }
            p.at.push(p.len as u32);
            p.len += b.len() as u64;
            drop(parts);
            self.note(e.index, e.term, &e.data);
        }
        Ok(())
    }

    fn truncate(&mut self, from: u64) -> Result<()> {
        anyhow::ensure!(from > self.base.0, "cannot take back entry {from}");
        let mut l = self.parts.write();
        // From the end, so that a crash leaves a log without gaps.
        while l.last().is_some_and(|p| p.first >= from && p.first > self.base.0 + 1) {
            let p = l.pop().unwrap();
            std::fs::remove_file(&p.path)?;
        }
        if let Some(p) = l.last_mut() {
            let n = (from - p.first) as usize;
            if n < p.at.len() {
                p.len = p.at[n] as u64;
                p.at.truncate(n);
                p.file.set_len(p.len)?;
            }
        }
        drop(l);
        self.unsynced = true;
        self.changes.retain(|c| c.0 < from);
        self.terms.retain(|t| t.0 < from);
        let term = if from - 1 == self.base.0 { self.base.1 } else { self.term(from - 1).unwrap_or(0) };
        self.last = (from - 1, term);
        Ok(())
    }

    fn read(&self, from: u64, max: usize) -> Result<Vec<Entry>> {
        let r = Reader(self.parts.clone());
        let (mut out, mut size) = (Vec::new(), 0);
        for i in from..=self.last.0 {
            let e = r.get(i)?;
            size += HEAD + e.data.len();
            if size > max && !out.is_empty() {
                break;
            }
            out.push(e);
        }
        Ok(out)
    }

    fn reset(&mut self, index: u64, term: u64) -> Result<()> {
        // The new file is what makes the old ones void.
        self.generation += 1;
        let old: Vec<Part> = std::mem::take(&mut *self.parts.write());
        self.terms.clear();
        self.changes.clear();
        (self.base, self.last) = ((index, term), (index, term));
        self.begin(index + 1, term)?;
        old.iter().try_for_each(|p| std::fs::remove_file(&p.path))?;
        Ok(())
    }

    fn vote(&self) -> Vote {
        self.vote
    }

    fn set_vote(&mut self, v: Vote) -> Result<()> {
        if v == self.vote {
            return Ok(());
        }
        let name = v.vote.map(|i| self.names.get(i).cloned().unwrap_or_default());
        let mut j = json!({"term": v.term, "vote": name, "joined": v.joined});
        if v.left {
            j["left"] = json!(true);
        }
        write_atomic(&self.dir.join("vote.json"), j.to_string().as_bytes())?;
        self.vote = v;
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        if self.unsynced {
            let l = self.parts.read();
            if let Some(p) = l.last() {
                p.file.sync_data().context("cannot write the log of the cluster to disk")?;
            }
            drop(l);
            self.unsynced = false;
        }
        Ok(())
    }

    fn members(&self) -> Option<(u64, Members)> {
        self.members.clone()
    }

    fn set_members(&mut self, index: u64, m: &Members) -> Result<()> {
        let new = (index, m.clone());
        if self.members.as_ref() != Some(&new) {
            write_atomic(&self.dir.join("members.json"), &serde_json::to_vec(&new)?)?;
            self.members = Some(new);
        }
        Ok(())
    }

    fn changes(&self) -> Vec<(u64, Members)> {
        self.changes.clone()
    }

    /// Removes files that only hold entries up to `index`, as far as more than `keep` is there.
    fn compact(&mut self, index: u64) -> Result<()> {
        loop {
            let size = self.size();
            let mut l = self.parts.write();
            let done = l.len() > 1 && l[1].first <= index + 1 && size - l[0].len > self.keep;
            if !done {
                return Ok(());
            }
            let old = l.remove(0);
            self.base = (l[0].first - 1, l[0].before);
            drop(l);
            std::fs::remove_file(&old.path)?;
            // One entry stays to say what term the first ones are of.
            while self.terms.len() > 1 && self.terms[1].0 <= self.base.0 {
                self.terms.remove(0);
            }
            self.changes.retain(|c| c.0 > self.base.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(n: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pudu-log-{n}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn open(d: &Path) -> DiskLog {
        DiskLog::open(d, &["a".into(), "b".into()], 1 << 20).unwrap()
    }

    fn add(l: &mut DiskLog, n: u64, term: u64, size: usize) {
        for _ in 0..n {
            let index = l.last().0 + 1;
            let data = vec![index as u8; size + index as usize % 7];
            l.append(vec![Entry { index, term, time: index as i64 * 10, data }]).unwrap();
        }
    }

    fn check(l: &DiskLog) {
        for i in l.base().0 + 1..=l.last().0 {
            let e = l.reader().get(i).unwrap();
            assert_eq!((e.index, Some(e.term), e.time), (i, l.term(i), i as i64 * 10));
            assert!(e.data.iter().all(|b| *b == i as u8));
        }
        assert!(l.reader().get(l.last().0 + 1).is_err());
    }

    #[test]
    fn keeps_entries_over_restarts() {
        let d = dir("keep");
        let mut l = open(&d);
        assert_eq!((l.base(), l.last(), l.vote()), ((0, 0), (0, 0), Vote::default()));
        add(&mut l, 5, 1, 10);
        add(&mut l, 5, 3, 10);
        l.set_vote(Vote { term: 3, vote: Some(1), joined: true, left: true }).unwrap();
        l.truncate(8).unwrap();
        assert_eq!(l.last(), (7, 3));
        add(&mut l, 4, 4, 10);
        l.sync().unwrap();
        check(&l);
        let l = open(&d);
        assert_eq!((l.last(), l.term(5), l.term(7), l.term(8)), ((11, 4), Some(1), Some(3), Some(4)));
        assert_eq!(l.vote(), Vote { term: 3, vote: Some(1), joined: true, left: true });
        check(&l);
        // A torn write at the end, and damage further ahead.
        let p = l.parts.read()[0].path.clone();
        let len = std::fs::metadata(&p).unwrap().len();
        OpenOptions::new().write(true).open(&p).unwrap().set_len(len - 3).unwrap();
        let mut l = open(&d);
        assert_eq!(l.last(), (10, 4));
        l.truncate(1).unwrap();
        assert_eq!((l.last(), l.term(0), l.term(1)), ((0, 0), Some(0), None));
        add(&mut l, 2, 5, 1);
        check(&open(&d));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn drops_old_files() {
        let d = dir("old");
        let mut l = open(&d);
        // An eighth of what is kept per file.
        add(&mut l, 100, 1, 16 << 10);
        add(&mut l, 100, 2, 16 << 10);
        assert_eq!(l.parts.read().len(), 25);
        l.compact(20).unwrap();
        assert_eq!(l.base(), (16, 1));
        l.compact(150).unwrap();
        let base = l.base();
        assert!(base.0 > 100 && base.0 <= 150 && base.1 == 2, "{base:?}");
        assert_eq!((l.term(base.0), l.term(base.0 - 1), l.term(200)), (Some(2), None, Some(2)));
        check(&l);
        l.sync().unwrap();
        let mut l = open(&d);
        assert_eq!((l.base(), l.last()), (base, (200, 2)));
        check(&l);
        l.truncate(base.0 + 1).unwrap();
        assert_eq!(l.last(), base);
        add(&mut l, 3, 3, 5);
        check(&open(&d));
        l.reset(500, 7).unwrap();
        assert_eq!((l.base(), l.last(), l.size()), ((500, 7), (500, 7), 0));
        add(&mut l, 3, 8, 5);
        let l = open(&d);
        assert_eq!((l.base(), l.last()), ((500, 7), (503, 8)));
        check(&l);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
