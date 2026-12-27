//! Errors with the HTTP status and type name Elasticsearch clients look at.

use std::fmt;

use serde_json::{Map, Value};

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
        if let Some(tantivy::TantivyError::InvalidArgument(m)) = e.downcast_ref() {
            return EsError::bad("illegal_argument_exception", m.clone());
        }
        eprintln!("error: {e:#}");
        EsError::new(500, "internal_error", format!("{e:#}"))
    }

    pub fn index_not_found(name: &str) -> Self {
        Self::new(404, "index_not_found_exception", format!("no such index [{name}]"))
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
