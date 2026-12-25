//! Errors with the HTTP status and type name Elasticsearch clients look at.

use std::fmt;

#[derive(Debug, Clone)]
pub struct EsError {
    pub status: u16,
    pub kind: &'static str,
    pub reason: String,
}

impl EsError {
    pub fn new(status: u16, kind: &'static str, reason: impl Into<String>) -> Self {
        EsError { status, kind, reason: reason.into() }
    }

    pub fn bad(kind: &'static str, reason: impl Into<String>) -> Self {
        Self::new(400, kind, reason)
    }

    pub fn parsing(reason: impl Into<String>) -> Self {
        Self::bad("parsing_exception", reason)
    }

    pub fn index_not_found(name: &str) -> Self {
        Self::new(404, "index_not_found_exception", format!("no such index [{name}]"))
    }
}

impl fmt::Display for EsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.kind, self.reason)
    }
}

impl std::error::Error for EsError {}
