//! Processors that put, move and remove fields. After the module `ingest-common` of Elasticsearch 7.10 (Apache
//! License 2.0, see NOTICE), except for `reroute` and `keep`, which are written after what 8.17 does.

use serde_json::{Map, Value};

use super::doc::{wrong_class, Doc, Field, Path, ABOUT};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow, Processor, Skip};
use super::texts::Filled;
use crate::mustache::{java, Escape};

type Made = Result<Does, Fail>;

fn escape(o: &mut Opts) -> Result<Escape, Fail> {
    let media = o.text("media_type")?.unwrap_or_else(|| "application/json".into());
    match Escape::of(&media) {
        Some(e) => Ok(e),
        None if !o.strict => Ok(Escape::Json),
        None => {
            Err(o.wrong("media_type", format!("property does not contain a supported media type [{media}]")))
        }
    }
}

fn is_empty(v: &Value) -> bool {
    v.is_null() || v.as_str() == Some("")
}

pub fn set(o: &mut Opts) -> Made {
    let field = o.need("field")?;
    let from = o.text("copy_from")?;
    let escape = escape(o)?;
    let (from, value) = match from {
        None => {
            let v = o.needed("value")?;
            (None, Some(Filled::new(o, v, escape)?))
        }
        Some(f) => {
            if o.take("value").is_some() {
                let m = "cannot set both `copy_from` and `value` in the same processor";
                return Err(o.wrong("copy_from", m));
            }
            (Some(Field::fixed(&f)), None)
        }
    };
    let replace = o.on("override", true)?;
    let field = Field::of(o.template(&field)?);
    let some = o.on("ignore_empty_value", false)?;
    Ok(Box::new(move |d, _| {
        let to = field.at(d)?;
        if !replace && d.there(&to)? && !d.get(&to)?.is_null() {
            return Ok(Flow::Go);
        }
        let v = match (&from, &value) {
            (Some(f), _) => {
                let v = d.find(&*f.at(d)?, some)?;
                d.room(&v)?;
                let v = v.into_owned();
                if some && is_empty(&v) {
                    return Ok(Flow::Go);
                }
                v
            }
            (_, Some(t)) => {
                let v = t.value(d)?;
                if some && t.is_template() && is_empty(&v) {
                    return Ok(Flow::Go);
                }
                v
            }
            _ => return Ok(Flow::Go),
        };
        d.set(&to, v)?;
        Ok(Flow::Go)
    }))
}

pub fn append(o: &mut Opts) -> Made {
    let field = o.need("field")?;
    let v = o.needed("value")?;
    let twice = o.on("allow_duplicates", true)?;
    let field = Field::of(o.template(&field)?);
    let escape = escape(o)?;
    let value = Filled::new(o, v, escape)?;
    Ok(Box::new(move |d, _| {
        let to = field.at(d)?;
        let v = value.value(d)?;
        d.append(&to, v, twice)?;
        Ok(Flow::Go)
    }))
}

fn special(name: &str) -> bool {
    is_about(name) || matches!(name, "_ingest" | "_source")
}

/// Takes out all fields in objects that are to be gone. The names of `others` may mean something else than the field
/// that has them: `a.b` is `b` in `a`, and `_index` is not in the document.
fn prune(m: &mut Map<String, Value>, before: &str, gone: &dyn Fn(&str) -> bool, others: &mut Vec<String>) {
    m.retain(|k, v| {
        let name = format!("{before}{k}");
        let other = k.contains('.') || k.is_empty() || (before.is_empty() && special(k));
        if gone(&name) {
            if other {
                others.push(name);
            }
            return other;
        }
        if let (Value::Object(m), false) = (v, other) {
            prune(m, &format!("{name}."), gone, others);
        }
        true
    });
}

/// Whether one of them is the other, or something in it.
fn within(outer: &str, inner: &str) -> bool {
    inner.strip_prefix(outer).is_some_and(|r| r.is_empty() || r.starts_with('.'))
}

pub fn remove(o: &mut Opts) -> Made {
    let fields = |o: &mut Opts, k: &str| -> Result<Vec<Field>, Fail> {
        let l = match o.take(k) {
            None => vec![],
            Some(Value::Array(l)) => l.iter().map(java).collect(),
            Some(v) => vec![java(&v)],
        };
        l.iter().map(|s| Ok(Field::of(o.template(s)?))).collect()
    };
    let has = |o: &Opts, k: &str| o.map.get(k).is_some_and(|v| !v.is_null());
    let (with, keeps) = (has(o, "field"), has(o, "keep"));
    let gone = fields(o, "field")?;
    let keep = fields(o, "keep")?;
    if with && keeps {
        return Err(o.wrong("keep", "and [field] cannot both be used in the same processor"));
    }
    if gone.is_empty() && keep.is_empty() {
        return Err(o.wrong("keep", "or [field] must be specified"));
    }
    let ignore = o.on("ignore_missing", false)?;
    if keeps && !keep.is_empty() {
        return Ok(Box::new(move |d, _| {
            let keep = keep.iter().map(|f| f.name(d)).collect::<Result<Vec<_>, Fail>>()?;
            let gone = |n: &str| !keep.iter().any(|k| within(k, n) || within(n, k));
            let mut others = Vec::new();
            prune(&mut d.source, "", &gone, &mut others);
            for n in others {
                let p = Path::new(&n)?;
                if d.has(&p) {
                    d.remove(&p)?;
                }
            }
            Ok(Flow::Go)
        }));
    }
    Ok(Box::new(move |d, _| {
        for f in &gone {
            let p = f.at(d)?;
            if !ignore || d.there(&p)? {
                d.remove(&p)?;
            }
        }
        Ok(Flow::Go)
    }))
}

pub fn rename(o: &mut Opts) -> Made {
    let from = o.need("field")?;
    let from = o.template(&from)?;
    let to = o.need("target_field")?;
    let to = o.template(&to)?;
    let ignore = o.on("ignore_missing", false)?;
    let replace = o.on("override", false)?;
    Ok(Box::new(move |d, _| {
        let name = d.render(&from)?;
        if name.is_empty() {
            return if ignore { Ok(Flow::Go) } else { Err(Fail::arg("field [] doesn't exist")) };
        }
        let p = Path::new(&name)?;
        if !d.has_within(&p)? {
            return if ignore {
                Ok(Flow::Go)
            } else {
                Err(Fail::arg(format!("field [{name}] doesn't exist")))
            };
        }
        // A place that a list does not have is found out before something is lost.
        let target = Path::new(&d.render(&to)?)?;
        if d.has_within(&target)? && !replace {
            return Err(Fail::arg(format!("field [{}] already exists", target.text)));
        }
        let v = d.get(&p)?.into_owned();
        d.remove(&p)?;
        if let Err(e) = d.set(&target, v.clone()) {
            d.set(&p, v)?;
            return Err(e);
        }
        Ok(Flow::Go)
    }))
}

pub fn fail(o: &mut Opts) -> Made {
    let m = o.need("message")?;
    let m = o.template(&m)?;
    Ok(Box::new(move |d, _| Err(Fail::new("fail_processor_exception", d.render(&m)?))))
}

pub fn foreach(o: &mut Opts, inner: Processor) -> Made {
    let field = o.field("field")?;
    let ignore = o.on("ignore_missing", false)?;
    Ok(Box::new(move |d, run| {
        let p = field.at(d)?;
        let v = d.find(&p, ignore)?;
        d.room(&v)?;
        let v = v.into_owned();
        // What happens to single values is not shown.
        let log = run.log.take();
        let mut one = |d: &mut Doc, k: Option<String>, v: Value| {
            let before = d.ingest.insert("_value".into(), v).unwrap_or_default();
            let key = k.map(|k| d.ingest.insert("_key".into(), k.into()).unwrap_or_default());
            let r = inner.run(d, run);
            let v = d.ingest.insert("_value".into(), before).unwrap_or_default();
            let k = key.map(|b| d.ingest.insert("_key".into(), b).unwrap_or_default());
            match r? {
                Flow::Go => Ok((k, v)),
                // Nothing can be dropped from within.
                Flow::Drop => Err(Fail::null(
                    "Cannot invoke \"org.elasticsearch.ingest.IngestDocument.getIngestMetadata()\" because \
                    \"ingestDocument\" is null",
                )),
            }
        };
        let r = match v {
            Value::Null if ignore => Ok(None),
            Value::Null => {
                Err(Fail::arg(format!("field [{}] is null, cannot loop over its elements.", p.text)))
            }
            Value::Array(l) => {
                l.into_iter().map(|v| Ok(one(d, None, v)?.1)).collect::<Result<_, Fail>>().map(Some)
            }
            Value::Object(m) => m
                .into_iter()
                .map(|(k, v)| one(d, Some(k), v).map(|(k, v)| (java(&k.unwrap_or_default()), v)))
                .collect::<Result<_, Fail>>()
                .map(|m| Some(Value::Object(m))),
            v => {
                let f = wrong_class(&p, &v, "a list or map");
                Err(Fail::arg(f.why.replace("[a list or map]", "a list or map")))
            }
        };
        run.log = log;
        match r? {
            None => Ok(Flow::Go),
            Some(v) => d.set(&p, v).map(|_| Flow::Go),
        }
    }))
}

/// Where what has a name with dots belongs, and whether something is there already.
fn expanded(d: &Doc, below: Option<&Path>, name: &str) -> Result<(Path, bool), Fail> {
    let text = below.map_or_else(|| name.to_string(), |b| format!("{}.{name}", b.text));
    let p = Path::new(&text)?;
    let has = d.there(&p)?;
    if !has {
        for (n, _) in text.match_indices('.') {
            let part = Path::new(&text[..n])?;
            if !d.has(&part) {
                break;
            }
            if !d.get(&part)?.is_object() {
                let part = part.text;
                let m = format!(
                    "cannot expand [{text}], because [{part}] is not an object field, but a value field"
                );
                return Err(Fail::arg(m));
            }
        }
    }
    Ok((p, has))
}

/// Puts what has names with dots below the fields that these stand for. `map` is where they are.
fn expand(
    d: &mut Doc,
    below: Option<&Path>,
    map: Map<String, Value>,
    which: impl Fn(&str) -> bool,
    replace: bool,
) -> Result<(), Fail> {
    // All are taken out at once: one by one takes long where there are many.
    let (dotted, rest): (Map<_, _>, Map<_, _>) = map.into_iter().partition(|(k, _)| which(k));
    let put = |d: &mut Doc, m: Map<String, Value>| match below {
        None => {
            d.source = m;
            Ok(())
        }
        Some(b) => d.set(b, m.into()),
    };
    put(d, rest)?;
    let mut l = dotted.into_iter();
    while let Some((k, v)) = l.next() {
        let (r, left) = match expanded(d, below, &k) {
            Ok((p, true)) if !replace => (d.append(&p, v, true), None),
            Ok((p, _)) => (d.set(&p, v), None),
            Err(f) => (Err(f), Some((k, v))),
        };
        if let Err(f) = r {
            // Those that follow stay as they are.
            let there = match below {
                None => std::mem::take(&mut d.source),
                Some(b) => d.get(b)?.as_object().cloned().unwrap_or_default(),
            };
            put(d, there.into_iter().chain(left).chain(l).collect())?;
            return Err(f);
        }
    }
    Ok(())
}

pub fn expand_dots(o: &mut Opts) -> Made {
    let field = o.need("field")?;
    if !field.contains('.') && field != "*" && o.strict {
        return Err(o.wrong("field", "field does not contain a dot and is not a wildcard"));
    }
    if o.strict && (field.starts_with('.') || field.ends_with('.') || field.contains("..")) {
        let first = field.starts_with('.') || field.ends_with('.');
        let m = if first { "Field can't start or end with a dot" } else { "No space between dots" };
        return Err(o.wrong("field", m));
    }
    let below = o.text("path")?;
    let replace = o.on("override", false)?;
    Ok(Box::new(move |d, _| {
        let below = below.as_deref().map(Path::new).transpose()?;
        let map = match &below {
            None => d.source.clone(),
            Some(b) => match d.get(b)?.into_owned() {
                Value::Object(m) => m,
                Value::Null => {
                    let what = if field == "*" { "keySet()" } else { "containsKey(Object)" };
                    let m = format!("Cannot invoke \"java.util.Map.{what}\" because \"map\" is null");
                    return Err(Fail::null(m));
                }
                v => return Err(wrong_class(b, &v, "java.util.Map")),
            },
        };
        if field == "*" {
            expand(d, below.as_ref(), map, |k| k.find('.').is_some_and(|n| n > 0), replace)?;
        } else if field.contains('.') && map.contains_key(&field) {
            expand(d, below.as_ref(), map, |k| k == field, replace)?;
        }
        Ok(Flow::Go)
    }))
}

/// Where a part of the name of a data stream comes from.
enum Source {
    Text(String),
    Field(Result<Path, Fail>),
}

/// Makes a text fit to be a part of the name of a data stream.
fn tidy(s: &str, dataset: bool) -> String {
    let s: String = s
        .to_lowercase()
        .chars()
        .map(|c| match c {
            '\\' | '/' | '*' | '?' | '"' | '<' | '>' | '|' | ' ' | ',' | '#' | ':' => '_',
            '-' if dataset => '_',
            c => c,
        })
        .collect();
    s.chars().take(100).collect()
}

pub fn reroute(o: &mut Opts) -> Made {
    let mut sources = |k: &str| -> Result<Vec<Source>, Fail> {
        let l = match o.take(k) {
            None => return Ok(vec![]),
            Some(Value::Array(l)) => l,
            Some(v @ Value::String(_)) => vec![v],
            Some(v) => {
                let m = format!("property isn't a string or list, but of type [{}]", super::doc::class(&v));
                return Err(o.wrong(k, m));
            }
        };
        l.iter()
            .map(|v| {
                let s = java(v);
                if s.contains("{{") || s.contains("}}") {
                    let within = |a: &str, z: &str| s.strip_prefix(a)?.strip_suffix(z);
                    let name = within("{{{", "}}}").or_else(|| within("{{", "}}")).map(str::trim);
                    let name = name.filter(|n| !n.contains(['{', '}']));
                    return name
                        .map(|n| Source::Field(Path::new(n)))
                        .ok_or_else(|| o.wrong(k, format!("'{s}' is not a valid field reference")));
                }
                if tidy(&s, k == "dataset") != s {
                    return Err(o.wrong(k, format!("'{s}' contains disallowed characters")));
                }
                Ok(Source::Text(s))
            })
            .collect()
    };
    let dataset = sources("dataset")?;
    let namespace = sources("namespace")?;
    let to = o.text("destination")?;
    if to.is_some() && !(dataset.is_empty() && namespace.is_empty()) {
        return Err(o.wrong("destination", "can only be set if dataset and namespace are not set"));
    }
    let (or_dataset, or_namespace) = (Path::new("data_stream.dataset")?, Path::new("data_stream.namespace")?);
    Ok(Box::new(move |d, run| {
        run.skip = Skip::Everything;
        run.moved = true;
        if let Some(to) = &to {
            d.set(&Path::new("_index")?, to.as_str().into())?;
            return Ok(Flow::Go);
        }
        let old = d.text("_index").unwrap_or_default().to_string();
        let mut parts = old.splitn(3, '-');
        let (Some(ty), Some(was), Some(space)) = (parts.next(), parts.next(), parts.next()) else {
            run.skip = Skip::Nothing;
            let m = "must follow naming scheme <type>-<dataset>-<namespace>";
            return Err(Fail::arg(format!("invalid data stream name: [{old}]; {m}")));
        };
        // Also from a field whose name has the dots in it.
        let read = |p: &Path, is_set: bool| -> Option<String> {
            let v = d.find(p, true).ok().filter(|v| !v.is_null()).map(|v| v.into_owned());
            let v = v.or_else(|| d.source.get(&p.text).cloned())?;
            v.as_str().map(|s| tidy(s, is_set)).filter(|s| !s.is_empty())
        };
        let part = |l: &[Source], usual: &Path, is_set: bool, was: &str| -> Result<String, Fail> {
            if l.is_empty() {
                return Ok(read(usual, is_set).unwrap_or_else(|| was.into()));
            }
            for s in l {
                match s {
                    Source::Text(s) => return Ok(s.clone()),
                    Source::Field(p) => {
                        if let Some(s) = read(p.as_ref().map_err(Clone::clone)?, is_set) {
                            return Ok(s);
                        }
                    }
                }
            }
            Ok(was.into())
        };
        let dataset = part(&dataset, &or_dataset, true, was)?;
        let namespace = part(&namespace, &or_namespace, false, space)?;
        let new = format!("{ty}-{dataset}-{namespace}");
        for (k, v) in [("type", ty), ("dataset", &dataset), ("namespace", &namespace)] {
            let name = format!("data_stream.{k}");
            match d.source.get_mut(&name) {
                Some(x) => *x = v.into(),
                None => d.set(&Path::new(&name)?, v.into())?,
            }
        }
        let event = Path::new("event.dataset")?;
        if d.has(&event) {
            d.set(&event, dataset.as_str().into())?;
        } else if let Some(x) = d.source.get_mut("event.dataset") {
            *x = dataset.as_str().into();
        }
        d.set(&Path::new("_index")?, new.into())?;
        Ok(Flow::Go)
    }))
}

/// Whether a name is one that documents cannot have.
pub fn is_about(name: &str) -> bool {
    ABOUT.contains(&name)
}
