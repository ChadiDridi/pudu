//! Which groups there are, where they are, and how they are doing.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::read::Far;
use super::write::parallel;
use super::Shards;
use crate::cluster::Cluster;
use crate::storage::Idx;

/// The state of all groups is asked for at most this often.
const OFTEN: Duration = Duration::from_millis(500);
/// Copies that miss more entries than this do not count.
const LATE: u64 = 1000;

impl Shards {
    /// What this node knows about its groups, for another one.
    pub fn mine(&self) -> Value {
        let l: Vec<_> = self.here.read().iter().map(|(g, l)| (*g, l.cluster.clone())).collect();
        let about = l.into_iter().map(|(g, c)| {
            let mut v = c.about_here();
            v["leads"] = json!(c.leads());
            v["members"] = json!(c.members());
            (v["witness"], v["last"]) = (json!(c.is_witness()), json!(c.last()));
            (g.to_string(), v)
        });
        Value::Object(about.collect())
    }

    /// What each node knows about its groups. Nothing if it does not answer.
    pub(super) fn everywhere(&self, hub: &Cluster) -> Vec<(String, Value)> {
        parallel(self.cfg.nodes.keys().collect(), |n: &String| {
            let ask = || hub.ask_soon(0, n, "groups").and_then(|b| serde_json::from_slice(&b).ok());
            (n.clone(), if n == hub.name() { self.mine() } else { ask().unwrap_or_default() })
        })
    }

    /// All groups, and the worst that is wrong with one of them. `None` if there are to be none.
    pub fn state(&self) -> Option<(&'static str, Value)> {
        let plan = self.plan().unwrap_or_default();
        if !self.is_on() && plan.groups.is_empty() {
            return None;
        }
        if let Some((_, status, v)) = self.state.lock().as_ref().filter(|s| s.0.elapsed() < OFTEN) {
            return Some((status, v.clone()));
        }
        let hub = self.hub.upgrade()?;
        let answers = self.everywhere(&hub);
        let mut worst = if plan.is_ready() { "green" } else { "yellow" };
        let mut out = Vec::new();
        for (g, group) in &plan.groups {
            let own = answers.iter().filter_map(|(_, a)| a.get(g.to_string()));
            let leader = own.filter(|a| a["leads"] == true).max_by_key(|a| a["term"].as_u64());
            let members = leader.map(|l| &l["members"]).filter(|m| m.is_object());
            let about = |n: &str| {
                let l = leader.and_then(|l| l["nodes"].as_array()).into_iter().flatten();
                l.into_iter().find(|x| x["name"] == n).cloned().unwrap_or_default()
            };
            let now = |kind: &str| members.and_then(|m| m[kind].as_array()).cloned().unwrap_or_default();
            let mut nodes = BTreeMap::new();
            for (kind, wanted) in [("data", &group.target.data), ("witness", &group.target.witness)] {
                let there: Vec<Value> = now(kind);
                let all = wanted.iter().map(|n| json!(n)).chain(there.iter().cloned());
                for n in all {
                    let name = n.as_str().unwrap_or_default().to_string();
                    let a = about(&name);
                    let behind = a["behind"].as_u64();
                    let ready = there.contains(&n) && a["up"] == true && behind.is_some_and(|b| b <= LATE);
                    let v = json!({
                        "name": n, "role": kind, "leader": leader.is_some_and(|l| l["leader"] == n),
                        "up": a["up"] == true, "behind": behind, "ready": ready,
                        "leaving": !wanted.contains(&name),
                    });
                    nodes.entry((kind, name)).or_insert(v);
                }
            }
            let ready = nodes.values().all(|n| n["ready"] == true && n["leaving"] == false);
            let status = match (group.founded, leader.is_some()) {
                (true, false) => "red",
                (true, true) if ready => "green",
                _ => "yellow",
            };
            if status == "red" || worst == "green" {
                worst = status;
            }
            let nodes: Vec<Value> = nodes.into_values().collect();
            out.push(
                json!({"group": g, "status": status, "leader": leader.map(|l| &l["leader"]), "nodes": nodes}),
            );
        }
        let v = Value::Array(out);
        *self.state.lock() = Some((Instant::now(), worst, v.clone()));
        Some((worst, v))
    }

    /// Each copy of each part of some divided indices.
    pub fn copies(&self, l: &[Arc<Idx>]) -> anyhow::Result<Vec<Map<String, Value>>> {
        let groups = self.state().map(|s| s.1).unwrap_or_default();
        let mut out = Vec::new();
        for i in l {
            let far = Far::new(&self.engine, &[(0, i.clone(), None)])?;
            let stats: BTreeMap<_, _> = far.visit().stats()?.into_iter().collect();
            for (part, g) in i.groups().unwrap_or_default().into_iter().enumerate() {
                let group = groups.as_array().into_iter().flatten().find(|x| x["group"] == g);
                let nodes = group.and_then(|g| g["nodes"].as_array()).into_iter().flatten();
                for n in nodes.filter(|n| n["role"] == "data") {
                    let s = stats.get(&part);
                    let row = json!({
                        "index": i.name, "shard": part, "prirep": if n["leader"] == true { "p" } else { "r" },
                        "state": if n["ready"] == true { "STARTED" } else { "INITIALIZING" },
                        "docs": s.map(|s| s.docs), "store": s.map(|s| s.bytes),
                        "segments": s.map(|s| s.segments), "node": n["name"], "group": g,
                    });
                    out.extend(row.as_object().cloned());
                }
            }
        }
        Ok(out)
    }
}
