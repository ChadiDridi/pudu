//! What scripts of pipelines get to see: `event` in Ruby, `ctx` in Painless.

use std::cell::RefCell;
use std::collections::HashMap;

use serde_json::{Map as Json, Value};

use super::{times::When, Host, Map, Script, V};
use crate::dates;
use crate::event::{Event, Path, Template};
use crate::ingest::doc::{check_about, class, Doc, ABOUT};

/// Names a `ruby` filter knows.
pub const RUBY: &[&str] = &["event", "new_event_block", "logger"];
/// Names an ingest script knows.
pub const INGEST: &[&str] = &["ctx", "params"];

/// The outcome of a `ruby` filter.
pub struct Ran {
    pub cancelled: bool,
    pub more: Vec<Event>,
}

struct EventHost<'a> {
    /// The event itself, then those the script makes.
    events: RefCell<Vec<(Event, bool)>>,
    more: RefCell<Vec<u32>>,
    /// `@name` variables, which live as long as the filter.
    kept: &'a parking_lot::Mutex<HashMap<String, Value>>,
    used: RefCell<HashMap<String, V>>,
}

fn value(e: &Event, p: &str) -> V {
    match e.get(&Path::new(p)) {
        None => V::Null,
        Some(v) if p == "@timestamp" => {
            let ms = v.as_str().map_or_else(|| v.as_i64(), dates::parse_date);
            ms.map_or(V::from(v), |ms| When::stamp(ms, dates::Zone::UTC).into())
        }
        Some(v) => v.into(),
    }
}

fn json(v: &V) -> Value {
    match v {
        V::Time(t) => dates::format_ms(t.at.ms).into(),
        v => v.json(),
    }
}

impl Host for EventHost<'_> {
    fn global(&self, name: &str) -> Option<V> {
        match name {
            "event" => Some(V::Obj("event", 0)),
            "new_event_block" => Some(V::Obj("new_event_block", 0)),
            "logger" => Some(V::Obj("logger", 0)),
            n => {
                let mut used = self.used.borrow_mut();
                if let Some(v) = used.get(n) {
                    return Some(v.clone());
                }
                let v = V::from(self.kept.lock().get(n)?);
                used.insert(n.into(), v.clone());
                Some(v)
            }
        }
    }

    fn assign(&self, name: &str, v: V) -> Result<(), String> {
        if !name.starts_with('@') {
            return Err(format!("cannot assign to {name}"));
        }
        let mut used = self.used.borrow_mut();
        if used.len() >= 1000 {
            return Err("too many variables".into());
        }
        used.insert(name.into(), v);
        Ok(())
    }

    fn call(&self, obj: &str, id: u32, name: &str, args: &[V]) -> Result<V, String> {
        let text = |i: usize| match args.get(i) {
            Some(V::Str(s)) => Ok(s.to_string()),
            _ => Err(format!("{name} needs the name of a field")),
        };
        let new = |e: Event| {
            let mut l = self.events.borrow_mut();
            if l.len() >= 10_000 {
                return Err("too many events".to_string());
            }
            l.push((e, false));
            Ok(V::Obj("event", l.len() as u32 - 1))
        };
        match (obj, name) {
            ("", "puts") => {
                args.iter().for_each(|a| eprintln!("ruby: {}", a.text()));
                return Ok(V::Null);
            }
            ("", "new_event") => {
                let m = match args.first() {
                    Some(m @ V::Map(_)) => m.whole()?,
                    None | Some(V::Null) => Value::Object(Json::new()),
                    _ => return Err("an event is made from a hash".into()),
                };
                return new(Event::from_map(m.as_object().cloned().unwrap_or_default()));
            }
            ("new_event_block", "call") => {
                let Some(V::Obj("event", i)) = args.first() else { return Err("call needs an event".into()) };
                self.more.borrow_mut().push(*i);
                return Ok(V::Null);
            }
            ("logger", _) => {
                eprintln!("ruby {name}: {}", args.iter().map(V::text).collect::<Vec<_>>().join(" "));
                return Ok(V::Null);
            }
            ("event", "clone" | "dup") => {
                let e = self.events.borrow()[id as usize].0.clone();
                return new(e);
            }
            ("event", _) => {}
            _ => return Err(format!("{obj} has no method {name}")),
        }
        let mut l = self.events.borrow_mut();
        let (e, cancelled) = &mut l[id as usize];
        Ok(match name {
            "get" | "[]" => value(e, &text(0)?),
            "set" | "[]=" => {
                let p = text(0)?;
                let v = args.get(1).cloned().unwrap_or(V::Null);
                let j = json(&v);
                if p == "@timestamp" && j.as_str().and_then(dates::parse_date).is_none() {
                    return Err("@timestamp must be a time".into());
                }
                e.set(&Path::new(&p), j);
                v
            }
            "remove" => {
                let p = text(0)?;
                let v = value(e, &p);
                e.remove(&Path::new(&p));
                v
            }
            "include?" => V::Bool(e.get(&Path::new(&text(0)?)).is_some()),
            "tag" => {
                e.tag(&text(0)?);
                V::Null
            }
            "cancel" => {
                *cancelled = true;
                V::Null
            }
            "uncancel" => {
                *cancelled = false;
                V::Null
            }
            "cancelled?" => V::Bool(*cancelled),
            "timestamp" => When::stamp(e.timestamp(), dates::Zone::UTC).into(),
            "timestamp=" => {
                e.set(&Path::new("@timestamp"), json(args.first().unwrap_or(&V::Null)));
                V::Null
            }
            "to_hash" | "to_h" => V::from(&Value::Object(e.data.clone())),
            "to_hash_with_metadata" => {
                let mut m = e.data.clone();
                m.insert("@metadata".into(), Value::Object(e.meta.clone()));
                V::from(&Value::Object(m))
            }
            "to_json" => Value::Object(e.data.clone()).to_string().into(),
            "metadata" => V::from(&Value::Object(e.meta.clone())),
            "sprintf" => Template::new(&text(0)?).map_err(|e| e.to_string())?.render(e).into(),
            "to_s" => Value::Object(e.data.clone()).to_string().into(),
            "nil?" => V::Bool(false),
            n => return Err(format!("event has no method {n}")),
        })
    }
}

/// Runs the code of a `ruby` filter on an event.
pub fn ruby(
    s: &Script,
    e: &mut Event,
    kept: &parking_lot::Mutex<HashMap<String, Value>>,
) -> Result<Ran, String> {
    let host = EventHost {
        events: RefCell::new(vec![(std::mem::take(e), false)]),
        more: RefCell::default(),
        kept,
        used: RefCell::default(),
    };
    let r = s.run(&host);
    let mut all = host.events.into_inner();
    let mut more: Vec<Event> = Vec::new();
    if r.is_ok() {
        for i in host.more.into_inner() {
            if i > 0 && !all[i as usize].1 {
                more.push(all[i as usize].0.clone());
            }
        }
    }
    let (first, cancelled) = all.swap_remove(0);
    *e = first;
    let used = host.used.into_inner();
    if !used.is_empty() {
        let mut k = kept.lock();
        used.into_iter().for_each(|(n, v)| {
            k.insert(n, v.json());
        });
    }
    r.map(|_| Ran { cancelled, more })
}

/// `ctx` for conditions. Only the fields a script asks for are converted.
struct Look<'a>(&'a Doc, &'a Value);

impl Look<'_> {
    fn field(&self, k: &str) -> Option<V> {
        self.0.first(false, k).map(V::from)
    }
}

impl Host for Look<'_> {
    fn global(&self, name: &str) -> Option<V> {
        match name {
            "ctx" => Some(V::Obj("ctx", 0)),
            "params" => Some(self.1.into()),
            _ => None,
        }
    }

    fn call(&self, _: &str, _: u32, name: &str, args: &[V]) -> Result<V, String> {
        let k = args.first().map(V::text).unwrap_or_default();
        Ok(match (name, args.len()) {
            ("[]" | "get", 1) => self.field(&k).unwrap_or(V::Null),
            ("getOrDefault", 2) => self.field(&k).unwrap_or_else(|| args[1].clone()),
            ("containsKey", 1) => V::Bool(self.field(&k).is_some()),
            ("size", 0) => V::Int((self.0.source.len() + self.0.about.len()) as i64),
            ("isEmpty", 0) => V::Bool(false),
            ("keySet", 0) => V::list(
                self.0.source.keys().chain(self.0.about.keys()).map(|k| V::from(k.as_str())).collect(),
            ),
            _ => return Err(format!("ctx.{name} is not supported in a condition")),
        })
    }
}

pub fn condition(s: &Script, e: &Doc, params: &Value) -> Result<bool, String> {
    match s.run(&Look(e, params))? {
        V::Bool(b) => Ok(b),
        V::Null => Err("Cannot invoke \"Object.getClass()\" because \"value\" is null".into()),
        v => Err(format!("cannot cast def [{}] to boolean", v.class())),
    }
}

/// `ctx` as a map that a script may change, and `params`.
pub struct Ctx {
    pub ctx: V,
    pub params: V,
}

impl Host for Ctx {
    fn global(&self, name: &str) -> Option<V> {
        match name {
            "ctx" => Some(self.ctx.clone()),
            "params" => Some(self.params.clone()),
            _ => None,
        }
    }
}

/// Runs an ingest script, which changes the document through `ctx`.
pub fn ingest(s: &Script, d: &mut Doc, params: &Value) -> Result<(), String> {
    let mut m = Map::new();
    m.extend(d.source.iter().chain(&d.about).map(|(k, v)| (k.clone(), V::from(v))));
    let host = Ctx { ctx: V::map(m), params: params.into() };
    s.run(&host)?;
    let Value::Object(mut out) = host.ctx.whole()? else { return Err("ctx is gone".into()) };
    let mut about = Json::new();
    for n in ABOUT {
        if let Some(v) = out.shift_remove(n) {
            if d.about.get(n) != Some(&v) {
                check_about(n, &v).map_err(|f| f.why)?;
            }
            about.insert(n.into(), v);
        } else if n == "_version" && d.about.contains_key(n) {
            return Err("_version cannot be removed".into());
        }
    }
    (d.source, d.about) = (out, about);
    Ok(())
}

/// A script as JSON gives it: text, or an object with `source` and `params`.
pub struct Given {
    pub source: String,
    pub params: Value,
}

/// `stored` looks up a script by its id.
pub fn given(v: &Value, stored: impl Fn(&str) -> Option<Value>) -> Result<Given, String> {
    let none = || Value::Object(Json::new());
    let lang = |v: &Value| match v.get("lang").and_then(Value::as_str) {
        None | Some("painless" | "expression") => Ok(()),
        Some(l) => Err(format!("script_lang not supported [{l}]")),
    };
    if let Some(s) = v.as_str() {
        return Ok(Given { source: s.into(), params: none() });
    }
    let o = v.as_object().ok_or("a script is text or an object")?;
    lang(v)?;
    let params = o.get("params").cloned().unwrap_or_else(none);
    if let Some(id) = o.get("id").and_then(Value::as_str) {
        let s = stored(id).ok_or_else(|| format!("unable to find script [{id}] in cluster state"))?;
        lang(&s["script"])?;
        let source = s["script"]["source"].as_str().ok_or_else(|| format!("script [{id}] has no source"))?;
        return Ok(Given { source: source.into(), params });
    }
    let source = o.get("source").or_else(|| o.get("inline")).and_then(Value::as_str);
    Ok(Given {
        source: source
            .ok_or("must specify either [source] for an inline script or [id] for a stored script")?
            .into(),
        params,
    })
}

/// What an update script decided.
pub struct Changed {
    /// `index`, `delete` or `none`.
    pub op: String,
    pub source: Value,
    /// The other entries of `ctx`.
    pub meta: Json<String, Value>,
}

/// Runs an update script. `meta` are the entries of `ctx` besides `_source`, of which it may only change those that are
/// `free`. Whether an operation that is not known is a mistake depends on the request: `strict`.
pub fn change(
    script: &Value,
    meta: Json<String, Value>,
    source: &Value,
    free: &[&str],
    strict: bool,
) -> Result<Changed, String> {
    let g = given(script, |_| None)?;
    let s = super::compile("update", &g.source, |s| super::painless::parse(s, INGEST, &[]))?;
    let mut m = Map::new();
    m.extend(meta.iter().map(|(k, v)| (k.clone(), V::from(v))));
    m.insert("_source".into(), source.into());
    let host = Ctx { ctx: V::map(m), params: (&g.params).into() };
    s.run(&host)?;
    let mut out = host.ctx.whole()?;
    // Older versions did not look at all of this, and all nodes have to do the same.
    let new = crate::entry::level() >= 9;
    let op = match out["op"].as_str() {
        _ if new && !matches!(out["op"], Value::String(_) | Value::Null) => {
            let (v, kind) = (crate::event::display(&out["op"]), class(&out["op"]));
            return Err(format!(
                "op [{v}] is wrong type, expected assignable to [java.lang.String], not [{kind}]"
            ));
        }
        None if new && strict => return Err("op cannot be null".into()),
        Some(o) if new && strict && !matches!(o, "delete" | "index" | "noop") => {
            return Err(format!("[op] must be one of delete, index, noop, not [{o}]"));
        }
        // A document that is new can only be created or left out.
        o if new && meta["op"] == "create" && o != Some("create") => "none",
        o if new && meta["op"] != "create" && !matches!(o, Some("index" | "delete")) => "none",
        Some("index" | "create") => "index",
        Some("none" | "noop") => "none",
        Some("delete") => "delete",
        o => return Err(format!("Operation type [{}] not allowed", o.unwrap_or("null"))),
    };
    let source = out["_source"].take();
    if op == "index" && !source.is_object() {
        return Err("ctx._source must stay an object".into());
    }
    let mut out = match out {
        Value::Object(o) => o,
        _ => Json::new(),
    };
    ["op", "_source"].iter().for_each(|k| drop(out.shift_remove(*k)));
    if new {
        for (k, v) in meta.iter().filter(|(k, _)| *k != "op" && !free.contains(&k.as_str())) {
            match out.get(k) {
                Some(new) if new == v => {}
                Some(_) => return Err(format!("{k} cannot be updated")),
                None => return Err(format!("{k} cannot be removed")),
            }
        }
        if let Some((k, v)) = out.iter().find(|(k, _)| !meta.contains_key(*k)) {
            return Err(format!("Cannot put key [{k}] with value [{}] into ctx", crate::event::display(v)));
        }
    }
    Ok(Changed { op: op.into(), source, meta: out })
}

/// Replaces the id of a stored script by its text.
pub fn inline(v: &mut Value, stored: impl Fn(&str) -> Option<Value>) -> Result<(), String> {
    if v.get("id").is_some() {
        let g = given(v, stored)?;
        *v = serde_json::json!({"source": g.source, "params": g.params});
    }
    Ok(())
}
