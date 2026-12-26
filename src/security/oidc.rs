//! Lets another server say who somebody is: Keycloak, Entra ID, Okta, Google and others that speak
//! OpenID Connect. People log in there with their browser and come back with a code. Programs can
//! send tokens from there with their requests.

use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, ensure, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use parking_lot::Mutex;
use ring::signature as sig;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{roles_for, secret, sha, Login};
use crate::config;
use crate::dates::now_ms;
use crate::net::{basic, ClientTls, Http};
use crate::outputs::url_encode;

/// Clocks differ by this much, in seconds.
const LEEWAY: i64 = 60;
/// How long a login may take, in milliseconds.
pub const PATIENCE: i64 = 10 * 60_000;

/// What the other server says about itself.
#[derive(Clone, Deserialize)]
struct About {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    userinfo_endpoint: Option<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
}

pub struct Oidc {
    cfg: config::Oidc,
    http: Http,
    about: Mutex<Option<(Instant, About)>>,
    /// Its keys, and when they were asked for.
    keys: Mutex<Option<(Instant, Vec<Value>)>>,
}

/// What the browser keeps between leaving for the other server and coming back.
#[derive(Serialize, Deserialize)]
pub struct Trip {
    state: String,
    nonce: String,
    verifier: String,
    pub until: i64,
}

/// The parts of a signed token. Nothing of it is known to be true.
struct Token<'a> {
    signed: &'a str,
    head: Value,
    claims: Value,
    signature: Vec<u8>,
}

fn part(s: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(s.trim_end_matches('=')).context("it is not a signed token")
}

impl Token<'_> {
    fn parse(t: &str) -> Result<Token<'_>> {
        let (signed, signature) = t.rsplit_once('.').context("it is not a signed token")?;
        let (head, claims) = signed.split_once('.').context("it is not a signed token")?;
        Ok(Token {
            signed,
            head: serde_json::from_slice(&part(head)?)?,
            claims: serde_json::from_slice(&part(claims)?)?,
            signature: part(signature)?,
        })
    }

    /// Whether it was signed with this key.
    fn is_by(&self, key: &Value) -> bool {
        let bytes = |k: &str| key[k].as_str().and_then(|s| part(s).ok());
        let m = self.signed.as_bytes();
        // The algorithm has to be one for this kind of key, whatever the token says.
        if key["alg"].as_str().is_some_and(|a| self.head["alg"] != a) || key["use"] == "enc" {
            return false;
        }
        let rsa = |p: &'static sig::RsaParameters| {
            let (Some(n), Some(e)) = (bytes("n"), bytes("e")) else { return false };
            sig::RsaPublicKeyComponents { n: &n, e: &e }.verify(p, m, &self.signature).is_ok()
        };
        let ec = |p: &'static sig::EcdsaVerificationAlgorithm, curve: &str| {
            let (Some(x), Some(y)) = (bytes("x"), bytes("y")) else { return false };
            let point = [&[4][..], &x, &y].concat();
            key["crv"] == curve && sig::UnparsedPublicKey::new(p, point).verify(m, &self.signature).is_ok()
        };
        match (self.head["alg"].as_str().unwrap_or(""), key["kty"].as_str().unwrap_or("")) {
            ("RS256", "RSA") => rsa(&sig::RSA_PKCS1_2048_8192_SHA256),
            ("RS384", "RSA") => rsa(&sig::RSA_PKCS1_2048_8192_SHA384),
            ("RS512", "RSA") => rsa(&sig::RSA_PKCS1_2048_8192_SHA512),
            ("PS256", "RSA") => rsa(&sig::RSA_PSS_2048_8192_SHA256),
            ("PS384", "RSA") => rsa(&sig::RSA_PSS_2048_8192_SHA384),
            ("PS512", "RSA") => rsa(&sig::RSA_PSS_2048_8192_SHA512),
            ("ES256", "EC") => ec(&sig::ECDSA_P256_SHA256_FIXED, "P-256"),
            ("ES384", "EC") => ec(&sig::ECDSA_P384_SHA384_FIXED, "P-384"),
            ("EdDSA", "OKP") => {
                let Some(x) = bytes("x") else { return false };
                key["crv"] == "Ed25519"
                    && sig::UnparsedPublicKey::new(&sig::ED25519, x).verify(m, &self.signature).is_ok()
            }
            _ => false,
        }
    }
}

/// Checks what a token with a good signature says. `ours` are the names it may be meant for.
fn valid(c: &Value, issuer: &str, ours: &[&str], now: i64) -> Result<()> {
    ensure!(c["iss"] == issuer, "it is from {} and not from {issuer}", c["iss"]);
    let aud: Vec<&str> = match &c["aud"] {
        Value::String(s) => vec![s],
        Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    ensure!(aud.iter().any(|a| ours.contains(a)), "it is meant for {} and not for {ours:?}", c["aud"]);
    let time = |k: &str| c[k].as_f64().map(|t| t as i64);
    let end = time("exp").context("it has no end")?;
    ensure!(end + LEEWAY > now, "it has expired");
    ensure!(time("nbf").is_none_or(|t| t - LEEWAY <= now), "it is not valid yet");
    Ok(())
}

/// The value at a path such as `realm_access.roles`. A name that has dots itself is found as well.
fn at<'a>(c: &'a Value, path: &str) -> &'a Value {
    match c.get(path) {
        Some(v) => v,
        None => path.split('.').fold(c, |v, k| &v[k]),
    }
}

impl Oidc {
    pub fn new(cfg: config::Oidc) -> Result<Oidc> {
        let secure = |u: &str| u.starts_with("https://") || u.starts_with("http://");
        ensure!(secure(&cfg.issuer), "auth.oidc.issuer must be a URL");
        ensure!(!cfg.client_id.is_empty(), "auth.oidc.client_id is missing");
        if let Some(u) = &cfg.redirect_url {
            ensure!(
                secure(u) && u.ends_with("/_security/oidc/callback"),
                "auth.oidc.redirect_url must be the address of this server with /_security/oidc/callback"
            );
        }
        let tls = ClientTls { ca: cfg.ca.clone(), insecure: cfg.insecure, identity: None };
        let http = Http::new(&tls, Duration::from_secs(10))?;
        Ok(Oidc { cfg, http, about: Default::default(), keys: Default::default() })
    }

    /// Whether people can log in there with their browser.
    pub fn has_login(&self) -> bool {
        self.cfg.redirect_url.is_some()
    }

    /// The name for the button.
    pub fn title(&self) -> &str {
        &self.cfg.title
    }

    /// Whether the cookies belong to an encrypted connection.
    pub fn is_secure(&self) -> bool {
        self.cfg.redirect_url.as_ref().is_some_and(|u| u.starts_with("https://"))
    }

    fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<Value> {
        let a = self.http.send("GET", url, headers, b"")?;
        ensure!(a.status == 200, "GET {url}: status {}", a.status);
        serde_json::from_slice(&a.body).with_context(|| format!("GET {url}"))
    }

    fn about(&self) -> Result<About> {
        let mut l = self.about.lock();
        if let Some((_, a)) = l.as_ref().filter(|(t, _)| t.elapsed() < Duration::from_secs(3600)) {
            return Ok(a.clone());
        }
        let url = format!("{}/.well-known/openid-configuration", self.cfg.issuer.trim_end_matches('/'));
        let a: About = serde_json::from_value(self.get(&url, &[])?).with_context(|| url.clone())?;
        ensure!(a.issuer == self.cfg.issuer, "{url} is about {} and not {}", a.issuer, self.cfg.issuer);
        *l = Some((Instant::now(), a.clone()));
        Ok(a)
    }

    /// Checks who signed a token.
    fn verified<'a>(&self, t: &'a str) -> Result<Token<'a>> {
        let t = Token::parse(t)?;
        let id = &t.head["kid"];
        let about = self.about()?;
        let mut keys = self.keys.lock();
        for again in [false, true] {
            let age = keys.as_ref().map(|k| k.0.elapsed());
            // Keys change now and then. But whoever sends nonsense must not make this ask all the time.
            let old = Duration::from_secs(if again { 30 } else { 600 });
            if age.is_none_or(|a| a > old) {
                let v = self.get(&about.jwks_uri, &[])?;
                *keys = Some((Instant::now(), v["keys"].as_array().cloned().unwrap_or_default()));
            }
            let l = keys.as_ref().map_or(&[][..], |k| &k.1);
            let fits = |k: &&Value| id.is_null() || k["kid"].is_null() || k["kid"] == *id;
            if l.iter().filter(fits).any(|k| t.is_by(k)) {
                return Ok(t);
            }
        }
        bail!("nobody known has signed it")
    }

    /// Who the claims are about, and how long they are good for.
    fn login(&self, c: &Value) -> Result<(Login, Duration)> {
        let name = at(c, &self.cfg.name_claim).as_str().or(c["sub"].as_str()).filter(|n| !n.is_empty());
        let groups: Vec<String> = match at(c, &self.cfg.groups_claim) {
            Value::Array(a) => a.iter().filter_map(Value::as_str).map(Into::into).collect(),
            Value::String(s) => s.split([',', ' ']).map(Into::into).collect(),
            _ => vec![],
        };
        let login = Login {
            name: name.context("it does not say who it is about")?.into(),
            realm: "oidc".into(),
            roles: roles_for(&groups, &self.cfg.roles, &self.cfg.default_roles),
        };
        let left = c["exp"].as_f64().map_or(0, |t| t as i64) + LEEWAY - now_ms() / 1000;
        Ok((login, Duration::from_secs(left.max(0) as u64)))
    }

    /// Checks a token that came with a request.
    pub fn token(&self, t: &str) -> Result<(Login, Duration)> {
        let t = self.verified(t)?;
        let mut ours: Vec<&str> = self.cfg.audiences.iter().map(String::as_str).collect();
        if ours.is_empty() {
            ours.push(&self.cfg.client_id);
        }
        valid(&t.claims, &self.cfg.issuer, &ours, now_ms() / 1000)?;
        self.login(&t.claims)
    }

    /// Where to send a browser, and what it has to remember.
    pub fn begin(&self) -> Result<(String, Trip)> {
        let back = self.cfg.redirect_url.as_ref().context("auth.oidc.redirect_url is missing")?;
        let random = || Ok::<_, anyhow::Error>(URL_SAFE_NO_PAD.encode(secret::<32>()?));
        let trip =
            Trip { state: random()?, nonce: random()?, verifier: random()?, until: now_ms() + PATIENCE };
        let to = self.about()?.authorization_endpoint;
        let params = [
            ("response_type", "code"),
            ("client_id", &self.cfg.client_id),
            ("redirect_uri", back),
            ("scope", &self.cfg.scopes.join(" ")),
            ("state", &trip.state),
            ("nonce", &trip.nonce),
            ("code_challenge", &URL_SAFE_NO_PAD.encode(sha(&trip.verifier))),
            ("code_challenge_method", "S256"),
        ];
        let q: Vec<String> = params.iter().map(|(k, v)| format!("{k}={}", url_encode(v))).collect();
        Ok((format!("{to}{}{}", if to.contains('?') { '&' } else { '?' }, q.join("&")), trip))
    }

    /// Turns the code that a browser came back with into a name.
    pub fn end(&self, trip: &Trip, state: &str, code: &str) -> Result<Login> {
        ensure!(
            crate::auth::same(trip.state.as_bytes(), state.as_bytes()),
            "the browser did not come from here"
        );
        ensure!(trip.until > now_ms(), "logging in took too long");
        let about = self.about()?;
        let back = self.cfg.redirect_url.as_deref().unwrap_or("");
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", back),
            ("code_verifier", &trip.verifier),
        ];
        let mut headers = vec![("content-type", "application/x-www-form-urlencoded")];
        let (id, auth);
        match &self.cfg.client_secret {
            None => form.push(("client_id", &self.cfg.client_id)),
            Some(s) => {
                let known = &about.token_endpoint_auth_methods_supported;
                if known.is_empty() || known.iter().any(|m| m == "client_secret_basic") {
                    id = (url_encode(&self.cfg.client_id), url_encode(s));
                    auth = basic(&id.0, &id.1);
                    headers.push(("authorization", &auth));
                } else {
                    form.extend([("client_id", self.cfg.client_id.as_str()), ("client_secret", s)]);
                }
            }
        }
        let body: Vec<String> = form.iter().map(|(k, v)| format!("{k}={}", url_encode(v))).collect();
        let a = self.http.send("POST", &about.token_endpoint, &headers, body.join("&").as_bytes())?;
        let v: Value = serde_json::from_slice(&a.body).unwrap_or_default();
        if a.status != 200 {
            bail!(
                "the login server refuses the code: status {} {} {}",
                a.status,
                v["error"],
                v["error_description"]
            );
        }
        let t = self.verified(v["id_token"].as_str().context("the login server gave no id_token")?)?;
        let mut c = t.claims;
        valid(&c, &self.cfg.issuer, &[&self.cfg.client_id], now_ms() / 1000)?;
        let mine = c["azp"].is_null() || c["azp"] == self.cfg.client_id.as_str();
        ensure!(mine, "the token was made for {}", c["azp"]);
        ensure!(c["nonce"] == trip.nonce.as_str(), "the token belongs to another login");
        // Some only say there which groups somebody is in.
        if let (true, Some(url), Some(access)) =
            (at(&c, &self.cfg.groups_claim).is_null(), &about.userinfo_endpoint, v["access_token"].as_str())
        {
            let more = self.get(url, &[("authorization", &format!("Bearer {access}"))])?;
            ensure!(more["sub"] == c["sub"], "the login server speaks of somebody else");
            if let (Some(c), Some(more)) = (c.as_object_mut(), more.as_object()) {
                more.iter().for_each(|(k, v)| {
                    c.entry(k).or_insert_with(|| v.clone());
                });
            }
        }
        Ok(self.login(&c).map_err(|e| anyhow!("the token: {e:#}"))?.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn claims() {
        let ok = json!({"iss": "i", "aud": ["x", "me"], "exp": 1000});
        let with = |k: &str, v: Value| {
            let mut c = ok.clone();
            c[k] = v;
            c
        };
        valid(&ok, "i", &["me"], 1000).unwrap();
        valid(&with("aud", json!("me")), "i", &["me"], 1000).unwrap();
        for c in [
            with("iss", json!("j")),
            with("iss", json!("i/")),
            with("aud", json!("you")),
            with("aud", Value::Null),
            with("exp", json!(900)),
            with("exp", Value::Null),
            with("exp", json!("2000")),
            with("nbf", json!(1100)),
        ] {
            assert!(valid(&c, "i", &["me"], 1000).is_err(), "{c}");
        }
        let c = json!({"realm_access": {"roles": ["a"]}, "https://x.org/groups": ["b"]});
        assert_eq!(
            (at(&c, "realm_access.roles"), at(&c, "https://x.org/groups")),
            (&json!(["a"]), &json!(["b"]))
        );
    }

    /// The example of RFC 7515, appendix A.3, and what must not pass for it.
    #[test]
    fn signatures() {
        let t = "eyJhbGciOiJFUzI1NiJ9.eyJpc3MiOiJqb2UiLA0KICJleHAiOjEzMDA4MTkzODAsDQogImh0dHA6Ly9leGFtcGxlLmNvbS9pc19yb290Ijp0cnVlfQ.DtEhU3ljbEg8L38VWAfUAqOyKAM6-Xx-F4GawxaepmXFCgfTjDxw5djxLa8ISlSApmWQxfKTUJqPP3-Kg6NU1Q";
        let key = json!({"kty": "EC", "crv": "P-256",
            "x": "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
            "y": "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0"});
        assert!(Token::parse(t).unwrap().is_by(&key));
        let mut other = key.clone();
        other["alg"] = json!("ES384");
        assert!(!Token::parse(t).unwrap().is_by(&other));
        let (head, rest) = t.split_once('.').unwrap();
        let (claims, signature) = rest.split_once('.').unwrap();
        let enc = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
        for bad in [
            format!("{head}.{}.{signature}", enc(json!({"iss": "joe"}))),
            format!("{}.{claims}.{signature}", enc(json!({"alg": "HS256"}))),
            format!("{}.{claims}.", enc(json!({"alg": "none"}))),
            format!("{head}.{claims}."),
        ] {
            assert!(!Token::parse(&bad).unwrap().is_by(&key), "{bad}");
        }
        assert!(Token::parse("a.b").is_err() && Token::parse("").is_err());
    }
}
