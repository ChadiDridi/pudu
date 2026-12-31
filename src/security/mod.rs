//! Who sends a request, and what they may do.
//!
//! Users come from the configuration, from the `_security` API, from a directory server or from a server
//! that people log in to with their browser. Roles say what they may do. API keys have what their owner
//! had, or less.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use parking_lot::{Condvar, Mutex};
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::auth::{hmac, same, stretch, verify, ROUNDS};
use crate::config::User;
use crate::dates::now_ms;
use crate::error::EsError;
use crate::storage::Engine;

pub mod audit;
pub mod ldap;
pub mod oidc;
pub mod rights;

use rights::{builtin, index, Rights, Set, Sight};

/// Where the state has users, roles and keys.
pub const USERS: &str = "user";
pub const ROLES: &str = "role";
pub const KEYS: &str = "api_key";
pub const SECTIONS: [&str; 3] = [USERS, ROLES, KEYS];
/// The name of the cookie of a session.
pub const COOKIE: &str = "pudu_session";
/// Accepted headers that are remembered.
const REMEMBERED: usize = 2_000;
/// Passwords that are checked at once. Each takes a processor for a while.
const AT_ONCE: usize = 4;
/// More than these need not wait for that.
const WAITING: usize = 60;

/// Random bytes, for secrets.
pub fn secret<const N: usize>() -> Result<[u8; N]> {
    let mut b = [0; N];
    ring::rand::SystemRandom::new()
        .fill(&mut b)
        .map_err(|_| anyhow::anyhow!("the system has no random numbers"))?;
    Ok(b)
}

pub fn sha(b: impl AsRef<[u8]>) -> [u8; 32] {
    Sha256::digest(b).into()
}

thread_local! {
    /// What the request that this thread works on was refused.
    static DENIED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(vec![]) };
}

/// Remembers that something was refused, for the audit log.
pub fn denied(what: &str) {
    DENIED.with_borrow_mut(|l| {
        if l.len() < 20 && !l.iter().any(|x| x == what) {
            l.push(what.into());
        }
    });
}

/// What was refused since the last time.
pub fn all_denied() -> Vec<String> {
    DENIED.take()
}

/// The answer to somebody who may not do something with an index, alias or data stream.
pub fn forbidden(name: &str) -> EsError {
    denied(name);
    let m = format!("this user is not allowed to do that with [{name}]");
    EsError::new(403, "security_exception", m)
}

/// Somebody who proved who they are, and the names of their roles.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Login {
    pub name: String,
    pub realm: String,
    pub roles: Vec<String>,
}

/// The one a request comes from.
#[derive(Debug)]
pub struct Who {
    pub login: Login,
    /// Id and name of the API key that was used.
    pub key: Option<(String, String)>,
    rights: Rights,
    all: bool,
    /// The definitions of the roles, and those that cut them down.
    defs: Vec<Value>,
    limits: Option<Vec<Value>>,
}

/// The roles that somebody has at another cluster, as JSON.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Roles {
    own: Vec<String>,
    limits: Option<Vec<String>>,
}

impl Roles {
    /// Whether there is nothing that they allow.
    pub fn is_nothing(&self) -> bool {
        self.own.is_empty() || self.limits.as_ref().is_some_and(Vec::is_empty)
    }

    pub fn rights(&self) -> Rights {
        let read =
            |l: &[String]| -> Vec<Value> { l.iter().filter_map(|r| serde_json::from_str(r).ok()).collect() };
        let own = sum(&read(&self.own));
        match &self.limits {
            Some(l) => own.within(sum(&read(l))),
            None => own,
        }
    }
}

/// The rights that some roles have together.
fn sum(defs: &[Value]) -> Rights {
    let mut r = Rights::default();
    // They were checked when they were made. What cannot be read gives nothing.
    defs.iter().filter_map(|d| Rights::parse(d).ok()).for_each(|d| r.add(d));
    r
}

impl Who {
    pub fn new(
        login: Login,
        defs: Vec<Value>,
        limits: Option<Vec<Value>>,
        key: Option<(String, String)>,
    ) -> Who {
        let mut rights = sum(&defs);
        if let Some(l) = &limits {
            rights = rights.within(sum(l));
        }
        Who { login, key, all: rights.is_all(), rights, defs, limits }
    }

    /// Somebody with one of the roles that always exist.
    pub fn builtin(name: &str, realm: &str, role: &str) -> Who {
        let login = Login { name: name.into(), realm: realm.into(), roles: vec![role.into()] };
        Who::new(login, builtin(role).into_iter().collect(), None, None)
    }

    /// The server itself.
    pub fn system() -> Arc<Who> {
        static ONE: std::sync::OnceLock<Arc<Who>> = std::sync::OnceLock::new();
        ONE.get_or_init(|| Arc::new(Who::builtin("_system", "system", "admin"))).clone()
    }

    pub fn is_all(&self) -> bool {
        self.all
    }

    pub fn cluster(&self, need: Set) -> bool {
        self.all || self.rights.cluster(need)
    }

    pub fn on(&self, name: &str, need: Set) -> Option<Sight> {
        if self.all {
            return Some(Sight::default());
        }
        self.rights.on(name, need)
    }

    /// Whether everything in an index is seen, when something is done that needs one of some privileges.
    pub fn sees_all(&self, name: &str, need: Set) -> bool {
        self.on(name, need).is_some_and(|s| s.is_all())
    }

    pub fn rights(&self) -> &Rights {
        &self.rights
    }

    pub fn defs(&self) -> &[Value] {
        &self.defs
    }

    /// The roles that this has at another cluster, and those that cut them down. `None` if they do not matter,
    /// because everything is allowed that this server may do there.
    pub fn abroad(&self, cluster: &str) -> Option<Roles> {
        let l = |l: &[Value]| rights::abroad(l, cluster).iter().map(Value::to_string).collect();
        match self.all {
            true => None,
            false => Some(Roles { own: l(&self.defs), limits: self.limits.as_deref().map(l) }),
        }
    }

    pub fn is_system(&self) -> bool {
        self.login.realm == "system"
    }

    /// For what a client keeps on the server: whether it is the same client, who may still do the
    /// same.
    pub fn mark(&self) -> String {
        let key = self.key.as_ref().map_or("", |k| &k.0);
        let rights = sha(json!([self.defs, self.limits]).to_string());
        let rights = URL_SAFE_NO_PAD.encode(&rights[..12]);
        format!("{}/{}/{key}/{rights}", self.login.realm, self.login.name)
    }

    /// The builtin role that says all about this, if there is one. Older nodes know no others.
    pub fn simple(&self) -> Option<&str> {
        let r = self.login.roles.as_slice();
        let known = |r: &&String| matches!(r.as_str(), "admin" | "read" | "write");
        match r {
            [r] if known(&r) && self.key.is_none() && self.limits.is_none() => Some(r),
            _ => None,
        }
    }

    /// Everything about this, for another node.
    pub fn encode(&self) -> Vec<u8> {
        json!({"login": self.login, "key": self.key, "defs": self.defs, "limits": self.limits})
            .to_string()
            .into()
    }

    pub fn decode(b: &[u8]) -> Result<Who> {
        #[derive(Deserialize)]
        struct All {
            login: Login,
            key: Option<(String, String)>,
            defs: Vec<Value>,
            limits: Option<Vec<Value>>,
        }
        let a: All = serde_json::from_slice(b)?;
        Ok(Who::new(a.login, a.defs, a.limits, a.key))
    }
}

/// Why a request was refused. Clients are not told which part was wrong.
#[derive(Debug, Default, PartialEq)]
pub struct Refused {
    pub name: String,
    pub why: String,
    /// Too many try at once, so nothing was checked.
    pub busy: bool,
}

fn no<T>(name: &str, why: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { name: name.into(), why: why.into(), busy: false })
}

fn busy(name: &str) -> Refused {
    Refused { name: name.into(), why: "too many log in at once".into(), busy: true }
}

/// What was found out about a header, so that it need not be done for each request.
enum Proof {
    /// The password fits this hash, which may not be the one of the user any more.
    Password { name: String, hash: String },
    /// Another server said so.
    Told { login: Login, until: Instant },
}

/// Lets only some in at once.
#[derive(Default)]
struct Gate {
    inside: Mutex<(usize, usize)>,
    free: Condvar,
}

impl Gate {
    fn enter(&self) -> Option<Guard<'_>> {
        let mut s = self.inside.lock();
        if s.1 >= WAITING {
            return None;
        }
        s.1 += 1;
        while s.0 >= AT_ONCE {
            self.free.wait(&mut s);
        }
        s.1 -= 1;
        s.0 += 1;
        Some(Guard(self))
    }
}

struct Guard<'a>(&'a Gate);

impl Drop for Guard<'_> {
    fn drop(&mut self) {
        self.0.inside.lock().0 -= 1;
        self.0.free.notify_one();
    }
}

type Sign = Box<dyn Fn(&[u8]) -> [u8; 32] + Send + Sync>;

pub struct Users {
    engine: Arc<Engine>,
    known: Mutex<HashMap<[u8; 32], Proof>>,
    /// What roles add up to, for one version of the state.
    whos: Mutex<(u64, HashMap<Login, Arc<Who>>)>,
    gate: Gate,
    /// For questions to other servers, which must not hold up those who are known here.
    far: Gate,
    /// Signs sessions.
    sign: Sign,
    ldap: Option<ldap::Ldap>,
    pub oidc: Option<oidc::Oidc>,
}

/// What a session cookie says.
#[derive(Serialize, Deserialize)]
struct Session {
    login: Login,
    /// Milliseconds.
    until: i64,
    /// Belongs to one password.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    mark: String,
}

impl Users {
    pub fn new(engine: Arc<Engine>) -> Result<Users> {
        let cfg = &engine.cfg;
        let key: [u8; 32] = match &cfg.cluster {
            // All nodes accept the sessions of the others.
            Some(c) => sha(format!("pudu sessions {}", c.secret)),
            None => {
                let p = cfg.data.join("session.key");
                match std::fs::read(&p).ok().and_then(|b| b.try_into().ok()) {
                    Some(k) => k,
                    None => {
                        let k = secret::<32>()?;
                        write_private(&p, &k).with_context(|| p.display().to_string())?;
                        k
                    }
                }
            }
        };
        Ok(Users {
            known: Default::default(),
            whos: Default::default(),
            gate: Default::default(),
            far: Default::default(),
            sign: Box::new(hmac(&key)),
            ldap: cfg.auth.ldap.clone().map(ldap::Ldap::new).transpose()?,
            oidc: cfg.auth.oidc.clone().map(oidc::Oidc::new).transpose()?,
            engine,
        })
    }

    /// Whether anybody has to say who they are.
    pub fn is_on(&self) -> bool {
        self.engine.cfg.auth.is_on()
    }

    /// The one with these roles.
    pub fn who(&self, login: &Login) -> Arc<Who> {
        let version = self.engine.access.load(Ordering::Acquire);
        let mut w = self.whos.lock();
        if w.0 != version || w.1.len() > REMEMBERED {
            *w = (version, HashMap::new());
        }
        if let Some(w) = w.1.get(login) {
            return w.clone();
        }
        let who = Arc::new(Who::new(login.clone(), self.roles(&login.roles), None, None));
        w.1.insert(login.clone(), who.clone());
        who
    }

    /// The definitions of roles. Those that do not exist give nothing.
    pub fn roles(&self, names: &[String]) -> Vec<Value> {
        names.iter().filter_map(|n| builtin(n).or_else(|| self.engine.state_get(ROLES, n))).collect()
    }

    fn fixed(&self, name: &str) -> Option<&User> {
        self.engine.cfg.auth.users.iter().find(|u| u.name == name)
    }

    /// A user with a password here, with the hash of that. `None` if there is none.
    fn local(&self, name: &str) -> Option<(Login, String)> {
        if let Some(u) = self.fixed(name) {
            let login = Login { name: name.into(), realm: "file".into(), roles: u.all_roles() };
            return Some((login, u.password_hash.clone()));
        }
        let u = self.engine.state_get(USERS, name).filter(|u| u["enabled"] != false)?;
        let roles = u["roles"].as_array().into_iter().flatten().filter_map(Value::as_str).map(Into::into);
        let login = Login { name: name.into(), realm: "native".into(), roles: roles.collect() };
        Some((login, u["password_hash"].as_str()?.to_string()))
    }

    /// Finds out who sends a request, from its headers.
    pub fn check(&self, auth: Option<&str>, cookie: Option<&str>) -> Result<Arc<Who>, Refused> {
        if !self.is_on() {
            return Ok(Who::system());
        }
        let Some(h) = auth else {
            return match cookie.and_then(session_in) {
                Some(s) => self.session(s),
                None => no("", "no user name and password"),
            };
        };
        let (scheme, value) = h.split_once(' ').unwrap_or((h, ""));
        let value = value.trim();
        match scheme.to_ascii_lowercase().as_str() {
            "basic" => {
                let raw = STANDARD.decode(value).ok().and_then(|b| String::from_utf8(b).ok());
                let Some((name, password)) = raw.as_deref().and_then(|r| r.split_once(':')) else {
                    return no("", "malformed header");
                };
                self.password(name, password).map(|l| self.who(&l))
            }
            "apikey" => self.key(value),
            "bearer" => self.bearer(value),
            _ => no("", format!("unknown scheme {scheme:?}")),
        }
    }

    /// Checks a password.
    pub fn password(&self, name: &str, password: &str) -> Result<Login, Refused> {
        let digest = (self.sign)(format!("password {name}\0{password}").as_bytes());
        let local = self.local(name);
        match (self.known.lock().get(&digest), &local) {
            (Some(Proof::Password { name: n, hash }), Some((l, h))) if n == name && hash == h => {
                return Ok(l.clone())
            }
            (Some(Proof::Told { login, until }), None) if *until > Instant::now() => return Ok(login.clone()),
            _ => {}
        }
        let gate = if local.is_none() && self.ldap.is_some() { &self.far } else { &self.gate };
        let _g = gate.enter().ok_or_else(|| busy(name))?;
        if let Some((login, hash)) = local {
            if !verify(password, &hash) {
                return no(name, "wrong password");
            }
            self.remember(digest, Proof::Password { name: name.into(), hash });
            return Ok(login);
        }
        // The same name may be disabled here, and must not come in through another door.
        if let Some(l) = self.ldap.as_ref().filter(|_| self.engine.state_get(USERS, name).is_none()) {
            return match l.login(name, password) {
                Ok(Some(roles)) => {
                    let login = Login { name: name.into(), realm: "ldap".into(), roles };
                    self.remember(
                        digest,
                        Proof::Told { login: login.clone(), until: Instant::now() + l.keep },
                    );
                    Ok(login)
                }
                Ok(None) => no(name, "refused by the directory server"),
                Err(e) => {
                    eprintln!("error: LDAP: {e:#}");
                    no(name, format!("the directory server cannot be asked: {e:#}"))
                }
            };
        }
        // Same cost as for a user that exists.
        stretch(password, b"0123456789abcdef", ROUNDS);
        no(name, "unknown user")
    }

    /// Asks other servers again about everybody.
    pub fn forget(&self) {
        self.known.lock().clear();
    }

    fn remember(&self, digest: [u8; 32], p: Proof) {
        let mut k = self.known.lock();
        if k.len() >= REMEMBERED {
            k.clear();
        }
        k.insert(digest, p);
    }

    fn key(&self, value: &str) -> Result<Arc<Who>, Refused> {
        let raw = STANDARD.decode(value).ok().and_then(|b| String::from_utf8(b).ok());
        let Some((id, secret)) = raw.as_deref().and_then(|r| r.split_once(':')) else {
            return no("", "malformed API key");
        };
        let name = format!("API key {id}");
        let Some(k) = self.engine.state_get(KEYS, id) else { return no(&name, "unknown") };
        let hash = k["hash"].as_str().and_then(|h| STANDARD.decode(h).ok()).unwrap_or_default();
        if !same(&hash, &sha(secret)) {
            return no(&name, "wrong secret");
        }
        if k["invalidated"] == true {
            return no(&name, "is not valid any more");
        }
        if k["expiration"].as_i64().is_some_and(|t| t <= now_ms()) {
            return no(&name, "has expired");
        }
        let text = |s: &str| k[s].as_str().unwrap_or_default().to_string();
        let owner = text("username");
        // Who is gone here has no keys either. Of others, there is no way to know.
        if matches!(k["realm"].as_str(), Some("file" | "native")) && self.local(&owner).is_none() {
            return no(&name, format!("its owner {owner} is gone"));
        }
        let list = |s: &str| -> Vec<Value> {
            match &k[s] {
                Value::Object(o) => o.values().cloned().collect(),
                Value::Array(a) => a.clone(),
                _ => vec![],
            }
        };
        let (own, limits) = (list("role_descriptors"), list("limited_by"));
        let login = Login { name: owner, realm: text("realm"), roles: vec![] };
        let defs = if own.is_empty() { limits.clone() } else { own };
        Ok(Arc::new(Who::new(login, defs, Some(limits), Some((id.into(), text("name"))))))
    }

    fn bearer(&self, token: &str) -> Result<Arc<Who>, Refused> {
        let Some(o) = &self.oidc else { return no("", "tokens are not accepted, there is no [auth.oidc]") };
        let digest = sha(token);
        if let Some(Proof::Told { login, until }) = self.known.lock().get(&digest) {
            if *until > Instant::now() {
                return Ok(self.who(login));
            }
        }
        let _g = self.far.enter().ok_or_else(|| busy(""))?;
        match o.token(token) {
            Ok((login, left)) => {
                let until = Instant::now() + left.min(Duration::from_secs(300));
                self.remember(digest, Proof::Told { login: login.clone(), until });
                Ok(self.who(&login))
            }
            Err(e) => no("", format!("token: {e:#}")),
        }
    }

    /// Something that shows that a user has still the password they logged in with.
    fn mark(&self, hash: &str) -> String {
        URL_SAFE_NO_PAD.encode(&(self.sign)(format!("password {hash}").as_bytes())[..12])
    }

    /// Signs something for a client to keep.
    pub fn seal(&self, what: &str, v: &impl Serialize) -> String {
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(v).unwrap_or_default());
        let sum = (self.sign)(format!("{what} {body}").as_bytes());
        format!("{body}.{}", URL_SAFE_NO_PAD.encode(sum))
    }

    pub fn unseal<T: serde::de::DeserializeOwned>(&self, what: &str, s: &str) -> Option<T> {
        let (body, sum) = s.split_once('.')?;
        let sum = URL_SAFE_NO_PAD.decode(sum).ok()?;
        if !same(&sum, &(self.sign)(format!("{what} {body}").as_bytes())) {
            return None;
        }
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
    }

    /// Begins a session for somebody who has just logged in.
    pub fn open(&self, login: Login) -> String {
        let mark =
            self.local(&login.name).filter(|(l, _)| l.realm == login.realm).map(|(_, h)| self.mark(&h));
        let until = now_ms() + i64::from(self.engine.cfg.auth.session_hours) * 3_600_000;
        self.seal("session", &Session { login, until, mark: mark.unwrap_or_default() })
    }

    fn session(&self, s: &str) -> Result<Arc<Who>, Refused> {
        let Some(s) = self.unseal::<Session>("session", s) else {
            return no("", "not a session of this server");
        };
        if s.until <= now_ms() {
            return no(&s.login.name, "the session has ended");
        }
        if !matches!(s.login.realm.as_str(), "file" | "native") {
            return Ok(self.who(&s.login));
        }
        match self.local(&s.login.name) {
            Some((l, h)) if l.realm == s.login.realm && same(self.mark(&h).as_bytes(), s.mark.as_bytes()) => {
                Ok(self.who(&l))
            }
            _ => no(&s.login.name, "the user or their password has changed"),
        }
    }

    /// The names of roles in the configuration that nobody has defined.
    pub fn strangers(&self) -> Vec<String> {
        let mut l: Vec<String> = self.engine.cfg.auth.role_names();
        l.sort();
        l.dedup();
        l.retain(|n| builtin(n).is_none() && self.engine.state_get(ROLES, n).is_none());
        l
    }
}

/// The session among the cookies of a request.
pub fn session_in(cookies: &str) -> Option<&str> {
    cookie_in(cookies, COOKIE)
}

pub fn cookie_in<'a>(cookies: &'a str, name: &str) -> Option<&'a str> {
    cookies.split(';').find_map(|c| c.trim().strip_prefix(name)?.strip_prefix('='))
}

/// Writes a file that only its owner can read.
fn write_private(p: &std::path::Path, b: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut f = o.open(p)?;
    f.write_all(b)?;
    Ok(f.sync_all()?)
}

/// Gives the roles of the groups that somebody is in.
pub fn roles_for(groups: &[String], map: &BTreeMap<String, Vec<String>>, all: &[String]) -> Vec<String> {
    let mut l: Vec<String> = all.to_vec();
    for (g, roles) in map {
        if groups.iter().any(|x| x.eq_ignore_ascii_case(g)) {
            l.extend(roles.iter().cloned());
        }
    }
    l.sort();
    l.dedup();
    l
}

/// What a write needs.
pub fn need_of(op: &crate::storage::Op) -> Set {
    use crate::storage::Op;
    match op {
        // Without an id, it never replaces another one.
        Op::Index { id: None, .. } | Op::Index { create: true, .. } => index::CREATE,
        Op::Index { .. } => index::INDEX,
        Op::Update { .. } => index::UPDATE,
        Op::Delete { .. } => index::DELETE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate() {
        let g = Gate::default();
        let l: Vec<_> = (0..AT_ONCE).map(|_| g.enter().unwrap()).collect();
        std::thread::scope(|s| {
            let t: Vec<_> = (0..WAITING).map(|_| s.spawn(|| drop(g.enter().unwrap()))).collect();
            while g.inside.lock().1 < WAITING {
                std::thread::yield_now();
            }
            assert!(g.enter().is_none());
            drop(l);
            t.into_iter().for_each(|t| t.join().unwrap());
        });
        assert_eq!(*g.inside.lock(), (0, 0));
    }

    #[test]
    fn cookies() {
        assert_eq!(session_in("a=b; pudu_session=x.y; c=d"), Some("x.y"));
        assert_eq!(session_in("xpudu_session=x; pudu_sessions=y"), None);
    }

    #[test]
    fn other_nodes_know_the_same() {
        let role = json!({"indices": [
            {"names": ["a"], "privileges": ["read"], "query": {"term": {"x": 1}}, "field_security": {"grant": ["x"]}},
        ]});
        let login = Login { name: "ada".into(), realm: "native".into(), roles: vec!["r".into()] };
        let w = Who::new(
            login,
            vec![role],
            Some(vec![builtin("admin").unwrap()]),
            Some(("1".into(), "k".into())),
        );
        let x = Who::decode(&w.encode()).unwrap();
        assert_eq!((x.rights(), &x.login, &x.key, x.is_all()), (w.rights(), &w.login, &w.key, false));
        let sight = x.on("a", index::READ).unwrap();
        assert_eq!(sight.docs, Some(json!({"term": {"x": 1}})));
        assert!(sight.fields.is_some_and(|f| f.sees("x") && !f.sees("y")));
        assert_eq!((w.simple(), Who::builtin("a", "file", "write").simple()), (None, Some("write")));
    }

    #[test]
    fn groups() {
        let map =
            [("CN=Ops".to_string(), vec!["admin".to_string()]), ("b".into(), vec!["read".into()])].into();
        assert_eq!(roles_for(&["cn=ops".into()], &map, &["read".into()]), ["admin", "read"]);
        assert!(roles_for(&["c".into()], &map, &[]).is_empty());
    }
}
