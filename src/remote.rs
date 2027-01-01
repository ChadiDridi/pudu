//! Other servers and clusters whose indices can be searched from here, and how to talk to them.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::cluster::wire::known;
use crate::config::{self, Config};
use crate::error::EsError;
use crate::net::{basic, ClientTls, Http};
use crate::search::{partial, Shards};
use crate::storage::glob;

/// Where another cluster takes questions.
pub const PATH: &str = "/_pudu/remote";
/// One that could not be reached is not tried again for this long, so that not every search waits for it.
const SLOW: Duration = Duration::from_secs(5);
/// The name of this cluster next to the others.
pub const HERE: &str = "(local)";

/// Another server or cluster.
pub struct Remote {
    /// What it is called here.
    pub name: String,
    pub cfg: config::Remote,
    login: Option<String>,
    /// The certificate of this server and its key, for those that ask for one.
    identity: Option<(PathBuf, PathBuf)>,
    http: OnceLock<Result<Http, String>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Which of the addresses answered last.
    good: usize,
    /// Since when none does.
    down: Option<Instant>,
}

impl Remote {
    /// All that the configuration knows.
    pub fn all(cfg: &Config) -> Vec<Arc<Remote>> {
        let one = |(name, r): (&String, &config::Remote)| {
            let login = match (&r.api_key, &r.user, &r.password) {
                (Some(k), ..) => Some(format!("ApiKey {k}")),
                (_, Some(u), Some(p)) => Some(basic(u, p)),
                _ => None,
            };
            Arc::new(Remote {
                name: name.clone(),
                cfg: r.clone(),
                login,
                identity: cfg.tls.cert.clone().zip(cfg.tls.key.clone()),
                http: OnceLock::new(),
                state: Mutex::default(),
            })
        };
        cfg.remote.iter().map(one).collect()
    }

    /// Whether files that it needs are missing or wrong.
    pub fn check(&self) -> Result<()> {
        self.tls().check()
    }

    fn tls(&self) -> ClientTls {
        ClientTls { ca: self.cfg.ca.clone(), insecure: self.cfg.insecure, identity: self.identity.clone() }
    }

    fn http(&self) -> Result<&Http, EsError> {
        let make = || {
            let time = Duration::from_secs(self.cfg.timeout_secs);
            Http::keeping(16, &self.tls(), time).map_err(|e| format!("{e:#}"))
        };
        self.http.get_or_init(make).as_ref().map_err(|e| {
            EsError::new(500, "connect_transport_exception", format!("Unable to use [{}]: {e}", self.name))
        })
    }

    /// Whether a search may go on without it.
    pub fn may_miss(&self) -> bool {
        self.cfg.skip_unavailable
    }

    /// Whether it answered when it was last asked. `None` if it was not asked lately.
    fn is_down(&self) -> bool {
        self.state.lock().down.is_some_and(|t| t.elapsed() < SLOW)
    }

    fn unreachable(&self) -> EsError {
        EsError::new(500, "connect_transport_exception", format!("Unable to connect to [{}]", self.name))
    }

    /// Sends something to the node at an address, or to any of them. Returns which one answered, and what.
    pub fn send(&self, to: Option<&str>, path: &str, body: &[u8]) -> Result<(String, Vec<u8>), EsError> {
        let http = self.http()?;
        let all = self.cfg.url.list();
        let good = self.state.lock().good;
        let l: Vec<(usize, &str)> = match to {
            Some(u) => vec![(good, u)],
            None if self.is_down() => return Err(self.unreachable()),
            None => (0..all.len()).map(|n| (n + good) % all.len()).map(|n| (n, all[n].as_str())).collect(),
        };
        let mut headers = vec![("content-type", "application/octet-stream")];
        headers.extend(self.login.as_deref().map(|l| ("authorization", l)));
        let mut why = None;
        for (n, url) in l {
            match http.send("POST", &format!("{}{path}", url.trim_end_matches('/')), &headers, body) {
                Ok(a) => {
                    let mut s = self.state.lock();
                    (s.good, s.down) = (n, None);
                    drop(s);
                    return match a.status {
                        200 => Ok((url.to_string(), a.body)),
                        s => Err(self.refused(s, &a.body)),
                    };
                }
                Err(e) if is_late(&e) => {
                    let m = format!("[{}] did not answer in {} seconds", self.name, self.cfg.timeout_secs);
                    return Err(EsError::new(504, "timeout_exception", m));
                }
                Err(e) => why = Some(e),
            }
        }
        if let Some(e) = why {
            let old = self.state.lock().down.replace(Instant::now());
            // Those who search are not told where it is.
            if old.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                eprintln!("error: remote cluster {}: {e:#}", self.name);
            }
        }
        Err(self.unreachable())
    }

    /// What another status than 200 means.
    fn refused(&self, status: u16, body: &[u8]) -> EsError {
        let v: Value = serde_json::from_slice(body).unwrap_or_default();
        let e = &v["error"];
        let text = |v: &Value, most| v.as_str().unwrap_or("").chars().take(most).collect::<String>();
        let kind = text(&e["type"], 2000);
        // It can be about many indices.
        let reason = text(&e["reason"], if kind == partial::KIND { 4 << 20 } else { 2000 });
        match status {
            // Somebody there has blocked it for everybody.
            403 | 429 if kind == "cluster_block_exception" => EsError::new(status, known(&kind), reason),
            401 | 403 => EsError::new(
                403,
                "security_exception",
                format!("[{}] does not allow it: {reason}", self.name),
            ),
            // Something that is not known there. What is known has other types.
            400 | 404 | 405 if kind.is_empty() || reason.contains("no handler") || kind == "not_found" => {
                let m = format!("[{}] is not a Pudu server of version 0.15 or later", self.name);
                EsError::new(502, "remote_transport_exception", m)
            }
            _ if kind.is_empty() || kind.len() > 100 => {
                let m = format!("[{}] answered with the status {status}", self.name);
                EsError::new(502, "remote_transport_exception", m)
            }
            _ => {
                let names = ["index", "index_uuid"].into_iter().filter(|k| e[k].is_string());
                let more = names.map(|k| (k.to_string(), text(&e[k], 300).into())).collect();
                EsError::new(status, known(&kind), reason).with(more)
            }
        }
    }

    /// Whether it answers now.
    pub fn is_there(&self) -> Result<(), EsError> {
        let mut s = self.state.lock();
        if s.down.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
            s.down = None;
        }
        drop(s);
        crate::shards::abroad::greet(self)
    }

    /// For `_remote/info`.
    pub fn json(&self) -> Value {
        let there = self.is_there().is_ok();
        let l = self.cfg.url.list();
        let hosts = l.iter().map(|u| u.split_once("://").map_or(u.as_str(), |u| u.1).trim_end_matches('/'));
        json!({
            "connected": there, "mode": "sniff", "seeds": hosts.collect::<Vec<_>>(),
            "num_nodes_connected": u8::from(there), "max_connections_per_cluster": 3,
            "initial_connect_timeout": "5s", "skip_unavailable": self.may_miss()
        })
    }
}

fn is_late(e: &anyhow::Error) -> bool {
    use ureq::{Error, Timeout};
    matches!(e.downcast_ref::<Error>(), Some(Error::Timeout(t)) if !matches!(t, Timeout::Connect | Timeout::Resolve))
}

/// The clusters that a request is about, and what became of them.
#[derive(Clone, Default)]
pub struct Clusters {
    list: Vec<Asked>,
    /// The aliases of indices of other clusters, by the names of these.
    names: BTreeMap<String, Vec<String>>,
}

#[derive(Clone)]
struct Asked {
    /// `None` is this one.
    who: Option<Arc<Remote>>,
    expr: String,
    /// Why there is nothing from it.
    why: Option<EsError>,
}

impl Clusters {
    pub fn add(&mut self, who: Option<Arc<Remote>>, expr: String, why: Option<EsError>) {
        self.list.push(Asked { who, expr, why });
    }

    /// Remembers under which other names an index is known in its cluster.
    pub fn names(&mut self, index: &str, also: Vec<String>) {
        self.names.insert(index.into(), also);
    }

    /// Whether a pattern without the name of a cluster stands for an index of another one.
    pub fn means(&self, pattern: &str, index: &str) -> bool {
        let bare = index.split_once(':').map_or(index, |x| x.1);
        let also = self.names.get(index).into_iter().flatten();
        also.map(String::as_str).chain([bare]).any(|n| glob(pattern, n))
    }

    /// Without those that are missing.
    pub fn present(mut self) -> Clusters {
        self.list.retain(|a| a.why.is_none());
        self
    }

    /// Whether there is any other cluster.
    pub fn is_abroad(&self) -> bool {
        self.list.iter().any(|a| a.who.is_some())
    }

    /// Why the first of those that are missing is.
    pub fn failure(&self) -> Option<&EsError> {
        self.list.iter().find_map(|a| a.why.as_ref())
    }

    /// Fails if one of them is missing, for what would be wrong without it.
    pub fn complete(&self) -> Result<(), EsError> {
        self.failure().map_or(Ok(()), |e| Err(e.clone()))
    }

    /// Fails if there is nothing from a cluster that a search cannot do without.
    pub fn needed(&self, s: &Shards) -> Result<(), EsError> {
        let of = |r: &Remote| s.of(Some(&r.name)).missing;
        match self.list.iter().filter_map(|a| a.who.as_ref()).filter(|r| !r.may_miss()).find_map(|r| of(r)) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// What is missing, as `_field_caps` tells it.
    pub fn failures(&self) -> Vec<Value> {
        let of = |a: &Asked| {
            let (r, e) = (a.who.as_ref()?, a.why.as_ref()?);
            let names: Vec<String> = a.expr.split(',').map(|i| format!("{}:{i}", r.name)).collect();
            Some(json!({"indices": names, "failure": {"error": e.json()}}))
        };
        self.list.iter().filter_map(of).collect()
    }

    /// For the answer to a search that took so many milliseconds.
    pub fn json(&self, s: &Shards, took: u128) -> Value {
        let (mut details, mut states) = (Map::new(), [0; 3]);
        for a in &self.list {
            let name = a.who.as_ref().map_or(HERE, |r| &r.name);
            let part = s.of(a.who.as_ref().map(|r| r.name.as_str()));
            let why = a.why.as_ref().or(part.missing.as_ref());
            let state = match why {
                Some(_) => 1,
                None if part.failed > 0 => 2,
                None => 0,
            };
            states[state] += 1;
            let word = ["successful", "skipped", "partial"][state];
            let mut o = json!({"status": word, "indices": a.expr, "timed_out": part.late});
            if state != 1 {
                let good = part.total - part.failed;
                o["took"] = json!(part.took.unwrap_or(took));
                o["_shards"] =
                    json!({"total": part.total, "successful": good, "skipped": 0, "failed": part.failed});
            }
            let whole = why.or(part.why.as_ref());
            let mut l: Vec<Value> =
                whole.map(|e| json!({"shard": -1, "index": null, "reason": e.json()})).into_iter().collect();
            if state != 1 {
                l.extend(part.told);
            }
            if !l.is_empty() {
                o["failures"] = json!(l);
            }
            details.insert(name.into(), o);
        }
        json!({
            "total": self.list.len(), "successful": states[0], "skipped": states[1], "running": 0,
            "partial": states[2], "failed": 0, "details": details
        })
    }
}
