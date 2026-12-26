//! Pipeline inputs: file, stdin, tcp, udp, syslog, beats, http, generator. Those that fetch their events
//! from other systems are in `sources`.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, UdpSocket};
use std::os::unix::fs::MetadataExt;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Value};

use crate::conf::Plugin;
use crate::dates;
use crate::event::{Event, Path, Template};
use crate::filters::{syslog_labels, Opts};
use crate::net::{self, Conn};
use crate::pipeline::Sink;
use crate::sources::{self, Ctx, Source};

/// Longer lines are cut into pieces of this size.
const MAX_LINE: usize = 1 << 20;
const BATCH: usize = 1000;
const MAX_CONNECTIONS: usize = 256;

#[derive(Clone, Default)]
pub enum Codec {
    #[default]
    Plain,
    Json,
    Multiline {
        pattern: regex::Regex,
        negate: bool,
        previous: bool,
        max_lines: usize,
    },
}

impl Codec {
    fn new(v: Option<Value>) -> Result<Codec> {
        let Some(v) = v else { return Ok(Codec::Plain) };
        let name = v.get("@plugin").unwrap_or(&v).as_str().unwrap_or_default().to_string();
        let mut o = Opts::new(v.as_object().cloned().unwrap_or_default());
        o.ignore(&["@plugin", "charset", "auto_flush_interval", "ecs_compatibility"]);
        let c = match name.as_str() {
            "plain" | "line" => Codec::Plain,
            "json" | "json_lines" => Codec::Json,
            "multiline" => Codec::Multiline {
                pattern: {
                    // The usual patterns are grok ones, such as ^%{TIMESTAMP_ISO8601}.
                    let p = o.need("pattern")?;
                    crate::grok::to_regex(&p)?
                },
                negate: o.bool("negate", false)?,
                previous: match o.need("what")?.as_str() {
                    "previous" => true,
                    "next" => false,
                    w => bail!("what => {w}: expected previous or next"),
                },
                max_lines: o.num("max_lines")?.unwrap_or(500).max(1) as usize,
            },
            c => bail!("codec '{c}' is not supported. Available: json, json_lines, line, multiline, plain"),
        };
        o.done()?;
        Ok(c)
    }

    /// Reads a message that is whole, whatever lines it has.
    pub fn whole(&self, s: String) -> Vec<Event> {
        match self {
            _ if s.is_empty() => vec![],
            Codec::Plain => vec![Event::new(s)],
            // Several may follow each other.
            Codec::Json if serde_json::from_str::<serde::de::IgnoredAny>(&s).is_err() && s.contains('\n') => {
                s.lines().filter(|l| !l.trim().is_empty()).flat_map(|l| from_json(l.into())).collect()
            }
            Codec::Json => from_json(s),
            Codec::Multiline { .. } => {
                let mut d = self.clone().decoder();
                let mut v: Vec<Event> = s.lines().flat_map(|l| d.line(l.into())).collect();
                v.extend(d.flush());
                v
            }
        }
    }

    pub fn decoder(self) -> Decoder {
        Decoder { codec: self, held: vec![] }
    }
}

/// Turns lines into events.
pub struct Decoder {
    codec: Codec,
    /// Lines of an unfinished multiline event.
    held: Vec<String>,
}

fn from_json(s: String) -> Vec<Event> {
    match serde_json::from_str::<Value>(&s) {
        Ok(Value::Object(m)) => vec![Event::from_map(m)],
        Ok(Value::Array(a)) if a.iter().all(Value::is_object) => a
            .into_iter()
            .filter_map(|v| if let Value::Object(m) = v { Some(Event::from_map(m)) } else { None })
            .collect(),
        _ => {
            let mut e = Event::new(s);
            e.tag("_jsonparsefailure");
            vec![e]
        }
    }
}

impl Decoder {
    pub fn line(&mut self, mut l: String) -> Vec<Event> {
        if l.ends_with('\r') {
            l.pop();
        }
        match &self.codec {
            _ if l.is_empty() && self.held.is_empty() => vec![],
            Codec::Plain => vec![Event::new(l)],
            Codec::Json => from_json(l),
            Codec::Multiline { pattern, negate, previous, max_lines } => {
                let joins = pattern.is_match(&l) != *negate;
                if *previous {
                    let out = if joins && self.held.len() < *max_lines { vec![] } else { self.flush() };
                    self.held.push(l);
                    out
                } else {
                    self.held.push(l);
                    if joins && self.held.len() < *max_lines {
                        vec![]
                    } else {
                        self.flush()
                    }
                }
            }
        }
    }

    pub fn flush(&mut self) -> Vec<Event> {
        if self.held.is_empty() {
            return vec![];
        }
        let many = self.held.len() > 1;
        let mut e = Event::new(std::mem::take(&mut self.held).join("\n"));
        if many {
            e.tag("multiline");
        }
        vec![e]
    }
}

enum Kind {
    Stdin,
    File {
        patterns: Vec<String>,
        exclude: Vec<String>,
        from_start: bool,
        interval: Duration,
    },
    Tcp(String),
    Udp(String),
    Syslog(String),
    Beats(String),
    Http(String),
    Generator {
        lines: Vec<String>,
        count: u64,
    },
    /// With what tells it apart from others in this pipeline.
    Source(Box<dyn Source>, String),
}

/// What every input can add to its events.
#[derive(Clone, Default)]
pub struct Extra {
    ty: Option<String>,
    tags: Vec<String>,
    fields: Vec<(Path, Template)>,
}

impl Extra {
    pub fn apply(&self, mut v: Vec<Event>) -> Vec<Event> {
        for e in &mut v {
            if let Some(t) = &self.ty {
                e.data.entry("type").or_insert_with(|| json!(t));
            }
            self.tags.iter().for_each(|t| e.tag(t));
            for (p, t) in &self.fields {
                let val = json!(t.render(e));
                e.append(p, val);
            }
        }
        v
    }
}

pub struct Input {
    kind: Kind,
    pub codec: Codec,
    extra: Extra,
    tls: Option<Arc<rustls::ServerConfig>>,
}

/// The TLS options of an input that listens.
fn tls(o: &mut Opts) -> Result<Option<Arc<rustls::ServerConfig>>> {
    let mut on = false;
    for k in ["ssl", "ssl_enable", "ssl_enabled"] {
        on = o.bool(k, on)?;
    }
    let cert = o.str("ssl_certificate").or_else(|| o.str("ssl_cert"));
    let key = o.str("ssl_key");
    let ca = o.strs("ssl_certificate_authorities");
    let clients = match (o.str("ssl_client_authentication"), o.str("ssl_verify_mode")) {
        (Some(m), _) => match m.as_str() {
            "none" => false,
            "required" => true,
            _ => bail!("ssl_client_authentication => {m} is not supported, only none and required"),
        },
        (None, Some(m)) => match m.as_str() {
            "none" => false,
            "force_peer" => true,
            _ => bail!("ssl_verify_mode => {m} is not supported, only none and force_peer"),
        },
        (None, None) => o.bool("ssl_verify", false)?,
    };
    if !on {
        return Ok(None);
    }
    let (Some(cert), Some(key)) = (cert, key) else { bail!("TLS needs ssl_certificate and ssl_key") };
    let ca = match (clients, ca.first()) {
        (false, _) => None,
        (true, Some(ca)) => Some(FsPath::new(ca)),
        (true, None) => bail!("checking clients needs ssl_certificate_authorities"),
    };
    net::server_config(FsPath::new(&cert), FsPath::new(&key), ca).map(Some)
}

impl Input {
    pub fn new(p: &Plugin) -> Result<Input> {
        Self::build(p).with_context(|| format!("line {}: input '{}'", p.line, p.name))
    }

    fn build(p: &Plugin) -> Result<Input> {
        let mut o = Opts::new(p.opts.clone());
        let id = o.str("id");
        o.ignore(&["enable_metric", "ecs_compatibility"]);
        let addr = |o: &mut Opts, port: Option<i64>| -> Result<String> {
            let host = o.str("host").unwrap_or_else(|| "0.0.0.0".into());
            let Some(port) = o.num("port")?.or(port) else { bail!("missing required option 'port'") };
            Ok(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") })
        };
        let kind = match p.name.as_str() {
            "stdin" => Kind::Stdin,
            "file" => {
                let patterns = o.strs("path");
                if patterns.is_empty() {
                    bail!("missing required option 'path'");
                }
                if let Some(r) = patterns.iter().find(|p| !p.starts_with('/')) {
                    bail!("path must be absolute: {r}");
                }
                o.ignore(&[
                    "sincedb_path",
                    "sincedb_write_interval",
                    "discover_interval",
                    "close_older",
                    "ignore_older",
                    "max_open_files",
                    "file_completed_action",
                    "file_completed_log_path",
                ]);
                let read = o.str("mode").as_deref() == Some("read");
                let interval = o.take("stat_interval").and_then(|v| v.as_f64()).unwrap_or(1.0);
                Kind::File {
                    patterns,
                    exclude: o.strs("exclude"),
                    from_start: match o.str("start_position").as_deref() {
                        None | Some("end") => read,
                        Some("beginning") => true,
                        Some(s) => bail!("start_position => {s}: expected beginning or end"),
                    },
                    interval: Duration::from_secs_f64(interval.clamp(0.05, 3600.0)),
                }
            }
            "tcp" => {
                if o.str("mode").is_some_and(|m| m != "server") {
                    bail!("only mode => server is supported");
                }
                Kind::Tcp(addr(&mut o, None)?)
            }
            "udp" => Kind::Udp(addr(&mut o, None)?),
            "syslog" => Kind::Syslog(addr(&mut o, Some(514))?),
            "beats" | "elastic_agent" => Kind::Beats(addr(&mut o, Some(5044))?),
            "http" => Kind::Http(addr(&mut o, Some(8080))?),
            "generator" => {
                let mut lines = o.strs("lines");
                if lines.is_empty() {
                    lines.push(o.str("message").unwrap_or_else(|| "Hello world!".into()));
                }
                Kind::Generator { lines, count: o.num("count")?.unwrap_or(0).max(0) as u64 }
            }
            name => match sources::new(name, &mut o)? {
                Some(s) => {
                    let id = id.unwrap_or_else(|| s.identity());
                    Kind::Source(s, format!("{name}-{:016x}.json", crate::sketch::hash_bytes(id.as_bytes())))
                }
                None => bail!(
                    "not supported. Available: beats, file, generator, http, stdin, syslog, tcp, udp, {}",
                    sources::NAMES
                ),
            },
        };
        let codec = match &kind {
            Kind::Source(s, _) => Some(json!(s.codec())),
            _ => None,
        };
        let listens = matches!(kind, Kind::Tcp(_) | Kind::Beats(_) | Kind::Http(_));
        let i = Input {
            tls: if listens { tls(&mut o)? } else { None },
            kind,
            codec: Codec::new(o.take("codec").or(codec))?,
            extra: Extra {
                ty: o.str("type"),
                tags: o.strs("tags"),
                fields: o
                    .pairs("add_field")?
                    .into_iter()
                    .map(|(k, v)| Ok((Path::new(&k), Template::new(&crate::event::display(&v))?)))
                    .collect::<Result<_>>()?,
            },
        };
        o.done()?;
        Ok(i)
    }

    /// Binds sockets before returning, so that a busy port is an error at startup.
    /// The thread is the one of an input that has something to say to others when it ends.
    pub fn start(
        self,
        name: &str,
        sink: Sink,
        state: &FsPath,
    ) -> Result<Option<std::thread::JoinHandle<()>>> {
        let Input { kind, codec, extra, tls } = self;
        let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new().name(name.to_string()).stack_size(512 << 10).spawn(f).map(|_| ())
        };
        let bind = |a: &str| TcpListener::bind(a).with_context(|| format!("cannot listen on {a}"));
        match kind {
            Kind::Source(s, place) => {
                let ctx = Arc::new(Ctx { name: name.into(), sink, extra, codec, place: state.join(place) });
                let t = std::thread::Builder::new().name(format!("in-{name}"));
                return Ok(Some(t.spawn(move || s.run(ctx))?));
            }
            Kind::Stdin => spawn(
                "in-stdin",
                Box::new(move || lines(std::io::stdin(), codec, &extra, &sink, &json!(null))),
            )?,
            Kind::File { patterns, exclude, from_start, interval } => {
                let db = state.join(format!(
                    "file-{:016x}.json",
                    crate::sketch::hash_bytes(patterns.join("\n").as_bytes())
                ));
                let mut t = Tail::open(patterns, exclude, from_start, db, codec, extra, sink)?;
                spawn(
                    "in-file",
                    Box::new(move || {
                        while !t.sink.stopping() {
                            let busy = t.poll();
                            if !busy {
                                std::thread::sleep(interval);
                            }
                        }
                    }),
                )?
            }
            Kind::Tcp(a) => {
                let l = bind(&a)?;
                spawn(
                    "in-tcp",
                    Box::new(move || {
                        serve(&l, &sink.clone(), tls, move |s| {
                            let peer = s.tcp().peer_addr().map_or(json!(null), |a| json!(a.ip().to_string()));
                            lines(s, codec.clone(), &extra, &sink, &peer);
                        })
                    }),
                )?
            }
            Kind::Beats(a) => {
                let l = bind(&a)?;
                spawn(
                    "in-beats",
                    Box::new(move || {
                        serve(&l, &sink.clone(), tls, move |s| {
                            if let Err(e) = crate::beats::serve(s, &sink, |v| extra.apply(v)) {
                                eprintln!("warning: beats: {e:#}");
                            }
                        })
                    }),
                )?
            }
            Kind::Udp(a) => {
                let s = UdpSocket::bind(&a).with_context(|| format!("cannot listen on {a}"))?;
                spawn(
                    "in-udp",
                    Box::new(move || {
                        datagrams(&s, &sink, |text, peer| {
                            let mut dec = codec.clone().decoder();
                            let mut v: Vec<Event> =
                                text.lines().flat_map(|l| dec.line(l.to_string())).collect();
                            v.extend(dec.flush());
                            v.iter_mut().for_each(|e| set_host(e, peer));
                            extra.apply(v)
                        })
                    }),
                )?
            }
            Kind::Syslog(a) => {
                let (l, u) =
                    (bind(&a)?, UdpSocket::bind(&a).with_context(|| format!("cannot listen on {a}"))?);
                let (s2, x2) = (sink.clone(), extra.clone());
                spawn(
                    "in-syslog-udp",
                    Box::new(move || {
                        datagrams(&u, &s2, |text, peer| x2.apply(vec![syslog(text.trim_end(), peer)]))
                    }),
                )?;
                spawn(
                    "in-syslog-tcp",
                    Box::new(move || {
                        serve(&l, &sink.clone(), tls, move |s| {
                            let peer = s.tcp().peer_addr().map_or(json!(null), |a| json!(a.ip().to_string()));
                            let mut r = Lines::new(s);
                            while let Some(l) = r.next() {
                                // Octet counting (RFC 6587) puts the length before the message.
                                let l = match l.split_once(' ') {
                                    Some((n, rest)) if rest.starts_with('<') && n.parse::<u32>().is_ok() => {
                                        rest
                                    }
                                    _ => l.as_str(),
                                };
                                if !l.is_empty() && !sink.send(extra.apply(vec![syslog(l, &peer)]), None) {
                                    return;
                                }
                            }
                        })
                    }),
                )?
            }
            Kind::Http(a) => {
                let l = bind(&a)?;
                spawn(
                    "in-http",
                    Box::new(move || {
                        serve(&l, &sink.clone(), tls, move |s| {
                            let _ = http(s, &codec, &extra, &sink);
                        })
                    }),
                )?
            }
            Kind::Generator { lines, count } => spawn(
                "in-generator",
                Box::new(move || {
                    let mut n = 0u64;
                    while (count == 0 || n < count) && !sink.stopping() {
                        let mut v = Vec::new();
                        while v.len() < BATCH && (count == 0 || n < count) {
                            for l in &lines {
                                let mut e = Event::new(l.clone());
                                e.data.insert("sequence".into(), json!(n));
                                v.push(e);
                            }
                            n += 1;
                        }
                        if !sink.send(extra.apply(v), None) {
                            return;
                        }
                    }
                }),
            )?,
        }
        Ok(None)
    }
}

fn set_host(e: &mut Event, peer: &Value) {
    if !peer.is_null() && !e.data.contains_key("host") {
        e.data.insert("host".into(), peer.clone());
    }
}

/// Accepts connections, one thread each. Extra connections are closed right away.
fn serve(
    l: &TcpListener,
    sink: &Sink,
    tls: Option<Arc<rustls::ServerConfig>>,
    f: impl Fn(Conn) + Send + Sync + 'static,
) {
    let f = Arc::new(f);
    let open = Arc::new(AtomicUsize::new(0));
    for s in l.incoming() {
        if sink.stopping() {
            return;
        }
        let Ok(s) = s else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if open.fetch_add(1, Ordering::Relaxed) >= MAX_CONNECTIONS {
            open.fetch_sub(1, Ordering::Relaxed);
            eprintln!("warning: more than {MAX_CONNECTIONS} connections, refusing one");
            continue;
        }
        let _ = s.set_read_timeout(Some(Duration::from_secs(600)));
        let (f, o, tls) = (f.clone(), open.clone(), tls.clone());
        let stack = if tls.is_some() { 512 << 10 } else { 256 << 10 };
        let r = std::thread::Builder::new().name("in-conn".into()).stack_size(stack).spawn(move || {
            if let Ok(s) = Conn::accept(s, tls.as_ref()) {
                f(s);
            }
            o.fetch_sub(1, Ordering::Relaxed);
        });
        if r.is_err() {
            open.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

fn datagrams(s: &UdpSocket, sink: &Sink, f: impl Fn(&str, &Value) -> Vec<Event>) {
    let mut buf = vec![0u8; 65_536];
    loop {
        match s.recv_from(&mut buf) {
            Ok((n, a)) => {
                let v = f(&String::from_utf8_lossy(&buf[..n]), &json!(a.ip().to_string()));
                if !sink.send(v, None) {
                    return;
                }
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Splits a stream into lines, and knows whether the next one is already here.
struct Lines<R> {
    r: R,
    buf: Vec<u8>,
    start: usize,
    eof: bool,
}

impl<R: Read> Lines<R> {
    fn new(r: R) -> Self {
        Lines { r, buf: Vec::new(), start: 0, eof: false }
    }

    fn buffered(&self) -> bool {
        self.buf[self.start..].contains(&b'\n')
    }

    fn next(&mut self) -> Option<String> {
        let mut from = self.start;
        loop {
            let nl = self.buf[from..].iter().position(|b| *b == b'\n').map(|n| from + n);
            let have = self.buf.len() - self.start;
            let (end, skip) = match nl {
                Some(n) => (n, 1),
                None if have >= MAX_LINE || (self.eof && have > 0) => (self.buf.len(), 0),
                None if self.eof => return None,
                None => {
                    self.buf.drain(..self.start);
                    self.start = 0;
                    from = self.buf.len();
                    let mut chunk = [0u8; 16 << 10];
                    match self.r.read(&mut chunk) {
                        Ok(0) | Err(_) => self.eof = true,
                        Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                    }
                    continue;
                }
            };
            let l = String::from_utf8_lossy(&self.buf[self.start..end]).into_owned();
            self.start = end + skip;
            return Some(l);
        }
    }
}

/// Reads a stream to its end. A batch is sent as soon as nothing more is waiting.
fn lines(r: impl Read, codec: Codec, extra: &Extra, sink: &Sink, peer: &Value) {
    let mut r = Lines::new(r);
    let mut dec = codec.decoder();
    let mut v: Vec<Event> = Vec::new();
    let send = |v: &mut Vec<Event>| {
        v.iter_mut().for_each(|e| set_host(e, peer));
        v.is_empty() || sink.send(extra.apply(std::mem::take(v)), None)
    };
    while let Some(l) = r.next() {
        v.extend(dec.line(l));
        if (v.len() >= BATCH || !r.buffered()) && !send(&mut v) {
            return;
        }
    }
    v.extend(dec.flush());
    send(&mut v);
}

/// One followed file.
struct Tailed {
    path: PathBuf,
    file: std::fs::File,
    /// Next byte to read, and the start of data not yet turned into events.
    pos: u64,
    dec: Decoder,
    held_since: Option<Instant>,
    held_start: u64,
    gone: bool,
}

struct Tail {
    patterns: Vec<String>,
    exclude: Vec<String>,
    from_start: bool,
    db: PathBuf,
    codec: Codec,
    extra: Extra,
    sink: Sink,
    files: BTreeMap<String, Tailed>,
    /// Stored positions by `device-inode`. Written by acknowledgements.
    done: Arc<Mutex<HashMap<String, u64>>>,
    saved: HashMap<String, u64>,
    first: bool,
}

impl Tail {
    fn open(
        patterns: Vec<String>,
        exclude: Vec<String>,
        from_start: bool,
        db: PathBuf,
        codec: Codec,
        extra: Extra,
        sink: Sink,
    ) -> Result<Tail> {
        let saved: HashMap<String, u64> = match std::fs::read(&db) {
            Ok(b) => serde_json::from_slice(&b).with_context(|| format!("{}", db.display()))?,
            Err(_) => HashMap::new(),
        };
        Ok(Tail {
            patterns,
            exclude,
            from_start,
            db,
            codec,
            extra,
            sink,
            files: BTreeMap::new(),
            done: Arc::new(Mutex::new(saved.clone())),
            saved,
            first: true,
        })
    }

    /// Looks at every file once. Returns whether there was anything new.
    fn poll(&mut self) -> bool {
        self.discover();
        let mut busy = false;
        let keys: Vec<String> = self.files.keys().cloned().collect();
        for k in keys {
            match self.read(&k) {
                Ok(b) => busy |= b,
                Err(e) => {
                    eprintln!("warning: {}: {e}", self.files[&k].path.display());
                    self.files.remove(&k);
                }
            }
        }
        // A rotated file is followed to its end, then let go.
        if !busy {
            self.files.retain(|_, f| !f.gone || !f.dec.held.is_empty());
        }
        let done = self.done.lock().clone();
        if done != self.saved {
            let tmp = self.db.with_extension("tmp");
            let ok = std::fs::write(&tmp, serde_json::to_vec(&done).unwrap_or_default())
                .and_then(|()| std::fs::rename(&tmp, &self.db));
            match ok {
                Ok(()) => self.saved = done,
                Err(e) => eprintln!("warning: cannot save positions in {}: {e}", self.db.display()),
            }
        }
        busy
    }

    fn discover(&mut self) {
        let mut seen = std::collections::HashSet::new();
        for path in self.patterns.iter().flat_map(|p| expand(p)) {
            let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if self.exclude.iter().any(|x| crate::storage::glob(x, &name)) {
                continue;
            }
            let Ok(m) = path.metadata() else { continue };
            if !m.is_file() {
                continue;
            }
            let key = format!("{}-{}", m.dev(), m.ino());
            seen.insert(key.clone());
            if self.files.contains_key(&key) {
                continue;
            }
            let known = self.done.lock().get(&key).copied();
            let start = match known {
                // A smaller file with a known inode is a new file.
                Some(p) if p <= m.len() => p,
                Some(_) => 0,
                // Files that appear later are read from their beginning.
                None if self.from_start || !self.first => 0,
                None => m.len(),
            };
            match std::fs::File::open(&path) {
                Ok(file) => {
                    self.done.lock().insert(key.clone(), start);
                    let dec = self.codec.clone().decoder();
                    self.files.insert(
                        key,
                        Tailed {
                            path,
                            file,
                            pos: start,
                            dec,
                            held_since: None,
                            held_start: start,
                            gone: false,
                        },
                    );
                }
                Err(e) if self.first => eprintln!("warning: {}: {e}", path.display()),
                Err(_) => {}
            }
        }
        self.first = false;
        self.files.iter_mut().for_each(|(k, f)| f.gone = !seen.contains(k));
    }

    fn read(&mut self, key: &str) -> std::io::Result<bool> {
        let f = self.files.get_mut(key).unwrap();
        let len = f.file.metadata()?.len();
        if len < f.pos {
            f.pos = 0; // truncated in place
            f.held_start = 0;
            f.dec.held.clear();
        }
        let mut events = Vec::new();
        let mut buf = Vec::new();
        if len > f.pos {
            f.file.seek(SeekFrom::Start(f.pos))?;
            (&mut f.file).take(MAX_LINE as u64).read_to_end(&mut buf)?;
        }
        let end = match buf.iter().rposition(|b| *b == b'\n') {
            Some(n) => n + 1,
            None if buf.len() >= MAX_LINE => buf.len(),
            None if f.gone => buf.len(), // nobody will finish this line
            None => 0,
        };
        if end > 0 {
            let body = &buf[..end];
            let body = body.strip_suffix(b"\n").unwrap_or(body);
            let mut at = f.pos;
            for l in body.split(|b| *b == b'\n') {
                let idle = f.dec.held.is_empty();
                let out = f.dec.line(String::from_utf8_lossy(l).into_owned());
                // Where the oldest unfinished event starts: nothing past it may be marked done.
                if !out.is_empty() || idle {
                    f.held_start = at;
                }
                events.extend(out);
                at += l.len() as u64 + 1;
            }
            f.pos += end as u64;
            f.held_since = Some(Instant::now());
        } else if f.held_since.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) || f.gone {
            events.extend(f.dec.flush());
            f.held_since = None;
        }
        let busy = end > 0;
        if events.is_empty() {
            return Ok(busy);
        }
        let safe = if f.dec.held.is_empty() { f.pos } else { f.held_start };
        let path = json!(f.path.to_string_lossy());
        events.iter_mut().for_each(|e| {
            e.data.entry("path").or_insert_with(|| path.clone());
        });
        let (done, k) = (self.done.clone(), key.to_string());
        self.sink.send(
            self.extra.apply(events),
            Some(Box::new(move || {
                done.lock().insert(k, safe);
            })),
        );
        Ok(busy)
    }
}

/// Files matching an absolute pattern with `*`, `?` and `**`.
fn expand(p: &str) -> Vec<PathBuf> {
    fn walk(dir: PathBuf, parts: &[&str], out: &mut Vec<PathBuf>, depth: usize) {
        let Some((first, rest)) = parts.split_first() else {
            out.push(dir);
            return;
        };
        if !first.contains(['*', '?']) {
            return walk(dir.join(first), rest, out, depth);
        }
        if *first == "**" {
            walk(dir.clone(), rest, out, depth);
            if depth > 20 {
                return;
            }
        }
        let re = regex::escape(first).replace("\\*", ".*").replace("\\?", ".");
        let Ok(re) = regex::Regex::new(&format!("^{re}$")) else {
            return;
        };
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        let mut names: Vec<_> = rd.flatten().collect();
        names.sort_by_key(|e| e.file_name());
        for e in names {
            // Links to directories are not followed by **, which avoids loops.
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            if *first == "**" {
                if is_dir {
                    walk(e.path(), parts, out, depth + 1);
                }
            } else if re.is_match(&e.file_name().to_string_lossy()) {
                walk(e.path(), rest, out, depth);
            }
        }
    }
    let mut out = Vec::new();
    let parts: Vec<&str> = p.split('/').filter(|s| !s.is_empty()).collect();
    walk("/".into(), &parts, &mut out, 0);
    out
}

/// Parses RFC 3164 and RFC 5424 messages into the fields Logstash uses.
pub fn syslog(s: &str, peer: &Value) -> Event {
    static OLD: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:<(\d{1,3})>)?([A-Z][a-z]{2} [ \d]\d \d\d:\d\d:\d\d|\d{4}-\d\d-\d\dT\S+) (\S+) ([^\s:\[]+)(?:\[(\d+)\])?: ?((?s).*)$").unwrap()
    });
    static NEW: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^<(\d{1,3})>1 (\S+) (\S+) (\S+) (\S+) (\S+) (-|(?:\[(?:[^\]"]|"(?:[^"\\]|\\.)*")*\])+) ?\x{feff}?((?s).*)$"#).unwrap()
    });
    let mut e = Event::new(s.to_string());
    let mut pri = None;
    let mut set = |k: &str, v: Option<&str>| {
        if let Some(v) = v.filter(|v| *v != "-" && !v.is_empty()) {
            e.data.insert(k.into(), json!(v));
        }
    };
    let mut time = None;
    if let Some(c) = NEW.captures(s) {
        let g = |i| c.get(i).map(|m| m.as_str());
        pri = g(1);
        time = g(2).and_then(dates::parse_iso);
        for (k, i) in [
            ("timestamp", 2),
            ("logsource", 3),
            ("program", 4),
            ("pid", 5),
            ("msgid", 6),
            ("structured_data", 7),
            ("message", 8),
        ] {
            set(k, g(i));
        }
    } else if let Some(c) = OLD.captures(s) {
        let g = |i| c.get(i).map(|m| m.as_str());
        pri = g(1);
        time = g(2).and_then(|t| {
            dates::parse_iso(t)
                .or_else(|| dates::parse_with(&t.replace("  ", " "), "%b %-d %H:%M:%S", dates::Zone::UTC))
        });
        for (k, i) in [("timestamp", 2), ("logsource", 3), ("program", 4), ("pid", 5), ("message", 6)] {
            set(k, g(i));
        }
    } else {
        e.tag("_grokparsefailure_sysloginput");
    }
    if let Some(ms) = time {
        e.data.insert("@timestamp".into(), json!(dates::format_ms(ms)));
    }
    let pri: u32 = pri.and_then(|p| p.parse().ok()).filter(|p| *p < 192).unwrap_or(0);
    e.data.insert("priority".into(), json!(pri));
    syslog_labels(pri, "facility", "severity", "", &mut e);
    set_host(&mut e, peer);
    e
}

fn answer(r: &mut BufReader<Conn>, b: &[u8]) -> std::io::Result<()> {
    let w = r.get_mut();
    w.write_all(b)?;
    w.flush()
}

/// A minimal HTTP/1.1 server for webhooks: one request body in, "ok" out.
fn http(s: Conn, codec: &Codec, extra: &Extra, sink: &Sink) -> std::io::Result<()> {
    let peer = json!(s.tcp().peer_addr()?.ip().to_string());
    let mut r = BufReader::new(s);
    loop {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let n = (&mut r).take(16_384).read_until(b'\n', &mut head)?;
            if n == 0 {
                return Ok(());
            }
            if head.len() > 32_768 {
                return answer(
                    &mut r,
                    b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n",
                );
            }
        }
        let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
        let header = |n: &str| head.lines().find_map(|l| l.strip_prefix(n)?.strip_prefix(':')).map(str::trim);
        let Some(len) = header("content-length").and_then(|v| v.parse::<usize>().ok()) else {
            return answer(
                &mut r,
                b"HTTP/1.1 411 Length Required\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
        };
        if len > 100 << 20 {
            return answer(
                &mut r,
                b"HTTP/1.1 413 Content Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
            );
        }
        if header("expect") == Some("100-continue") {
            answer(&mut r, b"HTTP/1.1 100 Continue\r\n\r\n")?;
        }
        let mut body = Vec::new();
        (&mut r).take(len as u64).read_to_end(&mut body)?;
        if body.len() < len {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&body).into_owned();
        let is_json = header("content-type").is_some_and(|c| c.contains("json"));
        let mut v: Vec<Event> = if text.trim().is_empty() {
            vec![]
        } else if is_json && serde_json::from_str::<Value>(&text).is_ok() {
            from_json(text)
        } else {
            let codec = if is_json { Codec::Json } else { codec.clone() };
            let mut dec = codec.decoder();
            let mut v: Vec<Event> = text.lines().flat_map(|l| dec.line(l.to_string())).collect();
            v.extend(dec.flush());
            v
        };
        v.iter_mut().for_each(|e| set_host(e, &peer));
        // Answer once the events are stored.
        let (tx, rx) = channel();
        sink.send(
            extra.apply(v),
            Some(Box::new(move || {
                let _ = tx.send(());
            })),
        );
        match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(()) => {
                answer(&mut r, b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok")?
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {
                return answer(
                    &mut r,
                    b"HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
            }
        }
        if header("connection") == Some("close") {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn syslog_formats() {
        let e = syslog("<34>Oct 11 22:14:15 mymachine su[77]: 'su root' failed", &json!("10.0.0.1"));
        assert_eq!(
            (&e.data["program"], &e.data["pid"], &e.data["severity_label"]),
            (&json!("su"), &json!("77"), &json!("critical"))
        );
        assert_eq!(
            (&e.data["logsource"], &e.data["message"]),
            (&json!("mymachine"), &json!("'su root' failed"))
        );
        let e =
            syslog(r#"<165>1 2003-10-11T22:14:15.003Z host app - ID47 [x@1 a="b]c"] hello"#, &json!(null));
        assert_eq!(
            (&e.data["@timestamp"], &e.data["message"]),
            (&json!("2003-10-11T22:14:15.003Z"), &json!("hello"))
        );
        assert!(e.data.get("pid").is_none());
        let e = syslog("garbage", &json!(null));
        assert_eq!(e.data["message"], "garbage");
    }

    #[test]
    fn multiline() {
        let mut d = Codec::Multiline {
            pattern: regex::Regex::new(r"^\s").unwrap(),
            negate: false,
            previous: true,
            max_lines: 500,
        }
        .decoder();
        let mut out = vec![];
        for l in ["Error: x", "  at a", "  at b", "next"] {
            out.extend(d.line(l.into()));
        }
        out.extend(d.flush());
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].data["message"], "Error: x\n  at a\n  at b");
    }

    #[test]
    fn globs() {
        let d = std::env::temp_dir().join(format!("pudu-glob-{}", std::process::id()));
        std::fs::create_dir_all(d.join("a/b")).unwrap();
        for f in ["x.log", "a/y.log", "a/b/z.log", "a/b/z.txt"] {
            std::fs::write(d.join(f), "").unwrap();
        }
        let n = |p: &str| expand(&format!("{}/{p}", d.display())).len();
        assert_eq!((n("*.log"), n("**/*.log"), n("a/?.log"), n("x.log")), (1, 3, 1, 1));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
