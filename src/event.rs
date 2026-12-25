//! Pipeline events, field references (`[a][b]`) and `%{...}` templates.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::dates;

#[derive(Debug, Clone, Default)]
pub struct Event {
    pub data: Map<String, Value>,
    /// `[@metadata]`: usable in the pipeline, never stored.
    pub meta: Map<String, Value>,
}

/// A parsed field reference.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Path(Vec<String>);

impl Path {
    /// Logstash notation: `[a][b]`, or `a` for a top-level field.
    pub fn new(s: &str) -> Path {
        if s.starts_with('[') && s.ends_with(']') {
            Path(s[1..s.len() - 1].split("][").map(str::to_string).collect())
        } else {
            Path(vec![s.to_string()])
        }
    }

    /// Ingest pipeline notation: `a.b`.
    pub fn dotted(s: &str) -> Path {
        let s = s.strip_prefix("_source.").unwrap_or(s);
        let meta = ["_index", "_id", "_ingest", "_routing"].contains(&s.split('.').next().unwrap_or(""));
        Path(meta.then_some("@metadata").into_iter().chain(s.split('.')).map(str::to_string).collect())
    }

    pub fn name(&self) -> String {
        if self.0.len() == 1 {
            self.0[0].clone()
        } else {
            self.0.iter().map(|p| format!("[{p}]")).collect()
        }
    }

    fn split(&self) -> (bool, &[String]) {
        if self.0[0] == "@metadata" {
            (true, &self.0[1..])
        } else {
            (false, &self.0)
        }
    }
}

impl Event {
    pub fn new(message: String) -> Event {
        let mut e = Event::default();
        e.data.insert("message".into(), Value::String(message));
        e.stamp();
        e
    }

    pub fn from_map(mut data: Map<String, Value>) -> Event {
        let meta = match data.shift_remove("@metadata") {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        let mut e = Event { data, meta };
        e.stamp();
        e
    }

    fn stamp(&mut self) {
        let ok = self
            .data
            .get("@timestamp")
            .is_some_and(|t| t.as_str().map_or_else(|| t.is_i64(), |s| dates::parse_iso(s).is_some()));
        if !ok {
            self.data.insert("@timestamp".into(), json!(dates::format_ms(dates::now_ms())));
        }
    }

    pub fn timestamp(&self) -> i64 {
        match self.data.get("@timestamp") {
            Some(Value::String(s)) => dates::parse_date(s),
            Some(v) => v.as_i64(),
            None => None,
        }
        .unwrap_or_else(dates::now_ms)
    }

    pub fn get(&self, p: &Path) -> Option<&Value> {
        let (meta, path) = p.split();
        let root = if meta { &self.meta } else { &self.data };
        let (first, rest) = path.split_first()?;
        rest.iter().try_fold(root.get(first)?, |v, k| match v {
            Value::Array(a) => a.get(k.parse::<usize>().ok()?),
            v => v.get(k),
        })
    }

    pub fn text(&self, p: &Path) -> Option<String> {
        match self.get(p)? {
            Value::Null => None,
            v => Some(display(v)),
        }
    }

    pub fn set(&mut self, p: &Path, v: Value) {
        let (meta, path) = p.split();
        let Some((last, parents)) = path.split_last() else {
            return;
        };
        let mut m = if meta { &mut self.meta } else { &mut self.data };
        for k in parents {
            let slot = m.entry(k.as_str()).or_insert_with(|| json!({}));
            if !slot.is_object() {
                *slot = json!({});
            }
            m = slot.as_object_mut().unwrap();
        }
        m.insert(last.clone(), v);
    }

    pub fn remove(&mut self, p: &Path) -> Option<Value> {
        let (meta, path) = p.split();
        let (last, parents) = path.split_last()?;
        let mut m = if meta { &mut self.meta } else { &mut self.data };
        for k in parents {
            m = m.get_mut(k)?.as_object_mut()?;
        }
        m.shift_remove(last)
    }

    /// Adds a value, turning the field into a list if it already has one.
    pub fn append(&mut self, p: &Path, v: Value) {
        let new = match self.remove(p) {
            None | Some(Value::Null) => v,
            Some(Value::Array(mut a)) => {
                a.push(v);
                Value::Array(a)
            }
            Some(old) => json!([old, v]),
        };
        self.set(p, new);
    }

    pub fn tag(&mut self, t: &str) {
        let tags = self.data.entry("tags").or_insert_with(|| json!([]));
        if !tags.is_array() {
            *tags = json!([tags.take()]);
        }
        let tags = tags.as_array_mut().unwrap();
        if !tags.iter().any(|x| x == t) {
            tags.push(json!(t));
        }
    }

    pub fn untag(&mut self, t: &str) {
        if let Some(Value::Array(a)) = self.data.get_mut("tags") {
            a.retain(|x| x != t);
        }
    }
}

pub fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(display).collect::<Vec<_>>().join(","),
        v => v.to_string(),
    }
}

/// Text with `%{field}` and `%{+YYYY.MM.dd}` references, parsed once.
#[derive(Debug, Clone)]
pub struct Template(Vec<Part>);

#[derive(Debug, Clone)]
enum Part {
    Text(String),
    Field(String, Path),
    Date(String),
    Epoch,
}

impl Template {
    pub fn new(s: &str) -> Result<Template> {
        Self::parse(s, "%{", "}", Path::new)
    }

    /// `{{field}}` as used by ingest pipelines, where a missing field is empty text.
    pub fn mustache(s: &str) -> Result<Template> {
        let s = s.replace("{{{", "{{").replace("}}}", "}}");
        let mut t = Self::parse(&s, "{{", "}}", |n| Path::dotted(n.trim()))?;
        for p in &mut t.0 {
            if let Part::Field(raw, _) = p {
                raw.clear();
            }
        }
        Ok(t)
    }

    fn parse(s: &str, open: &str, close: &str, path: fn(&str) -> Path) -> Result<Template> {
        let mut parts = Vec::new();
        let mut rest = s;
        while let Some(i) = rest.find(open) {
            let body = &rest[i + open.len()..];
            let Some(end) = body.find(close) else { break };
            if i > 0 {
                parts.push(Part::Text(rest[..i].to_string()));
            }
            let name = &body[..end];
            parts.push(match name.strip_prefix('+') {
                Some("%s") => Part::Epoch,
                Some(f) => {
                    let f = dates::joda_to_chrono(f);
                    use chrono::format::{Item, StrftimeItems};
                    if StrftimeItems::new(&f).any(|i| matches!(i, Item::Error)) {
                        bail!("bad date format in {s:?}");
                    }
                    Part::Date(f)
                }
                None => Part::Field(rest[i..i + open.len() + end + close.len()].to_string(), path(name)),
            });
            rest = &body[end + close.len()..];
        }
        if !rest.is_empty() {
            parts.push(Part::Text(rest.to_string()));
        }
        Ok(Template(parts))
    }

    /// References to missing fields are left in place, like Logstash does.
    pub fn render(&self, e: &Event) -> String {
        let mut out = String::new();
        for p in &self.0 {
            match p {
                Part::Text(t) => out.push_str(t),
                Part::Field(raw, p) => out.push_str(&e.text(p).unwrap_or_else(|| raw.clone())),
                Part::Date(f) => out.push_str(&dates::to_utc(e.timestamp()).format(f).to_string()),
                Part::Epoch => out.push_str(&(e.timestamp() / 1000).to_string()),
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_templates() {
        let mut e = Event::from_map(
            json!({"@timestamp": "2024-03-04T05:06:07Z", "a": {"b": 1}, "l": ["x"], "@metadata": {"i": "idx"}})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(e.get(&Path::new("[a][b]")), Some(&json!(1)));
        assert_eq!(e.get(&Path::new("[l][0]")), Some(&json!("x")));
        e.set(&Path::new("[c][d][e]"), json!(true));
        assert_eq!(e.data["c"]["d"]["e"], true);
        let t = Template::new("%{[@metadata][i]}-%{+YYYY.MM.dd}-%{[a][b]}-%{nope}").unwrap();
        assert_eq!(t.render(&e), "idx-2024.03.04-1-%{nope}");
        assert_eq!(Template::new("%{+%s}").unwrap().render(&e), "1709528767");
        assert_eq!(Template::mustache("x-{{{a.b}}}").unwrap().render(&e), "x-1");
        e.append(&Path::new("l"), json!("y"));
        assert_eq!(e.data["l"], json!(["x", "y"]));
        e.tag("t");
        e.tag("t");
        assert_eq!(e.data["tags"], json!(["t"]));
        assert!(e.remove(&Path::new("[c][d]")).is_some());
    }
}
