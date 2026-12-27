//! What is left to do when too many nodes of a group are gone for good.
//!
//! The rest of a group cannot know what the lost ones decided without it, so it never goes on by
//! itself. If somebody says that it should, another group takes its place, with a number of its own:
//! a node that comes back after all, with something of the old group, cannot get in its way. One
//! node begins the new group with what it has of the old one, and the others copy that.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::plan::Group;
use super::{Shards, ROLE};
use crate::cluster::log::DiskLog;
use crate::cluster::raft::{Entry, Log, Vote};
use crate::cluster::wire::Change;
use crate::error::EsError;

/// How long a node may take to say what it has.
const PATIENCE: Duration = Duration::from_secs(10);

fn refuse(status: u16, why: String) -> anyhow::Error {
    let kind = if status == 503 { "unavailable_shards_exception" } else { "illegal_argument_exception" };
    EsError::new(status, kind, why).into()
}

impl Shards {
    /// Lets another group go on with the most that any node still has of a group. `without` are the nodes that
    /// will not come back: whatever they have is given up.
    pub fn restart(&self, g: u32, without: &[&str]) -> Result<Value> {
        let hub = self.hub.upgrade().context("stopping")?;
        if let Some(n) = without.iter().find(|n| !self.cfg.nodes.contains_key(**n)) {
            return Err(refuse(400, format!("there is no node [{n}]")));
        }
        // Maybe there is just an election, or a node that has not begun with all of its groups.
        let begin = Instant::now();
        let least = Duration::from_millis((4 * self.cfg.timeout_ms).max(2000));
        let (plan, all) = loop {
            hub.fresh();
            let plan = self.plan().unwrap_or_default();
            let Some(group) = plan.groups.get(&g) else {
                return Err(refuse(404, format!("there is no group {g}")));
            };
            let all = self.everywhere(&hub);
            if all.iter().any(|(_, a)| a[g.to_string()]["leads"] == true) {
                return Err(refuse(400, format!("group {g} has a leader, so it needs no help")));
            }
            // Those that may have more than all others, if one could only ask them.
            let silent = |(n, a): &&(String, Value)| {
                let knows = |g: &u32| a.get(g.to_string()).is_some();
                let has = !group.target.data.contains(n) || group.was.iter().chain([&g]).any(knows);
                !without.contains(&n.as_str()) && !(a.is_object() && has)
            };
            let silent: Vec<&str> = all.iter().filter(silent).map(|(n, _)| n.as_str()).collect();
            let time = begin.elapsed();
            if silent.is_empty() && time > least {
                break (plan, all);
            }
            if time > least.max(PATIENCE) {
                let l = silent.join(",");
                let why = format!(
                    "no answer about group {g} from [{l}], which may have the newest of its data. Wait until they \
                     are there, or add &without={l} if they will not come back"
                );
                return Err(refuse(503, why));
            }
            std::thread::sleep(Duration::from_millis(200));
        };
        let group = &plan.groups[&g];
        let number = |v: &Value| v.as_u64().unwrap_or(0);
        // Whoever has the last entry of the latest leader has everything that is left.
        let has = all.iter().flat_map(|(n, a)| {
            group.was.iter().chain([&g]).filter_map(move |g| {
                let a = a.get(g.to_string()).filter(|a| a["witness"] == false)?;
                let (index, term) = (number(&a["last"][0]), number(&a["last"][1]));
                (term > 0).then_some(((*g, term, index), n))
            })
        });
        let best = has.max_by_key(|h| h.0).map(|h| h.1);
        let there = |n: &&String| all.iter().any(|(x, a)| x == *n && a.is_object());
        let Some(node) = best.or_else(|| group.target.data.iter().find(there)) else {
            let why = "no node that should have it is there. If they will not come back, take them out of \
                       cluster.nodes first, or start new ones with their names";
            return Err(refuse(503, format!("group {g}: {why}")));
        };
        let new = plan.last + 1;
        let change = json!({"renew": {"group": g, "as": new, "node": node}});
        hub.submit(Change::Plan(change.to_string().into_bytes()))?;
        if self.plan().is_some_and(|p| p.groups.contains_key(&g)) {
            return Err(refuse(409, "the groups have changed meanwhile, look at them again".into()));
        }
        eprintln!("cluster: group {new} takes the place of group {g}, with what {node} has");
        Ok(json!({"acknowledged": true, "group": new, "instead_of": g, "data_from": best}))
    }

    /// Before this node begins a group that takes the place of another one: moves what it has of
    /// that to where the new one will look for it. This can stop at any point and be done again.
    pub(super) fn take_over(&self, g: u32, group: &Group) -> Result<()> {
        let is_data = |g: &&u32| std::fs::read_to_string(self.dir(**g).join(ROLE)).is_ok_and(|r| r == "data");
        let Some(old) = group.was.iter().rev().find(is_data) else { return Ok(()) };
        if let Some(l) = self.leave_alone(*old) {
            l.cluster.engine().iter().for_each(|e| e.shutdown());
            l.cluster.checkpoint();
        }
        let dir = self.dir(*old).join("cluster");
        let names: Vec<String> = self.cfg.nodes.keys().cloned().collect();
        let mut log = DiskLog::open(&dir, &names, 0)?;
        let (index, term) = log.last();
        if term == 0 {
            // Its disk is new as well.
            drop(log);
            std::fs::remove_dir_all(&dir)?;
        } else {
            // From here on it decides alone. So everything in its log counts, also what it does not
            // know to be decided: the others may have told a client that it is.
            let vote = log.vote();
            let term = term.max(vote.term);
            log.append(vec![Entry { index: index + 1, term, time: 0, data: group.first.entry() }])?;
            log.sync()?;
            log.set_vote(Vote { term, joined: true, left: false, ..vote })?;
        }
        std::fs::rename(self.dir(*old), self.dir(g))?;
        std::fs::File::open(&self.root)?.sync_all()?;
        Ok(())
    }
}
