//! Runs documents through pipelines: conditions, failures and what is done about them. After `CompoundProcessor`
//! and `ConditionalProcessor` of Elasticsearch 7.10 (Apache License 2.0, see NOTICE).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::doc::{weight, Doc};
use super::fail::{At, Fail};
use crate::filters::Env;
use crate::script::{event as scripted, Script};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Flow {
    Go,
    /// The document is not wanted.
    Drop,
}

pub type Done = Result<Flow, Fail>;
/// What a processor does to a document.
pub type Does = Box<dyn Fn(&mut Doc, &mut Run) -> Done + Send + Sync>;

/// How much of what is left is skipped.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Skip {
    #[default]
    Nothing,
    Pipeline,
    Everything,
}

/// A document's way through the pipelines.
#[derive(Default)]
pub struct Run {
    /// The pipelines it is in.
    pub names: Vec<String>,
    pub skip: Skip,
    /// Whether it was sent to another data stream, whose own pipeline comes next.
    pub moved: bool,
    /// What each processor did, if somebody wants to know.
    pub log: Option<Vec<Value>>,
    /// How much more may be written there.
    pub left: usize,
    /// How many processors ran, and since when.
    pub ran: u32,
    pub began: Option<Instant>,
    /// Nothing helps any more, whatever is to be done about failures.
    pub over: bool,
}

/// A document may not take longer. Loops in loops would go on for years.
const LONGEST: Duration = Duration::from_secs(60);

impl Run {
    fn step(&mut self) -> Result<(), Fail> {
        // Most documents are done before a look at the clock is worth it.
        self.ran = self.ran.saturating_add(1);
        if self.ran > 16 && self.began.get_or_insert_with(Instant::now).elapsed() > LONGEST {
            self.over = true;
            let m =
                format!("the pipelines take too long for this document, more than {} s", LONGEST.as_secs());
            return Err(Fail::new("timeout_exception", m));
        }
        Ok(())
    }

    /// Writes down what a processor did.
    fn note(&mut self, e: Value) -> Result<(), Fail> {
        let Some(l) = &mut self.log else { return Ok(()) };
        match self.left.checked_sub(weight(&e)) {
            Some(n) => self.left = n,
            None => {
                self.over = true;
                return Err(Fail::arg(
                    "the answer gets too large, ask with fewer documents or without `verbose`",
                ));
            }
        }
        l.push(e);
        Ok(())
    }
}

pub struct Pipeline {
    pub list: Vec<Processor>,
    pub on_failure: Vec<Processor>,
}

pub struct Condition {
    code: Arc<Script>,
    params: Value,
    source: String,
}

pub struct Processor {
    pub kind: String,
    pub tag: Option<String>,
    pub about: Option<String>,
    pub only: Option<Condition>,
    pub does: Work,
    pub ignore_failure: bool,
    pub on_failure: Vec<Processor>,
}

pub enum Work {
    Do(Does),
    Other(Finds),
}

/// Finds another pipeline.
pub type Finds = Box<dyn Fn(&Doc) -> Result<Found, Fail> + Send + Sync>;

/// Another pipeline and its name, or the name of one that is not there and whether that is fine.
pub enum Found {
    It(String, Arc<Pipeline>),
    Nothing(String, bool),
}

fn no_pipeline(name: &str) -> Fail {
    let m = format!("Pipeline processor configured for non-existent pipeline [{name}]");
    Fail::new("illegal_state_exception", m)
}

/// What a script or a condition did wrong.
pub fn script_failed(source: &str, why: String) -> Fail {
    let kind = match why.contains("null def reference") || why.contains("\" is null") {
        true => "null_pointer_exception",
        false => "illegal_argument_exception",
    };
    let mut f = Fail::new("script_exception", "runtime error").by(kind, why);
    f.tell("script", json!(source));
    f.tell("lang", json!("painless"));
    f
}

/// What is wrong with a script before it runs.
fn broken(source: &str, why: String) -> Fail {
    let mut f = Fail::new("script_exception", "compile error").by("illegal_argument_exception", why);
    f.tell("script", json!(source));
    f.tell("lang", json!("painless"));
    f
}

/// Compiles a script given in JSON.
pub fn painless(v: &Value, env: &Env) -> Result<(Arc<Script>, Value, String), Fail> {
    let stored = |id: &str| env.engine.upgrade()?.state_get("script", id);
    let g = scripted::given(v, stored).map_err(Fail::arg)?;
    let parse = |s: &str| crate::script::painless::parse(s, scripted::INGEST, &[]);
    let code = crate::script::compile("ingest", &g.source, parse).map_err(|e| broken(&g.source, e))?;
    if code.body.is_empty() {
        let m = "invalid function definition: found no statements for function [execute]";
        return Err(broken(&g.source, m.into()));
    }
    Ok((code, g.params, g.source))
}

const FAILURE: [&str; 4] =
    ["on_failure_message", "on_failure_processor_type", "on_failure_processor_tag", "on_failure_pipeline"];

/// Does what is to be done about a failure.
fn handle(list: &[Processor], f: Fail, d: &mut Doc, run: &mut Run) -> Done {
    let at = f.at.as_deref();
    let known = |k: &str, v: Option<&str>| (k.to_string(), json!(v));
    d.ingest.extend([
        known(FAILURE[0], Some(f.root()).filter(|m| *m != "null")),
        known(FAILURE[1], at.map(|a| &*a.kind)),
        known(FAILURE[2], at.and_then(|a| a.tag.as_deref())),
    ]);
    if let Some(p) = at.and_then(|a| a.pipeline.as_deref()) {
        d.ingest.insert(FAILURE[3].into(), p.into());
    }
    let r = steps(list, d, run, true);
    FAILURE.iter().for_each(|k| {
        d.ingest.shift_remove(*k);
    });
    r
}

/// Runs one after the other. What is done about a failure goes on after `terminate`, except for processors that say
/// what to do about their own failures: so it is in Elasticsearch.
fn steps(list: &[Processor], d: &mut Doc, run: &mut Run, all: bool) -> Done {
    for p in list {
        if run.skip != Skip::Nothing && (!all || p.ignore_failure || !p.on_failure.is_empty()) {
            continue;
        }
        // Where there is a condition, Elasticsearch takes that for the processor.
        let kind = if p.only.is_some() { "conditional" } else { &p.kind };
        if p.run(d, run).map_err(|f| p.at(kind, f, run))? == Flow::Drop {
            return Ok(Flow::Drop);
        }
    }
    Ok(Flow::Go)
}

impl Pipeline {
    /// Fails for a pipeline that is running already.
    pub fn run(&self, name: &str, d: &mut Doc, run: &mut Run) -> Done {
        if run.names.iter().any(|n| n == name) {
            let m = format!("Cycle detected for pipeline: {name}");
            return Err(Fail::new("graph_structure_exception", m));
        }
        run.names.push(name.into());
        let before = d.ingest.insert("pipeline".into(), name.into());
        let r = steps(&self.list, d, run, false).or_else(|f| match self.on_failure.is_empty() || run.over {
            true => Err(f),
            false => handle(&self.on_failure, f, d, run),
        });
        run.names.pop();
        match before {
            Some(v) => d.ingest.insert("pipeline".into(), v),
            None => d.ingest.shift_remove("pipeline"),
        };
        if run.skip == Skip::Pipeline {
            run.skip = Skip::Nothing;
        }
        r
    }
}

impl Condition {
    pub fn new(v: &Value, env: &Env) -> Result<Condition, Fail> {
        let (code, params, source) = painless(v, env)?;
        Ok(Condition { code, params, source })
    }

    fn check(&self, d: &Doc) -> Result<bool, Fail> {
        scripted::condition(&self.code, d, &self.params).map_err(|e| script_failed(&self.source, e))
    }
}

impl Processor {
    fn at(&self, kind: &str, mut f: Fail, run: &Run) -> Fail {
        if f.at.is_none() {
            f.at = Some(Box::new(At {
                kind: kind.into(),
                tag: self.tag.clone(),
                pipeline: run.names.last().cloned(),
            }));
        }
        f
    }

    fn act(&self, d: &mut Doc, run: &mut Run) -> Done {
        match &self.does {
            Work::Do(f) => f(d, run),
            Work::Other(find) => match find(d)? {
                Found::It(name, p) => p.run(&name, d, run),
                Found::Nothing(_, true) => Ok(Flow::Go),
                Found::Nothing(name, false) => Err(no_pipeline(&name)),
            },
        }
    }

    pub fn run(&self, d: &mut Doc, run: &mut Run) -> Done {
        run.step()?;
        if run.log.is_some() {
            return self.run_shown(d, run);
        }
        if let Some(c) = &self.only {
            // This is outside of what is done about failures of the processor.
            if !c.check(d)? {
                return Ok(Flow::Go);
            }
        }
        match self.act(d, run) {
            Err(f) if run.over => Err(f),
            Err(_) if self.ignore_failure => Ok(Flow::Go),
            Err(f) if !self.on_failure.is_empty() => {
                handle(&self.on_failure, self.at(&self.kind, f, run), d, run)
            }
            r => r,
        }
    }

    /// The same, writing down what happens. Here a condition is a part of the processor.
    fn run_shown(&self, d: &mut Doc, run: &mut Run) -> Done {
        match self.act_shown(d, run) {
            Ok(f) => Ok(f),
            Err(f) => {
                let f = self.at(&self.kind, f, run);
                if run.over {
                    return Err(f);
                }
                if self.ignore_failure {
                    return Ok(Flow::Go);
                }
                if self.on_failure.is_empty() {
                    return Err(f);
                }
                handle(&self.on_failure, f, d, run)
            }
        }
    }

    fn act_shown(&self, d: &mut Doc, run: &mut Run) -> Done {
        let mut entry = Map::new();
        entry.insert("processor_type".into(), json!(self.kind));
        entry.insert("status".into(), Value::Null);
        for (k, v) in [("description", &self.about), ("tag", &self.tag)] {
            if let Some(v) = v {
                entry.insert(k.into(), json!(v));
            }
        }
        let mut put = |status: &str, more: Vec<(&str, Value)>, run: &mut Run| {
            let mut e = std::mem::take(&mut entry);
            e["status"] = status.into();
            e.extend(more.into_iter().map(|(k, v)| (k.to_string(), v)));
            run.note(e.into())
        };
        let mut only = vec![];
        if let Some(c) = &self.only {
            let yes = c.check(d)?;
            only.push(("if", json!({"condition": c.source, "result": yes})));
            if !yes {
                put("skipped", only, run)?;
                return Ok(Flow::Go);
            }
        }
        let r = match &self.does {
            Work::Do(f) => f(d, run),
            Work::Other(find) => match find(d) {
                Ok(Found::It(name, p)) => {
                    // Whether it ends up in itself is known before anything is shown.
                    let mut quiet =
                        Run { names: run.names.clone(), ran: run.ran, began: run.began, ..Run::default() };
                    match p.run(&name, &mut d.clone(), &mut quiet) {
                        Err(f) if f.kind == "graph_structure_exception" => Err(f),
                        _ => {
                            put("success", only, run)?;
                            return p.run(&name, d, run);
                        }
                    }
                }
                Ok(Found::Nothing(name, ignore)) => {
                    // Shown with another type than elsewhere, and as an error also where all are ignored.
                    let f = Fail::arg(no_pipeline(&name).why);
                    if ignore {
                        only.push(("ignored_error", json!({"error": f.json()})));
                        only.push(("doc", shown(d)));
                        put("error_ignored", only, run)?;
                        return Ok(Flow::Go);
                    }
                    only.push(("error", f.json()));
                    put("error", only, run)?;
                    return Err(no_pipeline(&name));
                }
                Err(f) => Err(f),
            },
        };
        match &r {
            Ok(Flow::Go) => {
                only.push(("doc", shown(d)));
                put("success", only, run)?;
            }
            Ok(Flow::Drop) => put("dropped", only, run)?,
            Err(f) if self.ignore_failure => {
                only.push(("ignored_error", json!({"error": f.json()})));
                only.push(("doc", shown(d)));
                put("error_ignored", only, run)?;
            }
            Err(f) => {
                only.push(("error", f.json()));
                put("error", only, run)?;
            }
        }
        r
    }
}

/// A document in the answer to `_simulate`.
pub fn shown(d: &Doc) -> Value {
    let mut m = Map::new();
    for (k, v) in &d.about {
        // They are texts here, whatever they are.
        m.insert(k.clone(), if v.is_null() { Value::Null } else { crate::mustache::java(v).into() });
    }
    m.insert("_source".into(), Value::Object(d.source.clone()));
    m.insert("_ingest".into(), Value::Object(d.ingest.clone()));
    m.into()
}
