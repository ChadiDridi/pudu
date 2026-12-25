//! Writes that may go through an ingest pipeline first.

use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde_json::{Map, Value};

use crate::error::EsError;
use crate::filters::{Ingest, IngestCache};
use crate::storage::{setting, Engine, Op, Outcome};

fn cache() -> &'static IngestCache {
    static C: OnceLock<IngestCache> = OnceLock::new();
    C.get_or_init(Default::default)
}

pub fn pipeline(engine: &Engine, name: &str) -> Result<Arc<Ingest>> {
    let Some(def) = engine.state_get("ingest_pipeline", name) else {
        let m = format!("pipeline with id [{name}] does not exist");
        return Err(EsError::bad("illegal_argument_exception", m).into());
    };
    let mut c = cache().lock();
    if let Some((d, p)) = c.get(name) {
        if *d == def {
            return Ok(p.clone());
        }
    }
    let p = Arc::new(Ingest::new(&def)?);
    c.insert(name.to_string(), (def, p.clone()));
    Ok(p)
}

/// Writes to one index, creating it if needed. `pipeline` overrides the default pipeline of the
/// index; `_none` turns it off.
pub fn write(
    engine: &Engine,
    index: &str,
    pipe: Option<&str>,
    ops: Vec<Op>,
) -> Result<Vec<Result<(String, Outcome)>>> {
    let idx = engine.write_target(index)?;
    let default =
        setting(&idx.settings.read(), "default_pipeline").and_then(Value::as_str).map(str::to_string);
    let name = pipe.map(str::to_string).or(default).filter(|n| n != "_none" && !n.is_empty());
    let Some(name) = name else {
        return idx.apply(ops);
    };
    let p = pipeline(engine, &name)?;
    // Keep the position of each write while some are dropped or refused.
    let mut out: Vec<Option<Result<(String, Outcome)>>> = Vec::with_capacity(ops.len());
    let mut run = Vec::new();
    for op in ops {
        let Op::Index { id, source, create } = op else {
            out.push(None);
            run.push(op);
            continue;
        };
        let doc: Result<Map<String, Value>, _> = serde_json::from_str(&source);
        let r = doc.map_err(|e| e.to_string()).and_then(|d| p.run(d));
        out.push(match r {
            Ok(Some(d)) => {
                run.push(Op::Index { id, source: Value::Object(d).to_string(), create });
                None
            }
            Ok(None) => Some(Ok((id.unwrap_or_default(), Outcome::Noop))),
            Err(m) => Some(Err(EsError::bad("illegal_argument_exception", m).into())),
        });
    }
    let mut done = idx.apply(run)?.into_iter();
    Ok(out.into_iter().map(|o| o.unwrap_or_else(|| done.next().unwrap())).collect())
}
