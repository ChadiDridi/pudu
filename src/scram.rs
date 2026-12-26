//! Proves to a server that a password is known without saying it (SCRAM, RFC 5802), as Kafka and
//! PostgreSQL want it.

use std::num::NonZeroU32;

use anyhow::{bail, ensure, Context, Result};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ring::{digest, hmac, pbkdf2};

#[derive(Clone, Copy)]
pub enum Hash {
    Sha256,
    Sha512,
}

pub struct Scram<'a> {
    hash: Hash,
    password: &'a str,
    nonce: String,
    first: String,
}

impl<'a> Scram<'a> {
    /// The other value is the first message.
    pub fn new(hash: Hash, user: &str, password: &'a str) -> Result<(Scram<'a>, String)> {
        let nonce = B64.encode(crate::security::secret::<18>()?);
        Ok(Self::with(hash, user, password, nonce))
    }

    fn with(hash: Hash, user: &str, password: &'a str, nonce: String) -> (Scram<'a>, String) {
        let first = format!("n={},r={nonce}", user.replace('=', "=3D").replace(',', "=2C"));
        let say = format!("n,,{first}");
        (Scram { hash, password, nonce, first }, say)
    }

    /// The second message, and how the last one of the server has to begin.
    pub fn answer(&self, server: &str) -> Result<(String, String)> {
        let get = |k: &str| server.split(',').find_map(|p| p.strip_prefix(k)).context("bad SCRAM answer");
        let (r, s, i) = (get("r=")?, get("s=")?, get("i=")?);
        ensure!(r.starts_with(&self.nonce) && r.len() > self.nonce.len(), "bad SCRAM nonce");
        let rounds: u32 = i.parse()?;
        let Some(rounds) = NonZeroU32::new(rounds).filter(|r| r.get() <= 1_000_000) else {
            bail!("bad SCRAM iteration count");
        };
        let (stretch, mac, sha, len) = match self.hash {
            Hash::Sha256 => (pbkdf2::PBKDF2_HMAC_SHA256, hmac::HMAC_SHA256, &digest::SHA256, 32),
            Hash::Sha512 => (pbkdf2::PBKDF2_HMAC_SHA512, hmac::HMAC_SHA512, &digest::SHA512, 64),
        };
        let mut salted = vec![0; len];
        pbkdf2::derive(stretch, rounds, &B64.decode(s)?, self.password.as_bytes(), &mut salted);
        let sign = |key: &[u8], m: &[u8]| hmac::sign(&hmac::Key::new(mac, key), m);
        let key = sign(&salted, b"Client Key");
        let last = format!("c=biws,r={r}");
        let all = format!("{},{server},{last}", self.first);
        let signature = sign(digest::digest(sha, key.as_ref()).as_ref(), all.as_bytes());
        let proof: Vec<u8> = key.as_ref().iter().zip(signature.as_ref()).map(|(a, b)| a ^ b).collect();
        let want = sign(sign(&salted, b"Server Key").as_ref(), all.as_bytes());
        Ok((format!("{last},p={}", B64.encode(proof)), format!("v={}", B64.encode(want))))
    }

    /// Whether the server knows the password too.
    pub fn check(want: &str, last: &str) -> Result<()> {
        ensure!(last.split(',').any(|p| p == want), "the server does not know the password either");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example of RFC 7677.
    #[test]
    fn known() {
        let (s, first) = Scram::with(Hash::Sha256, "user", "pencil", "rOprNGfwEbeRWgbNEkqO".into());
        assert_eq!(first, "n,,n=user,r=rOprNGfwEbeRWgbNEkqO");
        let server = "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let (last, want) = s.answer(server).unwrap();
        assert!(last.ends_with(",p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="), "{last}");
        Scram::check(&want, "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=").unwrap();
        assert!(Scram::check(&want, "v=6rriTRBi23WpRR").is_err());
        assert!(s.answer("r=other,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096").is_err());
    }
}
