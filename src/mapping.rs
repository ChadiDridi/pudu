//! Field types, dynamic mapping, and the conversion of a JSON document to what gets indexed.
//!
//! The Tantivy schema is the same for every index, which is what makes dynamic mapping cheap.
//! Each document is flattened to dotted paths, and every value goes to one or more of:
//!
//! * `t`: analysed text, inverted index with positions
//! * `k`: keywords and booleans, inverted index plus a columnar dictionary
//! * `n`: numbers and dates (epoch ms), points and vectors: columnar only, no postings

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use tantivy::schema::OwnedValue;

use crate::docs::Runtime;
use crate::query::{ip_num, ip_text};
use crate::storage::glob;
use crate::{dates, geo, vector};

/// Dynamic mapping stops adding fields here, so that hostile documents cannot blow up memory.
/// Raised with `index.mapping.total_fields.limit`.
pub const DEFAULT_MAX_FIELDS: usize = 1000;
const DEFAULT_IGNORE_ABOVE: usize = 256;

/// Columns every document has beside its own fields.
pub const SEQ_NO: &str = "_seq_no";
/// Left out when it is 1.
pub const VERSION: &str = "_version";
const METADATA: [&str; 7] = ["_id", "_index", "_source", "_routing", "_ignored", SEQ_NO, VERSION];

/// Among the field names of a document that is one object of a `nested` field.
pub const CHILD: &str = "\u{1}child";

/// The same for the objects at one path.
pub fn child_of(path: &str) -> String {
    format!("\u{1}{path}")
}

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
    GeoPoint,
    Vector(vector::Kind),
    /// From one value to another. Both ends are kept, and both belong to it.
    Range(Span),
    /// An object whose values are all keywords, without a mapping for each of them.
    Flattened,
    /// Kept in `_source` only.
    Disabled,
}

/// What a range is made of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Span {
    Date,
    Long,
    Double,
    Ip,
}

impl Span {
    /// The ends of a range. `None` if it is not one.
    fn ends(self, v: &Value) -> Option<(OwnedValue, OwnedValue)> {
        if let (Span::Ip, Value::String(s)) = (self, v) {
            let (net, bits) = s.split_once('/')?;
            let ip: std::net::IpAddr = net.parse().ok()?;
            let free = (if ip.is_ipv4() { 32u32 } else { 128 }).checked_sub(bits.parse().ok()?)?;
            let rest = 1u128.checked_shl(free).map_or(u128::MAX, |n| n - 1);
            let lo = ip_num(ip) & !rest;
            return Some((OwnedValue::Str(ip_text(lo)), OwnedValue::Str(ip_text(lo | rest))));
        }
        let o = v.as_object()?;
        if o.keys().any(|k| !matches!(k.as_str(), "gte" | "gt" | "lte" | "lt")) {
            return None;
        }
        let get = |k: &str| o.get(k).filter(|v| !v.is_null());
        let whole = |v: &Value, up| match (self, v) {
            (Span::Date, Value::String(s)) => dates::parse_math(s, dates::now_ms(), up),
            (_, v) => v.as_i64().or_else(|| v.as_str()?.parse().ok()),
        };
        let real = |v: &Value| v.as_f64().or_else(|| v.as_str()?.parse().ok());
        if self == Span::Ip {
            let ip = |k: &str| get(k).map(|v| v.as_str()?.parse().ok()).map(|ip| ip.map(ip_num));
            let lo = match (ip("gte"), ip("gt")) {
                (Some(v), _) => v?,
                (_, Some(v)) => v?.checked_add(1)?,
                _ => 0,
            };
            let hi = match (ip("lte"), ip("lt")) {
                (Some(v), _) => v?,
                (_, Some(v)) => v?.checked_sub(1)?,
                _ => u128::MAX,
            };
            return (lo <= hi).then(|| (OwnedValue::Str(ip_text(lo)), OwnedValue::Str(ip_text(hi))));
        }
        if self == Span::Double {
            let lo = match (get("gte"), get("gt")) {
                (Some(v), _) => real(v)?,
                (_, Some(v)) => real(v)?.next_up(),
                _ => f64::MIN,
            };
            let hi = match (get("lte"), get("lt")) {
                (Some(v), _) => real(v)?,
                (_, Some(v)) => real(v)?.next_down(),
                _ => f64::MAX,
            };
            return (lo <= hi).then_some((OwnedValue::F64(lo), OwnedValue::F64(hi)));
        }
        let lo = match (get("gte"), get("gt")) {
            (Some(v), _) => whole(v, false)?,
            (_, Some(v)) => whole(v, true)?.saturating_add(1),
            _ => i64::MIN,
        };
        let hi = match (get("lte"), get("lt")) {
            (Some(v), _) => whole(v, true)?,
            (_, Some(v)) => whole(v, false)?.saturating_sub(1),
            _ => i64::MAX,
        };
        (lo <= hi).then_some((OwnedValue::I64(lo), OwnedValue::I64(hi)))
    }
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
            FieldType::GeoPoint => "geo_point",
            FieldType::Vector(_) => "dense_vector",
            FieldType::Flattened => "flattened",
            FieldType::Range(Span::Date) => "date_range",
            FieldType::Range(Span::Long) => "long_range",
            FieldType::Range(Span::Double) => "double_range",
            FieldType::Range(Span::Ip) => "ip_range",
            FieldType::Disabled => "object",
        }
    }

    pub fn from_json(v: &Map<String, Value>) -> Result<FieldType> {
        let ignore_above = |v: &Map<String, Value>| {
            v.get("ignore_above").and_then(Value::as_u64).map_or(8191, |n| n as usize)
        };
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("object");
        Ok(match ty {
            // Values that are not to be searched need no index, but the type matters to clients.
            "binary" => FieldType::Disabled,
            "text" | "match_only_text" | "search_as_you_type" | "semantic_text" => {
                let sub = v.get("fields").and_then(|f| f.get("keyword")).and_then(Value::as_object);
                let sub = sub.filter(|s| s.get("type").is_some_and(|t| t == "keyword"));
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
            "geo_point" => FieldType::GeoPoint,
            "dense_vector" => FieldType::Vector(vector::Kind::from_json(v)?),
            "flattened" => FieldType::Flattened,
            "date_range" => FieldType::Range(Span::Date),
            "long_range" | "integer_range" => FieldType::Range(Span::Long),
            "double_range" | "float_range" => FieldType::Range(Span::Double),
            "ip_range" => FieldType::Range(Span::Ip),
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
            FieldType::Vector(k) => k.to_json(),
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

impl Dynamic {
    fn from_json(v: &Value) -> Dynamic {
        match v {
            Value::Bool(false) => Dynamic::False,
            Value::String(s) if s == "false" => Dynamic::False,
            Value::String(s) if s == "strict" => Dynamic::Strict,
            _ => Dynamic::True,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Dynamic::True => "true",
            Dynamic::False => "false",
            Dynamic::Strict => "strict",
        }
    }
}

/// What an object is besides a container of fields.
#[derive(Clone, Debug, Default, PartialEq)]
struct Object {
    dynamic: Option<Dynamic>,
    /// Each object of the field is a document of its own.
    nested: bool,
    in_parent: bool,
    in_root: bool,
}

#[derive(Clone, Debug)]
pub struct Mapping {
    /// The name of the index, which is a field as well.
    pub index: String,
    pub fields: BTreeMap<String, FieldType>,
    /// How a field was defined, if that says more than its type here.
    defs: BTreeMap<String, Value>,
    objects: BTreeMap<String, Object>,
    /// Fields that get the value of another one: sub-fields and `copy_to`.
    also: BTreeMap<String, Vec<String>>,
    /// The sub-fields among them, shown with their parent.
    subs: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    pub runtime: BTreeMap<String, Arc<Runtime>>,
    /// Rules for new fields.
    templates: Value,
    pub meta: Option<Value>,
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
            index: String::new(),
            fields: BTreeMap::new(),
            defs: BTreeMap::new(),
            objects: BTreeMap::new(),
            also: BTreeMap::new(),
            subs: BTreeMap::new(),
            aliases: BTreeMap::new(),
            runtime: BTreeMap::new(),
            templates: Value::Null,
            meta: None,
            dynamic: Dynamic::default(),
            strings: DynamicStrings::default(),
            reject_malformed: false,
            max_fields: DEFAULT_MAX_FIELDS,
        }
    }
}

/// Where a query or aggregation on a field name has to look.
#[derive(Clone, Debug)]
pub enum Target {
    Text(String),
    Keyword(String),
    Bool(String),
    Long(String),
    Double(String),
    Date(String),
    Ip(String),
    Geo(String),
    Vector(String, vector::Kind),
    /// The ends are in columns of their own, `gte` and `lte`.
    Range(String, Span),
    /// A script computes the values.
    Runtime(Arc<crate::docs::Bound>),
    /// The name of the index, the same for all documents.
    Index(String),
    Unmapped,
}

/// Free-form fields that are never aggregated on, so a keyword copy would be wasted disk.
fn is_message_like(path: &str) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(last, "message" | "msg" | "original" | "stack_trace" | "stacktrace" | "body" | "traceback")
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

/// The paths of the objects around a field, the innermost first.
fn parents(path: &str) -> impl Iterator<Item = &str> {
    path.rmatch_indices('.').map(|(i, _)| &path[..i])
}

impl Mapping {
    pub fn resolve(&self, name: &str) -> Target {
        let name = self.aliases.get(name).map_or(name, String::as_str);
        let (path, sub) = match self.fields.get(name) {
            Some(_) => (name, false),
            None => match name.strip_suffix(".keyword") {
                Some(p) if self.fields.contains_key(p) => (p, true),
                _ if name == SEQ_NO || name == VERSION => return Target::Long(name.into()),
                _ if name == "_index" => return Target::Index(self.index.clone()),
                _ if parents(name).any(|p| self.fields.get(p) == Some(&FieldType::Flattened)) => {
                    return Target::Keyword(name.into())
                }
                _ => return Target::Unmapped,
            },
        };
        let p = path.to_string();
        match self.fields.get(path) {
            Some(FieldType::Text { keyword: Some(_) }) if sub => Target::Keyword(p),
            Some(FieldType::Keyword { .. } | FieldType::Flattened) => Target::Keyword(p),
            _ if sub => Target::Unmapped,
            Some(FieldType::Text { .. }) => Target::Text(p),
            Some(FieldType::Long) => Target::Long(p),
            Some(FieldType::Double) => Target::Double(p),
            Some(FieldType::Boolean) => Target::Bool(p),
            Some(FieldType::Date) => Target::Date(p),
            Some(FieldType::Ip) => Target::Ip(p),
            Some(FieldType::GeoPoint) => Target::Geo(p),
            Some(FieldType::Vector(k)) => Target::Vector(p, k.clone()),
            Some(FieldType::Range(s)) => Target::Range(p, *s),
            Some(FieldType::Disabled) | None => Target::Unmapped,
        }
    }

    /// The field an alias stands for.
    pub fn real<'a>(&'a self, name: &'a str) -> &'a str {
        self.aliases.get(name).map_or(name, String::as_str)
    }

    pub fn aliases(&self) -> impl Iterator<Item = (&String, &String)> {
        self.aliases.iter()
    }

    pub fn has_nested(&self) -> bool {
        self.objects.values().any(|o| o.nested)
    }

    pub fn nested_paths(&self) -> Vec<String> {
        self.objects.iter().filter(|(_, o)| o.nested).map(|(p, _)| p.clone()).collect()
    }

    pub fn is_nested(&self, path: &str) -> bool {
        self.objects.get(path).is_some_and(|o| o.nested)
    }

    /// The `nested` objects around a path, the outermost first, without the path itself.
    pub fn nested_around(&self, path: &str) -> Vec<String> {
        let mut v: Vec<_> = parents(path).filter(|p| self.is_nested(p)).map(str::to_string).collect();
        v.reverse();
        v
    }

    /// Whether the path is an object rather than a field.
    pub fn is_object(&self, path: &str) -> bool {
        let pre = format!("{path}.");
        self.objects.contains_key(path)
            || !self.fields.contains_key(path)
                && self.fields.range(pre.clone()..).next().is_some_and(|(k, _)| k.starts_with(&pre))
    }

    /// Whether the name is a sub-field such as `title.raw`, whose value is found elsewhere.
    pub fn parent_field(&self, name: &str) -> Option<&str> {
        self.subs.get(name).map(String::as_str)
    }

    /// The names under which the value of a field was indexed as well.
    pub fn sub_fields(&self, name: &str) -> impl Iterator<Item = &String> {
        let l = self.also.get(name).into_iter().flatten();
        l.filter(|s| self.subs.contains_key(*s))
    }

    /// The sub-field that has a text as a keyword, whatever is in it, and how long that can be.
    pub fn whole_text(&self, name: &str) -> Option<(&str, usize)> {
        self.sub_fields(name).find_map(|f| match self.fields.get(f) {
            Some(FieldType::Keyword { ignore_above }) if *ignore_above >= 8191 && !self.lowercase(f) => {
                Some((f.as_str(), *ignore_above))
            }
            _ => None,
        })
    }

    /// Every field with its type, whether it can be searched, and whether it can be sorted on.
    pub fn list(&self) -> Vec<(String, String, bool, bool)> {
        let mut out = Vec::new();
        let mut add = |f: &str, own: &str| {
            let t = self.fields.get(own);
            let sorts = !matches!(
                t,
                Some(
                    FieldType::Text { .. } | FieldType::Vector(_) | FieldType::Range(_) | FieldType::Disabled
                )
            );
            out.push((
                f.to_string(),
                self.type_name(own).to_string(),
                match t {
                    Some(FieldType::Vector(_)) => self.defs.get(own).is_none_or(|d| d["index"] != false),
                    t => t != Some(&FieldType::Disabled),
                },
                sorts,
            ));
            if let Some(FieldType::Text { keyword: Some(_) }) = t {
                out.push((format!("{f}.keyword"), "keyword".into(), true, true));
            }
        };
        self.fields.keys().for_each(|f| add(f, f));
        self.aliases.iter().for_each(|(a, f)| add(a, f));
        let mut objects: std::collections::BTreeSet<&str> = self.objects.keys().map(String::as_str).collect();
        for f in self.fields.keys().filter(|f| !self.subs.contains_key(*f)) {
            objects.extend(parents(f));
        }
        for o in objects {
            if !self.fields.contains_key(o) {
                let t = if self.is_nested(o) { "nested" } else { "object" };
                out.push((o.into(), t.into(), false, false));
            }
        }
        out
    }

    /// Where the value of a field was copied to.
    pub fn copies(&self, name: &str) -> impl Iterator<Item = &String> {
        let l = self.also.get(name).into_iter().flatten();
        l.filter(|s| !self.subs.contains_key(*s))
    }

    /// How a field was defined.
    pub fn definition(&self, path: &str) -> Value {
        match (self.defs.get(path), self.fields.get(path)) {
            (Some(d), _) => d.clone(),
            (_, Some(t)) => t.to_json(),
            _ => Value::Null,
        }
    }

    /// The type a field was given, which may be a narrower one than what is stored.
    pub fn type_name(&self, path: &str) -> &str {
        let def = self.defs.get(path).and_then(|d| d["type"].as_str());
        def.or_else(|| self.fields.get(path).map(FieldType::es_name)).unwrap_or("object")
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
        if let Some(d) = m.get("dynamic") {
            next.dynamic = Dynamic::from_json(d);
        }
        if let Some(p) = m.get("properties").and_then(Value::as_object) {
            next.merge_props("", p, lenient)?;
        }
        if let Some(t) = m.get("dynamic_templates") {
            next.templates = t.clone();
        }
        if let Some(t) = m.get("_meta") {
            next.meta = Some(t.clone());
        }
        for (name, def) in m.get("runtime").and_then(Value::as_object).into_iter().flatten() {
            if def.is_null() {
                next.runtime.remove(name);
            } else {
                match Runtime::new(name, def) {
                    Ok(r) => {
                        next.runtime.insert(name.clone(), Arc::new(r));
                    }
                    Err(_) if lenient => {}
                    Err(e) => return Err(e),
                }
            }
        }
        *self = next;
        Ok(())
    }

    fn merge_props(&mut self, prefix: &str, props: &Map<String, Value>, lenient: bool) -> Result<()> {
        for (name, def) in props {
            let path = join(prefix, name);
            let Some(def) = def.as_object() else { bail!("Expected map for property [{path}]") };
            let ty = def.get("type").and_then(Value::as_str);
            let nested = ty == Some("nested");
            // Documents may use a path in both ways, and so it is written down like that.
            let both = def.contains_key("properties") && !matches!(ty, None | Some("object" | "nested"));
            let object = nested
                || def.contains_key("properties")
                || matches!(ty, None | Some("object")) && def.get("enabled") != Some(&json!(false));
            if object {
                if self.fields.contains_key(&path) && !both {
                    if !lenient {
                        bail!("can't merge a non object mapping [{path}] with an object mapping");
                    }
                    self.forget(&path);
                }
                let was = self.objects.get(&path).cloned().unwrap_or_default();
                if was.nested != nested && self.is_object(&path) && (nested || ty.is_some()) {
                    bail!(
                        "cannot change object mapping from {}",
                        if nested { "non-nested to nested" } else { "nested to non-nested" }
                    );
                }
                let flag = |k: &str| def.get(k) == Some(&json!(true));
                let o = Object {
                    dynamic: def.get("dynamic").map(Dynamic::from_json).or(was.dynamic),
                    nested: nested || was.nested,
                    in_parent: flag("include_in_parent") || was.in_parent,
                    in_root: flag("include_in_root") || was.in_root,
                };
                if o != Object::default() {
                    self.objects.insert(path.clone(), o);
                }
                if let Some(sub) = def.get("properties").and_then(Value::as_object) {
                    self.merge_props(&path, sub, lenient)?;
                }
                if both {
                    let mut own = def.clone();
                    own.shift_remove("properties");
                    match FieldType::from_json(&own) {
                        Ok(t) => self.define(path, t, &own, lenient)?,
                        Err(_) if lenient => {}
                        Err(e) => return Err(e),
                    }
                }
                continue;
            }
            if ty == Some("alias") {
                match def.get("path").and_then(Value::as_str) {
                    Some(to) => self.aliases.insert(path, to.to_string()),
                    None => bail!("The [path] parameter must be specified for field [{path}]."),
                };
                continue;
            }
            if self.is_object(&path)
                && self.fields.keys().any(|k| k.starts_with(&format!("{path}.")))
                && !self.also.contains_key(&path)
            {
                if !lenient {
                    bail!("can't merge a non object mapping [{path}] with an object mapping");
                }
                self.forget(&path);
            }
            match FieldType::from_json(def) {
                Ok(t) => self.define(path, t, def, lenient)?,
                Err(_) if lenient => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Of two templates that see a field differently, the later one is right.
    fn forget(&mut self, path: &str) {
        let pre = format!("{path}.");
        let gone = |p: &String| p == path || p.starts_with(&pre);
        self.fields.retain(|p, _| !gone(p));
        self.defs.retain(|p, _| !gone(p));
        self.objects.retain(|p, _| !gone(p));
        self.aliases.retain(|p, _| !gone(p));
        self.also.retain(|p, _| !gone(p));
        self.subs.retain(|p, _| !gone(p));
    }

    fn define(&mut self, path: String, ty: FieldType, def: &Map<String, Value>, lenient: bool) -> Result<()> {
        if let Some(old) = self.fields.get(&path) {
            let new = def.get("type").and_then(Value::as_str).unwrap_or("object");
            // What a dynamic field turned out to hold may be wider than what was asked for.
            let widened = *old == FieldType::Double && ty == FieldType::Long;
            if old.es_name() != ty.es_name() && !widened {
                bail!("mapper [{path}] cannot be changed from type [{}] to [{new}]", self.type_name(&path));
            }
            if let (FieldType::Vector(a), FieldType::Vector(b)) = (old, &ty) {
                if a.dims != 0 && a != b {
                    bail!("mapper [{path}] cannot change its dims, similarity or index options");
                }
            }
            if widened {
                return Ok(());
            }
        }
        let mut also = Vec::new();
        for (sub, d) in def.get("fields").and_then(Value::as_object).into_iter().flatten() {
            let Some(d) = d.as_object() else { bail!("Expected map for sub-field [{sub}] of [{path}]") };
            if sub == "keyword" && matches!(ty, FieldType::Text { keyword: Some(_) }) {
                continue;
            }
            match FieldType::from_json(d) {
                Ok(t) => {
                    let name = join(&path, sub);
                    self.define(name.clone(), t, d, lenient)?;
                    self.subs.insert(name.clone(), path.clone());
                    also.push(name);
                }
                Err(_) if lenient => {}
                Err(e) => return Err(e),
            }
        }
        match def.get("copy_to") {
            Some(Value::String(s)) => also.push(s.clone()),
            Some(Value::Array(a)) => also.extend(a.iter().filter_map(Value::as_str).map(str::to_string)),
            _ => {}
        }
        let mut def = def.clone();
        if let Some(c) = def.get_mut("copy_to").filter(|c| c.is_string()) {
            *c = json!([c.take()]);
        }
        if also.is_empty() {
            self.also.remove(&path);
        } else {
            self.also.insert(path.clone(), also);
        }
        let shown = Value::Object(def);
        if shown != ty.to_json() {
            self.defs.insert(path.clone(), shown);
        } else {
            self.defs.remove(&path);
        }
        self.fields.insert(path, ty);
        Ok(())
    }

    /// Fields that `base` does not have, or not like this, and how they are defined.
    pub fn news(&self, base: &Mapping) -> Vec<(String, Value)> {
        let new =
            |(p, t): &(&String, &FieldType)| base.fields.get(*p) != Some(t) && !self.subs.contains_key(*p);
        self.fields.iter().filter(new).map(|(p, _)| (p.clone(), self.definition(p))).collect()
    }

    /// Takes a field over that a document elsewhere brought, by the same rules as if it had come
    /// here. Returns whether that changed something.
    pub fn learn(&mut self, path: &str, def: &Value) -> bool {
        let Some(def) = def.as_object() else { return false };
        let Ok(t) = FieldType::from_json(def) else { return false };
        match (self.fields.get(path), &t) {
            (Some(FieldType::Long), FieldType::Double) => {
                self.fields.insert(path.to_string(), t);
                self.defs.remove(path);
                true
            }
            (Some(FieldType::Vector(old)), FieldType::Vector(new)) if old.dims == 0 && new.dims > 0 => {
                self.fields.insert(path.to_string(), t);
                self.defs.insert(path.to_string(), Value::Object(def.clone()));
                true
            }
            (Some(_), _) => false,
            (None, _) => {
                !self.runtime.contains_key(path)
                    && !self.aliases.contains_key(path)
                    && self.dynamic_at(path) == Dynamic::True
                    && self.fields.len() < self.max_fields
                    && self.define(path.to_string(), t, def, true).is_ok()
            }
        }
    }

    pub fn to_json(&self) -> Value {
        fn slot<'a>(root: &'a mut Map<String, Value>, path: &str) -> &'a mut Value {
            let mut cur = root;
            let mut parts = path.split('.').peekable();
            loop {
                let p = parts.next().unwrap_or_default();
                let s = cur.entry(p).or_insert_with(|| json!({}));
                if parts.peek().is_none() {
                    return s;
                }
                let o = s.as_object_mut().unwrap();
                cur = o.entry("properties").or_insert_with(|| json!({})).as_object_mut().unwrap();
            }
        }
        // Keep children when a path is both a value and an object.
        let put = |s: &mut Value, def: &Value| {
            for (k, v) in def.as_object().into_iter().flatten() {
                s[k.as_str()] = v.clone();
            }
        };
        let mut root = Map::new();
        for (path, o) in &self.objects {
            let mut def = json!({});
            if o.nested {
                def["type"] = json!("nested");
            }
            if let Some(d) = o.dynamic {
                def["dynamic"] = json!(d.name());
            }
            for (k, on) in [("include_in_parent", o.in_parent), ("include_in_root", o.in_root)] {
                if on {
                    def[k] = json!(true);
                }
            }
            put(slot(&mut root, path), &def);
        }
        for (path, ty) in self.fields.iter().filter(|(p, _)| !self.subs.contains_key(*p)) {
            let def = self.defs.get(path).cloned().unwrap_or_else(|| ty.to_json());
            put(slot(&mut root, path), &def);
        }
        for (path, to) in &self.aliases {
            put(slot(&mut root, path), &json!({"type": "alias", "path": to}));
        }
        let mut out = json!({ "properties": root });
        if self.dynamic != Dynamic::True {
            out["dynamic"] = json!(self.dynamic.name());
        }
        if !self.templates.is_null() {
            out["dynamic_templates"] = self.templates.clone();
        }
        if let Some(m) = &self.meta {
            out["_meta"] = m.clone();
        }
        if !self.runtime.is_empty() {
            out["runtime"] = self.runtime.iter().map(|(k, r)| (k.clone(), r.def.clone())).collect();
        }
        out
    }

    /// The definition for a new field: from a template, or what the value looks like.
    fn guess(&self, path: &str, v: &Value) -> Value {
        let ty = match v {
            Value::Bool(_) => FieldType::Boolean,
            Value::Number(n) if n.is_f64() => FieldType::Double,
            Value::Number(_) => FieldType::Long,
            Value::String(s) if path == "@timestamp" || dates::parse_iso(s).is_some() => FieldType::Date,
            _ if is_message_like(path) => FieldType::Text { keyword: None },
            _ => match self.strings {
                DynamicStrings::TextKeyword => FieldType::Text { keyword: Some(DEFAULT_IGNORE_ABOVE) },
                DynamicStrings::Keyword => FieldType::Keyword { ignore_above: 1024 },
            },
        };
        self.template(path, &ty).unwrap_or_else(|| ty.to_json())
    }

    fn template(&self, path: &str, ty: &FieldType) -> Option<Value> {
        let name = path.rsplit('.').next().unwrap_or(path);
        let found = match ty {
            FieldType::Text { .. } | FieldType::Keyword { .. } => "string",
            t => t.es_name(),
        };
        for t in self.templates.as_array()?.iter().filter_map(|t| t.as_object()?.values().next()) {
            let list = |k: &str| match t.get(k) {
                Some(Value::String(s)) => vec![s.as_str()],
                Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
                _ => vec![],
            };
            let regex = t.get("match_pattern").is_some_and(|p| p == "regex");
            let is = |p: &str, s: &str| {
                if regex {
                    regex::Regex::new(&format!("^(?:{p})$")).is_ok_and(|r| r.is_match(s))
                } else {
                    glob(p, s)
                }
            };
            let types = list("match_mapping_type");
            let fits = |k: &str, s: &str| list(k).is_empty() || list(k).iter().any(|p| is(p, s));
            let not = |k: &str, s: &str| list(k).iter().any(|p| is(p, s));
            if (types.is_empty() || types.contains(&"*") || types.contains(&found))
                && fits("match", name)
                && fits("path_match", path)
                && !not("unmatch", name)
                && !not("path_unmatch", path)
            {
                let mut def = t.get("mapping").or_else(|| t.get("runtime"))?.clone();
                let ty = if found == "string" { "text" } else { found };
                match def.get("type").and_then(Value::as_str) {
                    None => def["type"] = json!(ty),
                    Some(s) if s.contains("{dynamic_type}") => {
                        def["type"] = json!(s.replace("{dynamic_type}", ty))
                    }
                    _ => {}
                }
                return FieldType::from_json(def.as_object()?).is_ok().then_some(def);
            }
        }
        None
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
    /// The objects of `nested` fields, each after the ones inside it.
    pub children: Vec<Flat>,
}

fn push(list: &mut Vec<(String, OwnedValue)>, path: &str, v: OwnedValue) {
    // Values of one path usually arrive together, so the last entry is the one to look at first.
    let at = match list.last() {
        Some((p, _)) if p == path => Some(list.len() - 1),
        _ => None,
    };
    match at {
        Some(i) => add(&mut list[i].1, v),
        None => list.push((path.to_string(), v)),
    }
}

fn add(to: &mut OwnedValue, v: OwnedValue) {
    if let OwnedValue::Array(a) = to {
        a.push(v);
    } else {
        let first = std::mem::replace(to, OwnedValue::Null);
        *to = OwnedValue::Array(vec![first, v]);
    }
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
            Value::Object(_) | Value::Array(_) if self.whole(path, v, out, changed)? => Ok(()),
            Value::Object(m) => {
                let nested = match self.objects.get(path.as_str()) {
                    Some(o) if o.nested => Some((o.in_parent, o.in_root)),
                    _ => None,
                };
                if let Some((in_parent, in_root)) = nested {
                    let mut child = Flat::default();
                    self.members(path, m, &mut child, changed, depth)?;
                    child.names.extend([CHILD.to_string(), child_of(path)]);
                    let inner = std::mem::take(&mut child.children);
                    out.children.extend(inner);
                    if in_parent || in_root {
                        // The parent of a nested object inside another one is not the root, but
                        // both options are about finding its values without a `nested` query.
                        let mut copy = Flat::default();
                        self.members(path, m, &mut copy, changed, depth)?;
                        for (to, from) in [
                            (&mut out.text, copy.text),
                            (&mut out.keyword, copy.keyword),
                            (&mut out.number, copy.number),
                        ] {
                            from.into_iter().for_each(|(p, v)| match v {
                                OwnedValue::Array(a) => a.into_iter().for_each(|v| push(to, &p, v)),
                                v => push(to, &p, v),
                            });
                        }
                        out.names.extend(copy.names);
                    }
                    out.children.push(child);
                    return Ok(());
                }
                self.members(path, m, out, changed, depth)
            }
            Value::Array(a) => a.iter().try_for_each(|v| self.visit(path, v, out, changed, depth + 1)),
            scalar => self.leaf(path, scalar, out, changed),
        }
    }

    fn members(
        &mut self,
        path: &mut String,
        m: &Map<String, Value>,
        out: &mut Flat,
        changed: &mut bool,
        depth: usize,
    ) -> Result<()> {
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

    /// Handles types whose value is an object or a list as a whole.
    fn whole(&mut self, path: &str, v: &Value, out: &mut Flat, changed: &mut bool) -> Result<bool> {
        match self.fields.get(path) {
            Some(FieldType::Disabled) => Ok(true),
            Some(FieldType::GeoPoint) => {
                let points = geo::points(v).unwrap_or_default();
                if points.is_empty() && self.reject_malformed {
                    bail!("failed to parse field [{path}] of type [geo_point]");
                }
                points.iter().for_each(|p| push(&mut out.number, path, OwnedValue::I64(geo::pack(*p))));
                Ok(true)
            }
            Some(FieldType::Vector(k)) => {
                let mut k = k.clone();
                let v = vector::parse(v).map_err(|e| anyhow::anyhow!("field [{path}]: {e}"))?;
                if k.dims == 0 {
                    k.dims = v.len();
                    self.fields.insert(path.to_string(), FieldType::Vector(k.clone()));
                    if let Some(d) = self.defs.get_mut(path) {
                        d["dims"] = json!(k.dims);
                    }
                    *changed = true;
                }
                k.encode(path, &v)?.into_iter().for_each(|w| push(&mut out.number, path, OwnedValue::I64(w)));
                Ok(true)
            }
            Some(FieldType::Flattened) => {
                self.flattened(path, path, v, out, 0);
                Ok(true)
            }
            Some(FieldType::Range(s)) if v.is_object() => {
                match s.ends(v) {
                    Some((lo, hi)) => {
                        let to = if *s == Span::Ip { &mut out.keyword } else { &mut out.number };
                        push(to, &format!("{path}.gte"), lo);
                        push(to, &format!("{path}.lte"), hi);
                    }
                    None if self.reject_malformed => {
                        bail!("failed to parse field [{path}] of type [{}]", self.type_name(path))
                    }
                    None => {}
                }
                Ok(true)
            }
            None => {
                // Long lists of decimals are embeddings, as Elasticsearch sees it.
                let Value::Array(a) = v else { return Ok(false) };
                if !(128..=4096).contains(&a.len())
                    || !a.iter().all(Value::is_f64)
                    || self.dynamic_at(path) != Dynamic::True
                    || self.fields.len() >= self.max_fields
                {
                    return Ok(false);
                }
                let k = vector::Kind { dims: a.len(), ..Default::default() };
                self.fields.insert(path.to_string(), FieldType::Vector(k));
                *changed = true;
                self.whole(path, v, out, changed)
            }
            _ => Ok(false),
        }
    }

    fn flattened(&self, root: &str, path: &str, v: &Value, out: &mut Flat, depth: usize) {
        match v {
            Value::Null => {}
            _ if depth > 20 => {}
            Value::Object(o) => {
                o.iter().for_each(|(k, v)| self.flattened(root, &join(path, k), v, out, depth + 1))
            }
            Value::Array(a) => a.iter().for_each(|v| self.flattened(root, path, v, out, depth + 1)),
            v => {
                let s = scalar_to_string(v);
                if s.len() > 8191 {
                    return;
                }
                // The field itself has every value, wherever it is.
                if path != root {
                    push(&mut out.keyword, path, OwnedValue::Str(s.clone()));
                }
                match out.keyword.iter_mut().find(|(p, _)| p == root) {
                    Some((_, l)) => add(l, OwnedValue::Str(s)),
                    None => out.keyword.push((root.to_string(), OwnedValue::Str(s))),
                }
            }
        }
    }

    /// The setting of the closest object that has one.
    fn dynamic_at(&self, path: &str) -> Dynamic {
        if self.objects.is_empty() {
            return self.dynamic;
        }
        parents(path).find_map(|p| self.objects.get(p)?.dynamic).unwrap_or(self.dynamic)
    }

    fn leaf(&mut self, path: &str, v: &Value, out: &mut Flat, changed: &mut bool) -> Result<()> {
        if path.is_empty() || path.contains(['\0', '\u{1}']) {
            return Ok(());
        }
        let ty = match self.fields.get(path) {
            Some(t) => t.clone(),
            None => {
                if self.runtime.contains_key(path) || self.aliases.contains_key(path) {
                    return Ok(());
                }
                match self.dynamic_at(path) {
                    Dynamic::Strict => {
                        bail!("mapping set to strict, dynamic introduction of [{path}] is not allowed")
                    }
                    Dynamic::False => return Ok(()),
                    Dynamic::True if self.fields.len() >= self.max_fields => return Ok(()),
                    Dynamic::True => {}
                }
                let def = self.guess(path, v);
                let def = def.as_object().cloned().unwrap_or_default();
                let t = FieldType::from_json(&def)?;
                self.define(path.to_string(), t.clone(), &def, true)?;
                *changed = true;
                t
            }
        };
        let ok = self.index(path, &ty, v, out, changed)?;
        if !ok && self.reject_malformed {
            let t = self.type_name(path);
            bail!("failed to parse field [{path}] of type [{t}]: '{}'", scalar_to_string(v));
        }
        if !self.also.is_empty() {
            for to in self.also.get(path).cloned().unwrap_or_default() {
                match self.fields.get(&to).cloned() {
                    Some(t) => {
                        self.index(&to, &t, v, out, changed)?;
                    }
                    None => self.leaf(&to, v, out, changed)?,
                }
            }
        }
        Ok(())
    }

    /// Adds a value to the lists. Says whether it fits the type.
    fn index(
        &mut self,
        path: &str,
        ty: &FieldType,
        v: &Value,
        out: &mut Flat,
        changed: &mut bool,
    ) -> Result<bool> {
        Ok(match ty {
            FieldType::Disabled => true,
            FieldType::Text { keyword } => {
                let s = scalar_to_string(v);
                if let Some(max) = keyword {
                    if s.len() <= *max {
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
                let mut s = scalar_to_string(v);
                if self.lowercase(path) {
                    s = s.to_lowercase();
                }
                // Tantivy cannot hold terms of 64 KB and more.
                if s.len() <= (*ignore_above).min(32_766) {
                    push(&mut out.keyword, path, OwnedValue::Str(s));
                }
                true
            }
            FieldType::Flattened => {
                self.flattened(path, path, v, out, 0);
                true
            }
            FieldType::GeoPoint => match geo::points(v) {
                Some(l) => {
                    l.iter().for_each(|p| push(&mut out.number, path, OwnedValue::I64(geo::pack(*p))));
                    true
                }
                None => false,
            },
            FieldType::Vector(_) => bail!("field [{path}] of type [dense_vector] needs a list of numbers"),
            FieldType::Range(s) => match s.ends(v) {
                Some((lo, hi)) => {
                    push(&mut out.keyword, &format!("{path}.gte"), lo);
                    push(&mut out.keyword, &format!("{path}.lte"), hi);
                    true
                }
                None => false,
            },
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
                    Value::Number(n) => {
                        let unit = if self.in_seconds(path) { 1000.0 } else { 1.0 };
                        n.as_i64().map(|n| n * unit as i64).or_else(|| n.as_f64().map(|f| (f * unit) as i64))
                    }
                    Value::String(s) => match s.parse::<f64>() {
                        Ok(n) if self.in_seconds(path) => Some((n * 1000.0) as i64),
                        _ => dates::parse_date(s),
                    },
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
                            if *ty == FieldType::Long {
                                // Columns hold any numeric type, so widening loses nothing.
                                self.fields.insert(path.to_string(), FieldType::Double);
                                self.defs.remove(path);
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
        })
    }

    /// Whether the numbers of a date field are seconds.
    pub fn in_seconds(&self, path: &str) -> bool {
        !self.defs.is_empty()
            && self
                .defs
                .get(path)
                .and_then(|d| d["format"].as_str())
                .is_some_and(|f| f.contains("epoch_second") && !f.contains("epoch_millis"))
    }

    /// Whether a keyword field is searched without regard to case.
    pub fn lowercase(&self, path: &str) -> bool {
        !self.defs.is_empty()
            && self
                .defs
                .get(path)
                .and_then(|d| d["normalizer"].as_str())
                .is_some_and(|n| n.contains("lowercase"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(m: &Mapping, name: &str) -> String {
        format!("{:?}", m.resolve(name))
    }

    #[test]
    fn dynamic_types() {
        let mut m = Mapping::default();
        let doc = json!({"@timestamp": "2024-01-01T00:00:00Z", "message": "hi there", "n": 1,
            "host": {"name": "a"}, "tags": ["x", "y"], "ok": true, "none": null});
        let mut f = Flat::default();
        assert!(m.flatten(doc.as_object().unwrap(), &mut f).unwrap());
        assert_eq!(at(&m, "message"), format!("{:?}", Target::Text("message".into())));
        assert_eq!(at(&m, "message.keyword"), format!("{:?}", Target::Unmapped));
        assert_eq!(at(&m, "host.name.keyword"), format!("{:?}", Target::Keyword("host.name".into())));
        assert_eq!(at(&m, "@timestamp"), format!("{:?}", Target::Date("@timestamp".into())));
        assert_eq!(at(&m, "n"), format!("{:?}", Target::Long("n".into())));
        assert!(
            matches!(&f.keyword.iter().find(|(k, _)| k == "tags").unwrap().1, OwnedValue::Array(a) if a.len() == 2)
        );
        assert!(!m.flatten(doc.as_object().unwrap(), &mut Flat::default()).unwrap());
        m.flatten(json!({"n": 1.5}).as_object().unwrap(), &mut Flat::default()).unwrap();
        assert_eq!(at(&m, "n"), format!("{:?}", Target::Double("n".into())));
    }

    #[test]
    fn explicit_mapping_round_trips() {
        let mut m = Mapping::default();
        let j = json!({"properties": {"a": {"properties": {"b": {"type": "keyword"}, "c": {"type": "integer"}}}}});
        m.merge_json(&j).unwrap();
        assert_eq!(m.to_json()["properties"]["a"]["properties"]["c"]["type"], "integer");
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
