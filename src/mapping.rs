//! Field types, dynamic mapping, and the conversion of a JSON document to what gets indexed.
//!
//! The Tantivy schema is the same for every index, which is what makes dynamic mapping cheap.
//! Each document is flattened to dotted paths, and every value goes to one or more of:
//!
//! * `t`: analysed text, inverted index with positions
//! * `k`: keywords and booleans, inverted index plus a columnar dictionary
//! * `n`: numbers and dates (epoch ms), columnar only, no postings

use std::collections::BTreeMap;

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use tantivy::schema::OwnedValue;

use crate::dates;

/// Dynamic mapping stops adding fields here, so that hostile documents cannot blow up memory.
/// Raised with `index.mapping.total_fields.limit`.
pub const DEFAULT_MAX_FIELDS: usize = 1000;
const DEFAULT_IGNORE_ABOVE: usize = 256;

/// Columns every document has beside its own fields.
pub const SEQ_NO: &str = "_seq_no";
/// Left out when it is 1.
pub const VERSION: &str = "_version";
const METADATA: [&str; 7] = ["_id", "_index", "_source", "_routing", "_ignored", SEQ_NO, VERSION];

#[derive(Clone, Debug, PartialEq)]
pub enum FieldType {
    /// `keyword` is the `ignore_above` of the `.keyword` sub-field, if there is one.
    Text {
        keyword: Option<usize>,
    },
    Keyword {
        ignore_above: usize,
    },
    Long,
    Double,
    Boolean,
    Date,
    Ip,
    /// Kept in `_source` only.
    Disabled,
}

impl FieldType {
    pub fn es_name(&self) -> &'static str {
        match self {
            FieldType::Text { .. } => "text",
            FieldType::Keyword { .. } => "keyword",
            FieldType::Long => "long",
            FieldType::Double => "double",
            FieldType::Boolean => "boolean",
            FieldType::Date => "date",
            FieldType::Ip => "ip",
            FieldType::Disabled => "object",
        }
    }

    fn from_json(v: &Map<String, Value>) -> Result<FieldType> {
        let ignore_above = |v: &Map<String, Value>| {
            v.get("ignore_above").and_then(Value::as_u64).map_or(8191, |n| n as usize)
        };
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("object");
        Ok(match ty {
            "text" | "match_only_text" | "search_as_you_type" => {
                let sub = v.get("fields").and_then(|f| f.get("keyword")).and_then(Value::as_object);
                FieldType::Text { keyword: sub.map(ignore_above) }
            }
            "keyword" | "constant_keyword" | "wildcard" | "version" => {
                FieldType::Keyword { ignore_above: ignore_above(v) }
            }
            "long" | "integer" | "short" | "byte" | "unsigned_long" => FieldType::Long,
            "double" | "float" | "half_float" | "scaled_float" => FieldType::Double,
            "boolean" => FieldType::Boolean,
            "date" | "date_nanos" => FieldType::Date,
            "ip" => FieldType::Ip,
            "object" if v.get("enabled") == Some(&Value::Bool(false)) => FieldType::Disabled,
            other => bail!("No handler for type [{other}]"),
        })
    }

    fn to_json(&self) -> Value {
        match self {
            FieldType::Text { keyword: Some(n) } => {
                json!({"type": "text", "fields": {"keyword": {"type": "keyword", "ignore_above": n}}})
            }
            FieldType::Keyword { ignore_above } if *ignore_above != 8191 => {
                json!({"type": "keyword", "ignore_above": ignore_above})
            }
            FieldType::Disabled => json!({"type": "object", "enabled": false}),
            t => json!({"type": t.es_name()}),
        }
    }
}

/// How strings are mapped when a field is first seen.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum DynamicStrings {
    /// `text` with a `.keyword` sub-field, like Elasticsearch.
    #[default]
    TextKeyword,
    /// `keyword` only: smaller, no full-text search outside of message-like fields.
    Keyword,
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum Dynamic {
    #[default]
    True,
    False,
    Strict,
}

#[derive(Clone, Debug)]
pub struct Mapping {
    pub fields: BTreeMap<String, FieldType>,
    pub dynamic: Dynamic,
    pub strings: DynamicStrings,
    /// When false, a value that does not fit its field rejects the document.
    /// When true (the default) it is only left out of the index and stays in `_source`.
    pub reject_malformed: bool,
    pub max_fields: usize,
}

impl Default for Mapping {
    fn default() -> Self {
        Mapping {
            fields: BTreeMap::new(),
            dynamic: Dynamic::default(),
            strings: DynamicStrings::default(),
            reject_malformed: false,
            max_fields: DEFAULT_MAX_FIELDS,
        }
    }
}

/// Where a query or aggregation on a field name has to look.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    Text(String),
    Keyword(String),
    Bool(String),
    Long(String),
    Double(String),
    Date(String),
    Ip(String),
    Unmapped,
}

/// Free-form fields that are never aggregated on, so a keyword copy would be wasted disk.
fn is_message_like(path: &str) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(last, "message" | "msg" | "original" | "stack_trace" | "stacktrace" | "body" | "traceback")
}

impl Mapping {
    pub fn resolve(&self, name: &str) -> Target {
        let (path, sub) = match self.fields.get(name) {
            Some(_) => (name, false),
            None => match name.strip_suffix(".keyword") {
                Some(p) => (p, true),
                None if name == SEQ_NO => return Target::Long(name.into()),
                None => return Target::Unmapped,
            },
        };
        let p = path.to_string();
        match self.fields.get(path) {
            Some(FieldType::Text { keyword: Some(_) }) if sub => Target::Keyword(p),
            Some(FieldType::Keyword { .. }) => Target::Keyword(p),
            _ if sub => Target::Unmapped,
            Some(FieldType::Text { .. }) => Target::Text(p),
            Some(FieldType::Long) => Target::Long(p),
            Some(FieldType::Double) => Target::Double(p),
            Some(FieldType::Boolean) => Target::Bool(p),
            Some(FieldType::Date) => Target::Date(p),
            Some(FieldType::Ip) => Target::Ip(p),
            Some(FieldType::Disabled) | None => Target::Unmapped,
        }
    }

    /// Merges an Elasticsearch `mappings` object. Changing the type of a field is an error.
    pub fn merge_json(&mut self, m: &Value) -> Result<()> {
        self.merge(m, false)
    }

    /// Like `merge_json`, but fields of unsupported types are left to dynamic mapping. Used for
    /// index templates: the ones shipped with Beats use every type Elasticsearch has.
    pub fn merge_lenient(&mut self, m: &Value) -> Result<()> {
        self.merge(m, true)
    }

    fn merge(&mut self, m: &Value, lenient: bool) -> Result<()> {
        let mut next = self.clone();
        match m.get("dynamic") {
            Some(Value::Bool(false)) => next.dynamic = Dynamic::False,
            Some(Value::String(s)) if s == "false" => next.dynamic = Dynamic::False,
            Some(Value::String(s)) if s == "strict" => next.dynamic = Dynamic::Strict,
            Some(_) => next.dynamic = Dynamic::True,
            None => {}
        }
        if let Some(p) = m.get("properties").and_then(Value::as_object) {
            next.merge_props("", p, lenient)?;
        }
        *self = next;
        Ok(())
    }

    fn merge_props(&mut self, prefix: &str, props: &Map<String, Value>, lenient: bool) -> Result<()> {
        for (name, def) in props {
            let path = if prefix.is_empty() { name.clone() } else { format!("{prefix}.{name}") };
            let Some(def) = def.as_object() else { bail!("Expected map for property [{path}]") };
            if let Some(sub) = def.get("properties").and_then(Value::as_object) {
                self.merge_props(&path, sub, lenient)?;
                continue;
            }
            if def.get("type").is_none() && def.get("enabled").is_none() {
                continue; // an object with no known properties yet
            }
            if def.get("type").and_then(Value::as_str) == Some("object")
                && def.get("enabled") != Some(&json!(false))
            {
                continue;
            }
            let ty = match FieldType::from_json(def) {
                Ok(t) => t,
                Err(_) if lenient => continue,
                Err(e) => return Err(e),
            };
            match self.fields.get(&path) {
                Some(old) if old.es_name() != ty.es_name() => bail!(
                    "mapper [{path}] cannot be changed from type [{}] to [{}]",
                    old.es_name(),
                    ty.es_name()
                ),
                _ => {
                    self.fields.insert(path, ty);
                }
            }
        }
        Ok(())
    }

    pub fn to_json(&self) -> Value {
        let mut root = Map::new();
        for (path, ty) in &self.fields {
            let mut cur = &mut root;
            let mut parts = path.split('.').peekable();
            while let Some(p) = parts.next() {
                if parts.peek().is_none() {
                    // Keep children when a path is both a value and an object.
                    let slot = cur.entry(p).or_insert_with(|| json!({}));
                    for (k, v) in ty.to_json().as_object().unwrap() {
                        slot[k.as_str()] = v.clone();
                    }
                } else {
                    cur = cur
                        .entry(p)
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .unwrap()
                        .entry("properties")
                        .or_insert_with(|| json!({}))
                        .as_object_mut()
                        .unwrap();
                }
            }
        }
        let mut out = json!({ "properties": root });
        match self.dynamic {
            Dynamic::True => {}
            Dynamic::False => out["dynamic"] = json!("false"),
            Dynamic::Strict => out["dynamic"] = json!("strict"),
        }
        out
    }

    fn guess(&self, path: &str, v: &Value) -> FieldType {
        match v {
            Value::Bool(_) => FieldType::Boolean,
            Value::Number(n) if n.is_f64() => FieldType::Double,
            Value::Number(_) => FieldType::Long,
            Value::String(s) if path == "@timestamp" || dates::parse_iso(s).is_some() => FieldType::Date,
            _ if is_message_like(path) => FieldType::Text { keyword: None },
            _ => match self.strings {
                DynamicStrings::TextKeyword => FieldType::Text { keyword: Some(DEFAULT_IGNORE_ABOVE) },
                DynamicStrings::Keyword => FieldType::Keyword { ignore_above: 1024 },
            },
        }
    }
}

/// The indexable form of one document.
#[derive(Default)]
pub struct Flat {
    pub text: Vec<(String, OwnedValue)>,
    pub keyword: Vec<(String, OwnedValue)>,
    pub number: Vec<(String, OwnedValue)>,
    /// Paths of text values, so that `exists` works on fields that have no column.
    pub names: Vec<String>,
}

fn push(list: &mut Vec<(String, OwnedValue)>, path: &str, v: OwnedValue) {
    // Values of one path arrive together, so looking at the last entry is enough.
    if let Some((p, last)) = list.last_mut() {
        if p == path {
            if let OwnedValue::Array(a) = last {
                a.push(v);
            } else {
                let first = std::mem::replace(last, OwnedValue::Null);
                *last = OwnedValue::Array(vec![first, v]);
            }
            return;
        }
    }
    list.push((path.to_string(), v));
}

fn scalar_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Mapping {
    /// Flattens a document, adding newly seen fields to the mapping. Returns whether it changed.
    pub fn flatten(&mut self, doc: &Map<String, Value>, out: &mut Flat) -> Result<bool> {
        let mut changed = false;
        let mut path = String::new();
        for (k, v) in doc {
            if METADATA.contains(&k.as_str()) {
                bail!("Field [{k}] is a metadata field and cannot be added inside a document. Use the index API request parameters.");
            }
            path.clear();
            path.push_str(k);
            self.visit(&mut path, v, out, &mut changed, 0)?;
        }
        Ok(changed)
    }

    fn visit(
        &mut self,
        path: &mut String,
        v: &Value,
        out: &mut Flat,
        changed: &mut bool,
        depth: usize,
    ) -> Result<()> {
        if depth > 20 {
            bail!("The depth of the document exceeds the limit of [20] at [{path}]");
        }
        match v {
            Value::Null => Ok(()),
            Value::Object(m) => {
                if self.fields.get(path.as_str()) == Some(&FieldType::Disabled) {
                    return Ok(());
                }
                let len = path.len();
                for (k, v) in m {
                    path.push('.');
                    path.push_str(k);
                    let r = self.visit(path, v, out, changed, depth + 1);
                    path.truncate(len);
                    r?;
                }
                Ok(())
            }
            Value::Array(a) => a.iter().try_for_each(|v| self.visit(path, v, out, changed, depth + 1)),
            scalar => self.leaf(path, scalar, out, changed),
        }
    }

    fn leaf(&mut self, path: &str, v: &Value, out: &mut Flat, changed: &mut bool) -> Result<()> {
        if path.is_empty() || path.contains('\0') {
            return Ok(());
        }
        let ty = match self.fields.get(path) {
            Some(t) => t.clone(),
            None => {
                match self.dynamic {
                    Dynamic::Strict => {
                        bail!("mapping set to strict, dynamic introduction of [{path}] is not allowed")
                    }
                    Dynamic::False => return Ok(()),
                    Dynamic::True if self.fields.len() >= self.max_fields => return Ok(()),
                    Dynamic::True => {}
                }
                let t = self.guess(path, v);
                self.fields.insert(path.to_string(), t.clone());
                *changed = true;
                t
            }
        };
        let ok = match ty {
            FieldType::Disabled => true,
            FieldType::Text { keyword } => {
                let s = scalar_to_string(v);
                if let Some(max) = keyword {
                    if s.len() <= max {
                        push(&mut out.keyword, path, OwnedValue::Str(s.clone()));
                    }
                }
                push(&mut out.text, path, OwnedValue::Str(s));
                if out.names.last().is_none_or(|n| n != path) {
                    out.names.push(path.to_string());
                }
                true
            }
            FieldType::Keyword { ignore_above } => {
                let s = scalar_to_string(v);
                // Tantivy cannot hold terms of 64 KB and more.
                if s.len() <= ignore_above.min(32_766) {
                    push(&mut out.keyword, path, OwnedValue::Str(s));
                }
                true
            }
            FieldType::Ip => match v.as_str().and_then(|s| s.parse::<std::net::IpAddr>().ok()) {
                Some(ip) => {
                    push(&mut out.keyword, path, OwnedValue::Str(ip.to_string()));
                    true
                }
                None => false,
            },
            FieldType::Boolean => {
                let b = match v {
                    Value::Bool(b) => Some(*b),
                    Value::String(s) if s == "true" => Some(true),
                    Value::String(s) if s == "false" || s.is_empty() => Some(false),
                    _ => None,
                };
                b.map(|b| push(&mut out.keyword, path, OwnedValue::Bool(b))).is_some()
            }
            FieldType::Date => {
                let ms = match v {
                    Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                    Value::String(s) => dates::parse_date(s),
                    _ => None,
                };
                ms.map(|ms| push(&mut out.number, path, OwnedValue::I64(ms))).is_some()
            }
            FieldType::Long | FieldType::Double => {
                let num = match v {
                    Value::Number(n) => Some(n.clone()),
                    Value::String(s) => s.trim().parse::<serde_json::Number>().ok(),
                    _ => None,
                };
                match num {
                    Some(n) => {
                        let val = if let Some(i) = n.as_i64() {
                            OwnedValue::I64(i)
                        } else if let Some(u) = n.as_u64() {
                            OwnedValue::U64(u)
                        } else {
                            let f = n.as_f64().unwrap_or(0.0);
                            if ty == FieldType::Long {
                                // Columns hold any numeric type, so widening loses nothing.
                                self.fields.insert(path.to_string(), FieldType::Double);
                                *changed = true;
                            }
                            OwnedValue::F64(f)
                        };
                        push(&mut out.number, path, val);
                        true
                    }
                    None => false,
                }
            }
        };
        if !ok && self.reject_malformed {
            let t = self.fields[path].es_name();
            bail!("failed to parse field [{path}] of type [{t}]: '{}'", scalar_to_string(v));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_types() {
        let mut m = Mapping::default();
        let doc = json!({"@timestamp": "2024-01-01T00:00:00Z", "message": "hi there", "n": 1,
            "host": {"name": "a"}, "tags": ["x", "y"], "ok": true, "none": null});
        let mut f = Flat::default();
        assert!(m.flatten(doc.as_object().unwrap(), &mut f).unwrap());
        assert_eq!(m.resolve("message"), Target::Text("message".into()));
        assert_eq!(m.resolve("message.keyword"), Target::Unmapped);
        assert_eq!(m.resolve("host.name.keyword"), Target::Keyword("host.name".into()));
        assert_eq!(m.resolve("@timestamp"), Target::Date("@timestamp".into()));
        assert_eq!(m.resolve("n"), Target::Long("n".into()));
        assert!(
            matches!(&f.keyword.iter().find(|(k, _)| k == "tags").unwrap().1, OwnedValue::Array(a) if a.len() == 2)
        );
        assert!(!m.flatten(doc.as_object().unwrap(), &mut Flat::default()).unwrap());
        m.flatten(json!({"n": 1.5}).as_object().unwrap(), &mut Flat::default()).unwrap();
        assert_eq!(m.resolve("n"), Target::Double("n".into()));
    }

    #[test]
    fn explicit_mapping_round_trips() {
        let mut m = Mapping::default();
        let j = json!({"properties": {"a": {"properties": {"b": {"type": "keyword"}, "c": {"type": "integer"}}}}});
        m.merge_json(&j).unwrap();
        assert_eq!(m.to_json()["properties"]["a"]["properties"]["c"]["type"], "long");
        let mut again = Mapping::default();
        again.merge_json(&m.to_json()).unwrap();
        assert_eq!(again.fields, m.fields);
        assert!(m
            .merge_json(&json!({"properties": {"a": {"properties": {"b": {"type": "long"}}}}}))
            .is_err());
        assert!(m.merge_json(&json!({"properties": {"g": {"type": "geo_shape"}}})).is_err());
    }

    #[test]
    fn malformed_values() {
        let mut m = Mapping::default();
        m.merge_json(&json!({"properties": {"n": {"type": "long"}}})).unwrap();
        let doc = json!({"n": "abc"});
        let mut f = Flat::default();
        m.flatten(doc.as_object().unwrap(), &mut f).unwrap();
        assert!(f.number.is_empty());
        m.reject_malformed = true;
        assert!(m.flatten(doc.as_object().unwrap(), &mut f).is_err());
    }
}
