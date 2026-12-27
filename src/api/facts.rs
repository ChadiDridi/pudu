//! What a node knows about itself and its machine, and what the others say about theirs.

use std::collections::BTreeMap;
use std::sync::Arc;

use parking_lot::Mutex;
use serde_json::{json, Value};

use super::cat::Cell;
use super::{memory, App};
use crate::cluster::wire::Request;
use crate::security::Who;
use crate::shards::write::parallel;
use crate::storage::{Engine, Idx};

/// A node. `about` is null when it does not answer, or is of a version that does not know this.
pub(super) struct Facts {
    pub name: String,
    pub id: String,
    /// How the others reach it.
    pub url: String,
    /// Host and port of that.
    pub addr: String,
    pub leads: bool,
    pub up: bool,
    /// Whether this is the node that was asked.
    pub here: bool,
    pub behind: Option<u64>,
    pub about: Value,
}

impl Facts {
    /// Host and port.
    pub fn address(&self) -> (&str, &str) {
        self.addr.rsplit_once(':').unwrap_or((&self.addr, ""))
    }

    pub fn ip(&self) -> Cell {
        self.address().0.into()
    }

    pub fn state(&self) -> &'static str {
        if self.up {
            "up"
        } else {
            "down"
        }
    }
}

fn read(p: &str) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// How busy the processors were since this was last asked, in percent. At first, since the machine started.
fn cpu() -> Option<u64> {
    static LAST: Mutex<(u64, u64, u64)> = Mutex::new((0, 0, 0));
    let text = read("/proc/stat");
    let l: Vec<u64> =
        text.lines().next()?.split_whitespace().skip(1).filter_map(|n| n.parse().ok()).collect();
    // The time of guests is already in the first two.
    let all: u64 = l.iter().take(8).sum();
    let idle = l.get(3)? + l.get(4).unwrap_or(&0);
    let mut last = LAST.lock();
    let time = all.saturating_sub(last.0);
    // Too little time says nothing.
    if time >= 20 {
        let busy = time.saturating_sub(idle.saturating_sub(last.1));
        *last = (all, idle, (100 * busy).div_ceil(time).min(100));
    }
    Some(last.2)
}

/// What `GET /_pudu/node` answers. Walking through all files for their sizes takes longer.
pub(super) fn about(app: &App, sizes: bool) -> Value {
    let e = &app.engine;
    let info = read("/proc/meminfo");
    let ram = |k: &str| {
        let l = info.lines().find_map(|l| l.strip_prefix(k))?;
        l.split_whitespace().next()?.parse::<u64>().ok().map(|kb| kb << 10)
    };
    let load: Vec<f64> = read("/proc/loadavg").split(' ').take(3).filter_map(|n| n.parse().ok()).collect();
    let disk = rustix::fs::statvfs(&e.cfg.data).ok();
    let limits = read("/proc/self/limits");
    let limit = limits.lines().find_map(|l| l.strip_prefix("Max open files"));
    let limit = limit.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
    let open = std::fs::read_dir("/proc/self/fd").ok().map(|d| d.count().saturating_sub(1));
    let (all, private) = memory();
    let mut v = json!({
        "version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(),
        "uptime": e.started.elapsed().as_millis() as u64,
        "cpu": cpu(), "load": load, "busy": e.server.busy(),
        "memory": {"resident": all, "private": private, "limit": crate::config::available_memory()},
        "ram": {"total": ram("MemTotal:"), "free": ram("MemFree:"), "available": ram("MemAvailable:")},
        "files": {"open": open, "limit": limit},
        "disk": disk.map(|d| json!({"total": d.f_blocks * d.f_frsize, "free": d.f_bavail * d.f_frsize})),
    });
    if sizes {
        let whole = e.all().into_iter().filter(|i| i.groups().is_none());
        let groups = e.cluster().and_then(|c| c.shards().map(|s| s.engines())).unwrap_or_default();
        let parts = groups.iter().flat_map(|(_, e)| e.all());
        let (mut docs, mut bytes) = (0, 0);
        for s in whole.chain(parts).map(|i| i.stats()) {
            docs += s.docs;
            bytes += s.bytes;
        }
        v["indices"] = json!({"docs": docs, "bytes": bytes});
    }
    v
}

fn alone(e: &Engine) -> Facts {
    Facts {
        name: "pudu".into(),
        id: e.cluster_uuid(),
        url: format!("http://{}", e.cfg.listen),
        addr: e.cfg.listen.clone(),
        leads: true,
        up: true,
        here: true,
        behind: Some(0),
        about: Value::Null,
    }
}

/// All nodes, without asking them.
pub(super) fn known(app: &App) -> Vec<Facts> {
    let Some(c) = app.engine.cluster() else { return vec![alone(&app.engine)] };
    let v = c.about();
    let fact = |n: &Value| {
        let text = |k: &str| n[k].as_str().unwrap_or_default().to_string();
        let (name, url) = (text("name"), text("url"));
        let addr = url.split("://").last().unwrap_or_default();
        Facts {
            here: name == c.name(),
            id: name.clone(),
            addr: addr.split('/').next().unwrap_or_default().to_string(),
            name,
            url,
            leads: n["leader"] == true,
            up: n["up"] == true,
            behind: n["behind"].as_u64(),
            about: Value::Null,
        }
    };
    v["nodes"].as_array().into_iter().flatten().map(fact).collect()
}

/// Lets a node answer a question about itself.
fn ask(app: &App, node: &str, path: &[&str], sizes: bool) -> Option<Value> {
    let c = app.engine.cluster()?;
    let params = if sizes { [("sizes".to_string(), String::new())].into() } else { Default::default() };
    let path = path.iter().map(|p| p.to_string()).collect();
    let r = Request { method: "GET".into(), path, params, body: vec![] };
    let a = c.ask(c.id(node)?, &r, &Who::system()).ok().filter(|a| a.status == 200)?;
    serde_json::from_slice(&a.body).ok()
}

/// All nodes, with what they say about themselves.
pub(super) fn everywhere(app: &App, sizes: bool) -> Vec<Facts> {
    parallel(known(app), |mut f| {
        f.about = match (f.here, f.up) {
            (true, _) => {
                let mut v = about(app, sizes);
                // This request does not count.
                v["busy"] = json!(app.engine.server.busy().saturating_sub(1));
                v
            }
            (_, true) => ask(app, &f.name, &["_pudu", "node"], sizes).unwrap_or_default(),
            _ => Value::Null,
        };
        f
    })
}

/// This node.
pub(super) fn here(app: &App) -> Facts {
    known(app).into_iter().find(|f| f.here).unwrap_or_else(|| alone(&app.engine))
}

/// What is in some indices here, segment by segment. Answers `GET /_pudu/node/segments/{names}`.
pub(super) fn segments_here(e: &Engine, l: &[Arc<Idx>]) -> Value {
    let groups = e.cluster().and_then(|c| c.shards().map(|s| (s.clone(), s.engines())));
    let version = tantivy::version_string().trim_start_matches("tantivy v").split(',').next();
    let mut out = Vec::new();
    let mut add = |i: &Idx, part: usize, first: Option<bool>, data: &Idx| {
        let sizes = data.sizes();
        for (n, s) in data.snapshot().segment_readers().iter().enumerate() {
            let id = s.segment_id().uuid_string();
            out.push(json!({
                "index": i.name, "shard": part, "first": first, "name": format!("_{}", &id[..8]),
                "number": n, "docs": s.num_docs(), "deleted": s.num_deleted_docs(), "bytes": sizes.get(&id),
                "version": version,
            }));
        }
    };
    for i in l {
        let Some(parts) = i.groups() else {
            add(i, 0, None, i);
            continue;
        };
        let Some((shards, engines)) = &groups else { continue };
        for (at, g) in parts.iter().enumerate() {
            let data = engines.iter().find(|x| x.0 == *g).and_then(|(_, e)| e.index(&i.uuid));
            if let Some(d) = data {
                add(i, at, Some(shards.local(*g).is_some_and(|c| c.leads())), &d);
            }
        }
    }
    json!(out)
}

/// The same from all nodes, with whether they lead the cluster.
pub(super) fn segments(app: &App, l: &[Arc<Idx>]) -> Vec<(String, bool, Value)> {
    if l.is_empty() {
        return vec![];
    }
    let names = l.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(",");
    let up = known(app).into_iter().filter(|f| f.up || f.here).collect();
    parallel(up, |f| {
        let v = match f.here {
            true => segments_here(&app.engine, l),
            false => ask(app, &f.name, &["_pudu", "node", "segments", &names], false).unwrap_or_default(),
        };
        (f.name, f.leads, v)
    })
}

/// How many copies of a part there are, and how they are doing.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub(super) struct Counts {
    /// Parts that can be written to.
    pub first: usize,
    /// Copies in use, with the first ones.
    pub active: usize,
    pub missing: usize,
    pub missing_first: usize,
}

impl Counts {
    pub fn percent(&self) -> f64 {
        match self.active + self.missing {
            0 => 100.0,
            all => 100.0 * self.active as f64 / all as f64,
        }
    }

    pub fn status(&self) -> &'static str {
        match self {
            c if c.missing_first > 0 => "red",
            c if c.missing > 0 => "yellow",
            _ => "green",
        }
    }
}

pub(super) fn sum(l: &[Vec<Counts>]) -> Counts {
    l.iter().flatten().fold(Counts::default(), |a, b| Counts {
        first: a.first + b.first,
        active: a.active + b.active,
        missing: a.missing + b.missing,
        missing_first: a.missing_first + b.missing_first,
    })
}

/// Counts the copies of each part of some indices. `about` is what the cluster says about itself.
pub(super) fn count(l: &[Arc<Idx>], about: Option<&Value>) -> Vec<Vec<Counts>> {
    let list = |v: Option<&Value>| v.and_then(Value::as_array).cloned().unwrap_or_default();
    let nodes = list(about.map(|a| &a["nodes"]));
    let up = nodes.iter().filter(|n| n["up"] == true).count().max(1);
    let all = nodes.len().max(1);
    let group = |g: &Value| {
        let ready = list(g.get("nodes")).iter().filter(|n| n["role"] == "data" && n["ready"] == true).count();
        Some((g["group"].as_u64()?, (g["leader"].is_string(), ready)))
    };
    let groups: BTreeMap<u64, (bool, usize)> =
        list(about.map(|a| &a["groups"])).iter().filter_map(group).collect();
    let of = |copies: usize, led: bool, ready: usize| match led {
        true => {
            let active = ready.clamp(1, copies.max(1));
            Counts { first: 1, active, missing: copies - active, missing_first: 0 }
        }
        false => Counts { first: 0, active: 0, missing: copies, missing_first: 1 },
    };
    let one = |i: &Arc<Idx>| match i.groups() {
        // Every node has it.
        None => vec![of(all, true, up)],
        Some(parts) => {
            let copies = i.spread().1.max(1);
            let part = |g: &u32| {
                let (led, ready) = groups.get(&u64::from(*g)).copied().unwrap_or_default();
                of(copies, led, ready)
            };
            parts.iter().map(part).collect()
        }
    };
    l.iter().map(one).collect()
}

/// The color of the cluster, how many nodes are there, and how many there should be.
pub(super) fn health(about: Option<&Value>) -> (String, usize, usize) {
    let Some(v) = about else { return ("green".into(), 1, 1) };
    let nodes = v["nodes"].as_array().map_or(&[][..], |l| l);
    let up = nodes.iter().filter(|n| n["up"] == true).count();
    (v["status"].as_str().unwrap_or("red").to_string(), up.max(1), nodes.len().max(1))
}
