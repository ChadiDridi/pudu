//! Reads what is written about a processor, and says what is wrong with it like Elasticsearch does.
//! After `ConfigurationUtils` of Elasticsearch 7.10 (Apache License 2.0, see NOTICE).

use serde_json::{json, Map, Value};

use super::doc::{class, Field};
use super::fail::Fail;
use crate::event::display;
use crate::mustache::{java, java_order, Escape, Template, NO_PARTS};

/// The options of a processor. Everything has to be read, what is left over is refused.
pub struct Opts {
    pub kind: String,
    pub tag: Option<String>,
    pub map: Map<String, Value>,
    /// Off for what was stored already: older versions took more than Elasticsearch does.
    pub strict: bool,
}

type Read<T> = Result<T, Fail>;

impl Opts {
    pub fn new(kind: &str, map: Map<String, Value>, strict: bool) -> Opts {
        Opts { kind: kind.into(), tag: None, map, strict }
    }

    /// What is wrong with an option.
    pub fn wrong(&self, option: &str, why: impl std::fmt::Display) -> Fail {
        self.about(Fail::parse(format!("[{option}] {why}")), Some(option))
    }

    /// Says which processor it is about.
    pub fn about(&self, mut f: Fail, option: Option<&str>) -> Fail {
        let more = [
            ("property_name", option),
            ("processor_type", Some(&*self.kind)),
            ("processor_tag", self.tag.as_deref()),
        ];
        for (k, v) in more {
            if let Some(v) = v.filter(|v| !v.is_empty() && !f.tells(k)) {
                f.tell(k, json!(v));
            }
        }
        f
    }

    /// `null` is the same as nothing.
    pub fn take(&mut self, option: &str) -> Option<Value> {
        self.map.shift_remove(option).filter(|v| !v.is_null())
    }

    fn missing(&self, option: &str) -> Fail {
        self.wrong(option, "required property is missing")
    }

    fn other(&self, option: &str, want: &str, v: &Value) -> Fail {
        self.wrong(option, format!("property isn't a {want}, but of type [{}]", class(v)))
    }

    pub fn text(&mut self, option: &str) -> Read<Option<String>> {
        match self.take(option) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(v) if !self.strict => Ok(Some(display(&v))),
            Some(v) => Err(self.other(option, "string", &v)),
        }
    }

    pub fn need(&mut self, option: &str) -> Read<String> {
        self.text(option)?.ok_or_else(|| self.missing(option))
    }

    pub fn on(&mut self, option: &str, usual: bool) -> Read<bool> {
        match self.take(option) {
            None => Ok(usual),
            Some(Value::Bool(b)) => Ok(b),
            Some(Value::String(s)) if !self.strict => Ok(s == "true"),
            Some(v) => Err(self.other(option, "boolean", &v)),
        }
    }

    pub fn whole(&mut self, option: &str) -> Read<Option<i32>> {
        let Some(v) = self.take(option) else { return Ok(None) };
        match java(&v).parse() {
            Ok(n) => Ok(Some(n)),
            Err(_) if !self.strict => Ok(None),
            Err(_) => {
                Err(self.wrong(option, format!("property cannot be converted to an int [{}]", java(&v))))
            }
        }
    }

    pub fn list(&mut self, option: &str) -> Read<Option<Vec<Value>>> {
        match self.take(option) {
            None => Ok(None),
            Some(Value::Array(l)) => Ok(Some(l)),
            Some(v) if !self.strict => Ok(Some(vec![v])),
            Some(v) => Err(self.other(option, "list", &v)),
        }
    }

    /// A list of texts.
    pub fn texts(&mut self, option: &str) -> Read<Option<Vec<String>>> {
        Ok(self.list(option)?.map(|l| l.iter().map(java).collect()))
    }

    pub fn map(&mut self, option: &str) -> Read<Option<Map<String, Value>>> {
        match self.take(option) {
            None => Ok(None),
            Some(Value::Object(m)) => Ok(Some(m)),
            Some(_) if !self.strict => Ok(None),
            Some(v) => Err(self.other(option, "map", &v)),
        }
    }

    pub fn needed(&mut self, option: &str) -> Read<Value> {
        if !self.strict && self.map.get(option).is_some_and(Value::is_null) {
            return Ok(Value::Null);
        }
        self.take(option).ok_or_else(|| self.missing(option))
    }

    pub fn needed_list(&mut self, option: &str) -> Read<Vec<Value>> {
        self.list(option)?.ok_or_else(|| self.missing(option))
    }

    /// A field with a fixed name.
    pub fn field(&mut self, option: &str) -> Read<Field> {
        Ok(Field::fixed(&self.need(option)?))
    }

    pub fn template(&self, s: &str) -> Read<Template> {
        self.escaped(s, Escape::Json)
    }

    pub fn escaped(&self, s: &str, escape: Escape) -> Read<Template> {
        Template::with(s, escape).or_else(|e| {
            if !self.strict {
                // It was taken for a text.
                return Ok(Template::plain(s));
            }
            if e == NO_PARTS {
                let m = format!("Failed to compile inline script [{s}] using lang [mustache]");
                return Err(Fail::new("general_script_exception", m).by("mustache_exception", e));
            }
            let mut f = Fail::new("script_exception", &*e).by("mustache_exception", &*e);
            f.tell("script_stack", json!([]));
            f.tell("script", json!(s));
            f.tell("lang", json!("mustache"));
            Err(self.about(f, None))
        })
    }

    /// Says what is left over.
    pub fn done(self) -> Read<()> {
        if self.map.is_empty() || !self.strict {
            return Ok(());
        }
        let l: Vec<&str> = java_order(&self.map).into_iter().map(|(k, _)| k.as_str()).collect();
        let m = "doesn't support one or more provided configuration parameters";
        let f = Fail::parse(format!("processor [{}] {m} [{}]", self.kind, l.join(", ")));
        Err(self.about(f, None))
    }
}
