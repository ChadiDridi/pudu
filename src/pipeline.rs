//! Runs Logstash-syntax pipelines: inputs feed a bounded queue, a worker filters each batch and
//! writes it out, and only then is the input told that the batch is safe. A file position or a
//! Beats acknowledgement therefore never gets ahead of the data.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError, SyncSender};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::conf::{self, Cond, Plugin, Stmt};
use crate::event::{Event, Template};
use crate::filters::{eval, Opts, Program};
use crate::inputs;
use crate::storage::{Engine, Op};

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
    Store(Box<Store>),
    Stdout(Format),
    File { path: Template, format: Format },
    Null,
}

struct Store {
    index: Template,
    id: Option<Template>,
    action: Template,
    pipeline: Option<Template>,
}

#[derive(Clone)]
enum Format {
    Json,
    Pretty,
    Dots,
    Line(Template),
}

impl Format {
    fn new(v: Option<Value>, d: Format) -> Result<Format> {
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

    fn write(&self, e: &Event, out: &mut Vec<u8>) {
        let _ = match self {
            Format::Json => {
                serde_json::to_writer(&mut *out, &e.data).map_err(Into::into).and_then(|()| writeln!(out))
            }
            Format::Pretty => serde_json::to_writer_pretty(&mut *out, &e.data)
                .map_err(Into::into)
                .and_then(|()| writeln!(out)),
            Format::Dots => write!(out, "."),
            Format::Line(t) => writeln!(out, "{}", t.render(e)),
        };
    }
}

/// Outputs with their conditions.
enum OutStep {
    Out(Output),
    If(Vec<(Cond, Vec<OutStep>)>, Vec<OutStep>),
}

fn outputs(stmts: &[Stmt]) -> Result<Vec<OutStep>> {
    stmts
        .iter()
        .map(|s| {
            Ok(match s {
                Stmt::Plugin(p) => {
                    OutStep::Out(output(p).with_context(|| format!("line {}: output '{}'", p.line, p.name))?)
                }
                Stmt::If(arms, other) => OutStep::If(
                    arms.iter().map(|(c, b)| Ok((c.clone(), outputs(b)?))).collect::<Result<_>>()?,
                    outputs(other)?,
                ),
            })
        })
        .collect()
}

fn output(p: &Plugin) -> Result<Output> {
    let mut o = Opts::new(p.opts.clone());
    o.ignore(&["id", "enable_metric"]);
    let out = match p.name.as_str() {
        "elasticsearch" | "pudu" => {
            for h in o.strs("hosts") {
                let host = h.split("://").last().unwrap_or("");
                if !["localhost", "127.0.0.1", "[::1]"].iter().any(|l| host.starts_with(l)) {
                    bail!("hosts => {h}: events are stored in this Pudu server, sending them elsewhere is not supported");
                }
            }
            // About the connection and template setup of a real cluster.
            o.ignore(&[
                "user",
                "password",
                "api_key",
                "ssl",
                "ssl_enabled",
                "cacert",
                "ssl_certificate_verification",
                "manage_template",
                "template",
                "template_name",
                "template_overwrite",
                "ilm_enabled",
                "sniffing",
                "ecs_compatibility",
                "document_type",
                "data_stream",
            ]);
            Output::Store(Box::new(Store {
                index: Template::new(&o.str("index").unwrap_or_else(|| "logstash-%{+YYYY.MM.dd}".into()))?,
                id: o.str("document_id").map(|s| Template::new(&s)).transpose()?,
                action: Template::new(&o.str("action").unwrap_or_else(|| "index".into()))?,
                pipeline: o.str("pipeline").map(|s| Template::new(&s)).transpose()?,
            }))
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
        _ => bail!("not supported. Available: elasticsearch, file, null, stdout"),
    };
    o.done()?;
    Ok(out)
}

/// Checks a configuration without running it.
pub fn check(text: &str) -> Result<()> {
    let c = conf::parse(text)?;
    Program::new(&c.filters)?;
    outputs(&c.outputs)?;
    c.inputs.iter().try_for_each(|p| inputs::Input::new(p).map(|_| ()))
}

pub struct Running {
    pub name: String,
    pub path: PathBuf,
    pub stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Running {
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

/// Starts the pipeline in `path`. Every mistake in the file is reported before anything starts.
pub fn start(engine: &Arc<Engine>, path: &FsPath) -> Result<Running> {
    let ctx = || format!("pipeline {}", path.display());
    let text = std::fs::read_to_string(path).with_context(ctx)?;
    let c = conf::parse(&text).with_context(ctx)?;
    let program = Program::new(&c.filters).with_context(ctx)?;
    let outs = outputs(&c.outputs).with_context(ctx)?;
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
    for i in ins {
        i.start(sink.clone(), &state).with_context(ctx)?;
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
        let mut wait = 1;
        while let Err(e) = emit(&engine, &outs, &events, &st, &label) {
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
    Ok(Running { name, path: path.to_path_buf(), stats, stop, worker: Some(worker) })
}

/// Index name and ingest pipeline.
type Target = (String, Option<String>);

#[derive(Default)]
struct Pending<'a> {
    stores: BTreeMap<Target, Vec<(Op, &'a Event)>>,
    files: BTreeMap<String, Vec<u8>>,
    stdout: Vec<u8>,
}

fn route<'a>(steps: &[OutStep], e: &'a Event, p: &mut Pending<'a>) -> Result<()> {
    for s in steps {
        match s {
            OutStep::If(arms, other) => {
                route(arms.iter().find(|(c, _)| eval(c, e)).map_or(other, |(_, b)| b), e, p)?;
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
            OutStep::Out(Output::Store(s)) => {
                let id = s.id.as_ref().map(|t| t.render(e));
                let source = Value::Object(e.data.clone()).to_string();
                let op = match (s.action.render(e).as_str(), id) {
                    ("delete", Some(id)) => Op::Delete { id },
                    ("update", Some(id)) => {
                        Op::Update { id, body: json!({"doc": e.data, "doc_as_upsert": true}) }
                    }
                    (a, id) => Op::Index { id, source, create: a == "create" },
                };
                let key = (s.index.render(e).to_lowercase(), s.pipeline.as_ref().map(|t| t.render(e)));
                p.stores.entry(key).or_default().push((op, e));
            }
        }
    }
    Ok(())
}

fn emit(engine: &Engine, outs: &[OutStep], events: &[Event], st: &Stats, label: &str) -> Result<()> {
    let mut p = Pending::default();
    events.iter().try_for_each(|e| route(outs, e, &mut p))?;
    let mut dead: Vec<(String, &Event)> = Vec::new();
    for ((index, pipeline), ops) in p.stores {
        let (ops, evs): (Vec<Op>, Vec<&Event>) = ops.into_iter().unzip();
        let results = match crate::ingest::write(engine, &index, pipeline.as_deref(), ops) {
            Ok(r) => r,
            // An index that cannot exist will not exist later either.
            Err(e) if e.downcast_ref::<crate::error::EsError>().is_some() => {
                dead.extend(evs.iter().map(|ev| (format!("[{index}] {e}"), *ev)));
                continue;
            }
            Err(e) => return Err(e),
        };
        for (r, ev) in results.into_iter().zip(evs) {
            match r {
                Ok(_) => {
                    st.stored.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => dead.push((format!("[{index}] {e}"), ev)),
            }
        }
    }
    for (path, bytes) in p.files {
        if let Some(d) = FsPath::new(&path).parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(&bytes))
            .with_context(|| format!("cannot write {path}"))?;
    }
    if !p.stdout.is_empty() {
        let mut o = std::io::stdout().lock();
        let _ = o.write_all(&p.stdout).and_then(|()| o.flush());
    }
    if !dead.is_empty() {
        st.rejected.fetch_add(dead.len() as u64, Ordering::Relaxed);
        dead_letter(engine, label, &dead)?;
    }
    Ok(())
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
pub fn test_run(text: &str, input: impl std::io::BufRead) -> Result<()> {
    let c = conf::parse(text)?;
    let p = Program::new(&c.filters)?;
    outputs(&c.outputs)?;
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
