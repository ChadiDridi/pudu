//! Makes pipelines out of their definitions.

use serde_json::{Map, Value};

use super::doc::{class, Field};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Condition, Flow, Found, Pipeline, Processor, Skip, Work};
use super::{fields, parts, places, texts, times, web};
use crate::enrich::Adder;
use crate::entry;
use crate::filters::Env;
use crate::mustache::java_order;
use crate::shape::Relation;

/// What pipelines and processors are made with.
pub struct Maker<'a> {
    pub env: &'a Env,
    /// Off for what is stored already.
    pub strict: bool,
}

/// Processors in each other.
const DEEPEST: usize = 50;

impl Maker<'_> {
    pub fn pipeline(&self, name: &str, def: &Value) -> Result<Pipeline, Fail> {
        let Value::Object(m) = def else {
            return Err(Fail::parse("the definition of a pipeline must be an object"));
        };
        let mut o = Opts::new("", m.clone(), self.strict);
        o.text("description")?;
        o.whole("version")?;
        o.map("_meta")?;
        o.on("deprecated", false)?;
        let list = match self.strict {
            true => o.needed_list("processors")?,
            false => o.list("processors")?.unwrap_or_default(),
        };
        let mut list = self.list(list, 0)?;
        let had = m.get("on_failure").is_some_and(|v| !v.is_null());
        if !self.strict {
            o.map.retain(|k, v| k != "on_failure" || v.is_array());
        }
        let on_failure = self.list(o.list("on_failure")?.unwrap_or_default(), 0)?;
        if !self.strict && m.get("on_failure").and_then(Value::as_array).is_some_and(Vec::is_empty) {
            list.iter_mut().filter(|p| p.on_failure.is_empty()).for_each(|p| p.ignore_failure = true);
        }
        if self.strict && !o.map.is_empty() {
            let l: Vec<&str> = java_order(&o.map).into_iter().map(|(k, _)| k.as_str()).collect();
            let why = "doesn't support one or more provided configuration parameters";
            return Err(Fail::parse(format!("pipeline [{name}] {why} [{}]", l.join(", "))));
        }
        if self.strict && had && on_failure.is_empty() {
            let m = format!("pipeline [{name}] cannot have an empty on_failure option defined");
            return Err(Fail::parse(m));
        }
        Ok(Pipeline { list, on_failure })
    }

    /// All that is wrong with them, not just the first.
    fn list(&self, l: Vec<Value>, depth: usize) -> Result<Vec<Processor>, Fail> {
        let (mut out, mut wrong) = (Vec::new(), Vec::<Fail>::new());
        for p in l {
            let Value::Object(p) = p else {
                let null =
                    "Cannot invoke \"java.util.Map.entrySet()\" because \"processorConfigWithKey\" is null";
                return Err(if p.is_null() {
                    Fail::null(null)
                } else {
                    Fail::cast(class(&p), "java.util.Map")
                });
            };
            for (kind, body) in p {
                match self.processor(&kind, body, depth) {
                    Ok(p) => out.push(p),
                    Err(f) => wrong.push(f),
                }
            }
        }
        let mut wrong = wrong.into_iter();
        let Some(mut first) = wrong.next() else { return Ok(out) };
        let others: Vec<Value> = wrong
            .map(|f| {
                let mut v = f.json();
                v.as_object_mut().unwrap().shift_remove("root_cause");
                v
            })
            .collect();
        if !others.is_empty() {
            first.tell("suppressed", others);
        }
        Err(first)
    }

    pub fn processor(&self, kind: &str, body: Value, depth: usize) -> Result<Processor, Fail> {
        if self.strict {
            return self.made(kind, body, depth);
        }
        // Older versions took more. What was stored then must not keep the others from their work.
        let rest = body.clone();
        self.made(kind, body, depth).or_else(|f| {
            let get = |k: &str| rest.get(k);
            let tag = get("tag").map(crate::event::display);
            let ignore_failure = get("ignore_failure").is_some_and(|v| *v == true || v == "true");
            let l = get("on_failure").and_then(Value::as_array).cloned().unwrap_or_default();
            let on_failure = self.list(l, depth + 1)?;
            let does = Work::Do(Box::new(move |_, _| Err(f.clone())));
            Ok(Processor {
                kind: kind.into(),
                tag,
                about: None,
                only: None,
                does,
                ignore_failure,
                on_failure,
            })
        })
    }

    fn made(&self, kind: &str, body: Value, depth: usize) -> Result<Processor, Fail> {
        if depth > DEEPEST {
            return Err(Fail::parse(format!("processors can be {DEEPEST} deep and no more")));
        }
        let mut o = Opts::new("", Map::new(), self.strict);
        o.map = match body {
            Value::Object(m) => m,
            Value::String(s) if kind == "script" => {
                Map::from_iter([("source".to_string(), Value::String(s))])
            }
            v => {
                o.kind = kind.into();
                let why = match v {
                    Value::Null => "processor config cannot be [null]".into(),
                    v => format!("property isn't a map, but of type [{}]", class(&v)),
                };
                return Err(o.about(Fail::parse(why), None));
            }
        };
        let tag = o.text("tag")?;
        o.tag = tag.clone();
        let about = o.text("description")?;
        let only = o.take("if");
        // Nodes that do not know them refuse them.
        let is_new = matches!(kind, "circle" | "geo_grid") && self.strict && entry::level() < 11;
        if !KINDS.contains(&kind) || is_new {
            o.kind = kind.into();
            return Err(o.about(Fail::parse(format!("No processor type exists with name [{kind}]")), None));
        }
        o.tag = None;
        let mut ignore_failure = o.on("ignore_failure", false)?;
        if !self.strict {
            // This is how they were understood.
            o.map.retain(|k, v| k != "on_failure" || v.is_array());
            ignore_failure |= o.map.get("on_failure").and_then(Value::as_array).is_some_and(Vec::is_empty);
        }
        let had = o.map.get("on_failure").is_some_and(|v| !v.is_null());
        let on_failure = self.list(o.list("on_failure")?.unwrap_or_default(), depth + 1)?;
        (o.kind, o.tag) = (kind.into(), tag.clone());
        if self.strict && had && on_failure.is_empty() {
            return Err(o.wrong("on_failure", "processors list cannot be empty"));
        }
        let field = o.map.get("field").map(crate::event::display).unwrap_or_default();
        let mut does = self.work(kind, &mut o, depth).map_err(|f| o.about(f, None))?;
        if !self.strict && matches!(kind, "join" | "sort" | "json") && o.on("ignore_missing", false)? {
            // These took it, unlike in Elasticsearch.
            let field = Field::fixed(&field);
            does = match does {
                Work::Do(f) => Work::Do(Box::new(move |d, run| match d.there(&*field.at(d)?)? {
                    true => f(d, run),
                    false => Ok(Flow::Go),
                })),
                other => other,
            };
        }
        let only = match only {
            None => None,
            // It never was true.
            Some(Value::String(s)) if !self.strict && s.trim().is_empty() => {
                Some(Condition::new(&"false".into(), self.env)?)
            }
            Some(v) => Some(Condition::new(&v, self.env).map_err(|f| o.about(f, None))?),
        };
        o.done()?;
        Ok(Processor { kind: kind.into(), tag, about, only, does, ignore_failure, on_failure })
    }

    fn work(&self, kind: &str, o: &mut Opts, depth: usize) -> Result<Work, Fail> {
        if let Some(f) = texts::simple(kind, o) {
            return f.map(Work::Do);
        }
        Ok(Work::Do(match kind {
            "convert" => texts::convert(o)?,
            "split" => texts::split_up(o)?,
            "join" => texts::join(o)?,
            "sort" => texts::sort(o)?,
            "set" => fields::set(o)?,
            "append" => fields::append(o)?,
            "remove" => fields::remove(o)?,
            "rename" => fields::rename(o)?,
            "fail" => fields::fail(o)?,
            "dot_expander" => fields::expand_dots(o)?,
            "reroute" => fields::reroute(o)?,
            "drop" => Box::new(|_, _| Ok(Flow::Drop)),
            "terminate" => Box::new(|_, run| {
                run.skip = Skip::Pipeline;
                Ok(Flow::Go)
            }),
            "foreach" => {
                let m = o
                    .map("processor")?
                    .ok_or_else(|| o.wrong("processor", "required property is missing"))?;
                if m.len() != 1 {
                    return Err(o.wrong("processor", "Must specify exactly one processor type"));
                }
                let (k, v) = m.into_iter().next().unwrap();
                // Where it is wrong is told as if it were this one.
                let inner = self.processor(&k, v, depth + 1).map_err(|mut f| {
                    if let Some(m) = &mut f.more {
                        m.retain(|k, _| !matches!(k.as_str(), "processor_type" | "processor_tag"));
                    }
                    f
                })?;
                fields::foreach(o, inner)?
            }
            "script" => self.script(o)?,
            "pipeline" => return self.other(o),
            "enrich" => self.enrich(o)?,
            "json" => parts::json(o)?,
            "kv" => parts::pairs(o)?,
            "csv" => parts::csv(o)?,
            "dissect" => parts::dissect(o)?,
            "grok" => parts::grok(o)?,
            "date" => times::date(o)?,
            "date_index_name" => times::index_name(o)?,
            "user_agent" => web::agent(o)?,
            "geoip" | "ip_location" => web::place(o, self.env)?,
            "circle" => places::circle(o)?,
            "geo_grid" => places::grid(o)?,
            "community_id" => web::community(o)?,
            "network_direction" => web::direction(o)?,
            "uri_parts" => web::uri(o)?,
            "registered_domain" => web::domain(o)?,
            "fingerprint" => super::prints::fingerprint(o)?,
            "redact" => super::prints::redact(o)?,
            _ => return Err(Fail::parse(format!("No processor type exists with name [{kind}]"))),
        }))
    }

    fn script(&self, o: &mut Opts) -> Result<super::run::Does, Fail> {
        let mut v = Map::new();
        for k in ["source", "inline", "id", "lang", "params", "options"] {
            if let Some(x) = o.take(k) {
                v.insert(k.into(), x);
            }
        }
        let (code, params, source) = super::run::painless(&v.into(), self.env)?;
        Ok(Box::new(move |d, _| {
            crate::script::event::ingest(&code, d, &params)
                .map_err(|e| super::run::script_failed(&source, e))?;
            Ok(Flow::Go)
        }))
    }

    /// The processor that runs another pipeline.
    fn other(&self, o: &mut Opts) -> Result<Work, Fail> {
        let name = o.need("name")?;
        let name = o.template(&name)?;
        let ignore = o.on("ignore_missing_pipeline", false)?;
        let engine = self.env.engine.clone();
        Ok(Work::Other(Box::new(move |d| {
            let name = d.render(&name)?;
            let e = engine.upgrade().ok_or_else(|| Fail::arg("no pipelines here"))?;
            match super::stored(&e, &name)? {
                Some(p) => Ok(Found::It(name, p)),
                None => Ok(Found::Nothing(name, ignore)),
            }
        })))
    }

    fn enrich(&self, o: &mut Opts) -> Result<super::run::Does, Fail> {
        let policy = o.need("policy_name")?;
        let field = o.need("field")?;
        let field = Field::of(o.template(&field)?);
        let ignore_missing = o.on("ignore_missing", false)?;
        let replace = o.on("override", true)?;
        let target = o.need("target_field")?;
        let target = Field::of(o.template(&target)?);
        let max = o.whole("max_matches")?.unwrap_or(1);
        if !(1..=128).contains(&max) {
            return Err(o.wrong("max_matches", "should be between 1 and 128"));
        }
        // Left over, it is an unknown option.
        let known = !self.strict || entry::level() >= 11;
        let how = if known { o.text("shape_relation")? } else { None };
        let how = how.unwrap_or_else(|| "intersects".into());
        let Some(how) = Relation::read(&how) else {
            return Err(o.wrong("shape_relation", format!("unknown relation [{how}]")));
        };
        let engine = self.env.engine.clone();
        let a = Adder { engine, policy, field, target, ignore_missing, replace, max: max as usize, how };
        if self.strict {
            a.check().map_err(|e| Fail::arg(format!("{e:#}")))?;
        }
        Ok(Box::new(move |d, _| {
            a.run(d)?;
            Ok(Flow::Go)
        }))
    }
}

/// All processors there are.
pub const KINDS: [&str; 42] = [
    "append",
    "bytes",
    "circle",
    "community_id",
    "convert",
    "csv",
    "date",
    "date_index_name",
    "dissect",
    "dot_expander",
    "drop",
    "enrich",
    "fail",
    "fingerprint",
    "foreach",
    "geo_grid",
    "geoip",
    "grok",
    "gsub",
    "html_strip",
    "ip_location",
    "join",
    "json",
    "kv",
    "lowercase",
    "network_direction",
    "pipeline",
    "redact",
    "registered_domain",
    "remove",
    "rename",
    "reroute",
    "script",
    "set",
    "sort",
    "split",
    "terminate",
    "trim",
    "uppercase",
    "uri_parts",
    "urldecode",
    "user_agent",
];
