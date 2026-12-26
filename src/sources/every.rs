//! Inputs that do something again and again: run a command, ask web servers, or only say that they live.

use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use super::times::Times;
use super::{Ctx, Source};
use crate::dates;
use crate::event::{display, Event, Path};
use crate::filters::Opts;
use crate::inputs::Codec;
use crate::net::{basic, ClientTls, Http};
use crate::outputs::tls;

/// More output of a command is cut off.
const LARGEST: u64 = 64 << 20;

/// `schedule` or `interval`, in seconds.
fn times(o: &mut Opts, default: Option<i64>) -> Result<Times> {
    let interval = o.num("interval")?;
    match (o.take("schedule"), interval.or(default)) {
        (Some(Value::Object(m)), _) => {
            let (k, v) = m.iter().next().context("schedule is empty")?;
            match k.as_str() {
                "cron" | "every" => Times::parse(&display(v)),
                k => bail!("schedule: {k} is not supported, only cron and every"),
            }
        }
        (Some(v), _) => Times::parse(&display(&v)),
        (None, Some(n)) => {
            ensure!(n > 0, "interval must be more than 0");
            Ok(Times::Every(n * 1000))
        }
        (None, None) => bail!("one of interval and schedule is needed"),
    }
}

pub struct Exec {
    command: String,
    times: Times,
    target: Option<Path>,
}

impl Exec {
    pub fn new(o: &mut Opts) -> Result<Exec> {
        Ok(Exec {
            command: o.need("command")?,
            times: times(o, None)?,
            target: o.str("target").map(|t| Path::new(&t)),
        })
    }

    fn once(&self, ctx: &Ctx) -> Result<bool> {
        let t = Instant::now();
        let mut c = std::process::Command::new("/bin/sh")
            .args(["-c", &self.command])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .context("cannot run /bin/sh")?;
        let out = c.stdout.take().context("no output")?;
        let reader = std::thread::spawn(move || {
            let mut b = Vec::new();
            let r = out.take(LARGEST).read_to_end(&mut b);
            (b, r)
        });
        while !reader.is_finished() {
            if ctx.stopping() {
                let _ = c.kill();
                let _ = c.wait();
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let (b, r) = reader.join().map_err(|_| anyhow::anyhow!("cannot read the output"))?;
        r?;
        let status = c.wait()?;
        let took = t.elapsed();
        let mut l = ctx.codec.whole(String::from_utf8_lossy(&b).into_owned());
        if b.is_empty() && matches!(ctx.codec, Codec::Plain) {
            // How it ended is worth to be known as well.
            l.push(Event::new(String::new()));
        }
        for e in &mut l {
            if let Some(t) = &self.target {
                if let Some(m) = e.data.shift_remove("message") {
                    e.set(t, m);
                }
            }
            e.set(&Path::new("[process][command_line]"), json!(self.command));
            e.set(&Path::new("[process][exit_code]"), json!(status.code()));
            e.set(&Path::new("[event][duration]"), json!(took.as_nanos() as u64));
        }
        Ok(ctx.send(l, None))
    }
}

/// Does it now, and then whenever it is time.
fn again(ctx: &Ctx, times: &Times, mut f: impl FnMut() -> Result<bool>) {
    let mut first = matches!(times, Times::Every(_));
    while std::mem::take(&mut first) || ctx.wait_for(times) {
        match f() {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => ctx.warn(&e),
        }
    }
}

impl Source for Exec {
    fn identity(&self) -> String {
        self.command.clone()
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        again(&ctx, &self.times, || self.once(&ctx));
    }
}

pub struct Heartbeat {
    message: String,
    interval: i64,
    count: i64,
    sequence: Option<String>,
}

impl Heartbeat {
    pub fn new(o: &mut Opts) -> Result<Heartbeat> {
        o.ignore(&["threads"]);
        let message = o.str("message").unwrap_or_else(|| "ok".into());
        Ok(Heartbeat {
            interval: o.num("interval")?.unwrap_or(60).max(1),
            count: o.num("count")?.unwrap_or(-1),
            // Older configurations say it with the message.
            sequence: match o.str("sequence") {
                Some(s) if s == "none" => None,
                Some(s) => {
                    ensure!(
                        matches!(s.as_str(), "epoch" | "sequence"),
                        "sequence => {s}: expected none, epoch or sequence"
                    );
                    Some(s)
                }
                None => Some(message.clone()).filter(|m| matches!(m.as_str(), "epoch" | "sequence")),
            },
            message,
        })
    }
}

impl Source for Heartbeat {
    fn identity(&self) -> String {
        self.message.clone()
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        let mut n = 0;
        let clock = Path::new("[heartbeat][clock]");
        while self.count < 0 || n < self.count {
            n += 1;
            let mut e = Event::new(self.message.clone());
            match self.sequence.as_deref() {
                Some("epoch") => e.set(&clock, json!(dates::now_ms() / 1000)),
                Some(_) => e.set(&clock, json!(n)),
                None => {}
            }
            if self.sequence.is_some() && matches!(self.message.as_str(), "epoch" | "sequence") {
                e.data.shift_remove("message");
            }
            if !ctx.send(vec![e], None) || !ctx.pause(Duration::from_secs(self.interval as u64)) {
                return;
            }
        }
    }
}

/// A web server that is asked again and again.
struct Page {
    name: String,
    method: String,
    url: String,
    headers: Vec<(String, String)>,
    body: String,
}

pub struct Poller {
    pages: Vec<Page>,
    times: Times,
    http: Http,
    about: Option<Path>,
    target: Option<Path>,
}

impl Poller {
    pub fn new(o: &mut Opts) -> Result<Poller> {
        o.ignore(&[
            "keepalive",
            "automatic_retries",
            "retry_non_idempotent",
            "validate_after_inactivity",
            "pool_max",
            "pool_max_per_route",
            "cookies",
            "socket_timeout",
            "connect_timeout",
        ]);
        ensure!(o.str("proxy").is_none(), "proxy is not supported");
        let (user, password) = (o.str("user"), o.str("password"));
        let login = |u: Option<String>, p: Option<String>| u.map(|u| basic(&u, &p.unwrap_or_default()));
        let all = login(user, password);
        let mut pages = Vec::new();
        for (name, v) in o.pairs("urls")? {
            let mut p =
                Page { name, method: "GET".into(), url: String::new(), headers: vec![], body: String::new() };
            let mut auth = all.clone();
            match v {
                Value::Object(m) => {
                    let mut m = Opts::new(m);
                    m.ignore(&["cookies", "eager", "socket_timeout", "connect_timeout", "request_timeout"]);
                    p.url = m.need("url")?;
                    p.method = m.str("method").unwrap_or_else(|| "get".into()).to_uppercase();
                    p.headers = m.pairs("headers")?.into_iter().map(|(k, v)| (k, display(&v))).collect();
                    p.body = m.str("body").unwrap_or_default();
                    let (mut u, mut w) = (m.str("user"), m.str("password"));
                    for (k, v) in m.pairs("auth")? {
                        match k.as_str() {
                            "user" => u = Some(display(&v)),
                            "password" => w = Some(display(&v)),
                            _ => {}
                        }
                    }
                    auth = login(u, w).or(auth);
                    m.done().with_context(|| format!("urls: {}", p.name))?;
                }
                v => p.url = display(&v),
            }
            ensure!(
                p.url.starts_with("http://") || p.url.starts_with("https://"),
                "urls: {} is no URL",
                p.url
            );
            p.headers.extend(auth.map(|a| ("authorization".to_string(), a)));
            pages.push(p);
        }
        ensure!(!pages.is_empty(), "missing required option 'urls'");
        let timeout = Duration::from_secs(o.num("request_timeout")?.unwrap_or(60).max(1) as u64);
        let redirects = if o.bool("follow_redirects", true)? { 10 } else { 0 };
        let tls: ClientTls = tls(o, true)?.unwrap_or_default();
        Ok(Poller {
            pages,
            times: times(o, None)?,
            http: Http::following(redirects, &tls, timeout)?,
            about: match o.str("metadata_target").as_deref() {
                None | Some("@metadata") => Some(Path::new("[@metadata][input][http_poller]")),
                Some("") => None,
                Some(t) => Some(Path::new(t)),
            },
            target: o.str("target").map(|t| Path::new(&t)),
        })
    }

    fn page(&self, ctx: &Ctx, p: &Page) -> bool {
        let t = Instant::now();
        let h: Vec<(&str, &str)> = p.headers.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        let r = self.http.send(&p.method, &p.url, &h, p.body.as_bytes());
        let mut about = json!({
            "name": p.name,
            "request": {"method": p.method, "url": p.url},
            "runtime_seconds": t.elapsed().as_secs_f64()
        });
        let mut l = match r {
            Ok(a) => {
                about["code"] = json!(a.status);
                let mut l = ctx.codec.whole(String::from_utf8_lossy(&a.body).into_owned());
                if let Some(t) = &self.target {
                    for e in &mut l {
                        let mut d = std::mem::take(&mut e.data);
                        let now = d.shift_remove("@timestamp");
                        e.data.extend(now.map(|n| ("@timestamp".into(), n)));
                        e.set(t, d.into());
                    }
                }
                l
            }
            Err(e) => {
                let mut failure = about.clone();
                failure["error"] = json!(format!("{e:#}"));
                let mut e = Event::from_map(Default::default());
                e.set(&Path::new("http_request_failure"), failure);
                e.tag("_http_request_failure");
                vec![e]
            }
        };
        for e in &mut l {
            if let Some(t) = &self.about {
                e.set(t, about.clone());
            }
        }
        ctx.send(l, None)
    }
}

impl Source for Poller {
    fn identity(&self) -> String {
        self.pages.iter().map(|p| p.url.as_str()).collect::<Vec<_>>().join("\n")
    }

    fn codec(&self) -> &'static str {
        "json"
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        again(&ctx, &self.times, || {
            // A slow one does not hold up the others.
            Ok(std::thread::scope(|s| {
                let l: Vec<_> = self.pages.iter().map(|p| s.spawn(|| self.page(&ctx, p))).collect();
                l.into_iter().all(|h| h.join().unwrap_or(false))
            }))
        });
    }
}
