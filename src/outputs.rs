//! Pipeline outputs that send events to other systems.
//!
//! Each one keeps a connection open and speaks just enough of a protocol to deliver batches and
//! to learn what became of them. A batch is tried again until everything is delivered or refused.

use std::io::{BufRead, BufReader, Write};
use std::net::UdpSocket;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use crate::event::{display, Event, Path, Template};
use crate::filters::Opts;
use crate::net::{basic, ClientTls, Conn, Http, TIMEOUT};

pub trait Remote: Send + Sync {
    /// Sends events and takes them out of `left`; what the other side refuses for good goes to
    /// `dead`. After an error, what remains in `left` is sent again.
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()>;
}

#[derive(Clone)]
pub enum Format {
    Json,
    Pretty,
    Dots,
    Line(Template),
}

impl Format {
    pub fn new(v: Option<Value>, d: Format) -> Result<Format> {
        let Some(v) = v else { return Ok(d) };
        let name = v.get("@plugin").unwrap_or(&v).as_str().unwrap_or_default().to_string();
        Ok(match name.as_str() {
            "json" | "json_lines" => Format::Json,
            "rubydebug" => Format::Pretty,
            "dots" => Format::Dots,
            "line" | "plain" => {
                Format::Line(Template::new(v.get("format").and_then(Value::as_str).unwrap_or("%{message}"))?)
            }
            c => bail!("codec '{c}' is not supported"),
        })
    }

    /// One event, without a line break after it.
    pub fn text(&self, e: &Event) -> String {
        match self {
            Format::Json => serde_json::to_string(&e.data).unwrap_or_default(),
            Format::Pretty => serde_json::to_string_pretty(&e.data).unwrap_or_default(),
            Format::Dots => ".".into(),
            Format::Line(t) => t.render(e),
        }
    }

    pub fn write(&self, e: &Event, out: &mut Vec<u8>) {
        out.extend_from_slice(self.text(e).as_bytes());
        if !matches!(self, Format::Dots) {
            out.push(b'\n');
        }
    }
}

/// The TLS options of a plugin, under all the names they have had. `None` when it is off.
pub fn tls(o: &mut Opts, default: bool) -> Result<Option<ClientTls>> {
    let mut on = default;
    for k in ["ssl", "ssl_enable", "ssl_enabled"] {
        on = o.bool(k, on)?;
    }
    let mut t = ClientTls::default();
    for k in ["cacert", "ssl_cacert", "ssl_certificate_authorities"] {
        if let Some(f) = o.strs(k).into_iter().next() {
            t.ca = Some(f.into());
        }
    }
    t.insecure = !o.bool("ssl_certificate_verification", true)? || !o.bool("ssl_verify", true)?;
    match o.str("ssl_verification_mode").as_deref() {
        None | Some("full") => {}
        Some("none") => t.insecure = true,
        Some(m) => bail!("ssl_verification_mode => {m} is not supported, only full and none"),
    }
    let cert = o.str("ssl_certificate").or_else(|| o.str("ssl_cert")).or_else(|| o.str("client_cert"));
    let key = o.str("ssl_key").or_else(|| o.str("client_key"));
    match (cert, key) {
        (Some(c), Some(k)) => t.identity = Some((c.into(), k.into())),
        (None, None) => {}
        _ => bail!("ssl_certificate and ssl_key belong together"),
    }
    if on {
        t.check()?;
    }
    Ok(on.then_some(t))
}

fn addr(o: &mut Opts, port: Option<i64>) -> Result<(String, u16)> {
    let host = o.strs("host").into_iter().next().unwrap_or_else(|| "127.0.0.1".into());
    let Some(p) = o.num("port")?.or(port) else { bail!("missing required option 'port'") };
    Ok((host, u16::try_from(p).context("bad port")?))
}

/// Splits `http://user:password@host:9200/path`.
pub struct Url {
    pub base: String,
    pub auth: Option<String>,
}

impl Url {
    pub fn new(s: &str, port: u16, tls: bool) -> Url {
        let (scheme, rest) = s.split_once("://").unwrap_or((if tls { "https" } else { "http" }, s));
        let (login, rest) = match rest.rsplit_once('@') {
            Some((l, r)) => (Some(l), r),
            None => (None, rest),
        };
        let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
        let has_port = host.rsplit_once(':').is_some_and(|(_, p)| p.parse::<u16>().is_ok());
        let host = if has_port { host.to_string() } else { format!("{host}:{port}") };
        let path = path.trim_end_matches('/');
        let base =
            if path.is_empty() { format!("{scheme}://{host}") } else { format!("{scheme}://{host}/{path}") };
        let dec = |s: &str| crate::filters::url_decode(s, false).unwrap_or_else(|| s.to_string());
        let auth = login.map(|l| {
            let (u, p) = l.split_once(':').unwrap_or((l, ""));
            basic(&dec(u), &dec(p))
        });
        Url { base, auth }
    }
}

/// The header for an API key: `id:key` as shown by Elasticsearch, or already encoded.
pub fn api_key(k: &str) -> String {
    use base64::Engine as _;
    if k.contains(':') {
        format!("ApiKey {}", base64::engine::general_purpose::STANDARD.encode(k))
    } else {
        format!("ApiKey {k}")
    }
}

/// Another Elasticsearch, OpenSearch or Pudu.
pub struct Elastic {
    urls: Vec<Url>,
    next: AtomicUsize,
    http: Http,
    auth: Option<String>,
    index: Template,
    id: Option<Template>,
    action: Template,
    pipeline: Option<Template>,
    routing: Option<Template>,
    gzip: bool,
}

/// What an `elasticsearch` output does with an event, there or here.
pub struct Target {
    pub index: Template,
    pub id: Option<Template>,
    pub action: Template,
    pub pipeline: Option<Template>,
    pub routing: Option<Template>,
}

impl Target {
    pub fn new(o: &mut Opts) -> Result<Target> {
        let stream = o.str("data_stream").is_some_and(|v| v == "true");
        let part = |o: &mut Opts, k: &str, d: &str| o.str(k).unwrap_or_else(|| d.into());
        let name = format!(
            "{}-{}-{}",
            part(o, "data_stream_type", "logs"),
            part(o, "data_stream_dataset", "generic"),
            part(o, "data_stream_namespace", "default")
        );
        o.ignore(&["data_stream_auto_routing", "data_stream_sync_fields"]);
        let index = o.str("index");
        if stream && index.is_some() {
            bail!("index and data_stream => true exclude each other");
        }
        let default = if stream { name } else { "logstash-%{+YYYY.MM.dd}".into() };
        let action = o.str("action").unwrap_or_else(|| if stream { "create" } else { "index" }.into());
        Ok(Target {
            index: Template::new(&index.unwrap_or(default))?,
            id: o.str("document_id").map(|s| Template::new(&s)).transpose()?,
            action: Template::new(&action)?,
            pipeline: o.str("pipeline").map(|s| Template::new(&s)).transpose()?,
            routing: o.str("routing").map(|s| Template::new(&s)).transpose()?,
        })
    }
}

impl Elastic {
    pub fn new(o: &mut Opts, hosts: &[String], t: Target) -> Result<Elastic> {
        let given = o.str("ssl_enabled").or_else(|| o.str("ssl"));
        let https = given.as_deref() == Some("true") || hosts.iter().any(|h| h.starts_with("https://"));
        let tls = tls(o, https)?.unwrap_or_default();
        let auth = match (o.str("api_key"), o.str("user"), o.str("password")) {
            (Some(k), ..) => Some(api_key(&k)),
            (_, Some(u), p) => Some(basic(&u, &p.unwrap_or_default())),
            _ => None,
        };
        let path = o.str("path").unwrap_or_default();
        let urls = hosts
            .iter()
            .map(|h| {
                let mut u = Url::new(h, 9200, https);
                if !path.is_empty() {
                    u.base = format!("{}/{}", u.base, path.trim_matches('/'));
                }
                u
            })
            .collect();
        let level = o.num("compression_level")?;
        Ok(Elastic {
            urls,
            next: AtomicUsize::new(0),
            http: Http::new(&tls, Duration::from_secs(o.num("timeout")?.unwrap_or(60).max(1) as u64))?,
            auth,
            index: t.index,
            id: t.id,
            action: t.action,
            pipeline: t.pipeline,
            routing: t.routing,
            gzip: o.bool("http_compression", level.is_none_or(|l| l > 0))?,
        })
    }

    fn lines(&self, e: &Event) -> String {
        let action = self.action.render(e);
        let mut meta = json!({"_index": self.index.render(e)});
        if let Some(id) = &self.id {
            meta["_id"] = json!(id.render(e));
        }
        if let Some(p) = self.pipeline.as_ref().map(|p| p.render(e)).filter(|p| !p.is_empty()) {
            meta["pipeline"] = json!(p);
        }
        if let Some(r) = self.routing.as_ref().map(|r| r.render(e)).filter(|r| !r.is_empty()) {
            meta["routing"] = json!(r);
        }
        match action.as_str() {
            "delete" => format!("{}\n", json!({ "delete": meta })),
            "update" => {
                format!("{}\n{}\n", json!({ "update": meta }), json!({"doc": e.data, "doc_as_upsert": true}))
            }
            a => {
                let a = if a == "create" { "create" } else { "index" };
                format!("{}\n{}\n", json!({ a: meta }), Value::Object(e.data.clone()))
            }
        }
    }
}

impl Remote for Elastic {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()> {
        while !left.is_empty() {
            // Clusters refuse requests over 100 MB, and suffer long before that.
            let (mut body, mut n) = (String::new(), 0);
            while n < left.len() && body.len() < 8 << 20 {
                body.push_str(&self.lines(left[n]));
                n += 1;
            }
            let u = &self.urls[self.next.load(Ordering::Relaxed) % self.urls.len()];
            let mut h = vec![("content-type", "application/x-ndjson")];
            if let Some(a) = u.auth.as_deref().or(self.auth.as_deref()) {
                h.push(("authorization", a));
            }
            let mut bytes = body.into_bytes();
            if self.gzip {
                let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                z.write_all(&bytes)?;
                bytes = z.finish()?;
                h.push(("content-encoding", "gzip"));
            }
            let sent = self.http.send("POST", &format!("{}/_bulk", u.base), &h, &bytes).and_then(|a| {
                if a.status != 200 {
                    let t = String::from_utf8_lossy(&a.body);
                    bail!(
                        "{}/_bulk: status {}: {}",
                        u.base,
                        a.status,
                        t.chars().take(300).collect::<String>()
                    );
                }
                Ok(serde_json::from_slice::<Value>(&a.body)?)
            });
            let r = match sent {
                Ok(r) => r,
                Err(e) => {
                    self.next.fetch_add(1, Ordering::Relaxed);
                    return Err(e);
                }
            };
            let items = r["items"].as_array().ok_or_else(|| anyhow!("{}: not a bulk answer", u.base))?;
            let (mut again, mut why) = (Vec::new(), String::new());
            for (e, item) in left.drain(..n).zip(items) {
                let (action, i) =
                    item.as_object().and_then(|o| o.iter().next()).context("empty bulk item")?;
                let reason = || {
                    format!(
                        "[{}] {}: {}",
                        display(&i["_index"]),
                        display(&i["error"]["type"]),
                        display(&i["error"]["reason"])
                    )
                };
                match i["status"].as_u64().unwrap_or(500) {
                    200..300 => {}
                    // Exists already, or is gone already.
                    409 if action == "create" => {}
                    404 if action == "delete" => {}
                    429 | 500.. => {
                        why = reason();
                        again.push(e);
                    }
                    _ => dead.push((reason(), e)),
                }
            }
            if !again.is_empty() {
                let n = again.len();
                again.append(left);
                *left = again;
                bail!("{}: {n} events have to wait: {why}", u.base);
            }
        }
        Ok(())
    }
}

enum Body {
    Json,
    Batch,
    Form,
    Message(Template),
}

struct Web {
    http: Http,
    method: Template,
    url: Template,
    headers: Vec<(String, Template)>,
    /// Fields to send instead of the whole event.
    mapping: Vec<(String, Value)>,
    body: Body,
    content_type: String,
    retry: Vec<u16>,
    ignore: Vec<u16>,
}

fn fill(v: &Value, e: &Event) -> Value {
    match v {
        Value::String(s) => match Template::new(s) {
            Ok(t) => json!(t.render(e)),
            Err(_) => v.clone(),
        },
        Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), fill(v, e))).collect::<Map<_, _>>().into(),
        Value::Array(a) => a.iter().map(|v| fill(v, e)).collect(),
        v => v.clone(),
    }
}

/// Percent-encodes everything but letters, digits and `-._~`.
pub fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => (b as char).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

impl Web {
    fn new(o: &mut Opts) -> Result<Web> {
        let codes = |v: Vec<String>, d: &[u16]| -> Result<Vec<u16>> {
            if v.is_empty() {
                return Ok(d.to_vec());
            }
            v.iter().map(|c| c.parse().with_context(|| format!("bad status code '{c}'"))).collect()
        };
        let url = o.need("url")?;
        let mut headers = Vec::new();
        for (k, v) in o.pairs("headers")? {
            headers.push((k, Template::new(&display(&v))?));
        }
        if let Some(u) = o.str("user") {
            headers.push((
                "authorization".into(),
                Template::new(&basic(&u, &o.str("password").unwrap_or_default()))?,
            ));
        }
        let format = o.str("format").unwrap_or_else(|| "json".into());
        let message = o.str("message");
        let (body, ctype) = match (format.as_str(), message) {
            ("json", _) => (Body::Json, "application/json"),
            ("json_batch", _) => (Body::Batch, "application/json"),
            ("form", _) => (Body::Form, "application/x-www-form-urlencoded"),
            ("message", Some(m)) => (Body::Message(Template::new(&m)?), "text/plain"),
            ("message", None) => bail!("format => message needs the option 'message'"),
            (f, _) => bail!("format => {f} is not supported"),
        };
        let timeout = o.num("request_timeout")?.unwrap_or(60).max(1) as u64;
        let retry = codes(o.strs("retryable_codes"), &[429, 500, 502, 503, 504])?;
        Ok(Web {
            http: Http::new(
                &tls(o, url.starts_with("https"))?.unwrap_or_default(),
                Duration::from_secs(timeout),
            )?,
            method: Template::new(&o.str("http_method").unwrap_or_else(|| "post".into()).to_uppercase())?,
            url: Template::new(&url)?,
            headers,
            mapping: o.pairs("mapping")?,
            body,
            content_type: o.str("content_type").unwrap_or_else(|| ctype.into()),
            retry: if o.bool("retry_failed", true)? { retry } else { vec![] },
            ignore: codes(o.strs("ignorable_codes"), &[])?,
        })
    }

    fn value(&self, e: &Event) -> Value {
        if self.mapping.is_empty() {
            return Value::Object(e.data.clone());
        }
        self.mapping.iter().map(|(k, v)| (k.clone(), fill(v, e))).collect::<Map<_, _>>().into()
    }

    /// Sends one request. `Some` is the reason why the other side does not want it.
    fn post(&self, e: &Event, body: &str) -> Result<Option<String>> {
        let url = self.url.render(e);
        let head: Vec<(&str, String)> =
            self.headers.iter().map(|(k, v)| (k.as_str(), v.render(e).replace(['\r', '\n'], " "))).collect();
        let mut h: Vec<(&str, &str)> = vec![("content-type", &self.content_type)];
        h.extend(head.iter().map(|(k, v)| (*k, v.as_str())));
        let a = self.http.send(&self.method.render(e), &url, &h, body.as_bytes())?;
        if (200..300).contains(&a.status) || self.ignore.contains(&a.status) {
            return Ok(None);
        }
        let text: String = String::from_utf8_lossy(&a.body).chars().take(300).collect();
        let why = format!("{url}: status {}: {text}", a.status);
        if self.retry.contains(&a.status) {
            bail!("{why}");
        }
        Ok(Some(why))
    }
}

impl Remote for Web {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()> {
        if let Body::Batch = self.body {
            let list: Vec<Value> = left.iter().map(|e| self.value(e)).collect();
            let Some(first) = left.first() else { return Ok(()) };
            let refused = self.post(first, &Value::Array(list).to_string())?;
            left.drain(..).for_each(|e| dead.extend(refused.clone().map(|r| (r, e))));
            return Ok(());
        }
        while let Some(e) = left.first().copied() {
            let body = match &self.body {
                Body::Message(t) => t.render(e),
                Body::Form => {
                    let v = self.value(e);
                    let pair =
                        |(k, v): (&String, &Value)| format!("{}={}", url_encode(k), url_encode(&display(v)));
                    v.as_object().into_iter().flatten().map(pair).collect::<Vec<_>>().join("&")
                }
                _ => self.value(e).to_string(),
            };
            let refused = self.post(e, &body)?;
            dead.extend(refused.map(|r| (r, e)));
            left.remove(0);
        }
        Ok(())
    }
}

/// A connection that is opened when needed, and again after it broke.
struct Line {
    host: String,
    port: u16,
    tls: Option<ClientTls>,
    conn: Mutex<Option<Conn>>,
}

impl Line {
    fn new(o: &mut Opts, port: Option<i64>) -> Result<Line> {
        let (host, port) = addr(o, port)?;
        Ok(Line { host, port, tls: tls(o, false)?, conn: Mutex::new(None) })
    }

    /// Runs `f` on the connection, which is dropped after an error. `open` prepares a new one.
    fn with<R>(
        &self,
        open: impl Fn(&mut Conn) -> Result<()>,
        f: impl FnOnce(&mut Conn) -> Result<R>,
    ) -> Result<R> {
        let mut c = self.conn.lock();
        // Writing to a connection the other side has closed succeeds once, and loses the data.
        if c.as_ref().is_some_and(|c| closed(c.tcp())) {
            *c = None;
        }
        if c.is_none() {
            let mut n = Conn::connect(&self.host, self.port, self.tls.as_ref())?;
            open(&mut n)?;
            *c = Some(n);
        }
        let r = f(c.as_mut().unwrap());
        if r.is_err() {
            *c = None;
        }
        r.with_context(|| format!("{}:{}", self.host, self.port))
    }
}

fn closed(s: &std::net::TcpStream) -> bool {
    let _ = s.set_nonblocking(true);
    let r = s.peek(&mut [0]);
    let _ = s.set_nonblocking(false);
    match r {
        Ok(n) => n == 0,
        Err(e) => e.kind() != std::io::ErrorKind::WouldBlock,
    }
}

struct Tcp(Line, Format);

impl Remote for Tcp {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, _: &mut Vec<(String, &'a Event)>) -> Result<()> {
        let mut b = Vec::new();
        left.iter().for_each(|e| self.1.write(e, &mut b));
        self.0.with(|_| Ok(()), |c| Ok(c.write_all(&b).and_then(|()| c.flush())?))?;
        left.clear();
        Ok(())
    }
}

struct Udp {
    to: String,
    socket: UdpSocket,
    format: Format,
}

impl Udp {
    fn new(host: &str, port: u16, format: Format) -> Result<Udp> {
        let v6 = host.contains(':');
        let socket = UdpSocket::bind(if v6 { "[::]:0" } else { "0.0.0.0:0" })?;
        let to =
            if v6 && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        Ok(Udp { to, socket, format })
    }
}

impl Remote for Udp {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()> {
        while let Some(e) = left.first().copied() {
            let text = self.format.text(e);
            if text.len() > 65_507 {
                dead.push((format!("{} bytes do not fit in a datagram", text.len()), e));
            } else {
                self.socket.send_to(text.as_bytes(), &self.to).with_context(|| self.to.clone())?;
            }
            left.remove(0);
        }
        Ok(())
    }
}

struct Syslog {
    line: Option<Line>,
    udp: Option<Udp>,
    rfc5424: bool,
    facility: Template,
    severity: Template,
    host: Template,
    app: Template,
    procid: Template,
    msgid: Template,
    message: Format,
}

const FACILITIES: [&str; 24] = [
    "kernel",
    "user-level",
    "mail",
    "daemon",
    "security/authorization",
    "syslogd",
    "line printer",
    "network news",
    "uucp",
    "clock",
    "security/authorization",
    "ftp",
    "ntp",
    "log audit",
    "log alert",
    "clock",
    "local0",
    "local1",
    "local2",
    "local3",
    "local4",
    "local5",
    "local6",
    "local7",
];
const SEVERITIES: [&str; 8] =
    ["emergency", "alert", "critical", "error", "warning", "notice", "informational", "debug"];

impl Syslog {
    fn new(o: &mut Opts) -> Result<Syslog> {
        let proto = o.str("protocol").unwrap_or_else(|| "udp".into());
        let mut t = |k: &str, d: &str| Template::new(&o.str(k).unwrap_or_else(|| d.into()));
        let (facility, severity) = (t("facility", "user-level")?, t("severity", "notice")?);
        let (host, app) = (t("sourcehost", "%{host}")?, t("appname", "LOGSTASH")?);
        let (procid, msgid, message) = (t("procid", "-")?, t("msgid", "-")?, t("message", "%{message}")?);
        o.ignore(&["use_labels", "priority", "reconnect_interval"]);
        let rfc5424 = match o.str("rfc").as_deref() {
            None | Some("rfc3164") => false,
            Some("rfc5424") => true,
            Some(r) => bail!("rfc => {r}: expected rfc3164 or rfc5424"),
        };
        let (line, udp) = match proto.as_str() {
            "udp" => {
                let (h, p) = addr(o, None)?;
                (None, Some(Udp::new(&h, p, Format::Dots)?))
            }
            "tcp" => (Some(Line::new(o, None)?), None),
            "ssl-tcp" => {
                let mut l = Line::new(o, None)?;
                l.tls = Some(l.tls.unwrap_or_default());
                (Some(l), None)
            }
            p => bail!("protocol => {p}: expected tcp, udp or ssl-tcp"),
        };
        Ok(Syslog {
            line,
            udp,
            rfc5424,
            facility,
            severity,
            host,
            app,
            procid,
            msgid,
            message: Format::new(o.take("codec"), Format::Line(message))?,
        })
    }

    fn text(&self, e: &Event) -> String {
        let find = |l: &[&str], v: String, d: usize| {
            l.iter().position(|x| *x == v).or_else(|| v.parse().ok().filter(|n| *n < l.len())).unwrap_or(d)
        };
        let pri =
            find(&FACILITIES, self.facility.render(e), 1) * 8 + find(&SEVERITIES, self.severity.render(e), 5);
        // Header fields end at a space.
        let word = |t: &Template, max: usize| {
            let s: String = t.render(e).chars().filter(char::is_ascii_graphic).take(max).collect();
            if s.is_empty() || s.contains("%{") {
                "-".to_string()
            } else {
                s
            }
        };
        let t = crate::dates::to_utc(e.timestamp());
        let msg = self.message.text(e).replace(['\n', '\r'], " ");
        let (host, app, procid) = (word(&self.host, 255), word(&self.app, 48), word(&self.procid, 128));
        if self.rfc5424 {
            let t = t.format("%Y-%m-%dT%H:%M:%S%.3fZ");
            return format!("<{pri}>1 {t} {host} {app} {procid} {} - {msg}", word(&self.msgid, 32));
        }
        let tag = if procid == "-" { app } else { format!("{app}[{procid}]") };
        format!("<{pri}>{} {host} {tag}: {msg}", t.format("%b %e %H:%M:%S"))
    }
}

impl Remote for Syslog {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, _: &mut Vec<(String, &'a Event)>) -> Result<()> {
        if let Some(u) = &self.udp {
            while let Some(e) = left.first() {
                let t = self.text(e);
                u.socket
                    .send_to(&t.as_bytes()[..t.len().min(65_507)], &u.to)
                    .with_context(|| u.to.clone())?;
                left.remove(0);
            }
        }
        if let Some(l) = &self.line {
            let b: String = left.iter().map(|e| self.text(e) + "\n").collect();
            l.with(|_| Ok(()), |c| Ok(c.write_all(b.as_bytes()).and_then(|()| c.flush())?))?;
            left.clear();
        }
        Ok(())
    }
}

struct Redis {
    line: Line,
    password: Option<String>,
    db: i64,
    key: Template,
    channel: bool,
    format: Format,
}

impl Redis {
    /// Sends commands together, then reads one answer for each.
    fn talk(c: &mut Conn, cmds: &[Vec<&[u8]>]) -> Result<()> {
        let mut b = Vec::new();
        for cmd in cmds {
            write!(b, "*{}\r\n", cmd.len())?;
            for a in cmd {
                write!(b, "${}\r\n", a.len())?;
                b.extend_from_slice(a);
                b.extend_from_slice(b"\r\n");
            }
        }
        c.write_all(&b)?;
        c.flush()?;
        let mut r = BufReader::new(c);
        for _ in cmds {
            let mut l = String::new();
            r.read_line(&mut l)?;
            match l.chars().next() {
                Some('+' | ':') => {}
                Some('-') => bail!("{}", l[1..].trim()),
                _ => bail!("unexpected answer {l:?}, is this Redis?"),
            }
        }
        Ok(())
    }
}

impl Remote for Redis {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, _: &mut Vec<(String, &'a Event)>) -> Result<()> {
        let open = |c: &mut Conn| {
            let db = self.db.to_string();
            let mut cmds: Vec<Vec<&[u8]>> = Vec::new();
            if let Some(p) = &self.password {
                cmds.push(vec![b"AUTH", p.as_bytes()]);
            }
            if self.db != 0 {
                cmds.push(vec![b"SELECT", db.as_bytes()]);
            }
            Redis::talk(c, &cmds)
        };
        let items: Vec<(String, String)> =
            left.iter().map(|e| (self.key.render(e), self.format.text(e))).collect();
        let cmd: &[u8] = if self.channel { b"PUBLISH" } else { b"RPUSH" };
        let cmds: Vec<Vec<&[u8]>> =
            items.iter().map(|(k, v)| vec![cmd, k.as_bytes(), v.as_bytes()]).collect();
        self.line.with(open, |c| Redis::talk(c, &cmds))?;
        left.clear();
        Ok(())
    }
}

/// Where and how to hand in mail.
#[derive(Clone, Debug, Default)]
pub struct Smtp {
    pub host: String,
    pub port: u16,
    pub user: Option<String>,
    pub password: Option<String>,
    /// Ask for encryption after connecting (`STARTTLS`). Port 465 is encrypted from the start.
    pub starttls: bool,
    pub tls: ClientTls,
    /// How we introduce ourselves.
    pub domain: String,
}

pub struct Mail {
    pub from: String,
    pub to: Vec<String>,
    /// Get the mail without being named in it.
    pub bcc: Vec<String>,
    pub subject: String,
    pub text: String,
    pub html: Option<String>,
}

/// The address in `Name <name@example.org>`.
fn bare(a: &str) -> String {
    let a = a.rsplit_once('<').map_or(a, |(_, r)| r.trim_end_matches('>'));
    a.chars().filter(|c| !c.is_whitespace() && !c.is_control() && !"<>".contains(*c)).collect()
}

fn header(s: &str) -> String {
    use base64::Engine as _;
    let s = s.replace(['\r', '\n'], " ");
    if s.is_ascii() {
        return s;
    }
    // An encoded word holds at most 75 characters.
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if cur.len() + c.len_utf8() > 42 {
            out.push(std::mem::take(&mut cur));
        }
        cur.push(c);
    }
    out.push(cur);
    let enc = |s: &String| format!("=?UTF-8?B?{}?=", base64::engine::general_purpose::STANDARD.encode(s));
    out.iter().map(enc).collect::<Vec<_>>().join("\r\n ")
}

impl Smtp {
    fn say(c: &mut Conn, line: &str, want: u16) -> Result<String> {
        if !line.is_empty() {
            c.write_all(line.as_bytes())?;
            c.write_all(b"\r\n")?;
            c.flush()?;
        }
        // One byte at a time: nothing may be read ahead before TLS starts.
        let mut all = String::new();
        loop {
            let mut l = Vec::new();
            let mut b = [0];
            while !l.ends_with(b"\n") && l.len() < 4096 {
                if std::io::Read::read(c, &mut b)? == 0 {
                    bail!("the mail server hung up");
                }
                l.push(b[0]);
            }
            let l = String::from_utf8_lossy(&l).into_owned();
            all.push_str(&l);
            if l.as_bytes().get(3) != Some(&b'-') {
                break;
            }
        }
        let code: u16 = all.get(..3).and_then(|c| c.parse().ok()).unwrap_or(0);
        if code / 100 != want / 100 {
            bail!("mail server: {}", all.trim());
        }
        Ok(all)
    }

    pub fn send(&self, m: &Mail) -> Result<()> {
        use base64::Engine as _;
        let b64 = |s: &str| base64::engine::general_purpose::STANDARD.encode(s);
        let direct = (self.port == 465).then_some(&self.tls);
        let mut c = Conn::connect(&self.host, self.port, direct)?;
        let hello = format!("EHLO {}", if self.domain.is_empty() { "localhost" } else { &self.domain });
        Self::say(&mut c, "", 220)?;
        Self::say(&mut c, &hello, 250)?;
        if self.starttls && direct.is_none() {
            Self::say(&mut c, "STARTTLS", 220)?;
            let Conn::Plain(s) = c else { unreachable!() };
            c = self.tls.wrap(&self.host, s)?;
            Self::say(&mut c, &hello, 250)?;
        }
        if let Some(u) = &self.user {
            let login = format!("\0{u}\0{}", self.password.as_deref().unwrap_or(""));
            Self::say(&mut c, &format!("AUTH PLAIN {}", b64(&login)), 235)?;
        }
        Self::say(&mut c, &format!("MAIL FROM:<{}>", bare(&m.from)), 250)?;
        for to in m.to.iter().chain(&m.bcc) {
            Self::say(&mut c, &format!("RCPT TO:<{}>", bare(to)), 250)?;
        }
        Self::say(&mut c, "DATA", 354)?;
        let now = crate::dates::to_utc(crate::dates::now_ms());
        let (kind, body) = match &m.html {
            Some(h) => ("html", h),
            None => ("plain", &m.text),
        };
        // Base64 lines cannot start with a dot, and survive any length and alphabet.
        let body: Vec<String> =
            b64(body).as_bytes().chunks(76).map(|c| String::from_utf8_lossy(c).into_owned()).collect();
        let text = format!(
            "From: {}\r\nTo: {}\r\nSubject: {}\r\nDate: {}\r\nMessage-ID: <{}@{}>\r\nMIME-Version: 1.0\r\nContent-Type: text/{kind}; charset=utf-8\r\nContent-Transfer-Encoding: base64\r\n\r\n{}\r\n.",
            header(&m.from),
            header(&m.to.join(", ")),
            header(&m.subject),
            now.format("%a, %d %b %Y %H:%M:%S +0000"),
            crate::storage::new_id(),
            if self.domain.is_empty() { "pudu" } else { &self.domain },
            body.join("\r\n")
        );
        Self::say(&mut c, &text, 250)?;
        let _ = Self::say(&mut c, "QUIT", 221);
        Ok(())
    }
}

/// Whether the mail server said a 5xx, other than about the login.
fn refused(e: &str) -> bool {
    e.contains("mail server: 5") && !e.contains("mail server: 53")
}

struct Email {
    smtp: Smtp,
    from: Template,
    to: Template,
    cc: Option<Template>,
    bcc: Option<Template>,
    subject: Template,
    text: Template,
    html: Option<Template>,
}

impl Email {
    fn new(o: &mut Opts) -> Result<Email> {
        if o.str("via").is_some_and(|v| v != "smtp") {
            bail!("only via => smtp is supported");
        }
        let t = |o: &mut Opts, k: &str| o.str(k).map(|s| Template::new(&s)).transpose();
        let or = |v: Option<Template>, d: &str| v.map_or_else(|| Template::new(d), Ok);
        let starttls = o.bool("use_tls", false)?;
        let smtp = Smtp {
            host: o.str("address").unwrap_or_else(|| "localhost".into()),
            port: o.num("port")?.unwrap_or(25) as u16,
            user: o.str("username"),
            password: o.str("password"),
            starttls,
            tls: tls(o, true)?.unwrap_or_default(),
            domain: o.str("domain").unwrap_or_else(|| "localhost".into()),
        };
        Ok(Email {
            smtp,
            from: or(t(o, "from")?, "logstash@localhost")?,
            to: Template::new(&o.need("to")?)?,
            cc: t(o, "cc")?,
            bcc: t(o, "bcc")?,
            subject: or(t(o, "subject")?, "")?,
            text: or(t(o, "body")?, "")?,
            html: t(o, "htmlbody")?,
        })
    }
}

impl Remote for Email {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()> {
        let list = |t: &Template, e: &Event| -> Vec<String> {
            t.render(e).split(',').map(|a| a.trim().to_string()).filter(|a| !a.is_empty()).collect()
        };
        while let Some(e) = left.first().copied() {
            let mut to = list(&self.to, e);
            to.extend(self.cc.iter().flat_map(|t| list(t, e)));
            let m = Mail {
                from: self.from.render(e),
                to,
                bcc: self.bcc.iter().flat_map(|t| list(t, e)).collect(),
                subject: self.subject.render(e),
                text: self.text.render(e),
                html: self.html.as_ref().map(|t| t.render(e)),
            };
            match self.smtp.send(&m) {
                Ok(()) => {}
                // The server will not change its mind about a 5xx.
                Err(err) if refused(&format!("{err:#}")) => dead.push((format!("{err:#}"), e)),
                Err(err) => return Err(err),
            }
            left.remove(0);
        }
        Ok(())
    }
}

pub const NAMES: &str = "elasticsearch, email, file, http, kafka, null, redis, stdout, syslog, tcp, udp";

/// The output `name`, `None` if it is not one of these.
pub fn new(name: &str, o: &mut Opts) -> Result<Option<Box<dyn Remote>>> {
    o.ignore(&["reconnect_interval"]);
    let mode = |o: &mut Opts| -> Result<()> {
        match o.str("mode").as_deref() {
            None | Some("client") => Ok(()),
            Some(m) => bail!("mode => {m} is not supported, only client"),
        }
    };
    Ok(Some(match name {
        "http" => {
            let w = Web::new(o)?;
            o.ignore(&[
                "automatic_retries",
                "connect_timeout",
                "socket_timeout",
                "keepalive",
                "pool_max",
                "pool_max_per_route",
                "validate_after_inactivity",
                "http_compression",
                "retry_non_idempotent",
                "follow_redirects",
            ]);
            Box::new(w)
        }
        "tcp" => {
            mode(o)?;
            let f = Format::new(o.take("codec"), Format::Json)?;
            Box::new(Tcp(Line::new(o, None)?, f))
        }
        "udp" => {
            let (h, p) = addr(o, None)?;
            Box::new(Udp::new(&h, p, Format::new(o.take("codec"), Format::Json)?)?)
        }
        "syslog" => Box::new(Syslog::new(o)?),
        "redis" => {
            o.ignore(&["batch", "batch_events", "batch_timeout", "timeout", "shuffle_hosts"]);
            Box::new(Redis {
                channel: match o.str("data_type").as_deref() {
                    None | Some("list") => false,
                    Some("channel") => true,
                    Some(t) => bail!("data_type => {t}: expected list or channel"),
                },
                line: Line::new(o, Some(6379))?,
                password: o.str("password"),
                db: o.num("db")?.unwrap_or(0),
                key: Template::new(&o.need("key")?)?,
                format: Format::new(o.take("codec"), Format::Json)?,
            })
        }
        "kafka" => Box::new(crate::kafka::Kafka::new(o)?),
        "email" => Box::new(Email::new(o)?),
        _ => return Ok(None),
    }))
}

/// The `[@metadata]` and time aside, what templates of alerts can refer to.
pub fn event(v: Value) -> Event {
    let mut e = Event::default();
    if let Value::Object(o) = v {
        o.into_iter().for_each(|(k, v)| e.set(&Path::new(&k), v));
    }
    e
}

/// How long one attempt may take, for things that wait for an answer.
pub const PATIENCE: Duration = TIMEOUT;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let u = Url::new("https://ada:p%40ss@es.example.org/base/", 9200, false);
        assert_eq!(u.base, "https://es.example.org:9200/base");
        assert_eq!(u.auth, Some(basic("ada", "p@ss")));
        assert_eq!(Url::new("es:9201", 9200, true).base, "https://es:9201");
        assert_eq!(url_encode("a b/é"), "a%20b%2F%C3%A9");
    }

    #[test]
    fn mail_headers() {
        assert_eq!(bare("Ada <ada@example.org>\r\nRCPT TO:<x@y>"), "x@y");
        assert_eq!(header("a\r\nBcc: x"), "a  Bcc: x");
        assert_eq!(header("é"), "=?UTF-8?B?w6k=?=");
    }

    #[test]
    fn syslog_lines() {
        let mut o = Opts::new(json!({"host": "127.0.0.1", "port": 5514, "rfc": "rfc5424", "severity": "error", "appname": "%{app}"}).as_object().unwrap().clone());
        let s = Syslog::new(&mut o).unwrap();
        o.done().unwrap();
        let e = event(
            json!({"@timestamp": "2024-01-02T03:04:05.006Z", "app": "my app", "host": "h1", "message": "two\nlines"}),
        );
        assert_eq!(s.text(&e), "<11>1 2024-01-02T03:04:05.006Z h1 myapp - - - two lines");
    }
}
