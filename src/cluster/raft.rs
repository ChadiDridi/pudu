//! Agreement between nodes on one order of writes, after the Raft paper (Ongaro, Ousterhout 2014).
//!
//! This is only the decision making: no clock, no network, no threads. Time and messages come in,
//! messages and a commit index come out. The tests run whole clusters of it with lost, repeated and
//! late messages, crashes and wiped disks.
//!
//! Beyond the paper: a round of questions before each election, so that a node that was cut off
//! does not disturb the others (its section 9.6 in the thesis), a leader that steps down when it no
//! longer hears from a majority, and care for nodes without a memory. A node whose disk is empty
//! may have voted and stored entries before. It only takes part in elections once it caught up
//! with a leader, or if all nodes are empty, which is how a cluster begins.

use anyhow::Result;

/// A node, by its place in the list of all nodes.
pub type Id = usize;

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub index: u64,
    pub term: u64,
    /// When the leader got it, the clock everything in it goes by.
    pub time: i64,
    pub data: Vec<u8>,
}

/// What a node must not forget.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Vote {
    pub term: u64,
    pub vote: Option<Id>,
    /// Nothing this node ever promised was lost.
    pub joined: bool,
}

/// Where entries are kept. `append`, `truncate` and `reset` need not be on disk before `sync`.
pub trait Log {
    /// Index and term of the entry before the first one that is still there.
    fn base(&self) -> (u64, u64);
    /// Index and term of the last entry.
    fn last(&self) -> (u64, u64);
    /// The term of an entry from `base` to `last`.
    fn term(&self, index: u64) -> Option<u64>;
    fn append(&mut self, l: Vec<Entry>) -> Result<()>;
    /// Removes this entry and all after it.
    fn truncate(&mut self, from: u64) -> Result<()>;
    /// Entries from `from` on, at least one if there is any, and not much more than `max` bytes.
    fn read(&self, from: u64, max: usize) -> Result<Vec<Entry>>;
    /// Forgets all entries, because the state up to `index` came another way.
    fn reset(&mut self, index: u64, term: u64) -> Result<()>;
    fn vote(&self) -> Vote;
    /// On disk when this returns.
    fn set_vote(&mut self, v: Vote) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq)]
pub enum Msg {
    Vote {
        term: u64,
        /// Only asks whether it would be worth trying.
        pre: bool,
        last: (u64, u64),
        /// The log is empty, and as far as the sender knows, so are all others: this founds the
        /// cluster.
        first: bool,
    },
    Append {
        term: u64,
        prev: (u64, u64),
        commit: u64,
        /// `commit` covers everything that was ever committed.
        sure: bool,
        entries: Vec<Entry>,
    },
    /// What the receiver needs is not in the log any more.
    Snapshot {
        term: u64,
        /// The last entry it contains.
        last: (u64, u64),
        name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Ballot {
    Yes,
    No,
    /// This node has no memory, but would found a cluster.
    Found,
    /// This node has no memory, so its vote does not count.
    Abstain,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Vote {
        term: u64,
        pre: bool,
        ballot: Ballot,
    },
    Append {
        term: u64,
        ok: bool,
        /// With `ok` the last entry known to be the same, without it where to try next.
        index: u64,
    },
    /// The state is being copied.
    Busy {
        term: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Role {
    Follower,
    /// Asks whether an election would be worth it.
    Asking,
    Candidate,
    Leader,
}

#[derive(Debug, Clone, Default)]
struct Peer {
    next: u64,
    matched: u64,
    /// When it last answered. For a new leader, when it began to lead.
    heard: u64,
    answered: bool,
    /// When something was last sent to it.
    sent: u64,
    /// The commit index it was told.
    told: u64,
    /// Asked in this election.
    asked: bool,
    ballot: Option<Ballot>,
}

/// A state to copy from the leader.
#[derive(Debug, Clone, PartialEq)]
pub struct Copy {
    pub from: Id,
    pub last: (u64, u64),
    pub name: String,
}

pub struct Raft<L> {
    pub me: Id,
    pub log: L,
    pub role: Role,
    pub leader: Option<Id>,
    pub commit: u64,
    /// Set when the leader offers its state instead of entries.
    pub copy: Option<Copy>,
    /// The state of the leader that nodes far behind can copy.
    pub offer: Option<((u64, u64), String)>,
    /// This node has data from before there was a cluster, which the others have to copy. The log
    /// then begins after this index. 0 if there is none.
    pub data: u64,
    /// This election founds the cluster.
    founding: bool,
    peers: Vec<Peer>,
    /// The first entry of this leader.
    start: u64,
    /// Entries up to here are on our own disk.
    synced: u64,
    deadline: u64,
    /// How long to wait for a leader. The real time is up to twice as long, by chance.
    timeout: u64,
    rng: u64,
}

/// Entries per message, in bytes.
const BATCH: usize = 4 << 20;

impl<L: Log> Raft<L> {
    pub fn new(me: Id, nodes: usize, log: L, timeout: u64, seed: u64, now: u64) -> Raft<L> {
        let (base, last) = (log.base().0, log.last().0);
        let mut r = Raft {
            me,
            log,
            role: Role::Follower,
            leader: None,
            commit: base,
            copy: None,
            offer: None,
            data: 0,
            founding: false,
            peers: vec![Peer::default(); nodes],
            start: 0,
            synced: last,
            deadline: 0,
            timeout,
            rng: seed | 1,
        };
        r.wait(now);
        r
    }

    pub fn term(&self) -> u64 {
        self.log.vote().term
    }

    pub fn is_leader(&self) -> bool {
        self.role == Role::Leader
    }

    /// The leader has committed something itself, so it knows all that was committed before.
    pub fn is_sure(&self) -> bool {
        self.is_leader() && self.commit >= self.start
    }

    /// For the leader: the last entry each node has, and when it last answered. `None` if it did
    /// not since this one leads.
    pub fn progress(&self, id: Id) -> (u64, Option<u64>) {
        let p = &self.peers[id];
        (p.matched, p.answered.then_some(p.heard))
    }

    fn majority(&self) -> usize {
        self.peers.len() / 2 + 1
    }

    fn wait(&mut self, now: u64) {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.deadline = now + self.timeout + self.rng % self.timeout;
    }

    fn follow(&mut self, term: u64, leader: Option<Id>, now: u64) -> Result<()> {
        let v = self.log.vote();
        if term > v.term {
            self.log.set_vote(Vote { term, vote: None, ..v })?;
        }
        if self.role != Role::Follower || leader.is_some() {
            self.wait(now);
        }
        self.role = Role::Follower;
        self.leader = leader;
        self.offer = None;
        Ok(())
    }

    /// To be called often: starts elections, and ends the rule of a leader nobody listens to.
    pub fn tick(&mut self, now: u64) -> Result<()> {
        if self.is_leader() {
            let alive = |(i, p): (Id, &Peer)| i == self.me || now < p.heard + self.timeout;
            if self.peers.iter().enumerate().filter(|x| alive(*x)).count() < self.majority() {
                return self.follow(self.term(), None, now);
            }
            return Ok(());
        }
        if now < self.deadline {
            return Ok(());
        }
        self.wait(now);
        self.leader = None;
        self.role = Role::Asking;
        self.ask();
        self.count(now)
    }

    fn ask(&mut self) {
        let mine = if self.log.vote().joined { Ballot::Yes } else { Ballot::Found };
        for (i, p) in self.peers.iter_mut().enumerate() {
            let me = i == self.me;
            (p.asked, p.ballot) = (me, me.then_some(mine));
        }
    }

    /// There is not a single entry. Data from before the cluster counts as one of term 0.
    fn is_blank(&self) -> bool {
        self.log.last().1 == 0
    }

    /// Goes on when there are enough votes.
    fn count(&mut self, now: u64) -> Result<()> {
        let v = self.log.vote();
        let votes = |b: Ballot| self.peers.iter().filter(|p| p.ballot == Some(b)).count();
        let (yes, found, abstain) = (votes(Ballot::Yes), votes(Ballot::Found), votes(Ballot::Abstain));
        let all = self.peers.len();
        // Every node that remembers something agrees, and those that do not are too few to have
        // been the only ones with an entry that counts.
        let survivors = yes + found + abstain == all && found + abstain < self.majority();
        let enough = v.joined && (yes >= self.majority() || survivors);
        match self.role {
            Role::Asking => {
                if self.is_blank() && yes + found == all {
                    // Everybody is there, and nobody knows of any entry. Now they all can join.
                    self.founding = true;
                    if !v.joined && self.data > 0 {
                        self.log.reset(self.data, 0)?;
                        self.log.sync()?;
                        (self.commit, self.synced) = (self.data, self.data);
                    }
                } else if enough {
                    self.founding = false;
                } else {
                    return Ok(());
                }
                self.log.set_vote(Vote { term: v.term + 1, vote: Some(self.me), joined: true })?;
                self.role = Role::Candidate;
                self.ask();
                self.count(now)
            }
            Role::Candidate if enough => {
                self.role = Role::Leader;
                self.leader = Some(self.me);
                let last = self.log.last().0;
                for p in &mut self.peers {
                    *p = Peer { next: last + 1, heard: now, ..Peer::default() };
                }
                // Something of its own, to find out what is committed.
                self.start = last + 1;
                self.log.append(vec![Entry { index: self.start, term: v.term, time: 0, data: vec![] }])
            }
            _ => Ok(()),
        }
    }

    /// Adds an entry, if this is the leader. Returns its index and term.
    pub fn propose(&mut self, time: i64, data: Vec<u8>) -> Result<Option<(u64, u64)>> {
        if !self.is_leader() {
            return Ok(None);
        }
        let (index, term) = (self.log.last().0 + 1, self.term());
        self.log.append(vec![Entry { index, term, time, data }])?;
        Ok(Some((index, term)))
    }

    /// Another node should lead, because this one cannot write.
    pub fn resign(&mut self, now: u64) -> Result<()> {
        self.follow(self.term(), None, now)
    }

    /// Some node that is there needs more than what is left of the log.
    pub fn is_missed(&self, now: u64) -> bool {
        let base = self.log.base().0;
        let there = |p: &Peer| now < p.heard + 30 * self.timeout;
        let short = |(i, p): (Id, &Peer)| i != self.me && p.next <= base && there(p);
        self.is_leader() && self.peers.iter().enumerate().any(short)
    }

    /// Everything added so far is on disk.
    pub fn sync(&mut self) -> Result<()> {
        self.log.sync()?;
        self.synced = self.log.last().0;
        if self.is_leader() {
            self.advance();
        }
        Ok(())
    }

    fn advance(&mut self) {
        let mut l: Vec<u64> = self.peers.iter().map(|p| p.matched).collect();
        l[self.me] = self.synced;
        l.sort_unstable_by(|a, b| b.cmp(a));
        let n = l[self.majority() - 1];
        // Entries of earlier leaders only count together with one of our own.
        if n > self.commit && self.log.term(n) == Some(self.term()) {
            self.commit = n;
        }
    }

    /// The next message for a node, `None` if there is nothing to say.
    pub fn message(&mut self, to: Id, now: u64) -> Result<Option<Msg>> {
        let v = self.log.vote();
        let last = self.log.last();
        match self.role {
            Role::Follower => return Ok(None),
            Role::Asking | Role::Candidate => {
                if std::mem::replace(&mut self.peers[to].asked, true) {
                    return Ok(None);
                }
                let pre = self.role == Role::Asking;
                let first = if pre { self.is_blank() } else { self.founding };
                let term = if pre { v.term + 1 } else { v.term };
                return Ok(Some(Msg::Vote { term, pre, last, first }));
            }
            Role::Leader => {}
        }
        let due = now >= self.peers[to].sent + self.timeout / 8;
        let p = &self.peers[to];
        if p.next <= self.log.base().0 {
            let Some((last, name)) = self.offer.clone().filter(|_| due) else {
                // Until the state can be copied, it should at least know that there is a leader.
                return Ok(due.then(|| self.append(to, last, vec![], now)));
            };
            self.peers[to].sent = now;
            return Ok(Some(Msg::Snapshot { term: v.term, last, name }));
        }
        let entries = if p.next <= last.0 { self.log.read(p.next, BATCH)? } else { vec![] };
        if entries.is_empty() && !due && p.told >= self.commit {
            return Ok(None);
        }
        let prev = p.next - 1;
        let prev = (prev, self.log.term(prev).unwrap_or(0));
        Ok(Some(self.append(to, prev, entries, now)))
    }

    fn append(&mut self, to: Id, prev: (u64, u64), entries: Vec<Entry>, now: u64) -> Msg {
        let (commit, sure, term) = (self.commit, self.is_sure(), self.term());
        let p = &mut self.peers[to];
        (p.sent, p.told) = (now, commit);
        Msg::Append { term, prev, commit, sure, entries }
    }

    /// Takes a message. The answer must not leave before `sync`.
    pub fn handle(&mut self, from: Id, m: Msg, now: u64) -> Result<Reply> {
        match m {
            Msg::Vote { term, pre, last, first } => {
                let ballot = self.vote(from, term, pre, last, first, now)?;
                let term = if ballot != Ballot::No { term } else { self.term() };
                Ok(Reply::Vote { term, pre, ballot })
            }
            Msg::Append { term, prev, commit, sure, entries } => {
                if term < self.term() {
                    return Ok(Reply::Append { term: self.term(), ok: false, index: 0 });
                }
                self.follow(term, Some(from), now)?;
                let (ok, index) = self.store(prev, commit, sure, entries)?;
                Ok(Reply::Append { term, ok, index })
            }
            Msg::Snapshot { term, last, name } => {
                if term < self.term() {
                    return Ok(Reply::Busy { term: self.term() });
                }
                self.follow(term, Some(from), now)?;
                if self.commit >= last.0 {
                    return Ok(Reply::Append { term, ok: true, index: self.commit });
                }
                self.copy = Some(Copy { from, last, name });
                Ok(Reply::Busy { term })
            }
        }
    }

    fn vote(
        &mut self,
        from: Id,
        term: u64,
        pre: bool,
        last: (u64, u64),
        first: bool,
        now: u64,
    ) -> Result<Ballot> {
        let v = self.log.vote();
        // Whoever hears a leader does not need another one.
        let content = self.leader.is_some() && (self.is_leader() || now < self.deadline);
        if content || term < v.term || (pre && term == v.term) {
            return Ok(Ballot::No);
        }
        let mine = self.log.last();
        let complete = (last.1, last.0) >= (mine.1, mine.0);
        if !v.joined {
            if first && self.data > 0 {
                return Ok(Ballot::No);
            }
            if !first || !self.is_blank() {
                return Ok(Ballot::Abstain);
            }
            if pre {
                return Ok(Ballot::Found);
            }
            // The other node made sure that all were empty.
        }
        if pre {
            return Ok(if complete { Ballot::Yes } else { Ballot::No });
        }
        if term > v.term {
            self.follow(term, None, now)?;
        }
        if !complete || self.log.vote().vote.is_some_and(|x| x != from) {
            return Ok(Ballot::No);
        }
        self.log.set_vote(Vote { term, vote: Some(from), joined: true })?;
        self.wait(now);
        Ok(Ballot::Yes)
    }

    /// Adds entries of the leader. Returns whether they fit, and up to where the logs are alike,
    /// or where to look for the place from which they are not.
    fn store(
        &mut self,
        mut prev: (u64, u64),
        commit: u64,
        sure: bool,
        mut entries: Vec<Entry>,
    ) -> Result<(bool, u64)> {
        let base = self.log.base();
        if prev.0 < base.0 {
            // What we do not have any more was committed, so it is the same.
            entries.retain(|e| e.index > base.0);
            if entries.first().is_none_or(|e| e.index != base.0 + 1) {
                return Ok((true, base.0));
            }
            prev = base;
        }
        match self.log.term(prev.0) {
            Some(t) if t == prev.1 => {}
            None => return Ok((false, self.log.last().0 + 1)),
            Some(t) => {
                // All entries of that term are doubtful.
                let mut i = prev.0;
                while i > base.0 + 1 && i > self.commit + 1 && self.log.term(i - 1) == Some(t) {
                    i -= 1;
                }
                return Ok((false, i));
            }
        }
        let end = prev.0 + entries.len() as u64;
        let same = entries.iter().take_while(|e| self.log.term(e.index) == Some(e.term)).count();
        entries.drain(..same);
        if let Some(e) = entries.first() {
            if e.index <= self.log.last().0 {
                anyhow::ensure!(e.index > self.commit, "a committed entry would be replaced");
                self.log.truncate(e.index)?;
                self.synced = self.synced.min(e.index - 1);
            }
            self.log.append(entries)?;
        }
        self.commit = self.commit.max(commit.min(end));
        let v = self.log.vote();
        if !v.joined && sure && end >= commit {
            // Must not be true before the entries are safe.
            self.log.sync()?;
            self.log.set_vote(Vote { joined: true, ..v })?;
        }
        Ok((true, end))
    }

    /// Takes the answer to a message, `None` if there was none.
    pub fn reply(&mut self, from: Id, r: Option<Reply>, now: u64) -> Result<()> {
        let Some(r) = r else { return Ok(()) };
        let term = match r {
            Reply::Vote { term, pre: true, ballot } if ballot != Ballot::No => term - 1,
            Reply::Vote { term, .. } | Reply::Append { term, .. } | Reply::Busy { term } => term,
        };
        if term > self.term() {
            return self.follow(term, None, now);
        }
        match r {
            Reply::Vote { pre, ballot, .. } => {
                let mine = match self.role {
                    Role::Asking => pre,
                    Role::Candidate => !pre,
                    _ => false,
                };
                if mine && term == self.term() {
                    self.peers[from].ballot = Some(ballot);
                    self.count(now)?;
                }
            }
            Reply::Append { ok, index, .. } if self.is_leader() && term == self.term() => {
                let p = &mut self.peers[from];
                (p.heard, p.answered) = (now, true);
                if ok {
                    p.matched = p.matched.max(index);
                    p.next = p.matched + 1;
                    self.advance();
                } else {
                    p.next = index.min(p.next.saturating_sub(1)).max(1);
                    // It may have had more before it lost its disk.
                    p.matched = p.matched.min(p.next - 1);
                }
            }
            Reply::Busy { .. } if self.is_leader() && term == self.term() => {
                let p = &mut self.peers[from];
                (p.heard, p.answered) = (now, true);
            }
            _ => {}
        }
        Ok(())
    }

    /// The copied state is in place.
    pub fn copied(&mut self, last: (u64, u64)) -> Result<()> {
        self.copy = None;
        if last.0 > self.commit {
            if self.log.term(last.0) != Some(last.1) {
                self.log.reset(last.0, last.1)?;
            }
            self.commit = last.0;
            self.sync()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};

    /// A log that can lose what was not synced.
    #[derive(Clone, Default)]
    struct Mem {
        base: (u64, u64),
        list: Vec<Entry>,
        vote: Vote,
        disk: ((u64, u64), Vec<Entry>),
    }

    impl Log for Mem {
        fn base(&self) -> (u64, u64) {
            self.base
        }
        fn last(&self) -> (u64, u64) {
            self.list.last().map_or(self.base, |e| (e.index, e.term))
        }
        fn term(&self, i: u64) -> Option<u64> {
            if i == self.base.0 {
                return Some(self.base.1);
            }
            self.list.get(i.checked_sub(self.base.0 + 1)? as usize).map(|e| e.term)
        }
        fn append(&mut self, l: Vec<Entry>) -> Result<()> {
            for e in l {
                assert_eq!(e.index, self.last().0 + 1);
                self.list.push(e);
            }
            Ok(())
        }
        fn truncate(&mut self, from: u64) -> Result<()> {
            self.list.truncate((from - self.base.0 - 1) as usize);
            Ok(())
        }
        fn read(&self, from: u64, _: usize) -> Result<Vec<Entry>> {
            let l = &self.list[(from - self.base.0 - 1) as usize..];
            // Often just one, so that leaders lose their office in the middle of old entries.
            Ok(l.iter().take([1, 1, 2, 5][self.list.len() % 4]).cloned().collect())
        }
        fn reset(&mut self, index: u64, term: u64) -> Result<()> {
            (self.base, self.list) = ((index, term), vec![]);
            Ok(())
        }
        fn vote(&self) -> Vote {
            self.vote
        }
        fn set_vote(&mut self, v: Vote) -> Result<()> {
            assert!(v.term >= self.vote.term && (v.joined || !self.vote.joined));
            self.vote = v;
            Ok(())
        }
        fn sync(&mut self) -> Result<()> {
            self.disk = (self.base, self.list.clone());
            Ok(())
        }
    }

    impl Mem {
        fn crash(&mut self, chance: u64) {
            // Some of what was written after the last sync may have made it.
            if self.disk.0 == self.base {
                let same = self.list.iter().zip(&self.disk.1).take_while(|(a, b)| a == b).count();
                let kept = same + (chance as usize % (self.list.len() - same + 1));
                if same == self.disk.1.len() || kept > same {
                    self.list.truncate(kept.max(same));
                    self.disk.1 = self.list.clone();
                    return;
                }
            }
            (self.base, self.list) = self.disk.clone();
        }

        fn compact(&mut self, to: u64) {
            if to > self.base.0 {
                let term = self.term(to).unwrap();
                self.list.drain(..(to - self.base.0) as usize);
                self.base = (to, term);
                self.disk.0 = self.base;
                self.disk.1.retain(|e| e.index > to);
            }
        }
    }

    type State = Vec<(u64, Vec<u8>)>;

    struct Node {
        raft: Raft<Mem>,
        /// Everything applied, with its index. `None` while the node is down.
        state: State,
        /// Applied and kept over a crash.
        safe: State,
        up: bool,
        since: Option<(u64, State)>,
    }

    enum Mail {
        Ask(Msg, u64),
        Answer(Reply, u64),
    }

    struct World {
        rng: u64,
        now: u64,
        nodes: Vec<Node>,
        /// To be delivered at, from, to.
        mail: Vec<(u64, Id, Id, Mail)>,
        /// The request each node waits for an answer to, for each other one, and until when.
        open: HashMap<(Id, Id), (u64, u64)>,
        states: HashMap<String, State>,
        truth: BTreeMap<u64, Vec<u8>>,
        terms: HashMap<u64, Id>,
        acked: Vec<(u64, Vec<u8>)>,
        asked: HashMap<(Id, u64), (u64, Vec<u8>)>,
        parts: Vec<u8>,
        loss: u64,
        /// The node with the worst disk.
        slow: Id,
        tag: u64,
    }

    impl World {
        fn new(n: usize, seed: u64) -> World {
            let mut w = World {
                rng: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
                now: 0,
                nodes: vec![],
                mail: vec![],
                open: HashMap::new(),
                states: HashMap::new(),
                truth: BTreeMap::new(),
                terms: HashMap::new(),
                acked: vec![],
                asked: HashMap::new(),
                parts: vec![0; n],
                loss: 0,
                slow: seed as usize % n,
                tag: 0,
            };
            for i in 0..n {
                let raft = Raft::new(i, n, Mem::default(), 300, w.chance(u64::MAX), 0);
                w.nodes.push(Node { raft, state: vec![], safe: vec![], up: true, since: None });
            }
            w
        }

        fn chance(&mut self, n: u64) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.rng.wrapping_mul(0x2545_f491_4f6c_dd1d) % n
        }

        fn send(&mut self, from: Id, to: Id, m: impl Fn() -> Mail) {
            if self.parts[from] != self.parts[to] || self.chance(100) < self.loss {
                return;
            }
            let copies = if self.chance(100) < self.loss / 2 { 2 } else { 1 };
            for _ in 0..copies {
                let slow = if self.chance(50) == 0 { 400 } else { 20 };
                let at = self.now + 1 + self.chance(slow);
                self.mail.push((at, from, to, m()));
            }
        }

        /// What the thread around `Raft` does after something happened.
        fn work(&mut self, i: Id) {
            let n = self.nodes.len();
            if !self.nodes[i].up {
                return;
            }
            let x = &mut self.nodes[i];
            if x.raft.is_leader() {
                let old = self.terms.insert(x.raft.term(), i);
                assert!(old.is_none_or(|o| o == i), "two leaders in term {}", x.raft.term());
            }
            if let Some(c) = x.raft.copy.clone() {
                let (at, _) = x.since.get_or_insert((self.now + 50, vec![]));
                if self.now >= *at {
                    x.since = None;
                    x.state = self.states[&c.name].clone();
                    x.safe = x.state.clone();
                    x.raft.copied(c.last).unwrap();
                }
            }
            for to in (0..n).filter(|t| *t != i) {
                if self.open.get(&(i, to)).is_some_and(|o| o.1 > self.now) {
                    continue;
                }
                if let Some(m) = self.nodes[i].raft.message(to, self.now).unwrap() {
                    self.tag += 1;
                    let tag = self.tag;
                    self.open.insert((i, to), (tag, self.now + 150));
                    self.send(i, to, || Mail::Ask(m.clone(), tag));
                }
            }
            // A slow disk: the messages are gone, but a crash can still lose the entries.
            if self.loss > 0 && self.chance(8) > if self.slow == i { 1 } else { 6 } {
                return;
            }
            let x = &mut self.nodes[i];
            x.raft.sync().unwrap();
            let mut at = x.state.last().map_or(0, |s| s.0).max(x.raft.log.base().0);
            while at < x.raft.commit {
                at += 1;
                let e = x.raft.log.read(at, 0).unwrap().remove(0);
                x.state.push((at, e.data.clone()));
                let known = self.truth.entry(at).or_insert_with(|| e.data.clone());
                assert_eq!(*known, e.data, "node {i} differs at {at}");
                if let Some((term, data)) = self.asked.remove(&(i, at)) {
                    if term == e.term {
                        assert_eq!(data, e.data);
                        self.acked.push((at, data));
                    }
                }
            }
        }

        fn step(&mut self) {
            self.now += 5;
            let (now, mut due) = (self.now, vec![]);
            let mut i = 0;
            while i < self.mail.len() {
                if self.mail[i].0 <= now {
                    due.push(self.mail.swap_remove(i));
                } else {
                    i += 1;
                }
            }
            for (_, from, to, m) in due {
                if !self.nodes[to].up {
                    continue;
                }
                match m {
                    Mail::Ask(m, tag) => {
                        let r = self.nodes[to].raft.handle(from, m, now).unwrap();
                        // Lost if it crashes before the answer is on its way, see `crash`.
                        self.nodes[to].raft.sync().unwrap();
                        self.send(to, from, || Mail::Answer(r.clone(), tag));
                    }
                    Mail::Answer(r, tag) => {
                        if self.open.get(&(to, from)).is_some_and(|o| o.0 == tag) {
                            self.open.remove(&(to, from));
                            self.nodes[to].raft.reply(from, Some(r), now).unwrap();
                        }
                    }
                }
                self.work(to);
            }
            for i in 0..self.nodes.len() {
                if self.nodes[i].up {
                    self.nodes[i].raft.tick(now).unwrap();
                    self.work(i);
                }
            }
        }

        fn propose(&mut self) {
            let i = self.chance(self.nodes.len() as u64) as usize;
            let data = self.chance(u64::MAX).to_le_bytes().to_vec();
            if self.nodes[i].up {
                if let Some((n, term)) = self.nodes[i].raft.propose(1, data.clone()).unwrap() {
                    self.asked.insert((i, n), (term, data));
                    if self.chance(3) > 0 {
                        self.work(i);
                    }
                }
            }
        }

        fn crash(&mut self, i: Id) {
            let c = self.chance(u64::MAX);
            let x = &mut self.nodes[i];
            x.up = false;
            x.since = None;
            x.raft.log.crash(c);
            self.asked.retain(|k, _| k.0 != i);
            self.open.retain(|k, _| k.0 != i);
        }

        fn start(&mut self, i: Id) {
            let (seed, now, n) = (self.chance(u64::MAX), self.now, self.nodes.len());
            let x = &mut self.nodes[i];
            let data = x.raft.data;
            x.raft = Raft::new(i, n, x.raft.log.clone(), 300, seed, now);
            x.raft.data = data;
            x.state = x.safe.clone();
            x.up = true;
        }

        /// Keeps the state and drops entries that are in it.
        fn compact(&mut self, i: Id) {
            let x = &mut self.nodes[i];
            let Some(at) = x.state.last().map(|s| s.0) else { return };
            x.safe = x.state.clone();
            x.raft.log.compact(at);
            if x.raft.is_leader() {
                let last = x.raft.log.base();
                let name = format!("{i}-{at}");
                x.raft.offer = Some((last, name.clone()));
                self.states.insert(name, x.state.clone());
            }
        }

        fn settle(&mut self) {
            self.loss = 0;
            self.parts.fill(0);
            for i in 0..self.nodes.len() {
                if !self.nodes[i].up {
                    self.start(i);
                }
            }
            let mut last = 0;
            for round in 0..4000 {
                if round % 50 == 0 {
                    if let Some(l) = self.nodes.iter().position(|n| n.raft.is_leader()) {
                        self.compact(l);
                        last = self.nodes[l].raft.propose(1, vec![1]).unwrap().unwrap().0;
                    }
                }
                self.step();
                if last > 0 && round % 50 == 49 && self.nodes.iter().all(|n| n.raft.commit >= last) {
                    break;
                }
            }
            let show = |n: &Node| {
                let l = &n.raft.log;
                format!("{:?} {:?} {:?} commit {}", l.vote, l.base, l.last(), n.raft.commit)
            };
            assert!(last > 0, "no leader: {:#?}", self.nodes.iter().map(show).collect::<Vec<_>>());
            for (i, n) in self.nodes.iter().enumerate() {
                assert!(n.raft.commit >= last, "node {i} stays behind: {} of {last}", n.raft.commit);
                assert!(n.raft.log.vote.joined);
                let state: HashMap<u64, &Vec<u8>> = n.state.iter().map(|(i, d)| (*i, d)).collect();
                for (at, d) in &self.acked {
                    assert_eq!(state.get(at), Some(&d), "node {i} lost {at}");
                }
            }
        }
    }

    fn run(n: usize, seed: u64, wipes: bool) -> usize {
        let mut w = World::new(n, seed);
        w.loss = w.chance(20);
        let mut wiped = None;
        for _ in 0..3000 {
            w.step();
            if w.chance(4) == 0 {
                w.propose();
            }
            let i = w.chance(n as u64) as usize;
            match w.chance(150) {
                0 if w.nodes[i].up => w.crash(i),
                1 | 2 if !w.nodes[i].up => w.start(i),
                3 => {
                    for p in 0..n {
                        w.parts[p] = w.chance(2) as u8;
                    }
                }
                4 | 5 => w.parts.fill(0),
                6 if w.nodes[i].up => w.compact(i),
                7 if wipes && n > 1 => {
                    // One disk at a time is what it has to survive.
                    let whole = |x: &Node| x.raft.log.vote.joined && x.raft.log.last().1 > 0;
                    let others = (0..n).filter(|o| *o != i).all(|o| whole(&w.nodes[o]));
                    if others && wiped.is_none_or(|x: Id| whole(&w.nodes[x])) {
                        w.crash(i);
                        w.nodes[i].raft.log = Mem::default();
                        w.nodes[i].safe.clear();
                        w.mail.retain(|m| m.1 != i && m.2 != i);
                        w.open.retain(|k, _| k.0 != i && k.1 != i);
                        w.start(i);
                        wiped = Some(i);
                    }
                }
                _ => {}
            }
        }
        w.settle();
        w.acked.len()
    }

    #[test]
    fn nothing_is_lost_and_all_agree() {
        // `RAFT_SEEDS=100000 cargo test --release raft` for a long run.
        let seeds = std::env::var("RAFT_SEEDS").map_or(150, |s| s.parse().unwrap());
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
        let acked: usize = std::thread::scope(|s| {
            let part = |t| {
                move || {
                    let one = |i: u64| run([1, 2, 3, 3, 5][i as usize % 5], i + 1, i % 2 == 0);
                    (t..seeds).step_by(threads as usize).map(one).sum::<usize>()
                }
            };
            let l: Vec<_> = (0..threads).map(|t| s.spawn(part(t))).collect();
            l.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert!(acked as u64 > seeds * 50, "only {acked} writes in {seeds} runs");
    }

    #[test]
    fn data_from_before_is_copied() {
        for seed in 1..40 {
            let mut w = World::new(3, seed);
            w.nodes[1].raft.data = 1;
            w.nodes[1].state = vec![(1, b"old".to_vec())];
            w.nodes[1].safe = w.nodes[1].state.clone();
            w.settle();
            for n in &w.nodes {
                assert_eq!(n.state[0], (1, b"old".to_vec()), "seed {seed}");
            }
        }
        // Two nodes with data cannot become one cluster.
        let mut w = World::new(3, 9);
        w.nodes[0].raft.data = 1;
        w.nodes[1].raft.data = 5;
        (0..2000).for_each(|_| w.step());
        assert!(w.nodes.iter().all(|n| n.raft.leader.is_none()));
    }

    #[test]
    fn a_node_that_was_cut_off_does_not_disturb() {
        let mut w = World::new(3, 5);
        (0..400).for_each(|_| w.step());
        let l = w.nodes.iter().position(|n| n.raft.is_leader()).unwrap();
        let term = w.nodes[l].raft.term();
        let other = (l + 1) % 3;
        w.parts[other] = 1;
        (0..1000).for_each(|_| w.step());
        w.parts[other] = 0;
        (0..400).for_each(|_| w.step());
        assert!(w.nodes[l].raft.is_leader());
        assert!(w.nodes.iter().all(|n| n.raft.term() == term));
        // The other way round, the leader notices that it is alone.
        w.parts[l] = 1;
        (0..400).for_each(|_| w.step());
        assert!(!w.nodes[l].raft.is_leader());
        assert_eq!(w.nodes.iter().filter(|n| n.raft.is_leader()).count(), 1);
    }
}
