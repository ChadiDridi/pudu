//! HTTP basic authentication with salted, stretched password hashes.

use std::collections::HashMap;

use base64::Engine as _;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::config::{Auth, Role};

const ROUNDS: u32 = 100_000;

/// HMAC-SHA256 with a key that is used more than once.
pub fn hmac(key: &[u8]) -> impl Fn(&[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new_with_prefix(block.map(|b| b ^ 0x36));
    let outer = Sha256::new_with_prefix(block.map(|b| b ^ 0x5c));
    move |m| outer.clone().chain_update(inner.clone().chain_update(m).finalize()).finalize().into()
}

/// PBKDF2-HMAC-SHA256 with one block of output.
pub fn stretch(password: &str, salt: &[u8], rounds: u32) -> [u8; 32] {
    let hmac = hmac(password.as_bytes());
    let mut u = hmac(&[salt, &1u32.to_be_bytes()].concat());
    let mut out = u;
    for _ in 1..rounds {
        u = hmac(&u);
        out.iter_mut().zip(u).for_each(|(o, x)| *o ^= x);
    }
    out
}

pub fn hash(password: &str) -> std::io::Result<String> {
    use std::io::Read;
    let mut salt = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut salt)?;
    let b = base64::engine::general_purpose::STANDARD_NO_PAD;
    Ok(format!("pbkdf2-sha256${ROUNDS}${}${}", b.encode(salt), b.encode(stretch(password, &salt, ROUNDS))))
}

fn verify(password: &str, stored: &str) -> bool {
    let b = base64::engine::general_purpose::STANDARD_NO_PAD;
    let p: Vec<&str> = stored.split('$').collect();
    let ["pbkdf2-sha256", rounds, salt, want] = p[..] else {
        return false;
    };
    let (Ok(rounds), Ok(salt), Ok(want)) = (rounds.parse(), b.decode(salt), b.decode(want)) else {
        return false;
    };
    let got = stretch(password, &salt, rounds);
    // No early exit, so that timing says nothing about the hash.
    want.len() == got.len() && want.iter().zip(got).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

pub struct Users {
    cfg: Auth,
    /// Digests of headers that were accepted: stretching on every request would be slow.
    known: Mutex<HashMap<[u8; 32], Role>>,
}

impl Users {
    pub fn new(cfg: Auth) -> Users {
        Users { cfg, known: Mutex::new(HashMap::new()) }
    }

    /// The role of a request, `None` when it has to be refused.
    pub fn check(&self, header: Option<&str>) -> Option<Role> {
        if self.cfg.users.is_empty() {
            return Some(Role::Admin);
        }
        let header = header?;
        let key: [u8; 32] = Sha256::digest(header).into();
        if let Some(r) = self.known.lock().get(&key) {
            return Some(*r);
        }
        let raw = header.get(..6).filter(|s| s.eq_ignore_ascii_case("basic ")).map(|_| header[6..].trim())?;
        let raw = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(raw).ok()?).ok()?;
        let (name, password) = raw.split_once(':')?;
        match self.cfg.users.iter().find(|u| u.name == name) {
            Some(u) if verify(password, &u.password_hash) => {
                self.known.lock().insert(key, u.role);
                Some(u.role)
            }
            Some(_) => None,
            None => {
                // Same cost as for a user that exists.
                stretch(password, b"0123456789abcdef", ROUNDS);
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::User;

    #[test]
    fn known_answer() {
        // RFC 7914, section 11.
        let hex: String = stretch("passwd", b"salt", 1).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc");
    }

    #[test]
    fn users() {
        let u = User { name: "ada".into(), password_hash: hash("p:w").unwrap(), role: Role::Write };
        let users = Users::new(Auth { users: vec![u], ..Default::default() });
        let h = |s: &str| format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(s));
        assert_eq!(users.check(Some(&h("ada:p:w"))), Some(Role::Write));
        assert_eq!(users.check(Some(&h("ada:p:w"))), Some(Role::Write));
        assert_eq!(users.check(Some(&h("ada:no"))), None);
        assert_eq!(users.check(Some(&h("bob:p:w"))), None);
        assert_eq!(users.check(Some("Basic é")), None);
        assert_eq!(users.check(None), None);
    }
}
