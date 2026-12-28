//! Runs Logstash-syntax pipelines: inputs feed a bounded queue, a worker filters each batch and
//! writes it out, and only then is the input told that the batch is safe. A file position or a
//! Beats acknowledgement therefore never gets ahead of the data.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::conf::{self, Cond, Plugin, Stmt};
use crate::error::EsError;
use crate::event::{Event, Template};
use crate::filters::{eval, Env, Opts, Program};
use crate::ingest;
use crate::inputs;
use crate::outputs::{self, Elastic, Format, Remote, Target};
use crate::security::Who;
use crate::storage::{Check, Engine, Op};

pub type Ack = Box<dyn FnOnce() + Send>;

pub struct Batch {
    pub events: Vec<Event>,
    /// Called when every event is stored (or was dropped on purpose).
    pub ack: Option<Ack>,
}

/// Where inputs send their batches.
#[derive(Clone)]
pub struct Sink {
    tx: SyncSender<Batch>,
    pub stop: Arc<AtomicBool>,
    pub stats: Arc<Stats>,
}

impl Sink {
    /// Waits while the queue is full, which slows the sender down. False when shutting down.
    pub fn send(&self, events: Vec<Event>, ack: Option<Ack>) -> bool {
        self.stats.received.fetch_add(events.len() as u64, Ordering::Relaxed);
        self.tx.send(Batch { events, ack }).is_ok()
    }

    pub fn stopping(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct Stats {
    pub received: AtomicU64,
    pub stored: AtomicU64,
    pub rejected: AtomicU64,
}

enum Output {
    Store(Box<Target>),
    Stdout(Format),
    File {
        path: Template,
        format: Format,
    },
    /// With a number to tell them apart.
    Remote(usize, Box<dyn Remote>),
    Null,
}

/// Outputs with their conditions.
enum OutStep {
    Out(Output),
    If(Vec<(Cond, Vec<OutStep>)>, Vec<OutStep>),
}

fn build_outputs(stmts: &[Stmt], port: u16) -> Result<Vec<OutStep>> {
    stmts
        .iter()
        .map(|s| {
            Ok(match s {
                Stmt::Plugin(p) => OutStep::Out(
                    output(p, port).with_context(|| format!("line {}: output '{}'", p.line, p.name))?,
                ),
                Stmt::If(arms, other) => OutStep::If(
                    arms.iter()
                        .map(|(c, b)| Ok((c.clone(), build_outputs(b, port)?)))
                        .collect::<Result<_>>()?,
                    build_outputs(other, port)?,
                ),
            })
        })
        .collect()
}

/// Whether `hosts` of an `elasticsearch` output means this server, whose API is on `port`.
fn is_here(host: &str, own: u16) -> bool {
    let h = host.split("://").last().unwrap_or("").split('/').next().unwrap_or("");
    let h = h.rsplit_once('@').map_or(h, |(_, h)| h);
    let (name, port) = match h.rsplit_once(':') {
        Some((n, p)) if p.parse::<u16>().is_ok() => (n, p.parse().unwrap_or(0)),
        _ => (h, 9200),
    };
    matches!(name, "localhost" | "127.0.0.1" | "[::1]") && port == own
}

fn remote(r: Box<dyn Remote>) -> Output {
    static N: AtomicUsize = AtomicUsize::new(0);
    Output::Remote(N.fetch_add(1, Ordering::Relaxed), r)
}

fn output(p: &Plugin, port: u16) -> Result<Output> {
    let mut o = Opts::new(p.opts.clone());
    o.ignore(&["id", "enable_metric"]);
    let out = match p.name.as_str() {
        "elasticsearch" | "pudu" => {
            // About the setup of a real cluster.
            o.ignore(&[
                "manage_template",
                "template",
                "template_name",
                "template_overwrite",
                "template_api",
                "ilm_enabled",
                "ilm_rollover_alias",
                "ilm_pattern",
                "ilm_policy",
                "sniffing",
                "ecs_compatibility",
                "document_type",
                "doc_as_upsert",
                "retry_on_conflict",
                "resurrect_delay",
                "retry_initial_interval",
                "retry_max_interval",
            ]);
            let hosts = o.strs("hosts");
            let target = Target::new(&mut o)?;
            if hosts.is_empty() || p.name == "pudu" || hosts.iter().any(|h| is_here(h, port)) {
                o.ignore(&["user", "password", "api_key", "ssl", "ssl_enabled", "cacert"]);
                o.ignore(&["ssl_certificate_verification", "ssl_verification_mode"]);
                o.ignore(&["ssl_certificate_authorities", "timeout", "http_compression"]);
                Output::Store(Box::new(target))
            } else {
                remote(Box::new(Elastic::new(&mut o, &hosts, target)?))
            }
        }
        "stdout" => Output::Stdout(Format::new(o.take("codec"), Format::Pretty)?),
        "file" => {
            o.ignore(&["flush_interval", "gzip"]);
            Output::File {
                path: Template::new(&o.need("path")?)?,
                format: Format::new(o.take("codec"), Format::Json)?,
            }
        }
        "null" | "sink" => Output::Null,
        name => match outputs::new(name, &mut o)? {
            Some(r) => remote(r),
            None => bail!("not supported. Available: {}", outputs::NAMES),
        },
    };
    o.done()?;
    Ok(out)
}

/// Checks a configuration without running it.
pub fn check(text: &str, env: &Env) -> Result<()> {
    let c = conf::parse(text)?;
    Program::new(&c.filters, env)?;
    build_outputs(&c.outputs, 9200)?;
    c.inputs.iter().try_for_each(|p| inputs::Input::new(p).map(|_| ()))
}

pub struct Running {
    pub name: String,
    pub path: PathBuf,
    pub stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    sources: Vec<std::thread::JoinHandle<()>>,
}

impl Running {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        // They still tell others what is stored now. If those do not answer, it is read again.
        let t = std::time::Instant::now();
        while self.sources.iter().any(|s| !s.is_finished()) && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Starts the pipeline in `path`; `port` is the one of our API. Every mistake in the file is reported before anything starts.
pub fn start(engine: &Arc<Engine>, path: &FsPath, port: u16) -> Result<Running> {
    let ctx = || format!("pipeline {}", path.display());
    let text = std::fs::read_to_string(path).with_context(ctx)?;
    let c = conf::parse(&text).with_context(ctx)?;
    let program = Program::new(&c.filters, &engine.env()).with_context(ctx)?;
    let outs = build_outputs(&c.outputs, port).with_context(ctx)?;
    if outs.is_empty() {
        bail!("{}: no output", path.display());
    }
    let ins = c.inputs.iter().map(inputs::Input::new).collect::<Result<Vec<_>>>().with_context(ctx)?;
    if ins.is_empty() {
        bail!("{}: no input", path.display());
    }
    let name = path.file_stem().map_or("main".into(), |s| s.to_string_lossy().into_owned());
    // Small on purpose: a slow disk must not turn into memory use.
    let (tx, rx) = sync_channel::<Batch>(8);
    let stop = Arc::new(AtomicBool::new(false));
    let stats = Arc::new(Stats::default());
    let sink = Sink { tx, stop: stop.clone(), stats: stats.clone() };
    let state = engine.cfg.data.join("inputs").join(&name);
    std::fs::create_dir_all(&state)?;
    let mut sources = Vec::new();
    for (i, p) in ins.into_iter().zip(&c.inputs) {
        sources.extend(i.start(&p.name, sink.clone(), &state).with_context(ctx)?);
    }
    drop(sink);
    let (engine, st, sp, label) = (engine.clone(), stats.clone(), stop.clone(), name.clone());
    let worker = std::thread::Builder::new().name(format!("pipe-{name}")).spawn(move || loop {
        let mut batch = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(b) => b,
            Err(RecvTimeoutError::Timeout) if sp.load(Ordering::Relaxed) => return,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        // Join what is already waiting: larger writes are much cheaper.
        let mut acks: Vec<Ack> = batch.ack.take().into_iter().collect();
        while batch.events.len() < 2000 {
            let Ok(b) = rx.try_recv() else { break };
            batch.events.extend(b.events);
            acks.extend(b.ack);
        }
        let events = match program.run(batch.events) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("error: pipeline {label}: {e}");
                continue;
            }
        };
        let mut p = Pending::default();
        for e in &events {
            route(&outs, e, &mut p);
        }
        let mut wait = 1;
        while let Err(e) = p.deliver(&engine, &st, &label) {
            eprintln!("error: pipeline {label}: {e:#}; retrying in {wait}s");
            for _ in 0..wait * 5 {
                std::thread::sleep(Duration::from_millis(200));
                if sp.load(Ordering::Relaxed) {
                    return; // not acknowledged, so it is read again after a restart
                }
            }
            wait = (wait * 2).min(30);
        }
        acks.into_iter().for_each(|a| a());
    })?;
    Ok(Running { name, path: path.to_path_buf(), stats, stop, worker: Some(worker), sources })
}

/// Index name and ingest pipeline.
type Key = (String, Option<String>);

/// What a batch still has to do. Whatever is done is taken out, so that trying again after a
/// failure does not repeat it.
#[derive(Default)]
struct Pending<'a> {
    stores: BTreeMap<Key, Vec<(&'a Target, &'a Event)>>,
    files: BTreeMap<String, Vec<u8>>,
    remotes: BTreeMap<usize, (&'a dyn Remote, Vec<&'a Event>)>,
    stdout: Vec<u8>,
    dead: Vec<(String, &'a Event)>,
}

fn route<'a>(steps: &'a [OutStep], e: &'a Event, p: &mut Pending<'a>) {
    for s in steps {
        match s {
            OutStep::If(arms, other) => {
                route(arms.iter().find(|(c, _)| eval(c, e)).map_or(other, |(_, b)| b), e, p);
            }
            OutStep::Out(Output::Null) => {}
            OutStep::Out(Output::Stdout(f)) => f.write(e, &mut p.stdout),
            OutStep::Out(Output::File { path, format }) => {
                let path = path.render(e);
                // Fields come from outside and must not choose where to write.
                if path.split('/').any(|s| s == "..") {
                    eprintln!("error: refusing to write to {path}");
                    continue;
                }
                format.write(e, p.files.entry(path).or_default());
            }
            OutStep::Out(Output::Remote(n, r)) => {
                p.remotes.entry(*n).or_insert_with(|| (&**r, vec![])).1.push(e);
            }
            OutStep::Out(Output::Store(s)) => {
                let key = (s.index.render(e).to_lowercase(), s.pipeline.as_ref().map(|t| t.render(e)));
                p.stores.entry(key).or_default().push((&**s, e));
            }
        }
    }
}

fn operation(t: &Target, e: &Event) -> Op {
    let id = t.id.as_ref().map(|t| t.render(e));
    let routing = t.routing.as_ref().map(|t| t.render(e)).filter(|r| !r.is_empty());
    let check = Check::default();
    match (t.action.render(e).as_str(), id) {
        ("delete", Some(id)) => Op::Delete { id, check, routing },
        ("update", Some(id)) => {
            let body = json!({"doc": e.data, "doc_as_upsert": true});
            Op::Update { id, body, check, routing, moves: false }
        }
        (a, id) => {
            let source = Value::Object(e.data.clone()).to_string();
            Op::Index { id, source, create: a == "create", check, routing }
        }
    }
}

impl Pending<'_> {
    fn deliver(&mut self, engine: &Engine, st: &Stats, label: &str) -> Result<()> {
        while let Some(entry) = self.stores.first_entry() {
            let (index, pipeline) = entry.key();
            let ops = entry.get().iter().map(|(t, e)| operation(t, e)).collect();
            let b = ingest::Batch {
                index: index.clone(),
                pipeline: pipeline.clone(),
                ops,
                seen: true,
                alias: false,
            };
            match ingest::write(engine, &Who::system(), b, false) {
                Ok((_, results)) => {
                    for (r, (_, ev)) in results.into_iter().zip(entry.get()) {
                        match r {
                            Ok(_) => {
                                st.stored.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(e) => self.dead.push((format!("[{index}] {e}"), ev)),
                        }
                    }
                }
                // An index that cannot exist will not exist later either.
                Err(e) if e.downcast_ref::<EsError>().is_some_and(|e| e.status < 500 && e.status != 429) => {
                    self.dead.extend(entry.get().iter().map(|(_, ev)| (format!("[{index}] {e}"), *ev)));
                }
                Err(e) => return Err(e),
            }
            entry.remove();
        }
        while let Some(entry) = self.files.first_entry() {
            let path = entry.key();
            if let Some(d) = FsPath::new(path).parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| f.write_all(entry.get()))
                .with_context(|| format!("cannot write {path}"))?;
            entry.remove();
        }
        if !self.stdout.is_empty() {
            let mut o = std::io::stdout().lock();
            let _ = o.write_all(&self.stdout).and_then(|()| o.flush());
            self.stdout.clear();
        }
        // Each one gets its turn even when another is down.
        let mut failed = None;
        for (r, left) in self.remotes.values_mut() {
            let (n, d) = (left.len(), self.dead.len());
            let res = r.send(left, &mut self.dead);
            let sent = n - left.len() - (self.dead.len() - d);
            st.stored.fetch_add(sent as u64, Ordering::Relaxed);
            failed = failed.or(res.err());
        }
        self.remotes.retain(|_, (_, left)| !left.is_empty());
        if !self.dead.is_empty() {
            st.rejected.fetch_add(self.dead.len() as u64, Ordering::Relaxed);
            dead_letter(engine, label, &self.dead)?;
            self.dead.clear();
        }
        failed.map_or(Ok(()), Err)
    }
}

/// Keeps rejected events in a file instead of losing them.
fn dead_letter(engine: &Engine, label: &str, dead: &[(String, &Event)]) -> Result<()> {
    let dir = engine.cfg.data.join("dead_letter");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{label}.ndjson"));
    eprintln!(
        "warning: pipeline {label}: {} events rejected ({}), see {}",
        dead.len(),
        dead[0].0,
        path.display()
    );
    if path.metadata().is_ok_and(|m| m.len() > 100 << 20) {
        std::fs::rename(&path, path.with_extension("old.ndjson"))?;
    }
    let mut buf = Vec::new();
    for (reason, e) in dead {
        writeln!(buf, "{}", json!({"reason": reason, "event": e.data}))?;
    }
    std::fs::OpenOptions::new().create(true).append(true).open(&path)?.write_all(&buf)?;
    Ok(())
}

/// `pudu pipeline test`: filters standard input and prints the result.
pub fn test_run(text: &str, input: impl std::io::BufRead, env: &Env) -> Result<()> {
    let c = conf::parse(text)?;
    let p = Program::new(&c.filters, env)?;
    build_outputs(&c.outputs, 9200)?;
    let codec = c.inputs.first().map(|i| inputs::Input::new(i).map(|i| i.codec)).transpose()?;
    let mut dec = codec.unwrap_or_default().decoder();
    let show = |ev: Vec<Event>| -> Result<()> {
        for e in p.run(ev).map_err(anyhow::Error::msg)? {
            println!("{}", serde_json::to_string_pretty(&e.data)?);
        }
        Ok(())
    };
    for l in input.lines() {
        show(dec.line(l?))?;
    }
    show(dec.flush())
}
