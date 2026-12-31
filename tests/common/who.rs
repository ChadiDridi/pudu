//! Somebody who uses a server, and what they may do.

use pudu::config::{Config, User};
use serde_json::{json, Value};

use super::{config, dir, T};

pub const PW: &str = "pass-word:1";

/// Somebody who uses a server.
pub struct As<'a>(pub &'a T, pub String);

impl As<'_> {
    pub fn raw(&self, m: &str, p: &str, b: Value) -> (u16, String) {
        let b = match b {
            Value::Null => String::new(),
            Value::String(s) => s,
            v => v.to_string(),
        };
        let h = format!("Authorization: {}\r\nContent-Type: application/json\r\n", self.1);
        let (st, _, b) = self.0.raw(m, p, &b, &h);
        (st, b)
    }

    pub fn req(&self, m: &str, p: &str, b: Value) -> (u16, Value) {
        let (st, b) = self.raw(m, p, b);
        (st, serde_json::from_str(&b).unwrap_or(Value::String(b)))
    }

    #[track_caller]
    pub fn ok(&self, m: &str, p: &str, b: Value) -> Value {
        let (st, v) = self.req(m, p, b);
        assert!(st < 300, "{m} {p}: {st} {v}");
        v
    }

    #[track_caller]
    pub fn no(&self, m: &str, p: &str, b: Value) {
        let (st, v) = self.req(m, p, b.clone());
        assert_eq!(st, 403, "{m} {p} {b}: {v}");
        assert_eq!(v["error"]["type"], "security_exception", "{v}");
    }

    /// The `n` of what a search finds.
    #[track_caller]
    pub fn find(&self, i: &str, b: Value) -> Vec<i64> {
        ns(&self.ok("POST", &format!("/{i}/_search"), b))
    }
}

pub fn ns(r: &Value) -> Vec<i64> {
    let l = r["hits"]["hits"].as_array().unwrap_or_else(|| panic!("{r}"));
    let mut l: Vec<i64> = l.iter().map(|h| h["_source"]["n"].as_i64().unwrap()).collect();
    l.sort();
    l
}

pub fn of<'a>(t: &'a T, user: &str) -> As<'a> {
    As(t, pudu::net::basic(user, PW))
}

pub fn with_root(cfg: &mut Config) {
    // Making one takes a while.
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let hash = HASH.get_or_init(|| pudu::auth::hash(PW).unwrap());
    cfg.auth.users = vec![User::new("root", hash.clone(), "admin")];
}

pub fn server(change: impl Fn(&mut Config)) -> T {
    let d = dir();
    let mut cfg = config(&d);
    with_root(&mut cfg);
    change(&mut cfg);
    T::with(cfg, d)
}

/// Makes a user with a role of the same name.
pub fn add(t: &T, name: &str, role: Value) {
    let root = of(t, "root");
    root.ok("PUT", &format!("/_security/role/{name}"), role);
    root.ok("PUT", &format!("/_security/user/{name}"), json!({"password": PW, "roles": [name]}));
}

pub fn can(names: &[&str], privileges: &[&str]) -> Value {
    json!({"indices": [{"names": names, "privileges": privileges}]})
}

pub fn keys(v: &Value) -> Vec<&str> {
    let mut l: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    l.sort();
    l
}
