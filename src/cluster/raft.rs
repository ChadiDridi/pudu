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

use std::collections::BTreeSet;

use anyhow::Result;
use serde::{Deserialize, Serialize};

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
    /// This node took part before, left, and begins anew. Unlike one that lost its disk, it knows
    /// that others went on without it.
    pub left: bool,
}

impl Vote {
    /// What stays of a node that leaves.
    pub fn leave(self) -> Vote {
        Vote { joined: false, left: true, ..self }
    }
}

/// Who takes part in decisions, by name, as it is written down.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Members {
    /// Nodes that have the data.
    pub data: Vec<String>,
    /// Nodes that vote and keep the log, but not the data.
    #[serde(default)]
    pub witness: Vec<String>,
    /// Counts the decisions on who should take part. All steps towards one have its number.
    #[serde(default)]
    pub version: u64,
}

/// The first byte of an entry that changes who takes part. What clients write begins with 0 or 1.
pub const MEMBERS: u8 = 2;

impl Members {
    pub fn has(&self, name: &str) -> bool {
        self.data.iter().chain(&self.witness).any(|n| n == name)
    }

    /// Whether the same nodes do the same, because of the same decision.
    pub fn is(&self, other: &Members) -> bool {
        let sorted = |m: &Members| {
            let (mut d, mut w) = (m.data.clone(), m.witness.clone());
            d.sort();
            w.sort();
            (d, w, m.version)
        };
        sorted(self) == sorted(other)
    }

    pub fn entry(&self) -> Vec<u8> {
        let mut b = vec![MEMBERS];
        serde_json::to_writer(&mut b, self).expect("names can be written");
        b
    }

    pub fn parse(b: &[u8]) -> Option<Members> {
        serde_json::from_slice(b.strip_prefix(&[MEMBERS])?).ok()
    }
}

/// The same by number, for quick use.
#[derive(Debug, Clone, PartialEq, Default)]
struct Voters {
    all: Vec<Id>,
    witness: Vec<Id>,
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
    /// Who took part as of an entry that may not be in the log any more.
    fn members(&self) -> Option<(u64, Members)>;
    /// On disk when this returns.
    fn set_members(&mut self, index: u64, m: &Members) -> Result<()>;
    /// All entries in the log that change it.
    fn changes(&self) -> Vec<(u64, Members)>;
    /// Entries up to this one are not needed any more.
    fn compact(&mut self, index: u64) -> Result<()>;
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
        /// The receiver should be a witness.
        witness: bool,
        entries: Vec<Entry>,
    },
    /// What the receiver needs is not in the log any more.
    Snapshot {
        term: u64,
        /// The last entry it contains.
        last: (u64, u64),
        /// Empty for a witness, which only has to know where the log goes on.
        name: String,
        /// Who took part then, and since which entry.
        members: (u64, Members),
    },
    /// The sender does not want to lead any more, and the receiver has everything.
    Go { term: u64 },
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
        /// What the node that answers is, and whether its vote counts.
        witness: bool,
        joined: bool,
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
    /// Its vote counts, see `Vote::joined`.
    joined: bool,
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
    pub members: (u64, Members),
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
    /// This node only votes and keeps the log.
    pub witness: bool,
    /// Nodes that get everything although they do not take part yet, and whether they will be
    /// witnesses.
    learners: Vec<(Id, bool)>,
    /// This election founds the cluster.
    founding: bool,
    /// There are only enough votes if nobody else was taken in since this node was last here. Then
    /// `confirm` is needed.
    pub doubt: bool,
    confirmed: bool,
    /// All nodes there are. Others that are named in the log are added at the end.
    names: Vec<String>,
    peers: Vec<Peer>,
    /// Nodes that do not listen to this one, because it is not in their configuration.
    deaf: BTreeSet<Id>,
    /// Who takes part, and since which entry. The last one counts, whether it is decided or not.
    /// The first one is from before the log begins.
    history: Vec<(u64, Members)>,
    voters: Voters,
    /// Who takes part is in the configuration of the nodes, and not in the log.
    fixed: bool,
    /// The first entry of this leader.
    start: u64,
    /// Entries up to here are on our own disk.
    synced: u64,
    /// Until then this node believes that there is a leader.
    quiet: u64,
    /// Then it tries to become one.
    deadline: u64,
    /// How long to wait for a leader. The real time is up to twice as long, by chance.
    timeout: u64,
    rng: u64,
}

/// Entries per message, in bytes.
const BATCH: usize = 4 << 20;

impl<L: Log> Raft<L> {
    /// `first` are those who take part as long as the log says nothing else. With `None` it is
    /// always all nodes.
    pub fn new(
        me: Id,
        names: &[String],
        first: Option<Members>,
        log: L,
        timeout: u64,
        seed: u64,
        now: u64,
    ) -> Raft<L> {
        let (base, last) = (log.base().0, log.last().0);
        let fixed = first.is_none();
        let mut history = vec![(0, Members { data: names.to_vec(), ..Default::default() })];
        if let Some(first) = first {
            history = vec![log.members().unwrap_or((0, first))];
            let from = history[0].0;
            history.extend(log.changes().into_iter().filter(|c| c.0 > from));
        }
        let mut r = Raft {
            me,
            log,
            role: Role::Follower,
            leader: None,
            commit: base,
            copy: None,
            offer: None,
            data: 0,
            witness: false,
            learners: vec![],
            founding: false,
            doubt: false,
            confirmed: false,
            names: names.to_vec(),
            peers: vec![Peer::default(); names.len()],
            deaf: BTreeSet::new(),
            history,
            voters: Voters::default(),
            fixed,
            start: 0,
            synced: last,
            quiet: 0,
            deadline: 0,
            timeout,
            rng: seed | 1,
        };
        r.count_voters();
        r.wait(now);
        r
    }

    /// Who takes part, and since which entry.
    pub fn members(&self) -> &(u64, Members) {
        self.history.last().expect("there is always one")
    }

    /// Whether that is decided.
    pub fn is_settled(&self) -> bool {
        self.members().0 <= self.commit
    }

    fn id(&mut self, name: &str) -> Id {
        self.names.iter().position(|n| n == name).unwrap_or_else(|| {
            self.names.push(name.to_string());
            let next = self.log.last().0 + 1;
            self.peers.push(Peer { next, ..Peer::default() });
            self.names.len() - 1
        })
    }

    fn count_voters(&mut self) {
        let m = self.members().1.clone();
        let witness: Vec<Id> = m.witness.iter().map(|n| self.id(n)).collect();
        let mut all: Vec<Id> = m.data.iter().map(|n| self.id(n)).collect();
        all.extend(&witness);
        self.voters = Voters { all, witness };
    }

    fn votes(&self, id: Id) -> bool {
        self.voters.all.contains(&id)
    }

    /// Whether a node has no data, now or as soon as it takes part.
    fn is_witness(&self, id: Id) -> bool {
        self.voters.witness.contains(&id) || self.learners.contains(&(id, true)) && !self.votes(id)
    }

    /// Those that took part when an entry was added.
    fn members_at(&self, index: u64) -> (u64, Members) {
        let n = self.history.partition_point(|h| h.0 <= index);
        self.history[n.saturating_sub(1)].clone()
    }

    /// Adds entries to the log. Changes of the members count at once.
    fn add(&mut self, l: Vec<Entry>) -> Result<()> {
        let new: Vec<_> = l.iter().filter_map(|e| Some((e.index, Members::parse(&e.data)?))).collect();
        self.log.append(l)?;
        if !self.fixed && !new.is_empty() {
            self.history.extend(new);
            self.count_voters();
        }
        Ok(())
    }

    fn take_back(&mut self, from: u64) -> Result<()> {
        self.log.truncate(from)?;
        if self.members().0 >= from {
            // The first one was decided, even if the entry itself is not here yet.
            let first = self.history.remove(0);
            self.history.retain(|h| h.0 < from);
            self.history.insert(0, first);
            self.count_voters();
        }
        Ok(())
    }

    /// Goes on after an entry whose content came another way, or is not needed.
    fn jump(&mut self, last: (u64, u64), members: &(u64, Members)) -> Result<()> {
        if !self.fixed {
            self.log.set_members(members.0, &members.1)?;
            self.history = vec![members.clone()];
            self.count_voters();
        }
        self.log.reset(last.0, last.1)
    }

    /// Entries up to this one are not needed any more.
    pub fn compact(&mut self, index: u64) -> Result<()> {
        let n = self.history.partition_point(|h| h.0 <= index);
        if n > 1 && !self.fixed {
            let (at, m) = &self.history[n - 1];
            self.log.set_members(*at, m)?;
            self.history.drain(..n - 1);
        }
        self.log.compact(index)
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
        self.voters.all.len() / 2 + 1
    }

    /// Leads only until another one can: because it has no data to answer with, or no longer
    /// takes part.
    fn is_leaving(&self) -> bool {
        self.is_leader()
            && (self.witness
                || !self.votes(self.me) && self.is_settled() && self.is_sure()
                || self.is_unheard() && (0..self.peers.len()).any(|i| self.can_follow(i, self.commit)))
    }

    /// Whether there are nodes that cannot follow this one. While the nodes get a new configuration
    /// one by one, that is so for the one that comes or goes.
    fn is_unheard(&self) -> bool {
        self.deaf.iter().any(|i| self.votes(*i))
    }

    /// Whether another node could lead, which needs to have the log up to an entry.
    fn can_follow(&self, i: Id, has: u64) -> bool {
        let p = &self.peers[i];
        i != self.me
            && self.votes(i)
            && !self.is_witness(i)
            && !self.deaf.contains(&i)
            && p.joined
            && p.matched >= has
    }

    /// A node answered that it does not know this one.
    pub fn unheard(&mut self, by: Id) {
        self.deaf.insert(by);
    }

    fn wait(&mut self, now: u64) {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        self.quiet = now + self.timeout + self.rng % self.timeout;
        // Those with data go first, and those that all others know.
        self.deadline = self.quiet + if self.witness || self.is_unheard() { self.timeout } else { 0 };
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
        self.learners.clear();
        Ok(())
    }

    /// To be called often: starts elections, and ends the rule of a leader nobody listens to.
    pub fn tick(&mut self, now: u64) -> Result<()> {
        if self.is_leader() {
            let alive = |i: &&Id| **i == self.me || now < self.peers[**i].heard + self.timeout;
            if self.voters.all.iter().filter(alive).count() < self.majority() {
                return self.follow(self.term(), None, now);
            }
            return Ok(());
        }
        if now < self.deadline {
            return Ok(());
        }
        self.wait(now);
        self.leader = None;
        let v = self.log.vote();
        // One that left is still needed until all know that it did.
        if !self.votes(self.me) && self.is_settled() || v.left && !v.joined {
            return Ok(());
        }
        (self.doubt, self.confirmed) = (false, false);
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
        let votes = |b: Ballot| self.voters.all.iter().filter(|i| self.peers[**i].ballot == Some(b)).count();
        let (yes, found, abstain) = (votes(Ballot::Yes), votes(Ballot::Found), votes(Ballot::Abstain));
        let all = self.voters.all.len();
        // Every node that remembers something agrees, and those that do not are too few to have
        // been the only ones with an entry that counts.
        let survivors = yes + found + abstain == all && found + abstain < self.majority();
        let clear = yes >= self.majority();
        self.doubt = v.joined && survivors && !clear && !self.fixed && !self.confirmed;
        let enough = v.joined && (clear || survivors && !self.doubt);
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
                self.log.set_vote(Vote {
                    term: v.term + 1,
                    vote: Some(self.me),
                    joined: true,
                    left: false,
                })?;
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
                // The log begins with who takes part, so that nobody has to know it from elsewhere.
                let data = if self.is_blank() && !self.fixed { self.members().1.entry() } else { vec![] };
                self.add(vec![Entry { index: self.start, term: v.term, time: 0, data }])
            }
            _ => Ok(()),
        }
    }

    /// Says who should take part now, as known after `doubt` was there. If that is not what this
    /// node remembers, others may have decided something without it.
    pub fn confirm(&mut self, newest: &Members, now: u64) -> Result<()> {
        if self.doubt && self.members().1.is(newest) {
            self.confirmed = true;
            self.count(now)?;
        }
        Ok(())
    }

    /// Adds an entry, if this is the leader. Returns its index and term.
    pub fn propose(&mut self, time: i64, data: Vec<u8>) -> Result<Option<(u64, u64)>> {
        if !self.is_leader() || self.is_leaving() {
            return Ok(None);
        }
        let (index, term) = (self.log.last().0 + 1, self.term());
        self.add(vec![Entry { index, term, time, data }])?;
        Ok(Some((index, term)))
    }

    /// Changes who takes part. That is only safe for one node at a time, and only after the last
    /// change is decided. Returns whether it began.
    pub fn change(&mut self, time: i64, to: &Members) -> Result<bool> {
        if self.fixed || !self.is_sure() || self.is_leaving() || !self.is_settled() || to.data.is_empty() {
            return Ok(false);
        }
        let old = &self.members().1;
        let role = |m: &Members, n: &String| (m.data.contains(n), m.witness.contains(n));
        let names = || old.data.iter().chain(&old.witness);
        let more = to.data.iter().chain(&to.witness).filter(|n| !names().any(|o| o == *n));
        let changed = names().filter(|n| role(old, n) != role(to, n)).chain(more).count();
        let swapped = names().any(|n| to.has(n) && role(old, n) != role(to, n));
        if changed != 1 || swapped {
            return Ok(false);
        }
        self.propose(time, to.entry()).map(|p| p.is_some())
    }

    /// Goes a step towards other members, if this is the leader. To be called often.
    pub fn aim(&mut self, to: &Members, time: i64, now: u64) -> Result<()> {
        if self.fixed || !self.is_leader() {
            return Ok(());
        }
        let old = Members { version: to.version, ..self.members().1.clone() };
        let before = std::mem::take(&mut self.learners);
        for (l, witness) in [(&to.data, false), (&to.witness, true)] {
            for n in l.iter().filter(|n| !old.has(n)) {
                let l = (self.id(n), witness);
                if !before.contains(&l) {
                    // It may have been here before, and have begun anew since.
                    self.peers[l.0] = Peer { next: self.log.last().0 + 1, ..Peer::default() };
                }
                self.learners.push(l);
            }
        }
        if !self.is_settled() || !self.is_sure() {
            return Ok(());
        }
        let there = |r: &Self, i: Id| {
            let p = &r.peers[i];
            i == r.me || p.joined && p.matched + 64 >= r.commit && now < p.heard + r.timeout
        };
        if !self.learners.is_empty() {
            let ready = self.learners.iter().find(|l| there(self, l.0)).copied();
            if let Some((id, witness)) = ready {
                let mut next = old;
                let l = if witness { &mut next.witness } else { &mut next.data };
                l.push(self.names[id].clone());
                self.change(time, &next)?;
            }
            return Ok(());
        }
        // All the new ones are in, so the others can go. This node goes last.
        let me = self.names[self.me].clone();
        let mut gone: Vec<&String> = old.data.iter().filter(|n| !to.data.contains(n)).collect();
        gone.extend(old.witness.iter().filter(|n| !to.witness.contains(n)));
        gone.sort_by_key(|n| **n == me);
        let Some(gone) = gone.first().map(|n| n.to_string()) else {
            if self.members().1.version != to.version {
                self.propose(time, old.entry())?;
            }
            return Ok(());
        };
        let mut next = old;
        next.data.retain(|n| *n != gone);
        next.witness.retain(|n| *n != gone);
        let mut stay: Vec<Id> = Vec::new();
        for n in next.data.iter().chain(&next.witness) {
            stay.push(self.id(n));
        }
        let whole = stay[..next.data.len()].iter().any(|i| there(self, *i) && self.has(*i) >= self.commit);
        if whole && stay.iter().filter(|i| there(self, **i)).count() > stay.len() / 2 {
            self.change(time, &next)?;
        }
        Ok(())
    }

    /// Another node should lead, because this one cannot write.
    pub fn resign(&mut self, now: u64) -> Result<()> {
        self.follow(self.term(), None, now)
    }

    /// Some node that is there needs more than what is left of the log.
    pub fn is_missed(&self, now: u64) -> bool {
        let base = self.log.base().0;
        let there = |p: &Peer| now < p.heard + 30 * self.timeout;
        let short = |(i, p): (Id, &Peer)| self.wants_data(i) && p.next <= base && there(p);
        self.is_leader() && self.peers.iter().enumerate().any(short)
    }

    /// Whether a node gets entries from this leader, to carry them out.
    fn wants_data(&self, i: Id) -> bool {
        i != self.me && !self.is_witness(i) && (self.votes(i) || self.learners.iter().any(|l| l.0 == i))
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
        let mut l: Vec<u64> = self.voters.all.iter().map(|i| self.has(*i)).collect();
        l.sort_unstable_by(|a, b| b.cmp(a));
        let n = l[self.majority() - 1];
        // Entries of earlier leaders only count together with one of our own.
        if n > self.commit && self.log.term(n) == Some(self.term()) {
            self.commit = n;
        }
    }

    fn has(&self, i: Id) -> u64 {
        if i == self.me {
            self.synced
        } else {
            self.peers[i].matched
        }
    }

    /// Up to where all nodes with data have the log, as far as this leader knows.
    fn everywhere(&self) -> u64 {
        let data = self.voters.all.iter().filter(|i| !self.voters.witness.contains(i));
        data.map(|i| self.has(*i)).min().unwrap_or(0)
    }

    /// The next message for a node, `None` if there is nothing to say.
    pub fn message(&mut self, to: Id, now: u64) -> Result<Option<Msg>> {
        let v = self.log.vote();
        let last = self.log.last();
        match self.role {
            Role::Follower => return Ok(None),
            _ if !self.votes(to) && !self.learners.iter().any(|l| l.0 == to) => return Ok(None),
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
        if self.is_leaving() && self.can_follow(to, last.0) {
            self.follow(v.term, None, now)?;
            return Ok(Some(Msg::Go { term: v.term }));
        }
        if p.next <= self.log.base().0 {
            let offer = if self.is_witness(to) {
                // It should have what some node with data may still need.
                let end = self.everywhere().min(self.commit).max(self.log.base().0);
                Some(((end, self.log.term(end).unwrap_or(0)), String::new()))
            } else {
                self.offer.clone()
            };
            let Some((last, name)) = offer.filter(|_| due) else {
                // Until the state can be copied, it should at least know that there is a leader.
                return Ok(due.then(|| self.append(to, last, vec![], now)));
            };
            self.peers[to].sent = now;
            let members = self.members_at(last.0);
            return Ok(Some(Msg::Snapshot { term: v.term, last, name, members }));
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
        let witness = self.is_witness(to);
        let p = &mut self.peers[to];
        (p.sent, p.told) = (now, commit);
        Msg::Append { term, prev, commit, sure, witness, entries }
    }

    fn appended(&self, term: u64, ok: bool, index: u64) -> Reply {
        Reply::Append { term, ok, index, witness: self.witness, joined: self.log.vote().joined }
    }

    /// Takes a message. The answer must not leave before `sync`.
    pub fn handle(&mut self, from: Id, m: Msg, now: u64) -> Result<Reply> {
        match m {
            Msg::Vote { term, pre, last, first } => {
                let ballot = self.vote(from, term, pre, last, first, now)?;
                let term = if ballot != Ballot::No { term } else { self.term() };
                Ok(Reply::Vote { term, pre, ballot })
            }
            Msg::Append { term, prev, commit, sure, witness, entries } => {
                if term < self.term() {
                    return Ok(self.appended(self.term(), false, 0));
                }
                self.follow(term, Some(from), now)?;
                if witness != self.witness {
                    // One of the two does not know yet what this node is.
                    return Ok(Reply::Busy { term });
                }
                let (ok, index) = self.store(prev, commit, sure, entries)?;
                Ok(self.appended(term, ok, index))
            }
            Msg::Snapshot { term, last, name, members } => {
                if term < self.term() {
                    return Ok(Reply::Busy { term: self.term() });
                }
                self.follow(term, Some(from), now)?;
                if name.is_empty() != self.witness {
                    return Ok(Reply::Busy { term });
                }
                if self.commit >= last.0 {
                    return Ok(self.appended(term, true, self.commit));
                }
                if name.is_empty() {
                    if self.log.term(last.0) != Some(last.1) {
                        self.jump(last, &members)?;
                    }
                    self.commit = last.0;
                    return Ok(self.appended(term, true, last.0));
                }
                self.copy = Some(Copy { from, last, name, members });
                Ok(Reply::Busy { term })
            }
            Msg::Go { term } => {
                if term == self.term() && !self.is_leader() && !self.witness {
                    self.leader = None;
                    (self.quiet, self.deadline) = (now, now);
                }
                Ok(Reply::Busy { term: self.term() })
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
        let content = self.leader.is_some() && (self.is_leader() || now < self.quiet);
        if content || term < v.term || (pre && term == v.term) {
            return Ok(Ballot::No);
        }
        let mine = self.log.last();
        let complete = (last.1, last.0) >= (mine.1, mine.0);
        if !complete && self.witness && self.votes(self.me) {
            // Only this node can bring the other one up to date.
            self.deadline = self.deadline.min(now + self.timeout / 4);
        }
        if !v.joined {
            if first && self.data > 0 || v.left {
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
        self.log.set_vote(Vote { term, vote: Some(from), joined: true, left: false })?;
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
                self.take_back(e.index)?;
                self.synced = self.synced.min(e.index - 1);
            }
            self.add(entries)?;
        }
        self.commit = self.commit.max(commit.min(end));
        let v = self.log.vote();
        if !v.joined && sure && end >= commit {
            // Must not be true before the entries are safe.
            self.log.sync()?;
            self.log.set_vote(Vote { joined: true, left: false, ..v })?;
        }
        Ok((true, end))
    }

    /// Takes the answer to a message, `None` if there was none.
    pub fn reply(&mut self, from: Id, r: Option<Reply>, now: u64) -> Result<()> {
        let Some(r) = r else { return Ok(()) };
        self.deaf.remove(&from);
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
            Reply::Append { ok, index, witness, joined, .. } if self.is_leader() && term == self.term() => {
                if witness != self.is_witness(from) {
                    // From before it became something else.
                    return Ok(());
                }
                let (begin, end) = (self.log.base().0 + 1, self.log.last().0 + 1);
                let p = &mut self.peers[from];
                (p.heard, p.answered, p.joined) = (now, true, joined);
                if ok {
                    p.matched = p.matched.max(index);
                    p.next = p.matched + 1;
                    self.advance();
                } else {
                    p.next = if self.witness && p.next < begin && index >= begin {
                        // It has no state to offer, so all it can do is to try again.
                        index.min(end)
                    } else {
                        // Before all of the state is copied: maybe the log is just enough.
                        let next = if p.next > begin { index.max(begin) } else { index };
                        next.min(p.next.saturating_sub(1)).max(1)
                    };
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
    pub fn copied(&mut self, last: (u64, u64), members: &(u64, Members)) -> Result<()> {
        self.copy = None;
        if last.0 > self.commit {
            if self.log.term(last.0) != Some(last.1) {
                self.jump(last, members)?;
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
        members: Option<(u64, Members)>,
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
        fn members(&self) -> Option<(u64, Members)> {
            self.members.clone()
        }
        fn set_members(&mut self, index: u64, m: &Members) -> Result<()> {
            self.members = Some((index, m.clone()));
            Ok(())
        }
        fn changes(&self) -> Vec<(u64, Members)> {
            self.list.iter().filter_map(|e| Some((e.index, Members::parse(&e.data)?))).collect()
        }
        fn compact(&mut self, to: u64) -> Result<()> {
            if to > self.base.0 {
                let term = self.term(to).unwrap();
                self.list.drain(..(to - self.base.0) as usize);
                self.base = (to, term);
                self.disk.0 = self.base;
                self.disk.1.retain(|e| e.index > to);
            }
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
        /// The receiver is not in the configuration of the sender.
        Unknown(u64),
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
        names: Vec<String>,
        /// How many of the nodes are in the configuration of each node.
        known: Vec<usize>,
        /// Who took part first and who shall, if that can change.
        first: Option<Members>,
        target: Members,
    }

    impl World {
        fn new(n: usize, seed: u64) -> World {
            World::with(n, seed, None)
        }

        fn with(n: usize, seed: u64, first: Option<Members>) -> World {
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
                names: (0..n).map(|i| i.to_string()).collect(),
                known: vec![n; n],
                target: first.clone().unwrap_or_default(),
                first,
            };
            for i in 0..n {
                let (names, seed) = (w.names.clone(), w.chance(u64::MAX));
                let mut raft = Raft::new(i, &names, w.first.clone(), Mem::default(), 300, seed, 0);
                raft.witness = w.target.witness.contains(&names[i]);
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

        fn leader(&self) -> Option<&Raft<Mem>> {
            let l = self.nodes.iter().filter(|n| n.up && n.raft.is_sure()).map(|n| &n.raft);
            l.max_by_key(|r| r.term())
        }

        /// Who should be in the group, at random.
        fn retarget(&mut self) {
            let n = self.nodes.len();
            let mut l = self.names.clone();
            for i in 0..n {
                let j = i + self.chance((n - i) as u64) as usize;
                l.swap(i, j);
            }
            let data = 1 + self.chance(3) as usize;
            let witness = l.split_off(data.min(n)).into_iter().take(self.chance(2) as usize).collect();
            let version = self.target.version + 1;
            self.target = Members { data: l, witness, version };
        }

        /// Nodes that left, or that get another role, begin anew.
        fn retire(&mut self) {
            let Some((_, m)) = self.leader().filter(|r| r.is_settled()).map(|r| r.members().clone()) else {
                return;
            };
            for i in 0..self.nodes.len() {
                let (r, name) = (&self.nodes[i].raft, &self.names[i]);
                let witness = self.target.witness.contains(name);
                let used = r.log.last().0 > 0 || r.log.vote.joined;
                if !m.has(name) && (witness != r.witness || used && !self.target.has(name)) {
                    let vote = r.log.vote.leave();
                    self.nodes[i].raft.witness = witness;
                    self.wipe(i, vote);
                }
            }
        }

        fn wipe(&mut self, i: Id, vote: Vote) {
            self.crash(i);
            self.nodes[i].raft.log = Mem { vote, ..Mem::default() };
            self.nodes[i].safe.clear();
            self.mail.retain(|m| m.1 != i && m.2 != i);
            self.open.retain(|k, _| k.0 != i && k.1 != i);
            self.start(i);
        }

        /// Whether only two nodes take part at some point on the way. None of them may lose its disk
        /// then.
        fn is_narrow(&self, m: &Members) -> bool {
            let t = &self.target;
            let other = |a: &[String], b: &[String]| a.iter().filter(|n| b.contains(n)).count();
            let swapped = other(&m.data, &t.witness) + other(&m.witness, &t.data);
            let count = |m: &Members| m.data.len() + m.witness.len();
            count(m).min(count(t) - swapped) < 3
        }

        /// Whether nothing is lost without the disk of this node, if all goes as it should.
        fn is_spare(&self, i: Id) -> bool {
            let whole = |x: Id| {
                let r = &self.nodes[x].raft;
                r.log.vote.joined && r.log.last().1 > 0
            };
            if self.first.is_none() {
                return (0..self.nodes.len()).filter(|o| *o != i).all(whole);
            }
            let Some(l) = self.leader().filter(|l| l.is_settled()) else { return false };
            let m = &l.members().1;
            if self.is_narrow(m) && !m.is(&self.target) {
                return false;
            }
            let id = |n: &String| self.names.iter().position(|x| x == n).unwrap();
            let base = m.witness.iter().map(|w| self.nodes[id(w)].raft.log.base.0).max().unwrap_or(0);
            let others = || m.data.iter().map(id).filter(|o| *o != i);
            others().count() > 0
                && others().all(|o| whole(o) && self.nodes[o].raft.commit >= base)
                && m.witness.iter().map(id).all(|o| o == i || whole(o))
        }

        /// What the thread around `Raft` does after something happened.
        fn work(&mut self, i: Id) {
            let n = self.known[i];
            if !self.nodes[i].up {
                return;
            }
            let x = &mut self.nodes[i];
            if self.first.is_some() {
                x.raft.aim(&self.target, 1, self.now).unwrap();
                x.raft.confirm(&self.target, self.now).unwrap();
            }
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
                    x.raft.copied(c.last, &c.members).unwrap();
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
                    Mail::Ask(_, tag) if from >= self.known[to] => self.send(to, from, || Mail::Unknown(tag)),
                    Mail::Unknown(tag) => {
                        if self.open.get(&(to, from)).is_some_and(|o| o.0 == tag) {
                            self.open.remove(&(to, from));
                            self.nodes[to].raft.unheard(from);
                        }
                    }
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
            let (seed, now) = (self.chance(u64::MAX), self.now);
            // Once there is something, a node without a memory waits until it is told.
            let first =
                self.first.clone().map(|f| if self.truth.is_empty() { f } else { Members::default() });
            let x = &mut self.nodes[i];
            let (data, witness) = (x.raft.data, x.raft.witness);
            x.raft = Raft::new(i, &self.names[..self.known[i]], first, x.raft.log.clone(), 300, seed, now);
            (x.raft.data, x.raft.witness) = (data, witness);
            x.state = x.safe.clone();
            x.up = true;
        }

        /// Keeps the state and drops entries that are in it.
        fn compact(&mut self, i: Id) {
            let x = &self.nodes[i];
            let Some(mut at) = x.state.last().map(|s| s.0) else { return };
            if x.raft.witness {
                // The real one keeps a lot, so that it can bring others up to date.
                let data = &x.raft.members().1.data;
                let there = self.nodes.iter().filter(|n| data.contains(&self.names[n.raft.me]));
                at = there.map(|n| n.raft.commit).min().unwrap_or(0).min(at);
            }
            let x = &mut self.nodes[i];
            x.safe = x.state.clone();
            x.raft.compact(at).unwrap();
            if x.raft.is_leader() && !x.raft.witness {
                let last = x.raft.log.base();
                let name = format!("{i}-{at}");
                x.raft.offer = Some((last, name.clone()));
                self.states.insert(name, x.state.clone());
            }
        }

        fn show(&self) -> Vec<String> {
            let show = |n: &Node| {
                let (l, m) = (&n.raft.log, n.raft.members());
                let role = (n.raft.role, n.raft.leader);
                format!("{role:?} {:?} {:?} {:?} commit {} {m:?}", l.vote, l.base, l.last(), n.raft.commit)
            };
            self.nodes.iter().map(show).collect()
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
            let all: Vec<String> = self.names.clone();
            for round in 0..6000 {
                if round % 50 == 0 {
                    if let Some(l) = self.nodes.iter().position(|n| n.raft.is_leader()) {
                        self.compact(l);
                        if let Some(p) = self.nodes[l].raft.propose(1, vec![1]).unwrap() {
                            last = p.0;
                        }
                    }
                }
                self.step();
                self.retire();
                let there = self.first.is_none()
                    || self.leader().is_some_and(|r| r.members().1.is(&self.target) && r.is_settled());
                let part = |n: &&Node| self.first.is_none() || self.target.has(&all[n.raft.me]);
                let done =
                    self.nodes.iter().filter(part).all(|n| n.raft.commit >= last && n.raft.log.vote.joined);
                if last > 0 && round % 50 == 49 && done && there {
                    break;
                }
            }
            assert!(last > 0, "no leader: {:#?}", self.show());
            for (i, n) in self.nodes.iter().enumerate() {
                if self.first.is_some() && !self.target.has(&all[i]) {
                    continue;
                }
                let (at, to) = (n.raft.commit, &self.target);
                assert!(at >= last, "node {i} stays behind: {at} of {last}, {to:?} {:#?}", self.show());
                assert!(n.raft.log.vote.joined);
                if self.target.witness.contains(&all[i]) {
                    continue;
                }
                let state: HashMap<u64, &Vec<u8>> = n.state.iter().map(|(i, d)| (*i, d)).collect();
                for (at, d) in &self.acked {
                    assert_eq!(state.get(at), Some(&d), "node {i} lost {at}");
                }
            }
        }
    }

    fn run(n: usize, seed: u64, wipes: bool, first: Option<Members>) -> usize {
        struct Say(usize, u64);
        impl Drop for Say {
            fn drop(&mut self) {
                if std::thread::panicking() {
                    eprintln!("this was seed {} with {} nodes", self.1, self.0);
                }
            }
        }
        let _say = Say(n, seed);
        let moves = first.is_some();
        let mut w = World::with(n, seed, first);
        w.loss = w.chance(20);
        let mut wiped = None;
        for _ in 0..3000 {
            w.step();
            if w.chance(4) == 0 {
                w.propose();
            }
            let i = w.chance(n as u64) as usize;
            if moves {
                w.retire();
                let old = w.target.clone();
                if w.chance(400) == 0 {
                    w.retarget();
                }
                // Not down to two nodes while one of them has lost its disk.
                let whole = |x: Id| w.nodes[x].raft.log.vote.joined;
                let wide = |r: &Raft<Mem>| !w.is_narrow(&r.members().1);
                if !wiped.is_none_or(whole) && !w.leader().is_some_and(wide) {
                    w.target = old;
                }
            }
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
                    let whole =
                        |x: Id| w.nodes[x].raft.log.vote.joined || moves && !w.target.has(&w.names[x]);
                    if w.is_spare(i) && wiped.is_none_or(whole) {
                        // A node that is not in it any more may not lose that as well.
                        let vote = w.nodes[i].raft.log.vote;
                        w.wipe(i, if vote.left { vote } else { Vote::default() });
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
                    let one = |i: u64| run([1, 2, 3, 3, 5][i as usize % 5], i + 1, i % 2 == 0, None);
                    (t..seeds).step_by(threads as usize).map(one).sum::<usize>()
                }
            };
            let l: Vec<_> = (0..threads).map(|t| s.spawn(part(t))).collect();
            l.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert!(acked as u64 > seeds * 50, "only {acked} writes in {seeds} runs");
    }

    #[test]
    fn nodes_come_and_go() {
        let seeds = std::env::var("RAFT_SEEDS").map_or(200, |s| s.parse().unwrap());
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
        let acked: usize = std::thread::scope(|s| {
            let part = |t| {
                move || {
                    let one = |i: u64| {
                        let names = |r: std::ops::Range<usize>| r.map(|n| n.to_string()).collect::<Vec<_>>();
                        let (data, witness) = [(1, 0), (2, 1), (3, 0), (2, 0), (2, 1)][i as usize % 5];
                        let first = Members {
                            data: names(0..data),
                            witness: names(data..data + witness),
                            version: 1,
                        };
                        run(3 + i as usize % 3, i + 1, i % 2 == 0, Some(first))
                    };
                    let from = std::env::var("RAFT_FROM").map_or(0, |s| s.parse().unwrap());
                    (from + t..from + seeds).step_by(threads as usize).map(one).sum::<usize>()
                }
            };
            let l: Vec<_> = (0..threads).map(|t| s.spawn(part(t))).collect();
            l.into_iter().map(|t| t.join().unwrap()).sum()
        });
        assert!(acked as u64 > seeds * 25, "only {acked} writes in {seeds} runs");
    }

    #[test]
    fn two_copies_and_a_witness_survive_one() {
        // Late messages can cost a leader its office, so this waits for one that is not a witness.
        let lead = |w: &mut World, what: &str| {
            for _ in 0..2000 {
                w.step();
                let l = w.nodes.iter().position(|n| n.up && n.raft.is_sure() && !n.raft.witness);
                if let Some(l) = l {
                    return l;
                }
            }
            panic!("{what}: {:#?}", w.show());
        };
        for seed in 1..200 {
            let first = Members { data: vec!["0".into(), "1".into()], witness: vec!["2".into()], version: 1 };
            let mut w = World::with(3, seed, Some(first));
            for lost in 0..3 {
                let l = lead(&mut w, "all are there");
                assert!(w.nodes[l].raft.propose(1, vec![6]).unwrap().is_some());
                (0..w.chance(60)).for_each(|_| w.step());
                w.crash(lost);
                (0..100).for_each(|_| w.step());
                let l = lead(&mut w, &format!("seed {seed}, without {lost}"));
                assert!(w.nodes[l].raft.propose(1, vec![7]).unwrap().is_some());
                (0..w.chance(60)).for_each(|_| w.step());
                w.start(lost);
                (0..200).for_each(|_| w.step());
            }
            w.settle();
        }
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

    /// One node after the other gets a new configuration, in which one more or one less takes part.
    /// The next one only waits for the last one to be there.
    #[test]
    fn configurations_change_one_by_one() {
        let run = |seed: u64| {
            let grows = seed % 2 == 0;
            let mut w = World::new(4, seed);
            w.loss = if seed % 3 == 0 { 10 } else { 0 };
            if grows {
                w.known = vec![3, 3, 3, 4];
                (0..3).for_each(|i| {
                    w.crash(i);
                    w.start(i);
                });
                w.crash(3);
            }
            // When the new node starts.
            let begin = w.chance(4) as usize;
            let there = |w: &mut World, i: Id, what: &str| {
                let mut last = None;
                for round in 0..4000 {
                    w.step();
                    if round % 7 == 0 {
                        w.propose();
                    }
                    let commit = w.nodes[i].raft.commit;
                    let goal = *last.get_or_insert(w.acked.last().map_or(1, |a| a.0) + 5);
                    if commit >= goal && w.nodes[i].raft.leader.is_some() {
                        return;
                    }
                }
                panic!("seed {seed}, {what} {i}: {:?} {:#?}", w.known, w.show());
            };
            (0..3).for_each(|i| there(&mut w, i, "at first"));
            for i in 0..3 {
                if grows && begin == i {
                    w.start(3);
                }
                (0..w.chance(100)).for_each(|_| w.step());
                w.crash(i);
                (0..w.chance(200)).for_each(|_| w.step());
                w.known[i] = if grows { 4 } else { 3 };
                w.start(i);
                there(&mut w, i, "with its new configuration");
            }
            if !grows {
                w.crash(3);
            } else if begin == 3 {
                w.start(3);
            }
            w.loss = 0;
            let n = if grows { 4 } else { 3 };
            (0..n).for_each(|i| there(&mut w, i, "in the end"));
            let end = w.acked.last().unwrap().0;
            for _ in 0..200 {
                w.step();
            }
            for (i, x) in w.nodes[..n].iter().enumerate() {
                let state: HashMap<u64, &Vec<u8>> = x.state.iter().map(|(i, d)| (*i, d)).collect();
                for (at, d) in w.acked.iter().filter(|a| a.0 <= end) {
                    assert_eq!(state.get(at), Some(&d), "seed {seed}: node {i} lost {at}");
                }
            }
        };
        let seeds = std::env::var("RAFT_SEEDS").map_or(300, |s| s.parse().unwrap());
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
        std::thread::scope(|s| {
            for t in 0..threads {
                s.spawn(move || (1 + t..=seeds).step_by(threads as usize).for_each(run));
            }
        });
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
