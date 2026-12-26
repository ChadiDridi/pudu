//! The threads that decide on the order of entries, and that talk to the other nodes.

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};

use super::*;

impl Cluster {
    pub(super) fn drive(self: Arc<Self>, raft: Raft<DiskLog>, inbox: Receiver<Event>) {
        if let Err(e) = self.decide(raft, inbox) {
            self.fail(format!("{e:#}"));
        }
        self.leading.store(0, Relaxed);
    }

    fn decide(self: &Arc<Self>, mut raft: Raft<DiskLog>, inbox: Receiver<Event>) -> Result<()> {
        let n = self.names.len();
        // Threads that send messages, for those nodes that got any.
        let mut peers: Vec<Option<Sender<Msg>>> = (0..n).map(|_| None).collect();
        let pause = Duration::from_millis((self.cfg.timeout_ms / 16).clamp(5, 100));
        // Whether a message to a node is still without an answer.
        let mut busy = vec![false; n];
        // The state that others can copy.
        let mut shown: Option<String> = None;
        let (mut copying, mut warned, mut compacted) = (false, false, 0);
        // When a copy for others was asked for, and whether it is being made.
        let (mut making, mut made) = (false, 0);
        // When the plan was read because of a doubt.
        let mut asked = 0;
        loop {
            let first = inbox.recv_timeout(pause).ok();
            {
                let s = self.shared.lock();
                if s.stop || s.broken.is_some() {
                    return Ok(());
                }
            }
            let mut answers = Vec::new();
            for e in first.into_iter().chain(inbox.try_iter().take(1000)) {
                let now = self.now();
                match e {
                    Event::Msg { from, msg, answer } => {
                        if raft.data > 0 && !raft.log.vote().joined && !matches!(msg, Msg::Vote { .. }) {
                            if !std::mem::replace(&mut warned, true) {
                                eprintln!(
                                    "error: cluster: the others began without this node, which has data of its \
                                     own. To join them, stop it and delete or move away {}",
                                    self.data.display()
                                );
                            }
                            let _ = answer.send(None);
                            continue;
                        }
                        let r = raft.handle(from, msg, now)?;
                        answers.push((answer, r));
                    }
                    Event::Reply { from, reply, fresh, known } => {
                        busy[from] &= !fresh;
                        if !known {
                            raft.unheard(from);
                        }
                        raft.reply(from, reply, now)?;
                    }
                    Event::Propose { data, waiter } => {
                        match raft.propose(crate::dates::now_ms(), data)? {
                            Some((index, term)) => {
                                // An older one at this place was cut off with the log.
                                let old = self.shared.lock().waiting.insert(index, (term, waiter));
                                if let Some((_, w)) = old {
                                    w(Err(Refusal::NotLeader));
                                }
                            }
                            None => waiter(Err(Refusal::NotLeader)),
                        }
                    }
                    Event::Offer { index, name } => {
                        making = false;
                        match (raft.log.term(index), name) {
                            (Some(term), Some(name)) if raft.is_leader() => {
                                raft.offer = Some(((index, term), name.clone()));
                                shown = Some(name);
                            }
                            (_, Some(name)) => self.discard(&name),
                            _ => {}
                        }
                    }
                    Event::Confirm(m) => raft.confirm(&m, now)?,
                    Event::Copied { last, members } => {
                        raft.copied(last, &members)?;
                        std::fs::remove_dir_all(incoming(&self.data))?;
                        copying = false;
                        eprintln!("{}: the copy is in place", self.title());
                    }
                    Event::CopyFailed => copying = false,
                }
            }
            let now = self.now();
            raft.tick(now)?;
            let target = self.target.lock().clone();
            if let Some(t) = target {
                raft.aim(&t, crate::dates::now_ms(), now)?;
            }
            if raft.doubt && now >= asked {
                asked = now + self.cfg.timeout_ms;
                self.ask_plan();
            }
            for (i, p) in peers.iter_mut().enumerate() {
                if i != self.me && !busy[i] {
                    if let Some(m) = raft.message(i, now)? {
                        let to = match p {
                            Some(p) => p,
                            None => p.insert(self.line_to(i)?),
                        };
                        busy[i] = to.send(m).is_ok();
                    }
                }
            }
            raft.sync()?;
            answers.into_iter().for_each(|(a, r)| drop(a.send(Some(r))));
            if let Some(c) = raft.copy.take() {
                if !std::mem::replace(&mut copying, true) {
                    self.begin_copy(c);
                }
            }
            let missed = raft.is_missed(now);
            if !missed {
                raft.offer = None;
            }
            if raft.offer.is_none() {
                if let Some(name) = shown.take() {
                    self.discard(&name);
                }
            }
            // What is carried out was decided, so it can be copied even before this leader is sure.
            // The first others need just that.
            let wanted = missed && raft.offer.is_none() && !making && now >= made;
            if wanted {
                (making, made) = (true, now + 10_000);
            }
            let checkpoint = {
                let mut s = self.shared.lock();
                let new = (raft.leader, raft.is_sure(), raft.log.last().0, raft.commit, raft.term());
                let changed = new != (s.leader, s.sure, s.last, s.commit, s.term) || wanted;
                if raft.leader != s.leader {
                    match raft.leader {
                        Some(l) => {
                            let name = self.names.get(l).map_or("another node", |n| n);
                            eprintln!("{}: {name} leads", self.title());
                        }
                        None => eprintln!("{}: no leader", self.title()),
                    }
                }
                if raft.is_sure() && !s.sure {
                    s.floor = raft.commit;
                }
                (s.leader, s.sure, s.last, s.commit, s.term) = new;
                s.last_term = raft.log.last().1;
                s.wanted |= wanted;
                s.copying = copying;
                (0..n).for_each(|i| s.progress[i] = raft.progress(i));
                if s.members.0 != raft.members().1 {
                    s.members.0 = raft.members().1.clone();
                }
                s.members.1 = raft.is_settled();
                if raft.witness {
                    // There is nothing to carry out.
                    (s.applied, s.checkpoint) = (raft.commit, raft.commit);
                }
                if changed {
                    self.changed.notify_all();
                }
                s.checkpoint
            };
            self.leading.store(if raft.is_leader() { now.max(1) } else { 0 }, Relaxed);
            let keep_from = raft.offer.as_ref().map_or(u64::MAX, |o| o.0 .0);
            // While a copy is made, it is not known yet which entries come after it.
            if !making {
                let to = checkpoint.min(keep_from).min(raft.commit);
                if to > compacted {
                    raft.compact(to)?;
                    compacted = to;
                }
            }
        }
    }

    /// Deletes a copy that nobody needs any more.
    pub(super) fn discard(&self, name: &str) {
        let _ = std::fs::remove_dir_all(self.dir.join(name));
    }

    /// Finds out who should take part, because what this node remembers may be old.
    fn ask_plan(&self) {
        let events = self.events.clone();
        let (group, hub) = (self.group, self.hub.clone());
        let ask = move || {
            let plan = hub.upgrade().filter(|h| h.is_up_to_date()).and_then(|h| h.shards()?.plan());
            if let Some(g) = plan.as_ref().and_then(|p| p.groups.get(&group)) {
                let _ = events.send(Event::Confirm(g.target.clone()));
            }
        };
        let _ = std::thread::Builder::new().name("confirm".into()).spawn(ask);
    }

    /// Begins to send messages to a node.
    fn line_to(self: &Arc<Self>, to: Id) -> Result<Sender<Msg>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let me = self.clone();
        let name = format!("to-{}", self.names[to]);
        let t = std::thread::Builder::new().name(name).spawn(move || me.send_to(to, rx))?;
        self.senders.lock().push(t);
        Ok(tx)
    }

    /// Carries messages to one node, one at a time.
    pub(super) fn send_to(self: Arc<Self>, to: Id, box_: Receiver<Msg>) {
        let pause = Duration::from_millis(self.cfg.timeout_ms / 4);
        let mut last: Option<Msg> = None;
        loop {
            let (msg, fresh) = match box_.recv_timeout(pause) {
                Ok(m) => {
                    last = Some(match &m {
                        Msg::Append { term, prev, commit, sure, witness, .. } => Msg::Append {
                            term: *term,
                            prev: *prev,
                            commit: *commit,
                            sure: *sure,
                            witness: *witness,
                            entries: vec![],
                        },
                        m => m.clone(),
                    });
                    (m, true)
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {
                    // A slow disk holds up the driver of this leader. That is no reason to elect
                    // another one, unless it takes too long.
                    let round = self.leading.load(Relaxed);
                    let held = round > 0
                        && self.now() < round + 10_000
                        && self.now() > round + self.cfg.timeout_ms / 4;
                    match last.clone().filter(|m| held && !matches!(m, Msg::Vote { .. })) {
                        Some(m) => (m, false),
                        None => continue,
                    }
                }
            };
            let mut known = true;
            let reply = match self.post(&self.lines.quick, to, "raft", &[], &msg.encode()) {
                Ok(a) if a.status == 200 => {
                    self.say(to, "");
                    Reply::decode(&a.body).ok()
                }
                // It does not know yet that it is in this group.
                Ok(a) if a.status == 404 && self.group > 0 => None,
                Ok(a) => {
                    known = a.status != http::UNKNOWN;
                    self.say(to, &String::from_utf8_lossy(&a.body));
                    None
                }
                Err(e) => {
                    self.say(to, if never_sent(&e) { "cannot be reached" } else { "does not answer" });
                    None
                }
            };
            if reply.is_none() {
                std::thread::sleep(pause.min(Duration::from_millis(500)));
            }
            if self.events.send(Event::Reply { from: to, reply, fresh, known }).is_err() {
                return;
            }
        }
    }
}
