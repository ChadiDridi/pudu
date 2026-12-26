//! Salted, stretched password hashes.

use base64::Engine as _;
use sha2::{Digest, Sha256};

pub const ROUNDS: u32 = 100_000;

/// HMAC-SHA256 with a key that is used more than once.
pub fn hmac(key: &[u8]) -> impl Fn(&[u8]) -> [u8; 32] + Send + Sync + 'static {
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

/// Rounds, salt and result of a hash.
fn parts(stored: &str) -> Option<(u32, Vec<u8>, Vec<u8>)> {
    let b = base64::engine::general_purpose::STANDARD_NO_PAD;
    let p: Vec<&str> = stored.split('$').collect();
    let ["pbkdf2-sha256", rounds, salt, want] = p[..] else { return None };
    let l = (rounds.parse().ok()?, b.decode(salt).ok()?, b.decode(want).ok()?);
    // More rounds than this would keep the server from its work.
    ((1..=10_000_000).contains(&l.0) && l.2.len() == 32).then_some(l)
}

/// Whether this is something that `hash` could have made.
pub fn is_hash(s: &str) -> bool {
    parts(s).is_some()
}

/// Compares secrets. No early exit, so that the time it takes says nothing about them.
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |d, (a, b)| d | (a ^ b)) == 0
}

pub fn verify(password: &str, stored: &str) -> bool {
    parts(stored).is_some_and(|(rounds, salt, want)| same(&want, &stretch(password, &salt, rounds)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_answer() {
        // RFC 7914, section 11.
        let hex: String = stretch("passwd", b"salt", 1).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc");
    }

    #[test]
    fn hashes() {
        let h = hash("p:w").unwrap();
        assert!(is_hash(&h) && verify("p:w", &h) && !verify("p:x", &h) && !verify("", &h));
        assert_ne!(h, hash("p:w").unwrap());
        for bad in ["", "p:w", "pbkdf2-sha256$0$AA$AA", "pbkdf2-sha256$1$AA$", "bcrypt$1$AA$AA"] {
            assert!(!is_hash(bad) && !verify("", bad), "{bad}");
        }
    }
}
