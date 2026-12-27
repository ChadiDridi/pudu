//! Shows what pipelines make of documents, without storing them.

use anyhow::Result;
use serde_json::{json, Value};

use super::doc::{class, Doc, Path};
use super::fail::Fail;
use super::run::{shown, Flow, Pipeline, Run};
use crate::mustache::java;

/// What pipelines in a request are called.
pub const NAME: &str = "_simulate_pipeline";

/// The documents of a request.
pub fn docs(b: &Value) -> Result<Vec<Doc>, Fail> {
    let missing = |k: &str| about(k, "required property is missing");
    let l = match b.get("docs") {
        None | Some(Value::Null) => return Err(missing("docs")),
        Some(Value::Array(l)) => l,
        Some(v) => return Err(about("docs", &format!("property isn't a list, but of type [{}]", class(v)))),
    };
    if l.is_empty() {
        return Err(Fail::arg("must specify at least one document in [docs]"));
    }
    l.iter().map(doc).collect()
}

fn about(k: &str, why: &str) -> Fail {
    let mut f = Fail::parse(format!("[{k}] {why}"));
    f.tell("property_name", k);
    f
}

fn doc(d: &Value) -> Result<Doc, Fail> {
    let Value::Object(m) = d else {
        return Err(Fail::arg("malformed [docs] section, should include an inner object"));
    };
    let source = match m.get("_source") {
        None | Some(Value::Null) => return Err(about("_source", "required property is missing")),
        Some(Value::Object(m)) => m.clone(),
        Some(v) => {
            return Err(about("_source", &format!("property isn't a map, but of type [{}]", class(v))))
        }
    };
    let text = |k: &str| match m.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(v @ Value::Number(n)) if n.is_i64() => Ok(Some(java(v))),
        Some(v) => Err(about(k, &format!("property isn't a string or int, but of type [{}]", class(v)))),
    };
    let index = text("_index")?.unwrap_or_else(|| "_index".into());
    let id = text("_id")?.unwrap_or_else(|| "_id".into());
    let mut d = Doc::new(source, &index, Some(&id));
    if let Some(r) = text("_routing")? {
        d.about.insert("_routing".into(), r.into());
    }
    for k in ["_version", "_if_seq_no", "_if_primary_term"] {
        if let Some(s) = text(k)? {
            let n: i64 = s
                .parse()
                .map_err(|_| Fail::new("number_format_exception", format!("For input string: \"{s}\"")))?;
            d.set(&Path::new(k)?, n.into())?;
        }
    }
    if let Some(s) = text("_version_type")? {
        if !matches!(s.as_str(), "internal" | "external" | "external_gte") {
            return Err(Fail::arg(format!("No version type match [{s}]")));
        }
        d.about.insert("_version_type".into(), s.into());
    }
    Ok(d)
}

/// Runs a pipeline on a document, with `verbose` showing what each processor does.
/// `left` is how large the answer may still get.
pub fn run(p: &Pipeline, name: &str, mut d: Doc, verbose: bool, left: &mut usize) -> Value {
    let mut run = Run { log: verbose.then(Vec::new), left: *left, ..Run::default() };
    let r = p.run(name, &mut d, &mut run);
    *left = run.left;
    if let (Some(l), false) = (run.log, run.over) {
        return json!({ "processor_results": l });
    }
    match r {
        Ok(Flow::Go) if left.checked_sub(d.weight()).is_none() => {
            json!({"error": Fail::arg("the answer gets too large, ask with fewer documents").json()})
        }
        Ok(Flow::Go) => {
            *left -= d.weight();
            json!({"doc": shown(&d)})
        }
        Ok(Flow::Drop) => Value::Null,
        Err(f) => json!({"error": f.json()}),
    }
}

/// The part of a request that defines a pipeline.
pub fn definition(b: &Value) -> Result<&Value, Fail> {
    match b.get("pipeline") {
        None | Some(Value::Null) => Err(about("pipeline", "required property is missing")),
        Some(v @ Value::Object(_)) => Ok(v),
        Some(v) => Err(about("pipeline", &format!("property isn't a map, but of type [{}]", class(v)))),
    }
}
