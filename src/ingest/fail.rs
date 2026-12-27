//! Why a document could not go on, or why something is no pipeline.

use serde_json::{json, Map, Value};

use crate::error::EsError;

/// Where in the pipelines something went wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct At {
    pub kind: String,
    pub tag: Option<String>,
    pub pipeline: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Fail {
    pub kind: &'static str,
    pub why: String,
    /// What was behind it.
    pub cause: Option<Box<Fail>>,
    /// What else is told about it. In a box, because errors are to be small.
    pub more: Option<Box<Map<String, Value>>>,
    pub at: Option<Box<At>>,
}

impl Fail {
    pub fn new(kind: &'static str, why: impl Into<String>) -> Fail {
        Fail { kind, why: why.into(), cause: None, more: None, at: None }
    }

    /// Tells more about it.
    pub fn tell(&mut self, k: &str, v: impl Into<Value>) {
        self.more.get_or_insert_default().insert(k.into(), v.into());
    }

    pub fn tells(&self, k: &str) -> bool {
        self.more.as_ref().is_some_and(|m| m.contains_key(k))
    }

    /// The usual kind.
    pub fn arg(why: impl Into<String>) -> Fail {
        Fail::new("illegal_argument_exception", why)
    }

    /// For something that is not there, where Java has a name for that.
    pub fn null(why: impl Into<String>) -> Fail {
        Fail::new("null_pointer_exception", why)
    }

    pub fn by(mut self, kind: &'static str, why: impl Into<String>) -> Fail {
        self.cause = Some(Box::new(Fail::new(kind, why)));
        self
    }

    /// For a value that Java cannot take for another.
    pub fn cast(from: &str, to: &str) -> Fail {
        let note = if [from, to].iter().all(|c| c.starts_with("java.")) {
            format!(" ({from} and {to} are in module java.base of loader 'bootstrap')")
        } else {
            String::new()
        };
        Fail::new("class_cast_exception", format!("class {from} cannot be cast to class {to}{note}"))
    }

    /// About the definition of a pipeline.
    pub fn parse(why: impl Into<String>) -> Fail {
        Fail::new("parse_exception", why)
    }

    /// What was at the beginning of it, which is what `on_failure_message` is about.
    pub fn root(&self) -> &str {
        self.cause.as_ref().map_or(&self.why, |c| c.root())
    }

    fn status(&self) -> u16 {
        match self.kind {
            "fail_processor_exception" | "null_pointer_exception" | "general_script_exception" => 500,
            "class_cast_exception" | "index_out_of_bounds_exception" | "graph_structure_exception" => 500,
            "exception" | "illegal_state_exception" => 500,
            _ => 400,
        }
    }

    fn rest(&self) -> Map<String, Value> {
        let mut m = self.more.as_deref().cloned().unwrap_or_default();
        if let Some(c) = &self.cause {
            let mut v = json!({"type": c.kind, "reason": c.why});
            v.as_object_mut().unwrap().extend(c.rest());
            m.insert("caused_by".into(), v);
        }
        m
    }

    pub fn error(&self) -> EsError {
        EsError::new(self.status(), self.kind, self.why.clone()).with(self.rest())
    }

    /// The way it is shown in the answer to `_simulate`.
    pub fn json(&self) -> Value {
        // Java does not always say why.
        let why = if self.why == "null" { Value::Null } else { json!(self.why) };
        let mut v =
            json!({"root_cause": [{"type": self.kind, "reason": why}], "type": self.kind, "reason": why});
        for (k, x) in self.rest() {
            if k != "caused_by" {
                v["root_cause"][0][&k] = x.clone();
            }
            v[&k] = x;
        }
        v
    }
}

impl From<Fail> for anyhow::Error {
    fn from(f: Fail) -> Self {
        f.error().into()
    }
}
