//! Queries for words that have a weight in each document.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{Map, Value};

use super::ask::{illegal, refused, wrong, Options};
use super::{none, perr, text, Ctx};
use crate::asked::java_text;
use crate::error::{token, EsError};
use crate::fields::{java_double, score};
use crate::mapping::Target;
use crate::score::feature::{Feature, Function, Pruning, Weighted, ONLY};
use crate::score::{Kind, Place, Q};
use crate::weights::{self, Weights};

const FUNCTIONS: [&str; 4] = ["log", "saturation", "sigmoid", "linear"];

fn odd<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::bad("x_content_parse_exception", m).into())
}

fn shown(f: f32) -> String {
    java_text(score(f))
}

impl Ctx<'_> {
    /// Where the words of a field with weights are.
    fn weighed(&self, path: &str) -> Arc<Place> {
        let fs = &self.fields;
        Arc::new(Place {
            field: fs.text,
            names: fs.names,
            path: path.into(),
            kind: Kind::Whole,
            alone: self.alone,
        })
    }

    /// Documents that have this word in the field. Its weight is the score.
    pub fn with_weight(&self, path: &str, of: Weights, word: &str) -> Result<Q> {
        if of == Weights::One {
            return refused("Queries on [rank_feature] fields are not supported");
        }
        let place = self.weighed(path);
        Ok(Box::new(Feature { place, word: word.into(), function: Function::Linear }))
    }

    pub fn rank_feature(&self, b: &Value) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return perr("[rank_feature] query malformed, no start_object after query name");
        };
        let named = |k: &&String| !matches!(k.as_str(), "field" | "boost" | "_name");
        if let Some(k) = o.keys().filter(named).find(|k| !FUNCTIONS.contains(&k.as_str())) {
            return odd(format!("[feature] unknown field [{k}]"));
        }
        let mut function = None;
        for (k, v) in o.iter().filter(|(k, _)| named(k)) {
            let f = read(k, v)?;
            if function.replace(f).is_some() {
                return odd("Can only specify one of [log], [saturation], [sigmoid] and [linear]");
            }
        }
        let Some(f) = o.get("field") else { return illegal("Required [field]") };
        let name = match f {
            Value::String(_) | Value::Number(_) => text(f),
            v => return odd(format!("[feature] field doesn't support values of type: {}", token(v))),
        };
        let function = function.unwrap_or(Function::Saturation(None));
        let of = self.resolve(&name);
        // A name in a field, which is behind the last dot.
        let (path, word) = match (&of, name.rsplit_once('.')) {
            (Target::Weights(p, Weights::One), _) => (p.clone(), ONLY),
            (Target::Unmapped, Some((parent, word))) => match self.resolve(parent) {
                Target::Weights(p, Weights::Many) => (p, word),
                _ => return Ok(none()),
            },
            (Target::Unmapped, _) if self.mapping.type_name(self.mapping.real(&name)) == "object" => {
                return Ok(none())
            }
            _ => {
                return refused(format!(
                    "[rank_feature] query only works on [rank_feature] fields and features of [rank_features] fields, \
                     not [{}]",
                    self.mapping.type_name(self.mapping.real(&name))
                ))
            }
        };
        match function {
            Function::Log(_) if word == ONLY && !self.mapping.rules(&path).positive => {
                return refused(
                    "Cannot use the [log] function with a field that has a negative score impact as it would trigger \
                     negative scores",
                )
            }
            Function::Log(a) if a.is_nan() || a < 1.0 => {
                return refused(format!("scalingFactor must be >= 1, got: {}", shown(a)))
            }
            Function::Saturation(Some(k)) | Function::Sigmoid(k, _) if k.is_nan() || k <= 0.0 => {
                return refused(format!("pivot must be > 0, got: {}", shown(k)))
            }
            Function::Sigmoid(_, a) if a.is_nan() || a <= 0.0 => {
                return refused(format!("exp must be > 0, got: {}", shown(a)))
            }
            _ => {}
        }
        Ok(Box::new(Feature { place: self.weighed(&path), word: word.into(), function }))
    }

    pub fn sparse_vector(&self, b: &Value) -> Result<Q> {
        const KNOWN: [&str; 6] =
            ["field", "query_vector", "inference_id", "query", "prune", "pruning_config"];
        let Some(o) = b.as_object() else {
            return perr("[sparse_vector] query malformed, no start_object after query name");
        };
        if let Some(k) = o.keys().find(|k| !KNOWN.contains(&k.as_str()) && *k != "boost" && *k != "_name") {
            return wrong(format!("[sparse_vector] unknown field [{k}]"));
        }
        let vector = match o.get("query_vector") {
            None => None,
            Some(Value::Object(v)) => Some(v),
            Some(v) => {
                return wrong(format!(
                    "[sparse_vector] query_vector doesn't support values of type: {}",
                    token(v)
                ))
            }
        };
        let pruning = o.get("pruning_config").map(pruning).transpose()?;
        let Some(field) = o.get("field") else { return wrong("Required [field]") };
        let with = Options::new("sparse_vector", Some(o));
        let prune = with.on("prune", false)?;
        let words = match (vector, with.get("inference_id"), with.get("query")) {
            (Some(v), None, _) => weights::asked(v).or_else(wrong)?,
            (None, Some(m), Some(_)) => return Err(no_model(m)),
            (None, Some(_), None) => {
                return wrong("[sparse_vector] requires [query] when [inference_id] is specified")
            }
            _ => return wrong("[sparse_vector] requires one of [query_vector] or [inference_id]"),
        };
        self.weighted(&text(field), words, pruning.filter(|_| prune).or(prune.then_some(USUAL)))
    }

    /// `weighted_tokens` and `text_expansion`, which are older ways to say the same.
    pub fn weighted_tokens(&self, name: &str, b: &Value) -> Result<Q> {
        let Some(o) = b.as_object() else {
            return perr(format!("[{name}] query malformed, no start_object after query name"));
        };
        let mut l = o.iter();
        let (field, v) = match (l.next(), l.next()) {
            (Some(x), None) => x,
            (_, Some(_)) => return perr(format!("[{name}] query doesn't support multiple fields")),
            (None, _) => return perr(format!("[{name}] unknown token [END_OBJECT]")),
        };
        let Some(o) = v.as_object() else {
            return perr(format!("[{name}] unknown token [{}] after [{field}]", token(v)));
        };
        let own: &[&str] = if name == "weighted_tokens" { &["tokens"] } else { &["model_id", "model_text"] };
        let known = |k: &str| own.contains(&k) || matches!(k, "pruning_config" | "boost" | "_name");
        if let Some(k) = o.keys().find(|k| !known(k)) {
            return perr(format!("[{name}] unknown token [{k}]"));
        }
        let pruning = o.get("pruning_config").map(pruning).transpose()?;
        if name == "text_expansion" {
            let get = |k: &str| o.get(k).filter(|v| !v.is_null());
            return match (get("model_text"), get("model_id")) {
                (None, _) => illegal("[text_expansion] requires a [model_text]"),
                (_, None) => illegal("[text_expansion] requires a [model_id]"),
                (_, Some(m)) => Err(no_model(m)),
            };
        }
        let mut words = Vec::new();
        match o.get("tokens") {
            Some(Value::Object(l)) => words = weights::asked(l).or_else(wrong)?,
            Some(Value::Array(l)) => {
                for v in l {
                    words.extend(weights::asked(v.as_object().unwrap_or(&Map::new())).or_else(wrong)?);
                }
            }
            _ => {}
        }
        if words.is_empty() {
            return illegal("[weighted_tokens] requires at least one token");
        }
        self.weighted(field, words, pruning)
    }

    fn weighted(&self, field: &str, words: Vec<(String, f32)>, pruning: Option<Pruning>) -> Result<Q> {
        let path = match self.resolve(field) {
            Target::Weights(p, Weights::Sparse) => p,
            Target::Unmapped if self.mapping.type_name(self.mapping.real(field)) == "object" => {
                return Ok(none())
            }
            _ => {
                return refused(format!(
                    "field [{field}] must be type [sparse_vector] but is type [{}]",
                    self.mapping.type_name(self.mapping.real(field))
                ))
            }
        };
        if let Some((_, w)) = words.iter().find(|w| w.1.is_nan() || w.1 < 0.0) {
            return refused(format!("boost must be a positive float, got {}", shown(*w)));
        }
        self.spend(words.len())?;
        Ok(Box::new(Weighted { place: self.weighed(&path), words, pruning }))
    }
}

/// One of the functions and what it needs.
fn read(name: &str, v: &Value) -> Result<Function> {
    let Some(o) = v.as_object() else {
        return odd(format!("[feature] {name} doesn't support values of type: {}", token(v)));
    };
    let known: &[&str] = match name {
        "log" => &["scaling_factor"],
        "saturation" => &["pivot"],
        "sigmoid" => &["pivot", "exponent"],
        _ => &[],
    };
    if let Some(k) = o.keys().find(|k| !known.contains(&k.as_str())) {
        return odd(format!("[{name}] unknown field [{k}]"));
    }
    let get = |k: &str| -> Result<Option<f32>> {
        let Some(v) = o.get(k) else { return Ok(None) };
        match v {
            Value::Number(_) | Value::String(_) => match java_double(&text(v)) {
                Some(f) => Ok(Some(f as f32)),
                None => odd(format!("[{name}] failed to parse field [{k}]")),
            },
            v => odd(format!("[{name}] {k} doesn't support values of type: {}", token(v))),
        }
    };
    let need = |k: &str| match get(k)? {
        Some(x) => Ok(x),
        None => odd(format!("[feature] failed to parse field [{name}]: Required [{k}]")),
    };
    Ok(match name {
        "log" => Function::Log(need("scaling_factor")?),
        "saturation" => Function::Saturation(get("pivot")?),
        "sigmoid" => Function::Sigmoid(need("pivot")?, need("exponent")?),
        _ => Function::Linear,
    })
}

const USUAL: Pruning = Pruning { often: 5.0, little: 0.4, only_pruned: false };

/// Which words are left out.
fn pruning(v: &Value) -> Result<Pruning> {
    let Some(o) = v.as_object() else {
        return wrong(format!("[sparse_vector] pruning_config doesn't support values of type: {}", token(v)));
    };
    let mut p = USUAL;
    let with = Options::new("pruning_config", Some(o));
    for k in o.keys() {
        match k.as_str() {
            "tokens_freq_ratio_threshold" => p.often = with.real(k)?.unwrap_or(p.often),
            "tokens_weight_threshold" => p.little = with.real(k)?.unwrap_or(p.little),
            "only_score_pruned_tokens" => p.only_pruned = with.on(k, false)?,
            k => return wrong(format!("[pruning_config] unknown token [{k}]")),
        }
    }
    if !(1.0..=100.0).contains(&p.often) {
        let m = "[tokens_freq_ratio_threshold] must be between [1] and [100], got";
        return illegal(format!("{m} {}", shown(p.often)));
    }
    if !(0.0..=1.0).contains(&p.little) {
        return illegal("[tokens_weight_threshold] must be between 0 and 1");
    }
    Ok(p)
}

/// There are no models here that could make words of a text.
fn no_model(m: &Value) -> anyhow::Error {
    let m = format!("[{}] is not an inference service model or a deployed ml model", text(m));
    EsError::new(404, "status_exception", m).into()
}
