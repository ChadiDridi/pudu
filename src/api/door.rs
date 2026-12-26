//! What is answered to those who have not said yet who they are, and what is written down about
//! those who have.

use std::sync::Arc;

use anyhow::Result;
use axum::extract::ConnectInfo;
use axum::http::{header, request::Parts, Method};
use serde_json::{json, Value};

use super::{failure, not_found, ok, App, Reply};
use crate::config::Watch;
use crate::error::EsError;
use crate::filters::url_decode;
use crate::net::Peer;
use crate::outputs::url_encode;
use crate::security::audit::Event;
use crate::security::rights::cluster;
use crate::security::{all_denied, cookie_in, oidc, Login, Refused, Who, COOKIE};
use crate::ui;

/// Requests of the user interface have this header.
pub(super) const UI: &str = "x-pudu-ui";
/// The cookie of a browser that went to another server to log in.
const TRIP: &str = "pudu_trip";

/// Whether a request is answered here, and to anybody.
pub(super) fn is_open(m: &Method, path: &str) -> bool {
    match path {
        "/_pudu/login" => m != Method::DELETE,
        "/_pudu/logout" => m == Method::POST,
        "/_ui" | "/favicon.ico" | "/_security/oidc/login" | "/_security/oidc/callback" => {
            m == Method::GET || m == Method::HEAD
        }
        p => p.starts_with("/_ui/") && (m == Method::GET || m == Method::HEAD),
    }
}

fn header_of<'a>(p: &'a Parts, h: &str) -> &'a str {
    p.headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("")
}

/// The address a request came from, and where a proxy says it did.
fn from(p: &Parts) -> String {
    let peer = p.extensions.get::<ConnectInfo<Peer>>().map(|c| c.0 .0.ip().to_string()).unwrap_or_default();
    match header_of(p, "x-forwarded-for") {
        "" => peer,
        f => format!("{peer} for {f}"),
    }
}

fn event<'a>(p: &'a Parts, from: &'a str) -> Event<'a> {
    Event { from, method: p.method.as_str(), path: p.uri.path(), ..Default::default() }
}

/// The answer to somebody who could not prove who they are.
pub(super) fn refused(app: &App, p: &Parts, r: &Refused) -> Reply {
    if let Some(a) = &app.audit {
        let from = from(p);
        let status = if r.busy { 429 } else { 401 };
        a.write(Watch::Failed, &Event { name: &r.name, why: &r.why, status, ..event(p, &from) });
    }
    let e = if r.busy {
        EsError::new(429, "es_rejected_execution_exception", r.why.clone())
    } else {
        EsError::new(401, "security_exception", "missing or wrong user name and password")
    };
    failure(&e.into())
}

/// Writes down what became of a request.
pub(super) fn note(app: &App, p: &Parts, who: &Who, writes: bool, status: u16) {
    let denied = all_denied();
    let Some(a) = &app.audit else { return };
    let from = from(p);
    let of = |why| Event { who: Some(who), status, why, ..event(p, &from) };
    if status == 403 || !denied.is_empty() {
        return a.write(Watch::Denied, &of(&denied.join(", ")));
    }
    if writes && status < 400 && p.uri.path().starts_with("/_security/") && a.wants(Watch::Security) {
        return a.write(Watch::Security, &of(""));
    }
    if writes && a.wants(Watch::Changes) {
        a.write(Watch::Changes, &of(""));
    } else {
        a.write(Watch::All, &of(""));
    }
}

fn redirect(to: String, cookies: Vec<String>) -> Reply {
    let mut more = vec![("location", to), ("cache-control", "no-store".to_string())];
    more.extend(cookies.into_iter().map(|c| ("set-cookie", c)));
    Reply { status: 302, ctype: "text/plain", body: vec![], csp: false, more }
}

/// A cookie that scripts cannot read, and that other sites cannot use. An empty one is deleted.
fn cookie(name: &str, value: &str, seconds: i64, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={seconds}{secure}")
}

pub(super) fn answer(app: &Arc<App>, p: &Parts, body: &[u8]) -> Result<Reply> {
    let path = p.uri.path();
    // A proxy in front may speak TLS for this server.
    let https = app.engine.cfg.tls.cert.is_some() || header_of(p, "x-forwarded-proto") == "https";
    let cookies = header_of(p, header::COOKIE.as_str());
    match (p.method.as_str(), path) {
        (_, "/favicon.ico") => {
            Ok(Reply { status: 204, ctype: "image/x-icon", body: vec![], csp: false, more: vec![] })
        }
        ("GET" | "HEAD", "/_pudu/login") => {
            let auth = Some(header_of(p, header::AUTHORIZATION.as_str())).filter(|a| !a.is_empty());
            let who = if auth.is_some() || cookie_in(cookies, COOKIE).is_some() || !app.users.is_on() {
                app.users.check(auth, Some(cookies)).ok()
            } else {
                None
            };
            let sso = app.users.oidc.as_ref().filter(|o| o.has_login()).map(|o| o.title());
            ok(json!({
                "on": app.users.is_on(), "sso": sso, "user": who.map(|w| about(&w, auth.is_none()))
            }))
        }
        (_, "/_pudu/login") => {
            let v: Value = serde_json::from_slice(body).unwrap_or_default();
            let (Some(name), Some(password)) = (v["username"].as_str(), v["password"].as_str()) else {
                let m = "[username] and [password] are needed";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            };
            if !app.users.is_on() {
                let m = "this server lets everybody in";
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            match app.users.password(name, password) {
                Ok(login) => {
                    let (who, c) = begin(app, p, login, https);
                    let mut r = ok(json!({ "user": about(&who, true) }))?;
                    r.more.push(("set-cookie", c));
                    Ok(r)
                }
                Err(r) => Ok(refused(app, p, &r)),
            }
        }
        (_, "/_pudu/logout") => {
            let mut r = ok(json!({"acknowledged": true}))?;
            r.more.push(("set-cookie", cookie(COOKIE, "", 0, https)));
            Ok(r)
        }
        (_, "/_security/oidc/login") => {
            let o = app.users.oidc.as_ref().filter(|o| o.has_login()).ok_or_else(not_found)?;
            match o.begin() {
                Ok((to, trip)) => {
                    let c = cookie(TRIP, &app.users.seal(TRIP, &trip), oidc::PATIENCE / 1000, o.is_secure());
                    Ok(redirect(to, vec![c]))
                }
                Err(e) => Ok(lost(app, p, &e, https)),
            }
        }
        (_, "/_security/oidc/callback") => {
            let o = app.users.oidc.as_ref().filter(|o| o.has_login()).ok_or_else(not_found)?;
            let q = p.uri.query().unwrap_or("");
            let param = |k: &str| {
                let v = q.split('&').find_map(|p| p.strip_prefix(k)?.strip_prefix('='));
                v.and_then(|v| url_decode(v, true)).unwrap_or_default()
            };
            let end = || -> Result<Login> {
                let e = param("error");
                anyhow::ensure!(e.is_empty(), "the login server says: {e} {}", param("error_description"));
                let trip = cookie_in(cookies, TRIP).and_then(|c| app.users.unseal::<oidc::Trip>(TRIP, c));
                let trip =
                    trip.ok_or_else(|| anyhow::anyhow!("this browser did not begin to log in here"))?;
                o.end(&trip, &param("state"), &param("code"))
            };
            match end() {
                Ok(login) => {
                    let c = begin(app, p, login, https || o.is_secure()).1;
                    Ok(redirect("/_ui/".into(), vec![c, cookie(TRIP, "", 0, o.is_secure())]))
                }
                Err(e) => Ok(lost(app, p, &e, https)),
            }
        }
        _ => {
            let (ctype, body) =
                ui::file(path.trim_start_matches("/_ui").trim_start_matches('/')).ok_or_else(not_found)?;
            Ok(Reply { status: 200, ctype, body: body.to_vec(), csp: true, more: vec![] })
        }
    }
}

/// Begins a session.
fn begin(app: &App, p: &Parts, login: Login, secure: bool) -> (Arc<Who>, String) {
    let who = app.users.who(&login);
    if let Some(a) = &app.audit {
        let from = from(p);
        a.write(Watch::Login, &Event { who: Some(&who), status: 200, ..event(p, &from) });
    }
    let seconds = i64::from(app.engine.cfg.auth.session_hours) * 3600;
    (who, cookie(COOKIE, &app.users.open(login), seconds, secure))
}

/// Back to the page to log in, with what went wrong.
fn lost(app: &App, p: &Parts, e: &anyhow::Error, secure: bool) -> Reply {
    let why = format!("{e:#}");
    eprintln!("error: OpenID Connect: {why}");
    refused(app, p, &Refused { name: String::new(), why: why.clone(), busy: false });
    let short: String = why.chars().take(300).collect();
    redirect(format!("/_ui/?sso_error={}", url_encode(&short)), vec![cookie(TRIP, "", 0, secure)])
}

/// What the user interface has to know about somebody, to show what they can do.
fn about(w: &Who, session: bool) -> Value {
    json!({
        "name": w.login.name, "realm": w.login.realm, "roles": w.login.roles, "session": session,
        "everything": w.is_all(),
        "can": {
            "monitor": w.cluster(cluster::MONITOR), "manage": w.cluster(cluster::MANAGE),
            "save": w.cluster(cluster::SAVED), "alerts": w.cluster(cluster::WATCH_READ),
            "change_alerts": w.cluster(cluster::WATCH), "backups": w.cluster(cluster::SNAPS_READ),
            "users": w.cluster(cluster::SECURITY_READ), "change_users": w.cluster(cluster::SECURITY),
            "keys": w.cluster(cluster::KEYS | cluster::OWN_KEYS),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn little_is_open() {
        let get = |p| is_open(&Method::GET, p);
        assert!(get("/_ui") && get("/_ui/app.js") && get("/_pudu/login") && get("/favicon.ico"));
        for p in [
            "/",
            "/_uix",
            "/_search",
            "/_security/user",
            "/_pudu/login/x",
            "//_ui/",
            "/a/_ui/",
            "/_pudu/logout",
        ] {
            assert!(!get(p), "{p}");
        }
        assert!(is_open(&Method::POST, "/_pudu/login") && !is_open(&Method::POST, "/_ui/x"));
        assert!(!is_open(&Method::PUT, "/_security/oidc/login"));
    }
}
