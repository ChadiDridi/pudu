//! Field types, dynamic mapping, and the conversion of a JSON document to what gets indexed.
//!
//! The Tantivy schema is the same for every index, which is what makes dynamic mapping cheap.
//! Each document is flattened to dotted paths, and every value goes to one or more of:
//!
//! * `t`: analysed text, inverted index with positions
//! * `k`: keywords and booleans, inverted index plus a columnar dictionary
//! * `n`: numbers and dates (epoch ms), points and vectors: columnar only, no postings

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::{anyhow, bail, Result};
use parking_lot::{RwLock, RwLockWriteGuard};
use serde_json::{json, Map, Value};
use tantivy::schema::OwnedValue;

use crate::analysis::pack::Texts;
use crate::analysis::{Analysis, Analyzer, TextField, STARTS};
use crate::complete::{self, Input};
use crate::dates::{Fine, Zone};
use crate::docs::Runtime;
use crate::entry;
use crate::error::EsError;
use crate::fields::{self, text, Often, Rules};
use crate::formats::{self, DateFormat};
use crate::query::{ip_num, ip_text, percolate};
use crate::relations::{Link, Relations};
use crate::search::SourceFilter;
use crate::shape::{self, Drawn, Shape};
use crate::storage::glob;
use crate::veil::Sees;
use crate::weights::{self, Features, Weights};
use crate::{dates, geo, vector};

/// Dynamic mapping stops adding fields here, so that hostile documents cannot blow up memory.
/// Raised with `index.mapping.total_fields.limit`.
pub const DEFAULT_MAX_FIELDS: usize = 1000;
const DEFAULT_IGNORE_ABOVE: usize = 256;

/// Columns every document has beside its own fields.
pub const SEQ_NO: &str = "_seq_no";
/// Left out when it is 1.
pub const VERSION: &str = "_version";
/// The fields of a document with a value that was left out, because it does not fit or is too long.
pub const IGNORED: &str = "_ignored";
/// Where a document belongs. All with the same one are in the same part of an index.
pub const ROUTING: &str = "_routing";
/// The names that belong to all documents, and cannot be those of fields.
pub const OWN: [&str; 8] = ["_id", "_index", "_source", "_version", "_field_names", SEQ_NO, IGNORED, ROUTING];
pub const METADATA: [&str; 7] = ["_id", "_index", "_source", ROUTING, IGNORED, SEQ_NO, VERSION];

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
    /// All documents of the index have the same value, once it is known.
    Constant(Option<String>),
    Long,
    Double,
    Boolean,
    Date,
    Ip,
    GeoPoint,
    /// Points, lines and areas.
    GeoShape,
    Vector(vector::Kind),
    /// From one value to another. Both ends are kept, and both belong to it.
    Range(Span),
    /// An object whose values are all keywords, without a mapping for each of them.
    Flattened,
    /// Inputs to be found by how they start.
    Completion,
    /// The version of some software.
    Version,
    /// Words with a weight, or just the weight.
    Weights(Weights),
    /// Which kind of document it is, and who its parent is.
    Join,
    /// Queries, which `percolate` asks about other documents.
    Percolator,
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
    pub fn ends(self, v: &Value, r: &Rules, exactly: bool, coerce: bool) -> Option<(OwnedValue, OwnedValue)> {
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
        let number = |v: &Value| r.number(v, coerce).ok().flatten();
        let whole = |v: &Value, up| match (self, v) {
            (Span::Date, Value::Number(n)) if r.date.is_none() && !exactly => n.as_i64(),
            (Span::Date, v @ (Value::String(_) | Value::Number(_))) => match exactly {
                true => r.format().exact_math(&text(v), up),
                false => r.format().math(&text(v), dates::now_ms(), up, Zone::UTC),
            }
            .map(|t| t.ms),
            (Span::Date, _) => None,
            (_, v) => match number(v)? {
                OwnedValue::I64(i) => Some(i),
                _ => None,
            },
        };
        let real = |v: &Value| match number(v)? {
            OwnedValue::F64(f) => Some(f),
            OwnedValue::I64(i) => Some(i as f64),
            OwnedValue::U64(u) => Some(u as f64),
            _ => None,
        };
        let narrow = r.num == Some(fields::Num::Float);
        let above = |f: f64| if narrow { f64::from((f as f32).next_up()) } else { f.next_up() };
        let below = |f: f64| if narrow { f64::from((f as f32).next_down()) } else { f.next_down() };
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
                (_, Some(v)) => above(real(v)?),
                _ => f64::MIN,
            };
            let hi = match (get("lte"), get("lt")) {
                (Some(v), _) => real(v)?,
                (_, Some(v)) => below(real(v)?),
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
            FieldType::Constant(_) => "constant_keyword",
            FieldType::Long => "long",
            FieldType::Double => "double",
            FieldType::Boolean => "boolean",
            FieldType::Date => "date",
            FieldType::Ip => "ip",
            FieldType::GeoPoint => "geo_point",
            FieldType::GeoShape => "geo_shape",
            FieldType::Vector(_) => "dense_vector",
            FieldType::Flattened => "flattened",
            FieldType::Completion => "completion",
            FieldType::Version => "version",
            FieldType::Weights(w) => w.es_name(),
            FieldType::Join => "join",
            FieldType::Percolator => "percolator",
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
            "constant_keyword" => FieldType::Constant(v.get("value").map(text)),
            "keyword" | "wildcard" => FieldType::Keyword { ignore_above: ignore_above(v) },
            "version" => FieldType::Version,
            "rank_feature" => FieldType::Weights(Weights::One),
            "rank_features" => FieldType::Weights(Weights::Many),
            "sparse_vector" => FieldType::Weights(Weights::Sparse),
            "join" => FieldType::Join,
            "percolator" => FieldType::Percolator,
            "long" | "integer" | "short" | "byte" | "unsigned_long" | "token_count" => FieldType::Long,
            "double" | "float" | "half_float" | "scaled_float" => FieldType::Double,
            "boolean" => FieldType::Boolean,
            "date" | "date_nanos" => FieldType::Date,
            "ip" => FieldType::Ip,
            "geo_point" => FieldType::GeoPoint,
            "geo_shape" => FieldType::GeoShape,
            "dense_vector" => FieldType::Vector(vector::Kind::from_json(v)?),
            "flattened" => FieldType::Flattened,
            "completion" => FieldType::Completion,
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
            FieldType::Constant(Some(v)) => json!({"type": "constant_keyword", "value": v}),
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
    /// New fields are not indexed. Searches read them from `_source`.
    Runtime,
}

impl Dynamic {
    fn from_json(v: &Value) -> Dynamic {
        match v {
            Value::Bool(false) => Dynamic::False,
            Value::String(s) if s == "false" => Dynamic::False,
            Value::String(s) if s == "strict" => Dynamic::Strict,
            Value::String(s) if s == "runtime" => Dynamic::Runtime,
            _ => Dynamic::True,
        }
    }

    fn check(v: &Value) -> Result<()> {
        let known = v.is_boolean()
            || v.as_str().is_some_and(|s| matches!(s, "true" | "false" | "strict" | "runtime"));
        if !known {
            bail!("Could not convert [dynamic] to boolean: [{}]", text(v));
        }
        Ok(())
    }

    fn name(self) -> &'static str {
        match self {
            Dynamic::True => "true",
            Dynamic::False => "false",
            Dynamic::Strict => "strict",
            Dynamic::Runtime => "runtime",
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
    /// Whether a dot in the name of a field leads into an object.
    subobjects: Option<bool>,
}

/// Where a mapping comes from, which is how much of it has to make sense.
#[derive(Clone, Copy, Debug, PartialEq)]
enum From {
    /// This wrote it down itself.
    Own,
    /// Templates may ask for things that are not known here, and later ones replace earlier ones.
    Template,
    /// The request that creates an index has the last word.
    Request,
    /// An index that exists can get more fields, but those it has stay the same.
    Change,
}

/// Remembers that somebody chose the type `long`, and that it is no guess: decimals do not make a `double` of it. An
/// empty `meta` says nothing else, older versions know it as well, and nobody is shown it.
fn chosen(def: &mut Map<String, Value>) {
    if def.get("type").is_some_and(|t| t == "long") && !def.contains_key("meta") && entry::level() >= 7 {
        def.insert("meta".into(), json!({}));
    }
}

/// Takes that out again, wherever it is.
fn unmarked(v: &mut Value) {
    let Some(o) = v.as_object_mut() else { return };
    for k in ["properties", "fields"] {
        o.get_mut(k)
            .and_then(Value::as_object_mut)
            .into_iter()
            .for_each(|l| l.values_mut().for_each(unmarked));
    }
    if o.get("meta").and_then(Value::as_object).is_some_and(Map::is_empty) {
        o.shift_remove("meta");
    }
}

const GIVEN: &str = "Cannot index data directly into a field with a [script] parameter";

/// What `reads` says for indices in which all parameters of fields count.
/// Since 3 they have their own analyzers, and texts are in the index as those made them. Since 4 versions are
/// not in the order of their texts, since 5 the routing of a document says in which part it is, and since 6 the
/// nanoseconds of dates are in the index.
pub const READS: u64 = 6;

/// The type of a field that something asks for. Nodes of older versions may have to do the same.
fn type_for(def: &Map<String, Value>, from: From) -> Result<FieldType> {
    match FieldType::from_json(def)? {
        FieldType::Completion if from != From::Own && entry::level() < 4 => bail!(
            "No handler for type [completion] as long as a node of this cluster may be older than version 0.13"
        ),
        FieldType::Weights(w) if from != From::Own && entry::level() < 8 => bail!(
            "No handler for type [{}] as long as a node of this cluster may be older than version 0.16",
            w.es_name()
        ),
        FieldType::Join if from != From::Own && entry::level() < 9 => bail!(
            "No handler for type [join] as long as a node of this cluster may be older than version 0.17"
        ),
        FieldType::Percolator if from != From::Own && entry::level() < 10 => bail!(
            "No handler for type [percolator] as long as a node of this cluster may be older than version 0.18"
        ),
        FieldType::GeoShape if from != From::Own && entry::level() < 11 => bail!(
            "No handler for type [geo_shape] as long as a node of this cluster may be older than version 0.19"
        ),
        t => Ok(t),
    }
}

#[derive(Clone, Debug)]
pub struct Mapping {
    /// The name of the index, which is a field as well.
    pub index: String,
    pub fields: BTreeMap<String, FieldType>,
    /// How a field was defined, if that says more than its type here.
    defs: BTreeMap<String, Value>,
    /// What the parameters of fields come down to, where they say something.
    rules: BTreeMap<String, Arc<Rules>>,
    objects: BTreeMap<String, Object>,
    /// Fields that get the value of another one: sub-fields and `copy_to`.
    also: BTreeMap<String, Vec<String>>,
    /// The sub-fields among them, shown with their parent.
    subs: BTreeMap<String, String>,
    aliases: BTreeMap<String, String>,
    /// Which documents are the children of which, if there is a field that says so.
    pub join: Option<Arc<Relations>>,
    pub runtime: BTreeMap<String, Arc<Runtime>>,
    /// Those of them that are a `script` in the definition of a field.
    computed: BTreeSet<String>,
    /// Rules for new fields.
    templates: Value,
    pub meta: Option<Value>,
    /// Other things that a mapping may say: `_source`, `date_detection` and so on.
    rest: Map<String, Value>,
    /// What is kept of the documents, if not everything.
    pub source: Option<SourceFilter>,
    /// The formats of `dynamic_date_formats`.
    date_formats: Option<Vec<DateFormat>>,
    /// Whether the parameters of fields count. In indices of version 0.8 and older they were
    /// written down, but few of them did anything, and what was indexed then has to be found.
    pub modern: bool,
    /// Whether the index has its own analyzers. Before version 0.10 there was one for everything.
    pub analyzed: bool,
    /// Whether versions are in their own order. Before version 0.16 they were just keywords.
    pub versions: bool,
    /// Whether the routing of a document says in which part of the index it is. Before version 0.17 it was the id.
    pub routed: bool,
    /// Whether all digits of `date_nanos` are in the index. Before version 0.27 it was those up to the milliseconds.
    pub fine: bool,
    pub analysis: Arc<Analysis>,
    /// Whether texts are taken as numbers and decimals as whole ones, for fields that do not say so.
    pub coerce: bool,
    /// With too many fields, the values of new ones are left out rather than the document refused.
    pub ignore_beyond: bool,
    pub dynamic: Dynamic,
    pub strings: DynamicStrings,
    /// When false, a value that does not fit its field rejects the document.
    /// When true (the default) it is only left out of the index and stays in `_source`.
    pub reject_malformed: bool,
    pub max_fields: usize,
    /// Where texts are looked for if a query does not name fields.
    pub usual: Vec<String>,
    /// Whether a `query_string` leaves out what a field cannot have if it does not say so.
    pub lenient: bool,
    /// Set if this is what somebody is left with who does not see all fields, see `under`.
    pub veil: Option<Arc<Veil>>,
}

/// What hides some fields.
#[derive(Debug)]
pub struct Veil {
    pub sees: Arc<Sees>,
    /// The mapping with all fields. The query that says which documents may be seen can be about any of them.
    pub whole: Arc<Mapping>,
}

/// The mapping of an index at this moment. Those who read it keep it as it was then. If they held on to a lock, a search
/// that takes long would stop the next document, and that one all other searches.
pub struct Current(RwLock<Arc<Mapping>>);

/// What is changed here is seen by others when it is dropped.
pub struct Change<'a>(RwLockWriteGuard<'a, Arc<Mapping>>);

impl Current {
    pub fn new(m: Mapping) -> Current {
        Current(RwLock::new(Arc::new(m)))
    }

    pub fn read(&self) -> Arc<Mapping> {
        self.0.read().clone()
    }

    pub fn write(&self) -> Change<'_> {
        Change(self.0.write())
    }
}

impl std::ops::Deref for Change<'_> {
    type Target = Mapping;

    fn deref(&self) -> &Mapping {
        &self.0
    }
}

impl std::ops::DerefMut for Change<'_> {
    /// Copies it if somebody still reads it.
    fn deref_mut(&mut self) -> &mut Mapping {
        Arc::make_mut(&mut self.0)
    }
}

impl Default for Mapping {
    fn default() -> Self {
        Mapping {
            index: String::new(),
            fields: BTreeMap::new(),
            defs: BTreeMap::new(),
            rules: BTreeMap::new(),
            objects: BTreeMap::new(),
            also: BTreeMap::new(),
            subs: BTreeMap::new(),
            aliases: BTreeMap::new(),
            join: None,
            runtime: BTreeMap::new(),
            computed: BTreeSet::new(),
            templates: Value::Null,
            meta: None,
            rest: Map::new(),
            source: None,
            date_formats: None,
            modern: true,
            analyzed: true,
            versions: true,
            routed: true,
            fine: true,
            analysis: Analysis::none(),
            coerce: true,
            ignore_beyond: false,
            dynamic: Dynamic::default(),
            strings: DynamicStrings::default(),
            reject_malformed: false,
            max_fields: DEFAULT_MAX_FIELDS,
            usual: vec!["*".into()],
            lenient: false,
            veil: None,
        }
    }
}

/// Where a query or aggregation on a field name has to look.
#[derive(Clone, Debug)]
pub enum Target {
    Text(String),
    Keyword(String),
    Version(String),
    Bool(String),
    Long(String),
    Double(String),
    Date(String),
    /// The same down to the nanoseconds, for those who ask for that. Others get a `Date`.
    Nanos(String),
    Ip(String),
    Geo(String),
    /// Shapes: their points, with more in the columns that `shape::parts` and `shape::frame` name.
    Shape(String),
    Vector(String, vector::Kind),
    /// The ends are in columns of their own, `gte` and `lte`.
    Range(String, Span),
    /// Only suggesters look into it.
    Completion(String),
    Weights(String, Weights),
    /// Queries, which only `percolate` looks at.
    Queries(String),
    /// A script computes the values.
    Runtime(Arc<crate::docs::Bound>),
    /// The words of a text as values, which its field allows.
    Words(String, Often),
    /// The name of the index, the same for all documents.
    Index(String),
    Unmapped,
}

impl Target {
    /// The name of a field that is in the documents.
    pub fn field(&self) -> Option<&str> {
        match self {
            Target::Text(p)
            | Target::Keyword(p)
            | Target::Version(p)
            | Target::Words(p, _)
            | Target::Bool(p)
            | Target::Long(p)
            | Target::Double(p)
            | Target::Date(p)
            | Target::Nanos(p)
            | Target::Ip(p)
            | Target::Geo(p)
            | Target::Shape(p)
            | Target::Vector(p, _)
            | Target::Completion(p)
            | Target::Weights(p, _)
            | Target::Queries(p)
            | Target::Range(p, _) => Some(p),
            Target::Runtime(_) | Target::Index(_) | Target::Unmapped => None,
        }
    }
}

/// Free-form fields that are never aggregated on, so a keyword copy would be wasted disk.
fn is_message_like(path: &str) -> bool {
    let last = path.rsplit('.').next().unwrap_or(path);
    matches!(last, "message" | "msg" | "original" | "stack_trace" | "stacktrace" | "body" | "traceback")
}

/// Whether a text is not longer than `ignore_above`, which counts like Java.
pub fn fits(s: &str, most: usize) -> bool {
    s.len() <= most || s.encode_utf16().count() <= most
}

/// The column with what the dates of a field have beyond their milliseconds.
pub fn nanos(path: &str) -> String {
    format!("{path}#nanos")
}

/// The first key that begins with a text.
fn first<'a, V>(m: &'a BTreeMap<String, V>, start: &str) -> Option<&'a String> {
    m.range(start.to_string()..).next().map(|(k, _)| k).filter(|k| k.starts_with(start))
}

/// Takes a path and all that is below it out of a map.
fn cut<V>(m: &mut BTreeMap<String, V>, path: &str) {
    m.remove(path);
    let below = format!("{path}.");
    while let Some(k) = first(m, &below).cloned() {
        m.remove(&k);
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}.{name}")
    }
}

/// The paths of the objects around a field, the innermost first.
pub fn parents(path: &str) -> impl Iterator<Item = &str> {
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
                _ if name == IGNORED || name == ROUTING => return Target::Keyword(name.into()),
                _ if self.open_part(name).is_some() => return Target::Text(name.into()),
                _ if self.join.as_ref().is_some_and(|j| j.is_column(name)) => {
                    return Target::Keyword(name.into())
                }
                _ if parents(name).any(|p| self.fields.get(p) == Some(&FieldType::Flattened)) => {
                    return Target::Keyword(name.into())
                }
                _ => return Target::Unmapped,
            },
        };
        let p = path.to_string();
        match self.fields.get(path) {
            Some(FieldType::Text { keyword: Some(_) }) if sub => Target::Keyword(p),
            Some(FieldType::Keyword { .. } | FieldType::Flattened | FieldType::Join) => Target::Keyword(p),
            _ if sub => Target::Unmapped,
            Some(FieldType::Constant(Some(v))) => Target::Index(v.clone()),
            Some(FieldType::Constant(None)) => Target::Unmapped,
            Some(FieldType::Text { .. }) => Target::Text(p),
            Some(FieldType::Long) => Target::Long(p),
            Some(FieldType::Double) => Target::Double(p),
            Some(FieldType::Boolean) => Target::Bool(p),
            Some(FieldType::Date) => Target::Date(p),
            Some(FieldType::Ip) => Target::Ip(p),
            Some(FieldType::GeoPoint) => Target::Geo(p),
            Some(FieldType::GeoShape) => Target::Shape(p),
            Some(FieldType::Vector(k)) => Target::Vector(p, k.clone()),
            Some(FieldType::Range(s)) => Target::Range(p, *s),
            Some(FieldType::Completion) => Target::Completion(p),
            Some(FieldType::Weights(w)) => Target::Weights(p, *w),
            Some(FieldType::Percolator) => Target::Queries(p),
            Some(FieldType::Version) => Target::Version(p),
            Some(FieldType::Disabled) | None => Target::Unmapped,
        }
    }

    /// The same for those who want to know the nanoseconds of a date, if the index has them.
    pub fn exact(&self, t: Target) -> Target {
        match t {
            Target::Date(p) if self.fine && self.rules(&p).nanos => Target::Nanos(p),
            t => t,
        }
    }

    /// Where the values of a field are, for what needs them document by document.
    pub fn column(&self, name: &str) -> Target {
        match self.resolve(name) {
            Target::Text(p) if self.analyzed => match self.rules(&p).fielddata {
                Some(often) => Target::Words(p, often),
                None => Target::Text(p),
            },
            Target::Unmapped if self.analyzed && self.whole_of(name).is_some() => {
                Target::Text(self.real(name).to_string())
            }
            t => t,
        }
    }

    /// The mapping for somebody who sees only some of the fields. The others are not there: nothing can be asked about
    /// them, and `source` takes them out of the documents.
    pub fn under(self: &Arc<Mapping>, sees: Arc<Sees>) -> Mapping {
        let mut m = Mapping::clone(self);
        // A sub-field has nothing that its parent does not have.
        let seen = |f: &str| {
            let own = match self.fields.get(f) {
                // What is in there can be looked for without its name.
                Some(FieldType::Flattened | FieldType::Weights(_)) => sees.sees_whole(f),
                _ => sees.sees(f),
            };
            own || self.subs.get(f).is_some_and(|p| sees.sees(p) && !sees.denies(f))
        };
        m.fields.retain(|f, _| seen(f));
        for (f, t) in &mut m.fields {
            if let FieldType::Text { keyword } = t {
                *keyword = keyword.take().filter(|_| !sees.denies(&format!("{f}.keyword")));
            }
        }
        let there = |f: &str| m.fields.contains_key(f);
        m.runtime.retain(|f, _| sees.sees(f));
        m.computed.retain(|f| m.runtime.contains_key(f));
        // Another name for something that is hidden would show it.
        m.aliases.retain(|a, f| sees.sees(a) && there(f));
        m.subs.retain(|f, p| there(f) && there(p));
        m.also.retain(|f, l| {
            l.retain(|to| there(to));
            there(f) && !l.is_empty()
        });
        m.join = m.join.take().filter(|j| there(&j.field));
        // Some rules are about the keyword in a text.
        m.rules.retain(|f, _| there(f) || f.strip_suffix(".keyword").is_some_and(there));
        m.defs.retain(|f, _| there(f));
        for (f, def) in &mut m.defs {
            if let Some(l) = def.get_mut("fields").and_then(Value::as_object_mut) {
                l.retain(|k, _| there(&format!("{f}.{k}")) || !sees.denies(&format!("{f}.{k}")));
            }
            if let Some(l) = def.get_mut("copy_to").and_then(Value::as_array_mut) {
                l.retain(|to| to.as_str().is_some_and(there));
            }
            if let Some(d) = def.as_object_mut() {
                let empty = |v: &Value| v.as_object().is_some_and(|o| o.is_empty()) || v == &json!([]);
                d.retain(|k, v| !(matches!(k.as_str(), "fields" | "copy_to") && empty(v)));
            }
        }
        let shown: std::collections::BTreeSet<&str> = m
            .fields
            .keys()
            .chain(m.aliases.keys())
            .chain(m.runtime.keys())
            .flat_map(|f| parents(f))
            .collect();
        m.objects.retain(|o, _| shown.contains(o.as_str()) || sees.sees(o));
        m.veil = Some(Arc::new(Veil { sees, whole: self.clone() }));
        m
    }

    /// Whether the same is hidden in both.
    pub fn hides_like(&self, other: &Mapping) -> bool {
        self.veil.as_ref().map(|v| &v.sees) == other.veil.as_ref().map(|v| &v.sees)
    }

    /// The `nested` fields whose objects somebody does not see.
    pub fn hidden_objects(&self) -> Vec<String> {
        let all = self.veil.iter().flat_map(|v| v.whole.nested_paths());
        all.filter(|p| !self.is_nested(p)).collect()
    }

    /// Without any fields, for those who only need the documents. It hides the same.
    pub fn emptied(&self) -> Mapping {
        Mapping { veil: self.veil.clone(), ..Mapping::default() }
    }

    /// What may be shown of the source of a document.
    pub fn source_seen(&self, text: String) -> String {
        match &self.veil {
            Some(v) => v.sees.source(&text, &|f| v.whole.fields.contains_key(f)),
            None => text,
        }
    }

    /// The same, if it was read already.
    pub fn value_seen(&self, v: Value) -> Value {
        match &self.veil {
            Some(_) => serde_json::from_str(&self.source_seen(v.to_string())).unwrap_or_default(),
            None => v,
        }
    }

    /// Whether a script in the definition of a field gives it its values.
    pub fn is_computed(&self, name: &str) -> bool {
        self.computed.contains(name)
    }

    /// Forgets the fields that are not among those of the documents.
    pub fn only_own_runtime(&mut self) {
        self.runtime.retain(|k, _| self.computed.contains(k));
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

    /// How many objects of `nested` fields a field is in that the other one is not in.
    fn levels(&self, path: &str, other: &str) -> usize {
        let within = |p: &str| other.strip_prefix(p).is_some_and(|rest| rest.starts_with('.'));
        parents(path).filter(|p| self.is_nested(p) && !within(p)).count()
    }

    /// Whether the values of a `nested` field are in the parent too, and in the root if they are not there
    /// anyway.
    fn included(&self, path: &str) -> (bool, bool) {
        let Some(o) = self.objects.get(path) else { return (false, false) };
        (o.in_parent, o.in_root && !(o.in_parent && self.parent_in_root(path)))
    }

    /// Whether what is in the document around a `nested` field is in the root.
    fn parent_in_root(&self, path: &str) -> bool {
        let of =
            |p: &str| self.objects.get(p).is_some_and(|o| o.in_root || o.in_parent && self.parent_in_root(p));
        parents(path).find(|p| self.is_nested(p)).is_none_or(of)
    }

    /// Why the value of a field cannot be copied to another one.
    fn no_copy(&self, path: &str, to: &str) -> Option<String> {
        if self.subs.contains_key(to) {
            return Some(format!("[copy_to] may not be used to copy to a multi-field: [{to}]"));
        }
        if self.is_object(to) {
            return Some(format!("Cannot copy to field [{to}] since it is mapped as an object"));
        }
        let of = |p: &str| self.nested_around(p).pop();
        let target = of(to).filter(|p| !path.strip_prefix(&**p).is_some_and(|rest| rest.starts_with('.')))?;
        Some(format!(
            "Illegal combination of [copy_to] and [nested] mappings: [copy_to] may only copy data to the current \
             nested document or any of its parents, however one [copy_to] directive is trying to copy data from \
             nested object [{}] to [{target}]",
            of(path).unwrap_or("null".into())
        ))
    }

    /// The fields to which others are copied, as pairs.
    fn copied(&self) -> impl Iterator<Item = (&str, &str)> {
        self.also.keys().flat_map(|path| {
            let l = self.defs.get(path).and_then(|d| d["copy_to"].as_array());
            l.into_iter().flatten().filter_map(|to| Some((path.as_str(), to.as_str()?)))
        })
    }

    /// Whether the path is an object rather than a field.
    pub fn is_object(&self, path: &str) -> bool {
        self.objects.contains_key(path)
            || !self.fields.contains_key(path) && first(&self.fields, &format!("{path}.")).is_some()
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
            Some(FieldType::Keyword { ignore_above }) if *ignore_above >= 8191 => {
                let r = self.rules(f);
                let whole = !r.lowercase && r.null.is_none() && (r.index || r.columns);
                whole.then_some((f.as_str(), *ignore_above))
            }
            _ => None,
        })
    }

    /// Whether all there is about a field is in the documents.
    pub fn is_unread(&self, path: &str) -> bool {
        let r = self.rules(path);
        !r.index && (!r.columns || matches!(self.fields.get(path), Some(FieldType::Text { .. })))
    }

    /// The mapping of one field, for whoever looks at its values later.
    pub fn alone(&self, path: &str) -> Mapping {
        // A keyword inside a text is part of that.
        fn one<T: Clone>(m: &BTreeMap<String, T>, path: &str) -> BTreeMap<String, T> {
            let l = [Some(path), path.strip_suffix(".keyword")].into_iter().flatten();
            l.filter_map(|p| m.get_key_value(p)).map(|(k, v)| (k.clone(), v.clone())).collect()
        }
        Mapping {
            fields: one(&self.fields, path),
            defs: one(&self.defs, path),
            rules: one(&self.rules, path),
            modern: self.modern,
            analyzed: self.analyzed,
            versions: self.versions,
            routed: self.routed,
            fine: self.fine,
            analysis: self.analysis.clone(),
            coerce: self.coerce,
            reject_malformed: self.reject_malformed,
            ..Default::default()
        }
    }

    /// Every field with its type, whether it can be searched, and whether it can be sorted on.
    pub fn list(&self) -> Vec<(String, String, bool, bool)> {
        let mut out = Vec::new();
        let mut add = |f: &str, own: &str| {
            let (t, r) = (self.fields.get(own), self.rules(own));
            let ty = self.type_name(own);
            let able = match t {
                Some(FieldType::Disabled) => (false, ty == "binary" && r.columns),
                Some(FieldType::Vector(_)) => (self.defs.get(own).is_none_or(|d| d["index"] != false), false),
                Some(FieldType::Completion | FieldType::Weights(_)) => (r.index, false),
                Some(FieldType::Percolator) => (true, false),
                Some(FieldType::Text { .. }) => (r.index, matches!(self.column(f), Target::Words(..))),
                Some(FieldType::Range(_) | FieldType::Flattened) => (r.index, r.columns),
                _ if ty == "unsigned_long" => (r.index, r.columns),
                // Columns can be searched as well, if slowly.
                _ => (r.index || r.columns, r.columns),
            };
            if ty == "object" {
                return;
            }
            out.push((f.to_string(), ty.to_string(), able.0, able.1));
            if ty == "search_as_you_type" {
                let parts = r.words.iter().flat_map(|w| &w.parts);
                let kind = |p: &str| if p == STARTS { "prefix" } else { ty }.to_string();
                out.extend(parts.map(|p| (format!("{f}.{}", p.0), kind(&p.0), able.0, false)));
            }
            if let Some(FieldType::Text { keyword: Some(_) }) = t {
                let r = self.keyword_rules(own);
                out.push((format!("{f}.keyword"), "keyword".into(), r.index || r.columns, r.columns));
            }
        };
        self.fields.keys().for_each(|f| add(f, f));
        self.aliases.iter().for_each(|(a, f)| add(a, f));
        out.extend(self.join.iter().flat_map(|j| j.columns()).map(|c| (c, "parent".into(), true, true)));
        // Only objects with something in them are known.
        let mut objects: std::collections::BTreeSet<&str> = Default::default();
        for f in self.fields.keys().filter(|f| !self.subs.contains_key(*f)) {
            objects.extend(parents(f));
        }
        self.aliases.keys().chain(self.runtime.keys()).for_each(|f| objects.extend(parents(f)));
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
        let ids = || self.join.as_ref().filter(|j| j.is_column(path)).map(|_| "parent");
        def.or_else(|| self.fields.get(path).map(FieldType::es_name)).or_else(ids).unwrap_or("object")
    }

    /// Merges an Elasticsearch `mappings` object. Changing the type of a field is an error.
    pub fn merge_json(&mut self, m: &Value) -> Result<()> {
        self.merge(m, From::Change)
    }

    /// The mapping of a request that creates an index, after those of the templates.
    pub fn merge_new(&mut self, m: &Value) -> Result<()> {
        self.merge(m, From::Request)
    }

    /// What `to_json` gave.
    pub fn merge_own(&mut self, m: &Value) -> Result<()> {
        self.merge(m, From::Own)
    }

    /// Whether values have to be what Elasticsearch takes. Older indices only refuse what they always
    /// did.
    fn strict(&self) -> bool {
        self.modern && self.reject_malformed
    }

    /// The same for an index that is there already: a field that makes no sense is left out, since
    /// all others would be lost with it.
    pub fn merge_saved(&mut self, m: &Value) -> Result<()> {
        let Err(e) = self.merge_own(m) else { return Ok(()) };
        eprintln!("error: index {}: a part of the mapping cannot be used: {e:#}", self.index);
        let Err(e) = self.merge_lenient(m) else { return Ok(()) };
        // Without its index nobody could start at all, so each field has to stand for itself.
        let mut rest = m.clone();
        let Some(l) = rest.as_object_mut().and_then(|o| o.shift_remove("properties")) else { return Err(e) };
        self.merge_lenient(&rest)?;
        for (name, def) in l.as_object().into_iter().flatten() {
            let one = json!({"properties": {name: def}});
            if let Err(e) = self.merge_own(&one).or_else(|_| self.merge_lenient(&one)) {
                eprintln!("error: index {}: the field [{name}] cannot be used: {e:#}", self.index);
            }
        }
        Ok(())
    }

    /// Like `merge_json`, but fields of unsupported types are left to dynamic mapping. Used for
    /// index templates: the ones shipped with Beats use every type Elasticsearch has.
    pub fn merge_lenient(&mut self, m: &Value) -> Result<()> {
        self.merge(m, From::Template)
    }

    fn merge(&mut self, m: &Value, from: From) -> Result<()> {
        let lenient = from == From::Template;
        let mut next = self.clone();
        if let Some(d) = m.get("dynamic") {
            if self.modern && matches!(from, From::Request | From::Change) {
                Dynamic::check(d)?;
            }
            next.dynamic = Dynamic::from_json(d);
        }
        if let Some(p) = m.get("properties").and_then(Value::as_object) {
            next.merge_props(None, p, from)?;
        } else if m.get("properties").is_some_and(|p| !p.is_null() && *p != json!([]))
            && matches!(from, From::Request | From::Change)
            && crate::entry::level() >= 9
        {
            bail!("properties must be a map type");
        }
        if let Some(t) = m.get("dynamic_templates") {
            if self.modern && matches!(from, From::Request | From::Change) {
                next.check_templates(t)?;
            }
            next.templates = t.clone();
        }
        if self.modern {
            for (k, v) in m.as_object().into_iter().flatten() {
                next.option(k, v, from)?;
            }
        }
        if let Some(t) = m.get("_meta") {
            next.meta = Some(t.clone());
        }
        for (name, def) in m.get("runtime").and_then(Value::as_object).into_iter().flatten() {
            if next.computed.contains(name) {
                if !lenient {
                    bail!(
                        "the field [{name}] has a [script] in the mapping, and cannot be a runtime field too"
                    );
                }
            } else if def.is_null() {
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
        if self.modern && matches!(from, From::Request | From::Change) {
            for (a, to) in next.aliases.iter().filter(|a| self.aliases.get(a.0) != Some(a.1)) {
                if !next.fields.contains_key(to) && !next.fields.contains_key(to.trim_end_matches(".keyword"))
                {
                    let m = format!("Invalid [path] value [{to}] for field alias [{a}]: an alias must refer to an existing field in the mappings.");
                    return Err(EsError::bad("mapper_parsing_exception", m).into());
                }
            }
            for (path, to) in next.copied() {
                // One that was let through by an older version stays.
                if let Some(why) = next
                    .no_copy(path, to)
                    .filter(|_| self.no_copy(path, to).is_none() || !self.copied().any(|c| c == (path, to)))
                {
                    return Err(EsError::bad("illegal_argument_exception", why).into());
                }
            }
            next.check_contexts()?;
            if next.count() > next.max_fields.max(self.count()) {
                let m = format!("Limit of total fields [{}] has been exceeded", next.max_fields);
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        *self = next;
        Ok(())
    }

    /// How many fields there are, as the limit counts them.
    fn count(&self) -> usize {
        self.fields.len() + self.aliases.len() + self.runtime.len() - self.computed.len()
    }

    /// The parts of a mapping that are about the whole index.
    fn option(&mut self, name: &str, v: &Value, from: From) -> Result<()> {
        let strict = matches!(from, From::Request | From::Change);
        let flag = |v: &Value| match fields::is_true(v) {
            None if strict => bail!("Could not convert [{name}] to boolean: [{}]", text(v)),
            b => Ok(b),
        };
        let known = |keys: &[&str]| {
            let o = v.as_object();
            match o.and_then(|o| o.keys().find(|k| !keys.contains(&k.as_str()))) {
                Some(k) if strict => bail!("unknown parameter [{k}] on metadata field [{name}]"),
                _ if o.is_none() && strict => bail!("[{name}] config must be an object"),
                _ => Ok(()),
            }
        };
        match name {
            "dynamic" | "properties" | "dynamic_templates" | "_meta" | "runtime" => return Ok(()),
            "date_detection" | "numeric_detection" | "subobjects" => {
                if flag(v)?.is_none() {
                    return Ok(());
                }
            }
            "dynamic_date_formats" => {
                let l = match v {
                    Value::Array(a) => a.iter().map(text).collect(),
                    v => vec![text(v)],
                };
                match l.iter().map(|f| DateFormat::parse(f)).collect::<Result<Vec<_>, _>>() {
                    Ok(l) => self.date_formats = Some(l),
                    Err(e) if strict => bail!("{e}"),
                    Err(_) => return Ok(()),
                }
            }
            "_source" => {
                known(&["enabled", "includes", "excludes", "mode"])?;
                if from == From::Change && self.rest.get(name).unwrap_or(&json!({})) != v {
                    bail!("Mapper for [_source] conflicts with existing mapper: it cannot be changed");
                }
                let list = |k: &str| match v.get(k) {
                    Some(Value::Array(a)) => a.iter().map(text).collect::<Vec<_>>(),
                    Some(Value::String(s)) => vec![s.clone()],
                    _ => vec![],
                };
                let off = v.get("enabled").and_then(fields::is_true) == Some(false)
                    || v.get("mode").is_some_and(|m| m == "disabled");
                let (includes, excludes) = (list("includes"), list("excludes"));
                self.source = match off {
                    true => Some(SourceFilter::None),
                    false if includes.is_empty() && excludes.is_empty() => None,
                    false => Some(SourceFilter::Some { includes, excludes }),
                };
            }
            "_routing" => {
                known(&["required"])?;
                // Older versions let it change, and what they wrote into the log has to do the same again.
                if strict && entry::level() >= 9 {
                    let needed = |v: Option<&Value>| match v.and_then(|v| v.get("required")) {
                        None => Ok(false),
                        Some(r) => fields::is_true(r).ok_or_else(|| {
                            anyhow!(
                                "Failed to parse value [{}] as only [true] or [false] are allowed.",
                                text(r)
                            )
                        }),
                    };
                    let (old, new) = (self.needs_routing(), needed(Some(v))?);
                    if from == From::Change && old != new {
                        bail!(
                            "Mapper for [_routing] conflicts with existing mapper:\n\tCannot update parameter \
                             [required] from [{old}] to [{new}]"
                        );
                    }
                }
            }
            "_data_stream_timestamp" | "_field_names" => known(&["enabled"])?,
            _ if strict => {
                bail!("Root mapping definition has unsupported parameters:  [{name} : {}]", text(v))
            }
            _ => return Ok(()),
        }
        self.rest.insert(name.into(), v.clone());
        Ok(())
    }

    /// An option of the whole index that is on or off.
    fn on(&self, name: &str) -> Option<bool> {
        self.rest.get(name).and_then(fields::is_true)
    }

    /// Whether documents have to come with a `routing`.
    pub fn needs_routing(&self) -> bool {
        self.rest.get("_routing").and_then(|r| fields::is_true(r.get("required")?)) == Some(true)
    }

    /// Whether the fields that suggestions take their places from have places.
    fn check_contexts(&self) -> Result<()> {
        for (f, t) in &self.fields {
            let Some(c) = &self.rules(f).complete else { continue };
            if *t != FieldType::Completion {
                continue;
            }
            for x in c.contexts.iter().filter(|x| x.geo.is_some()) {
                let Some(p) = &x.path else { continue };
                let (ty, name) = (self.type_name(self.real(p)), &x.name);
                let m = match self.fields.contains_key(self.real(p)) {
                    true if ty == "geo_point" => continue,
                    true => format!("field [{p}] referenced in context [{name}] must be mapped to geo_point, found [{ty}]"),
                    false => format!("field [{p}] referenced in context [{name}] is not defined in the mapping"),
                };
                return Err(EsError::bad("parse_exception", m).into());
            }
        }
        Ok(())
    }

    fn check_templates(&self, t: &Value) -> Result<()> {
        let Some(l) = t.as_array() else {
            bail!("Dynamic template syntax error. An array of named objects is expected.")
        };
        for t in l {
            let Some((name, t)) = t.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next()) else {
                bail!("A dynamic template must be defined with a name");
            };
            let Some(t) = t.as_object() else { bail!("Dynamic template [{name}] has to be an object") };
            const KNOWN: [&str; 9] = [
                "match",
                "path_match",
                "unmatch",
                "path_unmatch",
                "match_mapping_type",
                "unmatch_mapping_type",
                "match_pattern",
                "mapping",
                "runtime",
            ];
            if let Some(k) = t.keys().find(|k| !KNOWN.contains(&k.as_str())) {
                bail!("Illegal dynamic template parameter: [{k}]");
            }
            const TYPES: [&str; 8] = ["*", "object", "string", "long", "double", "boolean", "date", "binary"];
            for k in ["match_mapping_type", "unmatch_mapping_type"] {
                for ty in list_of(t.get(k)) {
                    if !TYPES.contains(&ty) {
                        bail!("No field type matched on [{ty}], possible values are [object, string, long, double, boolean, date, binary]");
                    }
                }
            }
            if t.get("match_pattern").is_some_and(|p| p == "regex") {
                for p in ["match", "unmatch"].iter().flat_map(|k| list_of(t.get(*k))) {
                    if let Err(e) = regex::Regex::new(&format!("^(?:{p})$")) {
                        bail!("Pattern [{p}] of type [regex] is invalid. Cannot create dynamic template [{name}].: {e}");
                    }
                }
            }
            let Some(def) = t.get("mapping").or_else(|| t.get("runtime")) else {
                bail!("template [{name}] must have either mapping or runtime set");
            };
            let def = filled(def, "f", "string", "text");
            let Some(o) = def.as_object() else {
                bail!("[mapping] of template [{name}] has to be an object")
            };
            let ty = o.get("type").and_then(Value::as_str);
            let r = match ty {
                Some("object" | "nested" | "alias") | None => Ok(()),
                Some(_) if t.contains_key("runtime") => Runtime::new("f", &def).map(|_| ()),
                Some(_) => type_for(o, From::Change).and_then(|_| fields::check("f", o)),
            };
            if let Err(e) = r {
                bail!("dynamic template [{name}] has invalid content: {e}");
            }
        }
        Ok(())
    }

    /// `within` is the path of the object that has them, or nothing if that is the whole document.
    fn merge_props(&mut self, within: Option<&str>, props: &Map<String, Value>, from: From) -> Result<()> {
        let lenient = from == From::Template;
        let strict = self.modern && matches!(from, From::Request | From::Change);
        for (name, def) in props {
            let path = match within {
                // An object can have a name without a letter, and is not the whole document then.
                Some(o) if from == From::Own => format!("{o}.{name}"),
                o => join(o.unwrap_or_default(), name),
            };
            let Some(def) = def.as_object() else { bail!("Expected map for property [{path}]") };
            let ty = def.get("type").and_then(Value::as_str);
            let nested = ty == Some("nested");
            if strict {
                if name.is_empty() || name.split('.').any(str::is_empty) {
                    bail!("field name cannot contain only whitespace or be empty: [{path}]");
                }
                if OWN.contains(&&*path) && entry::level() >= 9 {
                    bail!("Field [{path}] is defined more than once");
                }
                self.check_property(&path, def)?;
            }
            // Documents may use a path in both ways, and so it is written down like that.
            let off = ty == Some("object") && def.get("enabled") == Some(&json!(false));
            let both = def.contains_key("properties")
                && (!matches!(ty, None | Some("object" | "nested")) || off && from == From::Own);
            let object = nested
                || def.contains_key("properties")
                || matches!(ty, None | Some("object")) && def.get("enabled") != Some(&json!(false));
            if object {
                if self.fields.contains_key(&path) && !both {
                    if !lenient && from != From::Request {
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
                let flag = |k: &str| def.get(k).and_then(fields::is_true) == Some(true);
                let o = Object {
                    dynamic: def.get("dynamic").map(Dynamic::from_json).or(was.dynamic),
                    nested: nested || was.nested,
                    in_parent: flag("include_in_parent") || was.in_parent,
                    in_root: flag("include_in_root") || was.in_root,
                    subobjects: def.get("subobjects").and_then(fields::is_true).or(was.subobjects),
                };
                // One without fields is only known by being here.
                if o != Object::default() || self.modern && ty == Some("object") {
                    self.objects.insert(path.clone(), o);
                }
                if let Some(sub) = def.get("properties").and_then(Value::as_object) {
                    self.merge_props(Some(&path), sub, from)?;
                }
                if both && ty == Some("alias") {
                    if let Some(to) = def.get("path").and_then(Value::as_str) {
                        self.aliases.insert(path, to.to_string());
                    }
                } else if both {
                    let mut own = def.clone();
                    own.shift_remove("properties");
                    match type_for(&own, from) {
                        Ok(t) => self.define(path, t, &own, from)?,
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
                && first(&self.fields, &format!("{path}.")).is_some()
                && !self.also.contains_key(&path)
            {
                if !lenient && from != From::Request {
                    bail!("can't merge a non object mapping [{path}] with an object mapping");
                }
                self.forget(&path);
            }
            match type_for(def, from) {
                Ok(t) => {
                    if self.modern && matches!(from, From::Request | From::Template) {
                        self.forget(&path);
                    }
                    self.define(path, t, def, from)?
                }
                Err(_) if lenient => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Whether Elasticsearch would take the definition of a property.
    fn check_property(&self, path: &str, def: &Map<String, Value>) -> Result<()> {
        let ty = match def.get("type") {
            Some(Value::String(t)) => t.as_str(),
            Some(_) => bail!("[type] of field [{path}] has to be the name of a type"),
            None if def.contains_key("properties") || def.len() == 1 && def.contains_key("enabled") => {
                "object"
            }
            None => bail!("No type specified for field [{path}]"),
        };
        let known: &[&str] = match ty {
            "object" => &["dynamic", "enabled", "properties", "subobjects"],
            "nested" => &["dynamic", "enabled", "properties", "include_in_parent", "include_in_root"],
            "alias" => &["path"],
            // `to_json` shows a path that documents use in both ways like this.
            _ if def.contains_key("properties") && !self.strict() => {
                let mut own = def.clone();
                own.shift_remove("properties");
                return self.check_field(path, &own);
            }
            _ => return self.check_field(path, def),
        };
        for (k, v) in def.iter().filter(|(k, _)| *k != "type" && *k != "synthetic_source_keep") {
            if !known.contains(&k.as_str()) {
                bail!("Mapping definition for [{path}] has unsupported parameters:  [{k} : {}]", text(v));
            }
            match k.as_str() {
                "dynamic" => Dynamic::check(v)?,
                "properties" if !v.is_object() => bail!("Expected map for [properties] of [{path}]"),
                "enabled" | "subobjects" | "include_in_parent" | "include_in_root"
                    if fields::is_true(v).is_none() =>
                {
                    bail!("Failed to parse value [{}] as only [true] or [false] are allowed.", text(v))
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Fails if fields of a template name analyzers that are not there, which `merge_lenient` passes over.
    pub fn check_analyzers(&self, m: &Value) -> Result<()> {
        fn fields(m: &Mapping, around: &str, list: Option<&Value>) -> Result<()> {
            for (k, def) in list.and_then(Value::as_object).into_iter().flatten() {
                let (path, Some(o)) = (format!("{around}{k}"), def.as_object()) else { continue };
                if o.get("type").is_some_and(|t| t == "text" || t == "keyword" || t == "search_as_you_type") {
                    m.analysis.check(&path, o)?;
                }
                fields(m, &format!("{path}."), o.get("properties"))?;
                fields(m, &format!("{path}."), o.get("fields"))?;
            }
            Ok(())
        }
        if self.analyzed {
            fields(self, "", m.get("properties"))
        } else {
            Ok(())
        }
    }

    fn check_field(&self, path: &str, def: &Map<String, Value>) -> Result<()> {
        fields::check(path, def)?;
        if self.analyzed {
            self.analysis.check(path, def)
        } else {
            Ok(())
        }
    }

    /// What the texts of a field go through.
    pub fn text_field(&self, path: &str) -> &Arc<TextField> {
        let usual = self.analysis.plain_field();
        if self.rules.is_empty() {
            return usual;
        }
        self.rules(path).words.as_ref().or_else(|| self.part(path)).unwrap_or(usual)
    }

    /// A sub-field that is made of the texts of a field, like `_2gram`.
    fn part(&self, path: &str) -> Option<&Arc<TextField>> {
        let (field, name) = path.rsplit_once("._").map(|(f, n)| (f, &path[path.len() - n.len() - 1..]))?;
        let parts = &self.rules.get(field)?.words.as_ref()?.parts;
        parts.iter().find(|p| p.0 == name).map(|p| &p.1)
    }

    /// Those that can be searched under their own name.
    fn open_part(&self, path: &str) -> Option<&Arc<TextField>> {
        let field = path.rsplit_once('.')?.0;
        self.part(path).filter(|_| self.type_name(field) == "search_as_you_type")
    }

    /// The field that a part with a name belongs to.
    pub fn whole_of(&self, path: &str) -> Option<&str> {
        let name = self.real(path);
        if self.fields.contains_key(name) || self.open_part(name).is_none() {
            return None;
        }
        // Its name leads into this text or into the one of an alias.
        let (f, _) = name.rsplit_once('.')?;
        self.fields.get_key_value(f).map(|(f, _)| f.as_str())
    }

    /// The same, if the lengths of the part are kept.
    pub fn measured(&self, path: &str) -> Option<&str> {
        self.whole_of(path).filter(|_| self.open_part(self.real(path)).is_some_and(|p| p.norms))
    }

    /// The texts of a document by their fields. `size` is about how long they are.
    pub fn texts(&self, l: Vec<(String, OwnedValue)>, size: usize) -> Texts {
        fn put(v: &OwnedValue, out: &mut Texts) {
            match v {
                OwnedValue::Str(s) => out.push(s),
                OwnedValue::Array(l) => l.iter().for_each(|v| put(v, out)),
                _ => {}
            }
        }
        // Values of objects in a list come one after the other, but all count as one text. A few are found faster
        // by looking at all of them.
        let mut places: HashMap<&str, Vec<usize>> = HashMap::new();
        if l.len() > 32 {
            l.iter().enumerate().for_each(|(i, (p, _))| places.entry(p).or_default().push(i));
        }
        let mut out = Texts::with_room(l.len(), size);
        for (i, (path, v)) in l.iter().enumerate() {
            if places.is_empty() {
                if l[..i].iter().any(|o| o.0 == *path) {
                    continue;
                }
                out.start(path, self.text_field(path));
                put(v, &mut out);
                l[i + 1..].iter().filter(|o| o.0 == *path).for_each(|o| put(&o.1, &mut out));
            } else if let Some(all) = places.get(&**path).filter(|l| l[0] == i) {
                out.start(path, self.text_field(path));
                all.iter().for_each(|i| put(&l[*i].1, &mut out));
            }
        }
        out
    }

    /// The analyzer that shows what becomes of a text in a field, or why there is none.
    pub fn analyzer_of(&self, path: &str) -> Result<Arc<Analyzer>, String> {
        let name = self.real(path);
        let keyword = |r: &Rules| {
            let own = r.normalizer.as_ref().map(|n| Arc::new(n.analyzer()));
            own.unwrap_or_else(|| self.analysis.analyzer("keyword").expect("it is always there"))
        };
        // The places between the values of a list are a matter of the field.
        let spaced = |f: &Arc<TextField>| Arc::new(f.index.spaced(f.gap));
        let parent = name.strip_suffix(".keyword").and_then(|p| self.fields.get(p));
        match (self.fields.get(name), parent) {
            (Some(FieldType::Text { .. }), _) => Ok(spaced(self.text_field(name))),
            (Some(FieldType::Keyword { .. }), _) if self.type_name(name) == "keyword" => {
                Ok(keyword(self.rules(name)))
            }
            (None, Some(FieldType::Text { keyword: Some(_) })) => Ok(keyword(self.rules(name))),
            (None, _) => Ok(self.open_part(name).map_or_else(|| self.analysis.usual().clone(), spaced)),
            _ => Err(format!(
                "Can't process field [{path}], Analysis requests are only supported on tokenized fields"
            )),
        }
    }

    /// The type of a field in this index.
    fn read_type(&self, def: &Map<String, Value>) -> Result<FieldType> {
        Ok(match FieldType::from_json(def)? {
            // Older versions kept the value in every document.
            FieldType::Constant(_) if !self.modern => FieldType::Keyword { ignore_above: 8191 },
            FieldType::Version if !self.versions => FieldType::Keyword { ignore_above: 8191 },
            FieldType::Completion if !self.analyzed => {
                bail!("No handler for type [completion] in an index that was made by a version before 0.10")
            }
            FieldType::Weights(w) if !self.analyzed => bail!(
                "No handler for type [{}] in an index that was made by a version before 0.10",
                w.es_name()
            ),
            // Children may be in another part of the index than their parents.
            FieldType::Join if !self.routed => {
                bail!("No handler for type [join] in an index that was made by a version before 0.17")
            }
            FieldType::Percolator if !self.analyzed => {
                bail!("No handler for type [percolator] in an index that was made by a version before 0.10")
            }
            FieldType::GeoShape if !self.analyzed => {
                bail!("No handler for type [geo_shape] in an index that was made by a version before 0.10")
            }
            t => t,
        })
    }

    /// What the parameters of a field say about its values.
    pub fn rules(&self, path: &str) -> &Rules {
        self.fields
            .get(path)
            .map_or_else(|| self.rules.get(path).map_or(Rules::plain(), |r| r), |t| self.rules_of(path, t))
    }

    /// The same for a field whose type is known.
    fn rules_of(&self, path: &str, ty: &FieldType) -> &Rules {
        if !self.rules.is_empty() {
            if let Some(r) = self.rules.get(path) {
                return r;
            }
        }
        match ty {
            FieldType::Long | FieldType::Range(Span::Long) if self.modern => Rules::long(),
            FieldType::Double | FieldType::Range(Span::Double) if self.modern => Rules::double(),
            _ => Rules::plain(),
        }
    }

    /// The same for what is stored as keywords under a path, which may be those of a text.
    pub fn keyword_rules(&self, path: &str) -> &Rules {
        if self.rules.is_empty() {
            return Rules::plain();
        }
        match self.fields.get(path) {
            Some(FieldType::Text { .. }) => self.rules(&format!("{path}.keyword")),
            _ => self.rules(path),
        }
    }

    fn set_rules(&mut self, path: &str, def: &Map<String, Value>) {
        let r = match (self.analyzed, self.modern) {
            (true, _) => Some(Rules::analyzed(def, &self.analysis)),
            (_, true) => Some(Rules::new(def)),
            _ => Rules::old(def),
        };
        match r.filter(|r| !r.is_plain()) {
            Some(r) => self.rules.insert(path.into(), Arc::new(r)),
            None => self.rules.remove(path),
        };
    }

    /// Of two templates that see a field differently, the later one is right.
    fn forget(&mut self, path: &str) {
        if !self.computed.is_empty() {
            let pre = format!("{path}.");
            let gone = |p: &String| p == path || p.starts_with(&pre);
            self.runtime.retain(|p, _| !(gone(p) && self.computed.contains(p)));
            self.computed.retain(|p| !gone(p));
        }
        cut(&mut self.fields, path);
        cut(&mut self.defs, path);
        cut(&mut self.rules, path);
        cut(&mut self.objects, path);
        cut(&mut self.aliases, path);
        cut(&mut self.also, path);
        cut(&mut self.subs, path);
        if self.join.as_ref().is_some_and(|j| j.field == path) {
            self.join = None;
        }
    }

    fn define(&mut self, path: String, ty: FieldType, def: &Map<String, Value>, from: From) -> Result<()> {
        let lenient = from == From::Template;
        let own = matches!(
            ty,
            FieldType::Constant(_)
                | FieldType::Completion
                | FieldType::Version
                | FieldType::Weights(_)
                | FieldType::Join
                | FieldType::Percolator
                | FieldType::GeoShape
        );
        let ty = if own { self.read_type(def)? } else { ty };
        let mut def = def.clone();
        if self.modern {
            let ty = def.get("type").and_then(Value::as_str).unwrap_or("object").to_string();
            fields::tidy(&ty, &mut def);
            if from != From::Own {
                chosen(&mut def);
                let subs = def.get_mut("fields").and_then(Value::as_object_mut).into_iter();
                subs.flat_map(Map::values_mut).filter_map(Value::as_object_mut).for_each(chosen);
            }
        }
        let relations = if ty == FieldType::Join { Some(Relations::read(&path, &def)?) } else { None };
        if let (Some(new), Some(old)) = (&relations, &self.join) {
            if old.field != path {
                let mut l = [&old.field, &path];
                l.sort();
                let m = format!(
                    "Only one [parent-join] field can be defined per index, got [{}, {}]",
                    l[0], l[1]
                );
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
            old.change(new)?;
        }
        if let Some(old) = self.fields.get(&path) {
            let new = def.get("type").and_then(Value::as_str).unwrap_or("object");
            // What a dynamic field turned out to hold may be wider than what was asked for.
            let widened = *old == FieldType::Double
                && ty == FieldType::Long
                && (!self.modern || new == "long" && !self.defs.contains_key(&path));
            let other = old.es_name() != ty.es_name()
                || self.modern && from == From::Change && self.type_name(&path) != new;
            if other && !widened {
                bail!("mapper [{path}] cannot be changed from type [{}] to [{new}]", self.type_name(&path));
            }
            if let (FieldType::Vector(a), FieldType::Vector(b)) = (old, &ty) {
                if a.dims != 0 && a != b {
                    bail!("mapper [{path}] cannot change its dims, similarity or index options");
                }
            }
            if let (FieldType::Constant(Some(a)), FieldType::Constant(b)) = (old, &ty) {
                if b.as_ref().is_some_and(|b| a != b) {
                    bail!("Cannot update parameter [value] of mapper [{path}] from [{a}]");
                }
                def.insert("value".into(), json!(a));
            }
            if widened {
                return Ok(());
            }
            if self.modern && from == From::Change {
                let was = self.definition(&path);
                fields::change(&path, was.as_object().unwrap_or(&Map::new()), &mut def)?;
            }
        }
        let ty = if matches!(ty, FieldType::Constant(_)) { self.read_type(&def)? } else { ty };
        let ty = match ty {
            FieldType::Text { .. } => FieldType::from_json(&def)?,
            t => t,
        };
        let mut also = Vec::new();
        for (sub, d) in def.get("fields").and_then(Value::as_object).into_iter().flatten() {
            let Some(d) = d.as_object() else { bail!("Expected map for sub-field [{sub}] of [{path}]") };
            if sub == "keyword" && matches!(ty, FieldType::Text { keyword: Some(_) }) {
                self.set_rules(&join(&path, sub), d);
                continue;
            }
            match type_for(d, from) {
                Ok(t) => {
                    let name = join(&path, sub);
                    self.define(name.clone(), t, d, from)?;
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
        match def.get_mut("copy_to") {
            Some(c) if c.is_string() => *c = json!([c.take()]),
            Some(Value::Array(a)) if a.is_empty() && self.modern => drop(def.shift_remove("copy_to")),
            _ => {}
        }
        if also.is_empty() {
            self.also.remove(&path);
        } else {
            self.also.insert(path.clone(), also);
        }
        self.set_rules(&path, &def);
        if let Some(r) = relations {
            self.join = Some(Arc::new(r));
        }
        if self.computed.remove(&path) {
            self.runtime.remove(&path);
        }
        if self.modern && def.contains_key("script") {
            match Runtime::of_mapping(&path, &def) {
                Ok(r) => {
                    def.insert("script".into(), r.def["script"].clone());
                    self.runtime.insert(path.clone(), Arc::new(r));
                    self.computed.insert(path.clone());
                }
                Err(_) if lenient => {}
                Err(e) => return Err(e),
            }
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
        let runtime = self.runtime.iter().filter(|(p, _)| !base.runtime.contains_key(*p));
        let runtime = runtime.map(|(p, r)| (p.clone(), json!({"runtime": r.def})));
        self.fields.iter().filter(new).map(|(p, _)| (p.clone(), self.definition(p))).chain(runtime).collect()
    }

    /// Takes a field over that a document elsewhere brought, by the same rules as if it had come
    /// here. Returns whether that changed something.
    pub fn learn(&mut self, path: &str, def: &Value) -> bool {
        if let Some(def) = def.get("runtime") {
            let new = !self.runtime.contains_key(path) && !self.fields.contains_key(path);
            return new && self.see(path, def);
        }
        let Some(def) = def.as_object() else { return false };
        let Ok(t) = self.read_type(def) else { return false };
        match (self.fields.get(path), &t) {
            (Some(FieldType::Constant(None)), FieldType::Constant(Some(_))) => {
                self.fields.insert(path.to_string(), t);
                self.defs.insert(path.to_string(), Value::Object(def.clone()));
                true
            }
            (Some(FieldType::Long), FieldType::Double) => {
                self.fields.insert(path.to_string(), t);
                self.widened(path);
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
                    // Whoever took the document has looked at how many there may be.
                    && self.define(path.to_string(), t, def, From::Own).is_ok()
            }
        }
    }

    /// Adds a field that searches read from `_source`.
    fn see(&mut self, path: &str, def: &Value) -> bool {
        let Ok(r) = Runtime::new(path, def) else { return false };
        self.runtime.insert(path.to_string(), Arc::new(r));
        true
    }

    /// Where the definition of a path is in a mapping.
    fn slot<'a>(&self, root: &'a mut Map<String, Value>, path: &str) -> &'a mut Value {
        let mut cur = root;
        let mut at = 0;
        let mut flat = self.on("subobjects") == Some(false);
        loop {
            let rest = &path[at..];
            let end = if flat { None } else { rest.find('.') };
            let s = cur.entry(end.map_or(rest, |i| &rest[..i])).or_insert_with(|| json!({}));
            let Some(i) = end else { return s };
            at += i + 1;
            flat = self.objects.get(&path[..at - 1]).is_some_and(|o| o.subobjects == Some(false));
            let o = s.as_object_mut().unwrap();
            cur = o.entry("properties").or_insert_with(|| json!({})).as_object_mut().unwrap();
        }
    }

    /// The definition of each field by its whole name, sub-fields and aliases among them.
    pub fn definitions(&self) -> Vec<(String, Value)> {
        fn walk(l: &Value, around: &str, out: &mut Vec<(String, Value)>) {
            for (k, def) in l.as_object().into_iter().flatten() {
                let name = format!("{around}{k}");
                let inside = def["properties"].as_object().filter(|p| !p.is_empty());
                let is_object = matches!(def["type"].as_str(), None | Some("object" | "nested"));
                ["properties", "fields"].iter().for_each(|p| walk(&def[*p], &format!("{name}."), out));
                if !is_object && inside.is_none() {
                    out.push((name, def.clone()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.shown()["properties"], "", &mut out);
        out
    }

    /// What somebody is shown who asks for it.
    pub fn shown(&self) -> Value {
        let mut v = self.to_json();
        unmarked(&mut v);
        v
    }

    pub fn to_json(&self) -> Value {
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
            let (in_parent, in_root) =
                if self.modern { self.included(path) } else { (o.in_parent, o.in_root) };
            for (k, on) in [("include_in_parent", in_parent), ("include_in_root", in_root)] {
                if on {
                    def[k] = json!(true);
                }
            }
            if let Some(b) = o.subobjects {
                def["subobjects"] = json!(b);
            }
            put(self.slot(&mut root, path), &def);
        }
        for (path, ty) in self.fields.iter().filter(|(p, _)| !self.subs.contains_key(*p)) {
            let def = self.defs.get(path).cloned().unwrap_or_else(|| ty.to_json());
            put(self.slot(&mut root, path), &def);
        }
        for (path, to) in &self.aliases {
            put(self.slot(&mut root, path), &json!({"type": "alias", "path": to}));
        }
        for path in self.objects.keys() {
            let s = self.slot(&mut root, path);
            if s.get("properties").is_none() && s.get("type").is_none() {
                s["type"] = json!("object");
            }
        }
        let mut out = json!({});
        if !root.is_empty() {
            out["properties"] = Value::Object(root);
        }
        for (k, v) in &self.rest {
            out[k.as_str()] = v.clone();
        }
        if self.dynamic != Dynamic::True {
            out["dynamic"] = json!(self.dynamic.name());
        }
        if !self.templates.is_null() {
            out["dynamic_templates"] = self.templates.clone();
        }
        if let Some(m) = &self.meta {
            out["_meta"] = m.clone();
        }
        let mut own = self.runtime.iter().filter(|(k, _)| !self.computed.contains(*k)).peekable();
        if own.peek().is_some() {
            out["runtime"] = own.map(|(k, r)| (k.clone(), r.def.clone())).collect();
        }
        out
    }

    /// The format of a text that is a date, with nothing in it if that is the usual one.
    fn date_format(&self, path: &str, s: &str) -> Option<Option<&str>> {
        if self.on("date_detection") == Some(false) {
            return None;
        }
        // A number is more likely to be something else.
        if s.parse::<f64>().is_ok() {
            return (path == "@timestamp" && !self.strict()).then_some(None);
        }
        if let Some(l) = &self.date_formats {
            return l.iter().find(|f| f.exactly(s, false, Zone::UTC).is_some()).map(|f| Some(f.pattern()));
        }
        if !self.modern {
            return (path == "@timestamp" || dates::parse_iso(s).is_some()).then_some(None);
        }
        if s.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            if formats::USUAL.exactly(s, false, Zone::UTC).is_some() {
                return Some(None);
            }
            if formats::SLASHES.exactly(s, false, Zone::UTC).is_some() {
                return Some(Some(formats::SLASHES.pattern()));
            }
        }
        let other = path == "@timestamp" || dates::parse_iso(s).is_some();
        (other && !self.strict()).then_some(None)
    }

    /// The definition for a new field: from a template, or what the value looks like.
    fn guess(&self, path: &str, v: &Value) -> Guess {
        let numeric = |s: &str| {
            (self.on("numeric_detection") == Some(true))
                .then(|| match (s.parse::<i64>(), s.parse::<f64>()) {
                    (Ok(_), _) => Some(FieldType::Long),
                    (_, Ok(f)) if f.is_finite() => Some(FieldType::Double),
                    _ => None,
                })
                .flatten()
        };
        let mut format = None;
        let date = |s: &str| {
            let f = self.date_format(path, s)?;
            Some((f.map(str::to_string), FieldType::Date))
        };
        let ty = match v {
            Value::Bool(_) => FieldType::Boolean,
            Value::Number(n) if n.is_f64() => FieldType::Double,
            Value::Number(_) => FieldType::Long,
            Value::String(s) if numeric(s).is_some() => numeric(s).unwrap_or(FieldType::Double),
            Value::String(s) if date(s).is_some() => {
                let (f, t) = date(s).unwrap_or((None, FieldType::Date));
                format = f;
                t
            }
            _ if is_message_like(path) => FieldType::Text { keyword: None },
            _ => match self.strings {
                DynamicStrings::TextKeyword => FieldType::Text { keyword: Some(DEFAULT_IGNORE_ABOVE) },
                DynamicStrings::Keyword => FieldType::Keyword { ignore_above: 1024 },
            },
        };
        if let Some(g) = self.template(path, &ty) {
            return g;
        }
        let mut def = ty.to_json();
        if let Some(f) = format {
            def["format"] = json!(f);
        }
        if self.dynamic_at(path) == Dynamic::Runtime {
            if let FieldType::Text { .. } | FieldType::Keyword { .. } = ty {
                def = json!({"type": "keyword"});
            }
            return Guess::Runtime(def);
        }
        Guess::Field(def)
    }

    fn template(&self, path: &str, ty: &FieldType) -> Option<Guess> {
        let name = path.rsplit('.').next().unwrap_or(path);
        let found = match ty {
            FieldType::Text { .. } | FieldType::Keyword { .. } => "string",
            t => t.es_name(),
        };
        for t in self.templates.as_array()?.iter().filter_map(|t| t.as_object()?.values().next()) {
            let list = |k: &str| list_of(t.get(k));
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
            let others = list("unmatch_mapping_type");
            if (types.is_empty() || types.contains(&"*") || types.contains(&found))
                && !others.contains(&"*")
                && !others.contains(&found)
                && fits("match", name)
                && fits("path_match", path)
                && !not("unmatch", name)
                && !not("path_unmatch", path)
            {
                let runtime = t.get("runtime");
                let ty = match found {
                    "string" if runtime.is_some() => "keyword",
                    "string" => "text",
                    t => t,
                };
                let def = filled(t.get("mapping").or(runtime)?, name, ty, ty);
                if runtime.is_some() {
                    return Runtime::new(path, &def).is_ok().then_some(Guess::Runtime(def));
                }
                let mut o = def.as_object()?.clone();
                let ok = type_for(&o, From::Template).is_ok()
                    && (!self.modern || self.check_field(path, &o).is_ok());
                if self.modern && t.get("mapping").is_some_and(|m| m["type"] == "long") {
                    chosen(&mut o);
                }
                return ok.then_some(Guess::Field(Value::Object(o)));
            }
        }
        None
    }
}

/// What becomes of a field that is new.
enum Guess {
    Field(Value),
    Runtime(Value),
}

fn list_of(v: Option<&Value>) -> Vec<&str> {
    match v {
        Some(Value::String(s)) => vec![s.as_str()],
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    }
}

/// The definition of a template for one field, with its name and type in place of `{name}` and
/// `{dynamic_type}`.
fn filled(def: &Value, name: &str, ty: &str, default: &str) -> Value {
    fn fill(v: &Value, name: &str, ty: &str) -> Value {
        match v {
            Value::String(s) if s.contains('{') => {
                json!(s.replace("{name}", name).replace("{dynamic_type}", ty))
            }
            Value::Array(a) => a.iter().map(|v| fill(v, name, ty)).collect(),
            Value::Object(o) => o.iter().map(|(k, v)| (k.clone(), fill(v, name, ty))).collect(),
            v => v.clone(),
        }
    }
    let mut def = fill(def, name, ty);
    if let Some(o) = def.as_object_mut() {
        o.entry("type").or_insert(json!(default));
    }
    def
}

/// What a value was for the type of its field.
enum Read {
    Fine,
    /// As good as `null`.
    Nothing,
    /// Not one of its values, and why.
    Bad(String),
}

/// The mapping as it was before a document changed it, if it did.
type Before = Option<Box<Mapping>>;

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
    /// The fields with a value that is not in the index.
    pub ignored: Vec<String>,
    /// The values of `completion` fields, until the whole document is known.
    inputs: Vec<(String, Input)>,
    /// The words of fields that have a weight for each.
    pub weights: Vec<(String, Features)>,
    /// What goes into the document around this object of a `nested` field.
    up: Option<Box<Flat>>,
    /// Which parents and children the document has.
    links: Vec<Link>,
    /// Its id and its routing, if it is one that goes into the index.
    own: Option<(String, Option<String>)>,
}

impl Flat {
    /// For a document that goes into the index.
    pub fn of(id: &str, routing: Option<&str>) -> Flat {
        Flat { own: Some((id.into(), routing.map(str::to_string))), ..Flat::default() }
    }

    /// The document so many levels above this one.
    fn above(&mut self, levels: usize) -> &mut Flat {
        (0..levels).fold(self, |f, _| f.up.get_or_insert_with(Box::default))
    }

    /// Its own values, without the objects inside of it.
    fn values(&self) -> Flat {
        let Flat { text, keyword, number, names, inputs, weights, .. } = self;
        Flat {
            inputs: inputs.clone(),
            weights: weights.clone(),
            text: text.clone(),
            keyword: keyword.clone(),
            number: number.clone(),
            names: names.clone(),
            ..Flat::default()
        }
    }

    /// Adds the values of another document.
    fn take(&mut self, o: Flat) {
        for (to, from) in
            [(&mut self.text, o.text), (&mut self.keyword, o.keyword), (&mut self.number, o.number)]
        {
            from.into_iter().for_each(|(p, v)| match v {
                OwnedValue::Array(a) => a.into_iter().for_each(|v| push(to, &p, v)),
                v => push(to, &p, v),
            });
        }
        self.names.extend(o.names);
        self.inputs.extend(o.inputs);
        for (path, l) in o.weights {
            let own = self.weights_of(&path);
            for (word, w) in l {
                own.entry(word).and_modify(|x| *x = w.max(*x)).or_insert(w);
            }
        }
        o.ignored.iter().for_each(|p| self.ignore(p));
        if let Some(up) = o.up {
            self.above(1).take(*up);
        }
    }

    fn weights_of(&mut self, path: &str) -> &mut Features {
        let at = self.weights.iter().position(|w| w.0 == path).unwrap_or_else(|| {
            self.weights.push((path.to_string(), Features::new()));
            self.weights.len() - 1
        });
        &mut self.weights[at].1
    }

    fn ignore(&mut self, path: &str) {
        if !self.ignored.iter().any(|p| p == path) {
            self.ignored.push(path.to_string());
        }
    }
}

/// What `Mapping::flatten` says about a document that does not fit, for those who sent it.
pub fn unfit(e: anyhow::Error) -> EsError {
    match e.downcast::<EsError>() {
        Ok(e) => e,
        Err(e) => EsError::bad("document_parsing_exception", e.to_string()),
    }
}

pub fn push(list: &mut Vec<(String, OwnedValue)>, path: &str, v: OwnedValue) {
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

/// Whether it is a list with nothing in it, not even in other lists.
fn is_empty(v: &Value) -> bool {
    v.as_array().is_some_and(|l| l.iter().all(is_empty))
}

fn add(to: &mut OwnedValue, v: OwnedValue) {
    if let OwnedValue::Array(a) = to {
        a.push(v);
    } else {
        let first = std::mem::replace(to, OwnedValue::Null);
        *to = OwnedValue::Array(vec![first, v]);
    }
}

/// What a value of a document is for one of the fields it went to.
pub enum Seen {
    Date(Fine),
    Point(geo::Point),
    Shape(Box<Shape>),
    Value(Value),
    /// It says nothing about this field.
    Nothing,
    /// It is only in the source.
    Ignored,
}

/// The type that a field goes by where kinds that are searched alike are the same.
pub fn family(t: &str) -> &str {
    match t {
        "wildcard" | "constant_keyword" => "keyword",
        "match_only_text" => "text",
        "token_count" => "integer",
        t => t,
    }
}

impl Mapping {
    /// What searches show of a value that is in the source, for the field itself or a sub-field.
    pub fn seen(&self, name: &str, v: &Value) -> Seen {
        let keyword = |r: &Rules, most: usize| {
            let s = if v.is_null() { r.null.as_ref().map(text) } else { Some(text(v)) };
            match s {
                None => Seen::Nothing,
                Some(s) if !fits(&s, most) || s.len() > LONGEST_TERM => Seen::Ignored,
                Some(s) => Seen::Value(json!(r.keyword(s))),
            }
        };
        let Some(ty) = self.fields.get(name) else {
            let parent = name.strip_suffix(".keyword").and_then(|p| self.fields.get(p));
            return match parent {
                Some(FieldType::Text { keyword: Some(max) }) => keyword(self.rules(name), *max),
                _ if v.is_null() => Seen::Nothing,
                _ => Seen::Value(v.clone()),
            };
        };
        let r = self.rules(name);
        let null = v.is_null();
        let v = match (&r.null, v) {
            (Some(n), Value::Null) => n,
            (None, Value::Null) => return Seen::Nothing,
            (_, v) => v,
        };
        let or = |v: Option<Value>| v.map_or(Seen::Ignored, Seen::Value);
        match ty {
            FieldType::Keyword { ignore_above } => keyword(r, *ignore_above),
            FieldType::Text { .. } => or(Some(json!(text(v)))),
            FieldType::Version => {
                or(Some(text(v)).filter(|s| crate::version::check(s).is_ok()).map(Value::String))
            }
            FieldType::Constant(c) => c.as_ref().map_or(Seen::Nothing, |c| Seen::Value(json!(c))),
            FieldType::Date => {
                let t = match self.modern {
                    true => r.date(v, self.reject_malformed),
                    false => old_date(v, r.seconds).map(Fine::from),
                };
                t.map_or(Seen::Ignored, Seen::Date)
            }
            FieldType::Boolean => or(fields::boolean(v).map(Value::Bool)),
            FieldType::Ip => or(fields::ip(v).ok().map(|ip| json!(ip.to_string()))),
            // Elasticsearch does not show what `null` stands for in these.
            FieldType::GeoPoint | FieldType::Flattened if self.modern && null => Seen::Nothing,
            FieldType::GeoPoint => geo::read(v, r.ignore_z, self.strict(), self.forgives(name))
                .map_or(Seen::Ignored, Seen::Point),
            FieldType::GeoShape => r.shapes().read(v).map_or(Seen::Ignored, |s| Seen::Shape(Box::new(s))),
            FieldType::Long if r.count => or(Some(json!(self.count_words(r, &text(v))))),
            FieldType::Long | FieldType::Double => match r.shown_number(v, self.coerce) {
                Ok(Some(OwnedValue::I64(i))) => or(Some(json!(i))),
                Ok(Some(OwnedValue::U64(u))) => or(Some(json!(u))),
                // The digits that a number was written with, not those it has as a `double`.
                Ok(Some(OwnedValue::F64(f))) if r.num == Some(fields::Num::Float) => {
                    or(Some(json!(fields::short(f))))
                }
                Ok(Some(OwnedValue::F64(f))) => or(Some(json!(f))),
                Ok(_) => match &r.null {
                    Some(n) if n != v => self.seen(name, n),
                    _ => Seen::Nothing,
                },
                Err(_) => Seen::Ignored,
            },
            FieldType::Weights(Weights::One) => {
                match weights::seen(v).or_else(|| weights::seen(r.null.as_ref()?)) {
                    Some(w) => or(Some(json!(w))),
                    None => Seen::Nothing,
                }
            }
            _ => Seen::Value(v.clone()),
        }
    }

    /// Whether a field can be sorted and aggregated on, or why not.
    pub fn sorts(&self, name: &str) -> Result<(), String> {
        let name = self.real(name);
        match name {
            "_id" => return Err("Fielddata access on the _id field is disallowed, you can re-enable it by updating the dynamic cluster setting: indices.id_field_data.enabled".into()),
            "_source" | "_field_names" => {
                return Err(format!("Fielddata is not supported on field [{name}] of type [{name}]"))
            }
            _ => {}
        }
        match self.fields.get(name) {
            Some(FieldType::Text { .. }) if matches!(self.column(name), Target::Words(..)) => Ok(()),
            Some(FieldType::Text { .. }) if self.type_name(name) == "text" => {
                let index = &self.index;
                let m = format!("Fielddata is disabled on [{name}] in [{index}]. Text fields are not optimised for operations that require per-document field data like aggregations and sorting, so these operations are disabled by default. Please use a keyword field instead.");
                Err(match self.analyzed {
                    true => format!("{m} Alternatively, set fielddata=true on [{name}] in order to load field data by uninverting the inverted index. Note that this can use significant memory."),
                    false => m,
                })
            }
            Some(FieldType::Text { .. }) if self.type_name(name) == "match_only_text" => {
                Err("match_only_text fields do not support sorting and aggregations".into())
            }
            Some(FieldType::Text { .. }) if self.type_name(name) == "search_as_you_type" => {
                Err(format!("Fielddata is not supported on field [{name}] of type [search_as_you_type]"))
            }
            Some(FieldType::Completion) => {
                Err(format!("Fielddata is not supported on field [{name}] of type [completion]"))
            }
            Some(FieldType::Percolator) => {
                Err(format!("Fielddata is not supported on field [{name}] of type [percolator]"))
            }
            Some(FieldType::Weights(w)) => Err(format!(
                "[{}] fields do not support sorting, scripting or aggregating",
                w.es_name()
            )),
            None if self.analyzed && self.whole_of(name).is_some() => {
                Err(format!("Fielddata is not supported on field [{name}] of type [search_as_you_type]"))
            }
            Some(FieldType::Text { .. } | FieldType::Disabled) => Err(format!(
                "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{}]. Use doc values instead.",
                self.type_name(name)
            )),
            _ if self.rules(name).columns => Ok(()),
            _ => Err(format!(
                "Can't load fielddata on [{name}] because fielddata is unsupported on fields of type [{}]. Use doc values instead.",
                self.type_name(name)
            )),
        }
    }

    /// Whether the value of a field can be had with `stored_fields`.
    pub fn is_stored(&self, name: &str) -> bool {
        self.rules(name).store
    }

    /// Whether a mapping that `to_json` wrote lets documents be read again as they came.
    pub fn keeps_all(m: &Value) -> bool {
        let mut own = Mapping::default();
        own.merge_own(m).is_ok() && own.source.is_none()
    }

    /// Whether any field is kept beside a source that is not complete.
    pub fn keeps(&self) -> bool {
        self.source.is_some() && self.rules.values().any(|r| r.store)
    }

    /// Fields that have a value in documents that say nothing about them.
    pub fn constants(&self) -> impl Iterator<Item = (&String, &String)> {
        self.fields.iter().filter_map(|(k, t)| match t {
            FieldType::Constant(Some(v)) => Some((k, v)),
            _ => None,
        })
    }

    /// Flattens a document, adding newly seen fields to the mapping. Returns whether it changed. A
    /// document that is refused changes nothing.
    pub fn flatten(&mut self, doc: &Map<String, Value>, out: &mut Flat) -> Result<bool> {
        let mut before: Before = None;
        let r = self.flatten_into(doc, out, &mut before);
        match (r, before) {
            (Ok(()), before) => Ok(before.is_some()),
            (Err(e), before) => {
                if let Some(m) = before {
                    *self = *m;
                }
                Err(e)
            }
        }
    }

    fn flatten_into(&mut self, doc: &Map<String, Value>, out: &mut Flat, changed: &mut Before) -> Result<()> {
        let mut path = String::new();
        // What names with dots say about its parent.
        let mut link = Map::new();
        for (k, v) in doc {
            if let Some(k) = self.join.as_ref().and_then(|j| k.strip_prefix(&*j.field)?.strip_prefix('.')) {
                link.insert(k.to_string(), v.clone());
                continue;
            }
            if METADATA.contains(&k.as_str()) {
                bail!("Field [{k}] is a metadata field and cannot be added inside a document. Use the index API request parameters.");
            }
            path.clear();
            self.member(&mut path, k, v, out, changed, 0)?;
        }
        if let Some(j) = self.join.clone() {
            if !link.is_empty() {
                self.visit(&mut j.field.clone(), &Value::Object(link), out, changed, 0)?;
            }
            if let Some((id, routing)) = &out.own {
                for (column, v) in j.values(&out.links, id, routing.as_deref())? {
                    if v.len() > LONGEST_TERM {
                        let m = crate::analysis::pack::immense(&column, &v);
                        return Err(EsError::bad("illegal_argument_exception", m).into());
                    }
                    push(&mut out.keyword, &column, OwnedValue::Str(v));
                }
            }
        }
        self.settle(out)
    }

    /// Makes words of the inputs of `completion` fields, whose contexts can be in other fields.
    fn settle(&self, out: &mut Flat) -> Result<()> {
        out.children.iter_mut().try_for_each(|c| self.settle(c))?;
        for (path, i) in std::mem::take(&mut out.inputs) {
            let Some(c) = &self.rules(&path).complete else { continue };
            let mut found = Vec::new();
            for (n, x) in c.contexts.iter().enumerate() {
                if let Some(p) = &x.path {
                    found.extend(self.context(out, p, x.geo)?.into_iter().map(|v| (n, v)));
                }
            }
            for w in c.words(&path, &i, &found)? {
                push(&mut out.text, &path, OwnedValue::Str(w));
            }
        }
        Ok(())
    }

    /// The values of a field of a document as contexts.
    fn context(&self, out: &Flat, path: &str, geo: Option<u32>) -> Result<Vec<String>> {
        let of = self.resolve(path);
        let l = match &of {
            Target::Keyword(_) | Target::Version(_) | Target::Ip(_) | Target::Bool(_) => &out.keyword,
            Target::Text(_) => &out.text,
            Target::Long(_) | Target::Double(_) | Target::Date(_) | Target::Geo(_) => &out.number,
            _ => return Ok(vec![]),
        };
        let mut all = Vec::new();
        for (_, v) in l.iter().filter(|(p, _)| Some(p.as_str()) == of.field()) {
            match v {
                OwnedValue::Array(l) => all.extend(l),
                v => all.push(v),
            }
        }
        let one = |v: &OwnedValue| match (v, geo) {
            (OwnedValue::I64(p), Some(n)) => Some(complete::cell(geo::unpack(*p), n)),
            (_, Some(_)) => None,
            (OwnedValue::Str(s), _) => Some(s.clone()),
            (OwnedValue::I64(n), _) => Some(n.to_string()),
            (OwnedValue::U64(n), _) => Some(n.to_string()),
            (OwnedValue::F64(n), _) => Some(n.to_string()),
            (OwnedValue::Bool(b), _) => Some(b.to_string()),
            _ => None,
        };
        Ok(all.into_iter().filter_map(one).collect())
    }

    /// The definition of a `long` that is a `double` from now on.
    fn widened(&mut self, path: &str) {
        if let Some(d) = self.defs.get_mut(path) {
            d["type"] = json!("double");
        }
    }

    /// To be called before each change.
    fn mark(&self, before: &mut Before) {
        before.get_or_insert_with(|| Box::new(self.clone()));
    }

    fn visit(
        &mut self,
        path: &mut String,
        v: &Value,
        out: &mut Flat,
        changed: &mut Before,
        depth: usize,
    ) -> Result<()> {
        if depth > 20 {
            bail!("The depth of the document exceeds the limit of [20] at [{path}]");
        }
        if let Some(j) = self.join.as_ref().filter(|j| j.field == *path) {
            return j.link(v, &mut out.links).map_err(|m| anyhow::anyhow!("failed to parse: {m}"));
        }
        match v {
            Value::Null if self.strict() && self.aliases.contains_key(path.as_str()) => {
                bail!("Cannot write to a field alias [{path}].")
            }
            Value::Null => self.nothing(path, out, changed),
            Value::Object(_) | Value::Array(_) if self.whole(path, v, out, changed)? => Ok(()),
            Value::Object(_)
                if self.strict()
                    && self.fields.contains_key(path.as_str())
                    && !self.objects.contains_key(path.as_str())
                    && self.has_subobjects(path) =>
            {
                self.refuse(path, v, "Cannot parse object as a value of this type")
            }
            Value::Object(_) if self.strict() && self.aliases.contains_key(path.as_str()) => {
                bail!("Cannot write to a field alias [{path}].")
            }
            Value::Object(m) => {
                if self.is_nested(path) {
                    let mut child = Flat::default();
                    self.members(path, m, &mut child, changed, depth)?;
                    out.children.append(&mut child.children);
                    // Elasticsearch says it about the whole document too.
                    std::mem::take(&mut child.ignored).iter().for_each(|p| out.ignore(p));
                    if let Some(up) = child.up.take() {
                        out.take(*up);
                    }
                    let (in_parent, in_root) = self.included(path);
                    // Older indices have both in the parent.
                    if in_parent || in_root && !self.analyzed {
                        out.take(child.values());
                    }
                    if in_root && self.analyzed {
                        out.above(self.nested_around(path).len()).take(child.values());
                    }
                    child.names.extend([CHILD.to_string(), child_of(path)]);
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
        changed: &mut Before,
        depth: usize,
    ) -> Result<()> {
        let len = path.len();
        for (k, v) in m {
            path.push('.');
            let r = self.member(path, k, v, out, changed, depth + 1);
            path.truncate(len);
            r?;
        }
        Ok(())
    }

    /// Follows a name in the object that `path` leads to, which has a dot at its end unless it is the document.
    fn member(
        &mut self,
        path: &mut String,
        k: &str,
        v: &Value,
        out: &mut Flat,
        changed: &mut Before,
        depth: usize,
    ) -> Result<()> {
        let start = path.len();
        path.push_str(k);
        if entry::level() < 10 {
            return self.visit(path, v, out, changed, depth);
        }
        if self.strict() {
            self.check_name(path, start)?;
        }
        if let Some(end) = self.stop(path, start) {
            let rest = json!({&path[end + 1..]: v});
            path.truncate(end);
            return self.visit(path, &rest, out, changed, depth + 1);
        }
        // As if there was an object without a name in it, which Elasticsearch does not see either.
        let name = k.trim_end_matches('.');
        if name.len() < k.len() && !name.is_empty() && self.has_subobjects(path) {
            path.truncate(start + name.len());
        }
        self.visit(path, v, out, changed, depth)
    }

    /// Where a name with dots, which begins at `start`, comes to a field or a `nested` object. What follows
    /// is an object in it then, as if it was written like that.
    pub fn stop(&self, path: &str, start: usize) -> Option<usize> {
        let special =
            |p: &str| self.fields.contains_key(p) || self.aliases.contains_key(p) || self.is_nested(p);
        let mut ends = path[start..].match_indices('.').map(|(i, _)| start + i);
        ends.find(|end| *end > start && *end + 1 < path.len() && special(&path[..*end]))
    }

    /// Refuses the names that Elasticsearch refuses.
    fn check_name(&self, path: &str, start: usize) -> Result<()> {
        let k = &path[start..];
        let around = path[..start].strip_suffix('.');
        let unknown = |p: &str| !self.is_object(p) && self.dynamic_at(path) == Dynamic::False;
        if around.is_some_and(unknown) {
            return Ok(());
        }
        let blank = |s: &str| s.chars().all(char::is_whitespace);
        if !self.has_subobjects(path) {
            anyhow::ensure!(!k.is_empty(), "failed to parse: Field name cannot be an empty string");
            anyhow::ensure!(!blank(k), "Field name cannot contain only whitespace: [{path}]");
            return Ok(());
        }
        anyhow::ensure!(!k.is_empty(), "failed to parse: field name cannot be an empty string");
        if !k.contains('.') {
            anyhow::ensure!(!blank(k), "Field name cannot contain only whitespace: [{path}]");
            return Ok(());
        }
        let name = k.trim_end_matches('.');
        anyhow::ensure!(!name.is_empty(), "failed to parse: field name cannot contain only dots");
        for part in name.split('.') {
            if part.is_empty() {
                bail!("failed to parse: field name cannot contain only whitespace: ['{k}']");
            }
            if blank(part) {
                bail!("failed to parse: field name starting or ending with a [.] makes object resolution ambiguous: [{k}]");
            }
        }
        Ok(())
    }

    /// Handles types whose value is an object or a list as a whole.
    fn whole(&mut self, path: &str, v: &Value, out: &mut Flat, changed: &mut Before) -> Result<bool> {
        match self.fields.get(path) {
            Some(FieldType::Disabled) => {
                if self.strict() && v.is_object() && self.type_name(path) == "binary" {
                    self.refuse(path, v, "Current token (START_OBJECT) can not access binary value")?;
                }
                Ok(true)
            }
            Some(FieldType::GeoPoint) => {
                // One point can be a list too, of two or three numbers.
                match v.as_array().filter(|a| !a.first().is_some_and(Value::is_number)) {
                    Some(a) => {
                        for v in a {
                            if v.is_null() {
                                self.nothing(path, out, changed)?;
                            } else {
                                self.leaf(path, v, out, changed)?;
                            }
                        }
                    }
                    None => self.leaf(path, v, out, changed)?,
                }
                Ok(true)
            }
            Some(FieldType::GeoShape) => {
                match v {
                    Value::Array(l) => {
                        for v in l.iter().filter(|v| !v.is_null()) {
                            self.leaf(path, v, out, changed)?;
                        }
                    }
                    v => self.leaf(path, v, out, changed)?,
                }
                Ok(true)
            }
            Some(FieldType::Vector(k)) => {
                let mut k = k.clone();
                let v = vector::parse(v).map_err(|e| anyhow::anyhow!("field [{path}]: {e}"))?;
                if k.dims == 0 {
                    k.dims = v.len();
                    self.mark(changed);
                    self.fields.insert(path.to_string(), FieldType::Vector(k.clone()));
                    if let Some(d) = self.defs.get_mut(path) {
                        d["dims"] = json!(k.dims);
                    }
                }
                k.encode(path, &v)?.into_iter().for_each(|w| push(&mut out.number, path, OwnedValue::I64(w)));
                Ok(true)
            }
            Some(FieldType::Weights(Weights::One)) if !v.is_object() => Ok(false),
            Some(FieldType::Completion | FieldType::Weights(_)) => {
                self.leaf(path, v, out, changed)?;
                Ok(true)
            }
            Some(FieldType::Flattened) if v.is_object() || !self.strict() => {
                self.leaf(path, v, out, changed)?;
                Ok(true)
            }
            Some(FieldType::Percolator) if v.is_object() => {
                self.leaf(path, v, out, changed)?;
                Ok(true)
            }
            Some(FieldType::Range(_)) if v.is_object() => {
                self.leaf(path, v, out, changed)?;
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
                self.mark(changed);
                self.fields.insert(path.to_string(), FieldType::Vector(k));
                self.whole(path, v, out, changed)
            }
            _ => Ok(false),
        }
    }

    /// Adds the values of an object. Says whether it is one of not too many levels.
    fn flattened(&self, root: &str, path: &str, v: &Value, out: &mut Flat, depth: usize) -> bool {
        let r = self.rules(root);
        match v {
            Value::Null if r.null.is_none() => true,
            // The field itself is always one level.
            Value::Object(_) if depth > 0 && depth >= r.depth => false,
            Value::Object(o) => {
                let mut ok = true;
                for (k, v) in o {
                    ok &= self.flattened(root, &join(path, k), v, out, depth + 1);
                }
                ok
            }
            Value::Array(a) => {
                let mut ok = true;
                for v in a {
                    ok &= self.flattened(root, path, v, out, depth);
                }
                ok
            }
            v => {
                let s = text(if v.is_null() { r.null.as_ref().unwrap_or(v) } else { v });
                if !fits(&s, r.ignore_above.min(8191)) || !(r.index || r.columns) {
                    return true;
                }
                // The field itself has every value, wherever it is.
                if path != root {
                    push(&mut out.keyword, path, OwnedValue::Str(s.clone()));
                }
                match out.keyword.iter_mut().find(|(p, _)| p == root) {
                    Some((_, l)) => add(l, OwnedValue::Str(s)),
                    None => out.keyword.push((root.to_string(), OwnedValue::Str(s))),
                }
                true
            }
        }
    }

    /// Says no to a document.
    fn refuse(&self, path: &str, v: &Value, why: &str) -> Result<()> {
        let mut shown = text(v);
        if let Some((i, _)) = shown.char_indices().nth(100) {
            shown.truncate(i);
        }
        let t = self.type_name(path);
        bail!("failed to parse field [{path}] of type [{t}]. Preview of field's value: '{shown}': {why}")
    }

    /// Whether a value that does not fit a field is only left out of the index.
    fn forgives(&self, path: &str) -> bool {
        self.rules(path).ignore_malformed.unwrap_or(!self.reject_malformed)
    }

    /// What `null` is for a field and its sub-fields.
    fn nothing(&mut self, path: &str, out: &mut Flat, changed: &mut Before) -> Result<()> {
        self.empty(path, out, changed)?;
        for (to, _) in self.receivers(path, false) {
            self.empty(&to, out, changed)?;
            for (sub, _) in self.receivers(&to, true) {
                self.empty(&sub, out, changed)?;
            }
        }
        Ok(())
    }

    /// The fields that get what a field is given, and whether they are sub-fields of it. What was
    /// copied to a field goes to its sub-fields, but is not copied on, or circles would never end.
    fn receivers(&self, path: &str, copied: bool) -> Vec<(String, bool)> {
        let all = self.also.get(path).into_iter().flatten();
        all.map(|to| (to.clone(), self.subs.contains_key(to))).filter(|(_, sub)| *sub || !copied).collect()
    }

    /// What `null` is for the field itself.
    fn empty(&mut self, path: &str, out: &mut Flat, changed: &mut Before) -> Result<()> {
        if self.strict() && self.type_name(path) == "constant_keyword" {
            self.refuse(path, &Value::Null, "[constant_keyword] field doesn't accept [null] values")?;
        }
        if self.computed.contains(path) {
            self.refuse(path, &Value::Null, GIVEN)?;
        }
        if let Some(FieldType::Weights(Weights::Many | Weights::Sparse) | FieldType::Percolator) =
            self.fields.get(path)
        {
            self.leaf(path, &Value::Null, out, changed)?;
        }
        if self.rules.is_empty() {
            return Ok(());
        }
        if let Some(t) = self.fields.get(path).cloned() {
            if let Some(v) = self.rules(path).null.clone() {
                self.index(path, &t, &v, out, changed)?;
            }
            if let FieldType::Text { keyword: Some(_) } = t {
                if let Some(v) = self.keyword_rules(path).null.clone() {
                    push(&mut out.keyword, path, OwnedValue::Str(text(&v)));
                }
            }
        }
        Ok(())
    }

    /// Whether a dot in the name of a field below this path leads into an object.
    fn has_subobjects(&self, path: &str) -> bool {
        let near = parents(path).find_map(|p| self.objects.get(p)?.subobjects);
        near.or(self.on("subobjects")) != Some(false)
    }

    /// The setting of the closest object that has one.
    fn dynamic_at(&self, path: &str) -> Dynamic {
        if self.objects.is_empty() {
            return self.dynamic;
        }
        parents(path).find_map(|p| self.objects.get(p)?.dynamic).unwrap_or(self.dynamic)
    }

    fn leaf(&mut self, path: &str, v: &Value, out: &mut Flat, changed: &mut Before) -> Result<()> {
        self.put(path, v, false, out, changed)
    }

    fn put(
        &mut self,
        path: &str,
        v: &Value,
        copied: bool,
        out: &mut Flat,
        changed: &mut Before,
    ) -> Result<()> {
        if path.is_empty() || path.contains(['\0', '\u{1}', '\u{2}', '\u{3}']) {
            return Ok(());
        }
        let ty = match self.fields.get(path) {
            Some(_) if self.computed.contains(path) => return self.refuse(path, v, GIVEN),
            Some(t) => t.clone(),
            None => {
                if self.aliases.contains_key(path) && self.strict() {
                    bail!("Cannot write to a field alias [{path}].");
                }
                if self.runtime.contains_key(path) || self.aliases.contains_key(path) {
                    return Ok(());
                }
                if self.strict() && self.is_object(path) {
                    bail!("object mapping for [{path}] tried to parse field [{path}] as object, but found a concrete value");
                }
                // Its objects are documents of their own, beside which there can be no value.
                if self.is_nested(path) {
                    out.ignore(path);
                    return Ok(());
                }
                match self.dynamic_at(path) {
                    Dynamic::Strict => {
                        bail!("mapping set to strict, dynamic introduction of [{path}] is not allowed")
                    }
                    Dynamic::False => return Ok(()),
                    Dynamic::True | Dynamic::Runtime if self.count() >= self.max_fields => {
                        if self.strict() && !self.ignore_beyond {
                            bail!(
                                "Limit of total fields [{}] has been exceeded while adding new fields [1]",
                                self.max_fields
                            );
                        }
                        out.ignore(path);
                        return Ok(());
                    }
                    Dynamic::True | Dynamic::Runtime => {}
                }
                self.mark(changed);
                match self.guess(path, v) {
                    Guess::Runtime(def) => {
                        self.see(path, &def);
                        return Ok(());
                    }
                    Guess::Field(def) => {
                        let def = def.as_object().cloned().unwrap_or_default();
                        let t = self.read_type(&def)?;
                        self.define(path.to_string(), t.clone(), &def, From::Own)?;
                        t
                    }
                }
            }
        };
        match self.index(path, &ty, v, out, changed)? {
            Read::Fine => {}
            // Sub-fields and copies still get the text that says nothing here.
            Read::Nothing => self.empty(path, out, changed)?,
            Read::Bad(why) => {
                // What is an object cannot be left out in Elasticsearch, except for points.
                let place = matches!(ty, FieldType::GeoPoint | FieldType::GeoShape);
                let whole = v.is_object() && self.strict() && !place;
                if !self.forgives(path) || whole {
                    return self.refuse(path, v, &why);
                }
                out.ignore(path);
            }
        }
        if !self.also.is_empty() {
            for (to, own) in self.receivers(path, copied) {
                if own && ty == FieldType::Completion {
                    self.parts_of(path, &to, v, out, changed)?;
                    continue;
                }
                if own && matches!(ty, FieldType::Weights(w) if w != Weights::One) {
                    continue;
                }
                if self.modern && !own && (v.is_object() || v.is_array()) {
                    if self.strict() {
                        bail!("Cannot copy field [{path}] to fields [{to}]. Copy-to currently only works for value-type fields, not objects.");
                    }
                    continue;
                }
                if self.strict() && matches!(ty, FieldType::Range(_)) && v.is_object() {
                    return self.refuse(&to, v, "it is an object");
                }
                // Older indices have the copy beside the value.
                let levels = if own || !self.analyzed { 0 } else { self.levels(path, &to) };
                match self.put(&to, v, copied || !own, out.above(levels), changed) {
                    // Older indices take documents whatever becomes of the copies.
                    Err(_) if !self.modern => out.ignore(&to),
                    r => r?,
                }
            }
        }
        Ok(())
    }

    /// Gives a sub-field of a `completion` field each input.
    fn parts_of(
        &mut self,
        path: &str,
        to: &str,
        v: &Value,
        out: &mut Flat,
        changed: &mut Before,
    ) -> Result<()> {
        let Some(c) = self.rules(path).complete.clone() else { return Ok(()) };
        let whole = self.fields.get(to) == Some(&FieldType::Completion);
        for i in c.read(path, v).unwrap_or_default() {
            let v = if whole { i.value() } else { json!(i.text()) };
            self.put(to, &v, true, out, changed)?;
        }
        Ok(())
    }

    /// Adds a value to the lists, if it fits the type.
    fn index(
        &mut self,
        path: &str,
        ty: &FieldType,
        v: &Value,
        out: &mut Flat,
        changed: &mut Before,
    ) -> Result<Read> {
        let r = self.rules_of(path, ty);
        // Without both there is nothing that could be asked about it.
        let kept = r.index || r.columns && !matches!(ty, FieldType::Text { .. });
        let short = |s: &str, most: usize| fits(s, most) && s.len() <= LONGEST_TERM;
        Ok(match ty {
            // One that is only in the source is not looked at.
            FieldType::Disabled if self.modern && self.type_name(path) == "binary" && (r.columns || r.store) => {
                use base64::Engine as _;
                match v.as_str().map(|s| base64::engine::general_purpose::STANDARD.decode(s)) {
                    Some(Ok(_)) => Read::Fine,
                    _ => Read::Bad("it is not a text of base64".into()),
                }
            }
            FieldType::Disabled => Read::Fine,
            FieldType::Text { keyword } => {
                let s = text(v);
                if let Some(max) = keyword {
                    let r = self.keyword_rules(path);
                    if !short(&s, *max) {
                        out.ignore(&format!("{path}.keyword"));
                    } else if r.index || r.columns {
                        push(&mut out.keyword, path, OwnedValue::Str(r.keyword(s.clone())));
                    }
                }
                if !kept {
                    return Ok(Read::Fine);
                }
                push(&mut out.text, path, OwnedValue::Str(s));
                if out.names.last().is_none_or(|n| n != path) {
                    out.names.push(path.to_string());
                }
                Read::Fine
            }
            FieldType::Keyword { ignore_above } => {
                let mut s = text(v);
                let ok = short(&s, *ignore_above);
                s = r.keyword(s);
                if !ok || s.len() > LONGEST_TERM {
                    out.ignore(path);
                } else if kept {
                    push(&mut out.keyword, path, OwnedValue::Str(s));
                }
                Read::Fine
            }
            FieldType::Version => {
                let s = text(v);
                match crate::version::check(&s) {
                    _ if v.is_object() => Read::Bad("it is not a text".into()),
                    Err(e) => Read::Bad(e),
                    Ok(()) => {
                        push(&mut out.keyword, path, OwnedValue::Str(s));
                        Read::Fine
                    }
                }
            }
            // Only what was copied from another field gets here.
            FieldType::Join => {
                let j = self.join.as_ref().filter(|j| j.field == path);
                j.map_or(Ok(()), |j| j.link(v, &mut out.links)).map_err(|m| anyhow::anyhow!("failed to parse: {m}"))?;
                Read::Fine
            }
            FieldType::Percolator => {
                percolate::keep(self, path, v, out)?;
                Read::Fine
            }
            // Whatever is wrong with these, Elasticsearch never leaves them out.
            FieldType::Weights(w) => {
                if !is_empty(v) && out.names.last().is_none_or(|n| n != path) {
                    out.names.push(path.to_string());
                }
                let l = out.weights_of(path);
                match w.read(path, v, r.positive, l) {
                    Err(why) if *w == Weights::One => self.refuse(path, v, &why)?,
                    Err(why) => bail!("failed to parse: {why}"),
                    Ok(()) => {}
                }
                Read::Fine
            }
            FieldType::Constant(None) => {
                self.mark(changed);
                self.fields.insert(path.to_string(), FieldType::Constant(Some(text(v))));
                let mut def = self.definition(path);
                def["value"] = json!(text(v));
                self.defs.insert(path.to_string(), def);
                Read::Fine
            }
            FieldType::Constant(Some(c)) if *c == text(v) => Read::Fine,
            FieldType::Constant(Some(c)) => Read::Bad(format!(
                "[constant_keyword] field [{path}] only accepts values that are equal to the value defined in the mappings [{c}], but got [{}]",
                text(v)
            )),
            FieldType::Completion => {
                let Some(c) = &r.complete else { return Ok(Read::Nothing) };
                let l = c.read(path, v)?;
                if out.names.last().is_none_or(|n| n != path) {
                    out.names.push(path.to_string());
                }
                for i in l {
                    if i.is_blank() {
                        out.ignore(path);
                    } else {
                        out.inputs.push((path.to_string(), i));
                    }
                }
                Read::Fine
            }
            FieldType::Flattened if self.strict() && !v.is_object() => {
                Read::Bad("a [flattened] field has to be an object".into())
            }
            FieldType::Flattened => match self.flattened(path, path, v, out, 0) {
                true => Read::Fine,
                false => Read::Bad(format!(
                    "The provided [flattened] field [{path}] exceeds the maximum depth limit of [{}].",
                    r.depth
                )),
            },
            FieldType::GeoPoint if !self.modern && geo::points(v).is_none() => {
                Read::Bad("failed to parse the point".into())
            }
            FieldType::GeoPoint => match geo::read(v, r.ignore_z, self.strict(), !self.modern || self.forgives(path)) {
                Ok(p) if kept => {
                    push(&mut out.number, path, OwnedValue::I64(geo::pack(p)));
                    Read::Fine
                }
                Ok(_) => Read::Fine,
                Err(e) => Read::Bad(e),
            },
            FieldType::GeoShape => {
                let mut drawn = Drawn::default();
                match r.shapes().read(v).and_then(|s| s.draw(&mut drawn, true)) {
                    Err(e) => return Ok(Read::Bad(e)),
                    Ok(()) if !kept || drawn.is_empty() => return Ok(Read::Fine),
                    Ok(()) => {}
                }
                let l = drawn.store();
                let mut all = |to: &str, l: &[i64]| {
                    l.iter().for_each(|v| push(&mut out.number, to, OwnedValue::I64(*v)));
                };
                all(path, &l.dots);
                all(&shape::parts(path), &l.parts);
                all(&shape::frame(path), &l.frame);
                Read::Fine
            }
            FieldType::Vector(_) => bail!("field [{path}] of type [dense_vector] needs a list of numbers"),
            FieldType::Range(s) => {
                // In what `null` stands for and elsewhere, more is read than Elasticsearch takes.
                let coerce = r.coerce.unwrap_or(self.coerce);
                match s.ends(v, r, self.strict(), coerce) {
                    Some((lo, hi)) if kept => {
                        let to = if *s == Span::Ip { &mut out.keyword } else { &mut out.number };
                        push(to, &format!("{path}.gte"), lo);
                        push(to, &format!("{path}.lte"), hi);
                        Read::Fine
                    }
                    Some(_) => Read::Fine,
                    None => Read::Bad("it is not a range of this type".into()),
                }
            }
            FieldType::Ip => match fields::ip(v) {
                Ok(ip) => {
                    if kept {
                        push(&mut out.keyword, path, OwnedValue::Str(ip.to_string()));
                    }
                    Read::Fine
                }
                Err(e) => Read::Bad(e),
            },
            FieldType::Boolean => match fields::boolean(v) {
                Some(b) => {
                    if kept {
                        push(&mut out.keyword, path, OwnedValue::Bool(b));
                    }
                    Read::Fine
                }
                None => Read::Bad(format!(
                    "Failed to parse value [{}] as only [true] or [false] are allowed.",
                    text(v)
                )),
            },
            FieldType::Date if !self.modern => match old_date(v, r.seconds) {
                Some(ms) => {
                    push(&mut out.number, path, OwnedValue::I64(ms));
                    Read::Fine
                }
                None => Read::Bad(r.no_date(v)),
            },
            FieldType::Date => match r.date(v, self.strict()) {
                Some(t) => {
                    if kept {
                        push(&mut out.number, path, OwnedValue::I64(t.ms));
                    }
                    // For each value, so that it is clear whose they are.
                    if kept && r.nanos && self.fine {
                        push(&mut out.number, &nanos(path), OwnedValue::I64(t.rest.into()));
                    }
                    Read::Fine
                }
                None => Read::Bad(r.no_date(v)),
            },
            FieldType::Long if r.count => {
                let v = match v {
                    Value::Number(n) => n.to_string(),
                    v => text(v),
                };
                let n = self.count_words(r, &v);
                if kept {
                    push(&mut out.number, path, OwnedValue::I64(n));
                }
                Read::Fine
            }
            FieldType::Long | FieldType::Double => {
                let wide = |v: &Value| match v {
                    Value::Number(n) => n.is_f64().then(|| n.as_f64()).flatten(),
                    Value::String(s) => s.trim().parse::<serde_json::Number>().ok()?.as_f64(),
                    _ => None,
                };
                // Of a plain `long`, whose type may have been a guess, decimals make a `double`:
                // columns hold any kind of number, so that loses nothing.
                let plain = || !self.modern || !self.reject_malformed && !self.defs.contains_key(path);
                if *ty == FieldType::Long && !v.is_i64() && plain() {
                    if let Some(f) = wide(v).filter(|f| f.fract() != 0.0 || !self.modern && v.is_f64()) {
                        self.mark(changed);
                        self.fields.insert(path.to_string(), FieldType::Double);
                        self.widened(path);
                        push(&mut out.number, path, OwnedValue::F64(f));
                        return Ok(Read::Fine);
                    }
                }
                match r.number(v, self.coerce) {
                    Ok(Some(n)) => {
                        if kept {
                            push(&mut out.number, path, n);
                        }
                        Read::Fine
                    }
                    Ok(None) => Read::Nothing,
                    Err(e) => Read::Bad(e),
                }
            }
        })
    }

    /// The value of a `token_count`.
    fn count_words(&self, r: &Rules, s: &str) -> i64 {
        if self.analyzed {
            let f = r.words.as_ref().unwrap_or(self.analysis.plain_field());
            return f.index.count(s, r.places);
        }
        let mut n = 0;
        crate::storage::analyzer().token_stream(s).process(&mut |_| n += 1);
        n
    }

    /// Whether the keywords of a field are not indexed as they are in the documents.
    pub fn is_normalized(&self, path: &str) -> bool {
        !self.rules.is_empty() && self.keyword_rules(path).is_normalized()
    }

    /// What is looked up of a keyword.
    pub fn keyword_form(&self, path: &str, s: String) -> String {
        if self.rules.is_empty() {
            s
        } else {
            self.keyword_rules(path).keyword(s)
        }
    }
}

/// Tantivy cannot hold terms of 64 KB and more, and Elasticsearch none of 32.
const LONGEST_TERM: usize = 32_766;

/// The dates of documents, as they were read up to version 0.8.
fn old_date(v: &Value, seconds: bool) -> Option<i64> {
    match v {
        Value::Number(n) => {
            let unit = if seconds { 1000.0 } else { 1.0 };
            n.as_i64().map(|n| n * unit as i64).or_else(|| n.as_f64().map(|f| (f * unit) as i64))
        }
        Value::String(s) => match s.parse::<f64>() {
            Ok(n) if seconds => Some((n * 1000.0) as i64),
            _ => dates::parse_date(s),
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(m: &Mapping, name: &str) -> String {
        format!("{:?}", m.resolve(name))
    }

    #[test]
    fn names_without_a_letter() {
        // Each of these is a path of its own, and stays one if the mapping is written down and read again.
        let docs = [
            json!({"": {"field": true, "": {"field": 1}}, "field": {"x": "a"}}),
            json!({"field": 5, ".": 1, "a.": 2, "a..b": 3, "o": {"": {"p": "x"}, "p": 1}}),
            json!({"l": [{"": {"q": 1.5}}, {"q": "2020-01-01"}], "": 7}),
        ];
        for modern in [true, false] {
            let mut m = Mapping { modern, analyzed: modern, ..Mapping::default() };
            for d in &docs {
                m.flatten(d.as_object().unwrap(), &mut Flat::default()).unwrap();
            }
            let mut again = Mapping { modern, analyzed: modern, ..Mapping::default() };
            again.merge_own(&m.to_json()).unwrap();
            assert_eq!(again.fields, m.fields);
            assert_eq!(again.to_json(), m.to_json());
            assert!(again.fields.contains_key(".field") && again.fields.contains_key("field"));
        }
    }

    #[test]
    fn whatever_comes_can_be_read_again() {
        let mut seed = 7u64;
        let mut next = move |n: usize| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        };
        fn value(next: &mut dyn FnMut(usize) -> usize, depth: usize) -> Value {
            const NAMES: [&str; 12] =
                ["", ".", "a", "b", "a.b", "a.", ".a", "a..b", " ", "n", "keyword", "properties"];
            match next(if depth > 3 { 7 } else { 12 }) {
                0 => json!(next(100)),
                1 => json!(1.5),
                2 => json!("text"),
                3 => json!("2020-01-01"),
                4 => json!(true),
                5 => json!(null),
                6 => json!([]),
                7 => (0..next(3)).map(|_| value(next, depth + 1)).collect(),
                _ => {
                    let n = 1 + next(3);
                    let one = |_| (NAMES[next(NAMES.len())].to_string(), value(next, depth + 1));
                    Value::Object((0..n).map(one).collect())
                }
            }
        }
        let starts = [
            json!({}),
            json!({"properties": {"n": {"type": "nested"}, "a": {"type": "object"}}}),
            json!({"subobjects": false}),
            json!({"properties": {"a": {"subobjects": false, "properties": {}}, "b": {"type": "flattened"}}}),
            json!({"dynamic": "runtime"}),
            json!({"properties": {"a": {"enabled": false, "type": "object"}, "c": {"type": "alias", "path": "b"}}}),
        ];
        for n in 0..3000 {
            let mut m = Mapping { modern: n % 7 != 0, analyzed: n % 7 != 0, ..Mapping::default() };
            m.merge_own(&starts[n % starts.len()]).unwrap();
            let mut again = m.clone();
            for _ in 0..4 {
                if let Value::Object(d) = value(&mut next, 0) {
                    let _ = m.flatten(&d, &mut Flat::default());
                }
            }
            let shown = m.to_json();
            again = Mapping { modern: again.modern, analyzed: again.analyzed, ..Mapping::default() };
            again.merge_own(&shown).unwrap_or_else(|e| panic!("{n}: {e} in {shown}"));
            assert_eq!(again.fields, m.fields, "{n}: {shown}");
            assert_eq!(again.to_json(), shown, "{n}");
        }
    }

    #[test]
    fn a_saved_mapping_never_stops_an_index() {
        // No version writes this down, but whatever is there, the other fields are of use.
        let bad = json!({"dynamic": "strict", "properties": {
            "a": {"type": "long"}, "b": {"type": "nope"}, "c": 5,
            "d": {"type": "nested", "properties": {"e": {"type": "keyword"}}}, "d.e": {"type": "long"},
            "f": {"type": "date"}
        }});
        let mut m = Mapping { modern: true, analyzed: true, ..Mapping::default() };
        m.merge_saved(&bad).unwrap();
        assert_eq!(m.fields.get("a"), Some(&FieldType::Long));
        assert_eq!(m.fields.get("f"), Some(&FieldType::Date));
        assert!(m.is_nested("d") && m.dynamic == Dynamic::Strict);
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
        assert!(m.merge_json(&json!({"properties": {"g": {"type": "shape"}}})).is_err());
    }

    #[test]
    fn types_that_older_nodes_do_not_know() {
        let s = json!({"properties": {"s": {"type": "completion"}, "k": {"type": "keyword"}}});
        let sub = json!({"properties": {"k": {"type": "keyword", "fields": {"s": {"type": "completion"}}}}});
        let of_names =
            json!({"dynamic_templates": [{"s": {"match": "s", "mapping": {"type": "completion"}}}]});
        let old = |f: &dyn Fn(&mut Mapping) -> Result<()>| {
            let mut m = Mapping::default();
            let r = entry::run(1, 1000, 3, || f(&mut m)).unwrap();
            r.map(|()| m)
        };
        for j in [&s, &sub, &of_names] {
            assert!(old(&|m| m.merge_new(j)).is_err() && old(&|m| m.merge_json(j)).is_err());
            Mapping::default().merge_new(j).unwrap();
        }
        // They leave it out where it comes from a template, and to what documents bring.
        assert_eq!(old(&|m| m.merge_lenient(&s)).unwrap().fields.len(), 1);
        let doc = json!({"s": "x"});
        let learned = |m: &mut Mapping| {
            m.merge_lenient(&of_names)?;
            m.flatten(doc.as_object().unwrap(), &mut Flat::default()).map(drop)
        };
        assert!(matches!(old(&learned).unwrap().fields["s"], FieldType::Text { .. }));
        let mut new = Mapping::default();
        learned(&mut new).unwrap();
        assert_eq!(new.fields["s"], FieldType::Completion);
        // What an index has stays, whoever wrote the entry.
        assert_eq!(old(&|m| m.merge_own(&s)).unwrap().fields.len(), 2);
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
