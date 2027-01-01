//! Errors with the HTTP status and type name Elasticsearch clients look at.

use std::fmt;

use serde_json::{json, Map, Value};

use crate::search::partial::Broken;

#[derive(Debug, Clone, PartialEq)]
pub struct EsError {
    pub status: u16,
    pub kind: &'static str,
    pub reason: String,
    /// What else is told about it, such as `caused_by`. Other nodes are not told.
    pub more: Option<Box<Map<String, Value>>>,
}

impl EsError {
    pub fn new(status: u16, kind: &'static str, reason: impl Into<String>) -> Self {
        EsError { status, kind, reason: reason.into(), more: None }
    }

    pub fn with(self, more: Map<String, Value>) -> Self {
        EsError { more: (!more.is_empty()).then(|| Box::new(more)), ..self }
    }

    pub fn bad(kind: &'static str, reason: impl Into<String>) -> Self {
        Self::new(400, kind, reason)
    }

    pub fn parsing(reason: impl Into<String>) -> Self {
        Self::bad("parsing_exception", reason)
    }

    /// What a client is told about an error of any kind.
    pub fn of(e: &anyhow::Error) -> Self {
        if let Some(e) = e.downcast_ref::<EsError>() {
            return e.clone();
        }
        // Where that matters, somebody looked at all of them before.
        if let Some((_, e)) = e.downcast_ref::<Broken>().and_then(|b| b.0.first()) {
            return e.clone();
        }
        if let Some(tantivy::TantivyError::InvalidArgument(m)) = e.downcast_ref() {
            return EsError::bad("illegal_argument_exception", m.clone());
        }
        eprintln!("error: {e:#}");
        EsError::new(500, "internal_error", format!("{e:#}"))
    }

    pub fn index_not_found(name: &str) -> Self {
        // No index here has a `:` in its name, so one of another cluster is meant.
        if name.contains(':') && !name.starts_with('<') {
            return Self::abroad(name);
        }
        let hint = match name.starts_with('-') {
            true => {
                " and if you intended to exclude this index, ensure that you use wildcards that include it before \
                 explicitly excluding it"
            }
            false => "",
        };
        Self::new(404, "index_not_found_exception", format!("no such index [{name}]{hint}"))
    }

    /// Something that can only be done with the indices of this cluster.
    pub fn abroad(names: &str) -> Self {
        let m = "Cross-cluster calls are not supported in this context but remote indices were requested";
        Self::bad("illegal_argument_exception", format!("{m}: [{names}]"))
    }

    /// The type, the reason and what else is known.
    pub fn json(&self) -> Value {
        let mut v = json!({"type": self.kind, "reason": self.reason});
        if self.kind == "index_not_found_exception" {
            let name = self.reason.split(['[', ']']).nth(1).unwrap_or_default();
            v["resource.type"] = json!("index_or_alias");
            v["resource.id"] = json!(name);
            v["index_uuid"] = json!("_na_");
            v["index"] = json!(name);
        }
        for (k, x) in self.more.iter().flat_map(|m| m.iter()) {
            v[k] = x.clone();
        }
        v
    }
}

/// What the parser of Elasticsearch calls a value.
pub fn token(v: &Value) -> &'static str {
    match v {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    }
}

impl fmt::Display for EsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.reason)
    }
}

impl std::error::Error for EsError {}
