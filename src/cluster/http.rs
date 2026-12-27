//! What nodes say to each other, on the same port as everything else.

use std::io::{Read, Seek, SeekFrom};

use axum::body::Body;
use axum::http::{request::Parts, Response as HttpResponse};
use sha2::{Digest, Sha256};

use super::*;
use crate::net;

pub const PATH: &str = "/_pudu/cluster/node/";
const SECRET: &str = "x-pudu-secret";
const NODE: &str = "x-pudu-node";
const RULES: &str = "x-pudu-rules";
const GROUP: &str = "x-pudu-group";
const LEVEL: &str = "x-pudu-level";
pub(super) const ROLE: &str = "x-pudu-role";
/// The answer to a node that is not in the configuration of this one.
pub(super) const UNKNOWN: u16 = 410;
/// Bytes of a file per answer.
const PIECE: u64 = 8 << 20;
/// The parameter of a request that the node which gets it has to answer.
pub const HERE: &str = "pudu_here";

/// A request that is not to be passed on.
pub(super) fn here() -> Request {
    Request { params: [(HERE.to_string(), String::new())].into(), ..Default::default() }
}

/// A path that stays in its directory.
pub(super) fn is_plain(p: &str) -> bool {
    !p.is_empty() && p.split('/').all(|s| !matches!(s, "" | "." | "..")) && !p.contains(['\\', '\0'])
}

fn same(a: &str, b: &str) -> bool {
    let (a, b) = (Sha256::digest(a), Sha256::digest(b));
    a.iter().zip(&b).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

impl Cluster {
    pub(super) fn post(
        &self,
        http: &Http,
        to: Id,
        what: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<net::Answer> {
        self.post_to(self.group, http, to, what, headers, body)
    }

    pub(super) fn post_to(
        &self,
        group: u32,
        http: &Http,
        to: Id,
        what: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<net::Answer> {
        let level = self.levels.tell(self.me);
        let mut h = vec![
            (SECRET, self.cfg.secret.as_str()),
            (NODE, self.name()),
            (RULES, &self.rules),
            (LEVEL, &level),
        ];
        let number = group.to_string();
        if group > 0 {
            h.push((GROUP, &number));
        }
        h.extend(headers);
        let a = http.send("POST", &format!("{}{PATH}{what}", self.url(to)), &h, body)?;
        if let Some(l) = a.headers.get(LEVEL).and_then(|v| v.to_str().ok()) {
            self.levels.heard(to, l);
        }
        Ok(a)
    }

    /// Answers another node.
    pub async fn answer(self: Arc<Self>, parts: Parts, body: Body) -> HttpResponse<Body> {
        let level = self.levels.tell(self.me);
        let (status, body) = match self.answer_to(&parts, body).await {
            Ok(b) => (200, b),
            Err((status, m)) => (status, m.into_bytes()),
        };
        HttpResponse::builder().status(status).header(LEVEL, level).body(body.into()).unwrap_or_default()
    }

    /// Handles a request that came to another node.
    async fn asked_by(self: Arc<Self>, who: Arc<Who>, request: &[u8]) -> Result<Vec<u8>, (u16, String)> {
        let mut r = Request::decode(request).map_err(|e| (400, e.to_string()))?;
        r.params.insert(HERE.into(), String::new());
        let r = tokio::task::spawn_blocking(move || self.perform(&r, who)).await;
        Ok(Answer::Response(r.map_err(|e| (500, e.to_string()))?).encode())
    }

    async fn answer_to(self: Arc<Self>, parts: &Parts, body: Body) -> Result<Vec<u8>, (u16, String)> {
        let get = |h: &str| parts.headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("");
        if !same(get(SECRET), &self.cfg.secret) {
            return Err((403, "it has another cluster.secret".into()));
        }
        let Some(from) = self.id(get(NODE)).filter(|i| *i != self.me) else {
            return Err((
                UNKNOWN,
                format!("{} is not one of the other nodes in its configuration", get(NODE)),
            ));
        };
        if get(RULES) != self.rules {
            let m = "storage.dynamic_strings or the version is not the same on both nodes";
            return Err((409, m.into()));
        }
        self.levels.heard(from, get(LEVEL));
        if let Some(g) = Some(get(GROUP)).filter(|g| !g.is_empty() && self.group == 0) {
            let g = g.parse().map_err(|_| (400, "bad group".to_string()))?;
            let c = self.shards().and_then(|s| s.local(g)).ok_or((404, "it is not in this group".into()))?;
            return Box::pin(c.answer_to(parts, body)).await;
        }
        let bug = |m: String| (500, m);
        let body = crate::api::read_body(body, 0, usize::MAX).await.ok_or((400, "broken off".to_string()))?;
        match parts.uri.path().strip_prefix(PATH).unwrap_or("") {
            "raft" => {
                let msg = Msg::decode(&body).map_err(|e| (400, e.to_string()))?;
                let (answer, rx) = oneshot::channel();
                let _ = self.events.send(Event::Msg { from, msg, answer });
                match rx.await {
                    Ok(Some(r)) => Ok(r.encode()),
                    Ok(None) => Err((409, "it has data of its own, see its log".into())),
                    Err(_) => Err((503, "is stopping".into())),
                }
            }
            "leader" => {
                let leader = self.shared.lock().leader;
                match leader.and_then(|l| self.names.get(l)) {
                    Some(n) => Ok(n.clone().into_bytes()),
                    None => Err((421, "it knows no leader".into())),
                }
            }
            "members" => match self.members() {
                Some(m) => serde_json::to_vec(&m).map_err(|e| bug(e.to_string())),
                None => Err((421, "does not lead".into())),
            },
            "shape" => match self.shards() {
                Some(s) => Ok(s.shape().to_string().into_bytes()),
                None => Err((404, "has no groups".into())),
            },
            "groups" => match self.shards() {
                Some(s) => Ok(s.mine().to_string().into_bytes()),
                None => Err((404, "has no groups".into())),
            },
            "read" => {
                let s = self.shards().cloned().ok_or((404, "has no groups".to_string()))?;
                let r = tokio::task::spawn_blocking(move || s.answer(&body)).await;
                r.map_err(|e| bug(e.to_string()))?.map_err(|m| (503, m))
            }
            "halt" => {
                if let Some(s) = self.shards() {
                    s.halt(&String::from_utf8_lossy(&body));
                }
                Ok(vec![])
            }
            "told" => match self.told() {
                Some(n) => Ok(n.to_string().into_bytes()),
                None => Err((421, "does not lead".into())),
            },
            "submit" => {
                let (tx, rx) = oneshot::channel();
                self.propose(body, Box::new(move |r| drop(tx.send(r))));
                match rx.await {
                    Ok(Ok((index, a))) => {
                        let mut o = wire::Out::default();
                        o.num(index);
                        o.0.extend(a.encode());
                        Ok(o.0)
                    }
                    Ok(Err(Refusal::NotLeader)) => Err((421, "does not lead".into())),
                    Ok(Err(Refusal::Busy)) => Err((429, "too many writes are waiting".into())),
                    Err(_) => Err((503, "nobody knows what became of it".into())),
                }
            }
            "ask" => {
                let who = match get(ROLE) {
                    "admin" => Who::system(),
                    r @ ("write" | "read") => Arc::new(Who::builtin("", "", r)),
                    _ => return Err((400, "unknown role".into())),
                };
                self.asked_by(who, &body).await
            }
            "ask-as" => {
                let (who, request) = unsigned(&body).map_err(|e| (400, format!("{e:#}")))?;
                self.asked_by(Arc::new(who), request).await
            }
            "copy" => {
                // Which copy, which file of it, and where to begin.
                let r: (String, String, u64) =
                    serde_json::from_slice(&body).map_err(|e| (400, e.to_string()))?;
                let (name, file, at) = r;
                if !is_plain(&name) || name.contains('/') || !name.starts_with("snap-") {
                    return Err((404, "no such copy".into()));
                }
                let dir = self.dir.join(name);
                let read = move || if file.is_empty() { list(&dir) } else { piece(&dir, &file, at) };
                let r = tokio::task::spawn_blocking(read).await.map_err(|e| bug(e.to_string()))?;
                r.map_err(|e| (404, format!("{e:#}")))
            }
            _ => Err((404, "is of another version".into())),
        }
    }
}

/// A request, and who sends it.
pub(super) fn signed(who: &Who, r: &Request) -> Vec<u8> {
    let w = who.encode();
    [&(w.len() as u32).to_be_bytes()[..], &w, &r.encode()].concat()
}

fn unsigned(b: &[u8]) -> Result<(Who, &[u8])> {
    let (n, rest) = b.split_first_chunk::<4>().context("too short")?;
    let (who, request) = rest.split_at_checked(u32::from_be_bytes(*n) as usize).context("too short")?;
    Ok((Who::decode(who)?, request))
}

/// Every file below a directory, with its size.
fn list(dir: &Path) -> Result<Vec<u8>> {
    fn walk(d: &Path, prefix: &str, out: &mut Vec<(String, u64)>) -> Result<()> {
        for e in std::fs::read_dir(d)? {
            let e = e?;
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            let m = e.metadata()?;
            if m.is_dir() {
                walk(&e.path(), &format!("{name}/"), out)?;
            } else {
                out.push((name, m.len()));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, "", &mut out)?;
    Ok(serde_json::to_vec(&out)?)
}

fn piece(dir: &Path, file: &str, at: u64) -> Result<Vec<u8>> {
    anyhow::ensure!(is_plain(file), "bad file name");
    let mut f = std::fs::File::open(dir.join(file))?;
    f.seek(SeekFrom::Start(at))?;
    let mut out = Vec::new();
    f.take(PIECE).read_to_end(&mut out)?;
    Ok(out)
}
