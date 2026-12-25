//! Writes that may go through an ingest pipeline first.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use serde_json::{Map, Value};

use crate::error::EsError;
use crate::filters::{ingested, Ingest, IngestCache};
use crate::storage::{setting, Done, Engine, Idx, Op, Outcome};
use crate::wal::Stamp;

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
    let p = Arc::new(Ingest::new(&def, &engine.env())?);
    c.insert(name.to_string(), (def, p.clone()));
    Ok(p)
}

/// Forgets compiled pipelines, whose stored scripts may have changed.
pub fn forget() {
    cache().lock().clear();
}

/// Writes to an index by name, creating it if needed. `pipeline` overrides the default pipeline of the
/// index; `_none` turns it off.
pub fn write(engine: &Engine, index: &str, pipe: Option<&str>, ops: Vec<Op>) -> Result<Vec<Result<Done>>> {
    write_to(engine, &*engine.write_target(index)?, index, pipe, ops)
}

/// The same for an index that is known. `index` is the name it goes by.
pub fn write_to(
    engine: &Engine,
    idx: &Idx,
    index: &str,
    pipe: Option<&str>,
    ops: Vec<Op>,
) -> Result<Vec<Result<Done>>> {
    let default =
        setting(&idx.settings.read(), "default_pipeline").and_then(Value::as_str).map(str::to_string);
    let name = pipe.map(str::to_string).or(default).filter(|n| n != "_none" && !n.is_empty());
    let Some(name) = name else {
        return idx.apply(ops);
    };
    let p = pipeline(engine, &name)?;
    // Keep the position of each write while some are dropped or refused.
    let mut out: Vec<Option<Result<Done>>> = Vec::with_capacity(ops.len());
    let mut run = Vec::new();
    // Documents the pipeline sends to another index.
    let mut away: BTreeMap<String, Vec<(usize, Op)>> = BTreeMap::new();
    for op in ops {
        let Op::Index { id, source, create, check } = op else {
            out.push(None);
            run.push(op);
            continue;
        };
        let doc: Result<Map<String, Value>, _> = serde_json::from_str(&source);
        let r = doc.map_err(|e| e.to_string()).and_then(|d| p.run(ingested(d, index, id.as_deref())));
        out.push(match r {
            Ok(Some(e)) => {
                let id = e.meta.get("_id").and_then(Value::as_str).map(str::to_string);
                let to = e.meta.get("_index").and_then(Value::as_str).unwrap_or(index).to_string();
                let op = Op::Index { id, source: Value::Object(e.data).to_string(), create, check };
                if to == index {
                    run.push(op);
                } else {
                    away.entry(to).or_default().push((out.len(), op));
                }
                None
            }
            Ok(None) => {
                Some(Ok(Done { id: id.unwrap_or_default(), outcome: Outcome::Noop, stamp: Stamp::default() }))
            }
            Err(m) => Some(Err(EsError::bad("illegal_argument_exception", m).into())),
        });
    }
    let mut done = idx.apply(run)?.into_iter();
    for (to, ops) in away {
        let (at, ops): (Vec<usize>, Vec<Op>) = ops.into_iter().unzip();
        let r = engine.write_target(&to).and_then(|i| i.apply(ops));
        match r {
            Ok(r) => at.into_iter().zip(r).for_each(|(i, r)| out[i] = Some(r)),
            Err(e) => {
                let m = format!("{e:#}");
                at.into_iter().for_each(|i| {
                    out[i] = Some(Err(EsError::bad("illegal_argument_exception", m.clone()).into()));
                });
            }
        }
    }
    Ok(out.into_iter().map(|o| o.unwrap_or_else(|| done.next().unwrap())).collect())
}
