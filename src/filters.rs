//! Pipeline filters, and the programs (filters plus conditionals) built from them.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};

use crate::conf::{CmpOp, Cond, Plugin, RVal, Stmt};
use crate::dates::{self, Zone};
use crate::enrich;
use crate::event::{display, Event, Path, Template};
use crate::geoip;
use crate::grok::Grok;
use crate::script::{self, event as scripted, Script};
use crate::storage::Engine;

/// What filters and processors need from the server around them.
#[derive(Clone, Default)]
pub struct Env {
    /// Where databases for `geoip` are.
    pub geoip: PathBuf,
    pub engine: Weak<Engine>,
}

/// The options of a plugin. Everything has to be read, so that typos and options that are not
/// implemented are reported instead of being ignored.
pub struct Opts {
    map: Map<String, Value>,
    path: fn(&str) -> Path,
}

fn list(v: Value) -> Vec<Value> {
    match v {
        Value::Array(a) => a,
        v => vec![v],
    }
}

impl Opts {
    pub fn new(map: Map<String, Value>) -> Opts {
        Opts { map, path: Path::new }
    }

    pub fn take(&mut self, k: &str) -> Option<Value> {
        self.map.shift_remove(k)
    }

    pub fn str(&mut self, k: &str) -> Option<String> {
        self.take(k).map(|v| display(&v))
    }

    pub fn need(&mut self, k: &str) -> Result<String> {
        self.str(k).ok_or_else(|| anyhow!("missing required option '{k}'"))
    }

    pub fn bool(&mut self, k: &str, d: bool) -> Result<bool> {
        match self.take(k) {
            None => Ok(d),
            Some(Value::Bool(b)) => Ok(b),
            Some(Value::String(s)) if s == "true" || s == "false" => Ok(s == "true"),
            Some(v) => bail!("option '{k}' must be true or false, got {v}"),
        }
    }

    pub fn num(&mut self, k: &str) -> Result<Option<i64>> {
        self.take(k)
            .map(|v| {
                v.as_i64()
                    .or_else(|| display(&v).parse().ok())
                    .ok_or_else(|| anyhow!("option '{k}' must be a number"))
            })
            .transpose()
    }

    pub fn strs(&mut self, k: &str) -> Vec<String> {
        self.take(k).map(list).unwrap_or_default().iter().map(display).collect()
    }

    fn field(&mut self, k: &str) -> Option<Path> {
        self.str(k).map(|s| (self.path)(&s))
    }

    fn fields(&mut self, k: &str) -> Vec<Path> {
        self.strs(k).iter().map(|s| (self.path)(s)).collect()
    }

    /// A hash, also accepted as a flat list of pairs.
    pub fn pairs(&mut self, k: &str) -> Result<Vec<(String, Value)>> {
        Ok(match self.take(k) {
            None => vec![],
            Some(Value::Object(m)) => m.into_iter().collect(),
            Some(Value::Array(a)) if a.len() % 2 == 0 => {
                a.chunks(2).map(|c| (display(&c[0]), c[1].clone())).collect()
            }
            Some(_) => bail!("option '{k}' must be a hash"),
        })
    }

    fn templates(&mut self, k: &str) -> Result<Vec<(Path, Value)>> {
        Ok(self.pairs(k)?.into_iter().map(|(f, v)| ((self.path)(&f), v)).collect())
    }

    pub fn ignore(&mut self, keys: &[&str]) {
        keys.iter().for_each(|k| {
            self.map.shift_remove(*k);
        });
    }

    pub fn done(self) -> Result<()> {
        match self.map.keys().next() {
            Some(k) => bail!("option '{k}' is unknown or not supported"),
            None => Ok(()),
        }
    }
}

enum Convert {
    Integer,
    Float,
    Str,
    Bool,
    Auto,
}

impl Convert {
    fn new(s: &str) -> Result<Convert> {
        Ok(match s {
            "integer" | "int" | "long" => Convert::Integer,
            "float" | "double" => Convert::Float,
            "string" => Convert::Str,
            "boolean" => Convert::Bool,
            "auto" => Convert::Auto,
            t => bail!("cannot convert to type '{t}'"),
        })
    }

    fn run(&self, v: &Value) -> Option<Value> {
        if let Value::Array(a) = v {
            return a.iter().map(|v| self.run(v)).collect::<Option<Vec<_>>>().map(Value::Array);
        }
        let s = display(v);
        let t = s.trim();
        let float = || t.replace(',', "").parse::<f64>().ok().filter(|f| f.is_finite());
        Some(match self {
            Convert::Integer => match v {
                Value::Bool(b) => json!(i64::from(*b)),
                _ => t.parse::<i64>().map(|i| json!(i)).ok().or_else(|| float().map(|f| json!(f as i64)))?,
            },
            Convert::Float => json!(float()?),
            Convert::Str => json!(s),
            Convert::Bool => match t.to_ascii_lowercase().as_str() {
                "true" | "t" | "yes" | "y" | "1" | "1.0" => json!(true),
                "false" | "f" | "no" | "n" | "0" | "0.0" | "" => json!(false),
                _ => return None,
            },
            Convert::Auto => [Convert::Integer, Convert::Float]
                .iter()
                .find_map(|c| if t.contains('.') && matches!(c, Convert::Integer) { None } else { c.run(v) })
                .or_else(|| (t == "true" || t == "false").then(|| json!(t == "true")))
                .unwrap_or_else(|| v.clone()),
        })
    }
}

enum Mutate {
    /// A default for fields that are null.
    Coerce(Path, Value),
    Const(Path, Value),
    Rename(Path, Path),
    Copy(Path, Path),
    /// Only fields that exist.
    Update(Path, Template),
    Replace(Path, Template),
    Convert(Path, Convert),
    Gsub(Path, regex::Regex, String),
    Text(Path, fn(&str) -> String),
    Split(Path, String),
    Join(Path, String),
    Merge(Path, Path),
}

/// One token of a dissect pattern: the field to fill and the text that ends it.
struct Dissect {
    prefix: String,
    parts: Vec<(DissectKey, String, bool)>,
}

enum DissectKey {
    Skip,
    Set(Path),
    Append(Path),
    /// `%{?name}` and `%{&name}`: the first gives the name of the field the second fills.
    Name(String),
    Value(String),
}

impl Dissect {
    fn new(p: &str, path: fn(&str) -> Path) -> Result<Dissect> {
        let mut parts = Vec::new();
        let mut it = p.split("%{");
        let prefix = it.next().unwrap_or("").to_string();
        for s in it {
            let Some((key, delim)) = s.split_once('}') else { bail!("bad dissect pattern {p:?}") };
            let pad = key.ends_with("->");
            let key = key.trim_end_matches("->").split('/').next().unwrap_or("");
            let key = match key.chars().next() {
                None => DissectKey::Skip,
                Some('+') => DissectKey::Append(path(&key[1..])),
                Some('?' | '*') => DissectKey::Name(key[1..].to_string()),
                Some('&') => DissectKey::Value(key[1..].to_string()),
                _ => DissectKey::Set(path(key)),
            };
            parts.push((key, delim.to_string(), pad));
        }
        Ok(Dissect { prefix, parts })
    }

    fn run(&self, text: &str, sep: &str, e: &mut Event) -> bool {
        let Some(mut rest) = text.strip_prefix(self.prefix.as_str()) else {
            return false;
        };
        let mut found: Vec<(&DissectKey, &str)> = Vec::new();
        for (key, delim, pad) in &self.parts {
            let val = if delim.is_empty() {
                std::mem::take(&mut rest)
            } else {
                let Some(i) = rest.find(delim.as_str()) else {
                    return false;
                };
                let v = &rest[..i];
                rest = &rest[i + delim.len()..];
                while *pad && rest.starts_with(delim.as_str()) {
                    rest = &rest[delim.len()..];
                }
                v
            };
            found.push((key, val));
        }
        for (k, v) in &found {
            match k {
                DissectKey::Skip | DissectKey::Name(_) => {}
                DissectKey::Set(p) => e.set(p, json!(v)),
                DissectKey::Append(p) => {
                    let new = e.text(p).map_or(v.to_string(), |old| format!("{old}{sep}{v}"));
                    e.set(p, json!(new));
                }
                DissectKey::Value(n) => {
                    if let Some((_, name)) =
                        found.iter().find(|(k, _)| matches!(k, DissectKey::Name(m) if m == n))
                    {
                        e.set(&Path::new(name), json!(v));
                    }
                }
            }
        }
        true
    }
}

struct Kv {
    source: Path,
    target: Option<Path>,
    prefix: String,
    field_split: regex::Regex,
    value_split: String,
    include: Vec<String>,
    exclude: Vec<String>,
    trim_key: String,
    trim_value: String,
}

impl Kv {
    fn run(&self, e: &mut Event) -> Outcome {
        let Some(text) = e.text(&self.source) else {
            return Outcome::Skip;
        };
        let b = text.as_bytes();
        let mut found = Vec::new();
        let mut i = 0;
        while i < text.len() {
            // Key: up to a value separator, starting after the last field separator before it.
            let Some(n) = text[i..].find(|c| self.value_split.contains(c)) else {
                break;
            };
            let key = &text[i..i + n];
            let key = self.field_split.find_iter(key).last().map_or(key, |m| &key[m.end()..]);
            i += n + 1;
            let close = match b.get(i) {
                Some(b'"') => Some('"'),
                Some(b'\'') => Some('\''),
                Some(b'[') => Some(']'),
                Some(b'(') => Some(')'),
                _ => None,
            };
            let quoted = close.and_then(|c| text[i + 1..].find(c).map(|n| (i + 1, i + 1 + n)));
            let (start, end, next) = match quoted {
                Some((s, e)) => (s, e, e + 1),
                None => {
                    let end = self.field_split.find(&text[i..]).map_or(text.len(), |m| i + m.start());
                    (i, end, end)
                }
            };
            let key = key.trim().trim_matches(|c| self.trim_key.contains(c));
            let val = text[start..end].trim_matches(|c| self.trim_value.contains(c));
            i = next;
            let keep = !key.is_empty()
                && !val.is_empty()
                && (self.include.is_empty() || self.include.iter().any(|k| k == key))
                && !self.exclude.iter().any(|k| k == key);
            if keep {
                found.push((format!("{}{key}", self.prefix), val.to_string()));
            }
        }
        if found.is_empty() {
            return Outcome::Skip;
        }
        let mut m = match self.target.as_ref().and_then(|t| e.remove(t)) {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        };
        for (k, v) in found {
            match &self.target {
                Some(_) => {
                    m.insert(k, json!(v));
                }
                None => e.set(&Path::new(&k), json!(v)),
            }
        }
        if let Some(t) = &self.target {
            e.set(t, Value::Object(m));
        }
        Outcome::Ok
    }
}

enum Kind {
    Grok {
        rules: Vec<(Path, Vec<Grok>)>,
        overwrite: Vec<Path>,
        break_on_match: bool,
        keep_empty: bool,
        dotted: bool,
    },
    Date {
        source: Path,
        formats: Vec<String>,
        target: Path,
        zone: Zone,
    },
    Mutate(Vec<Mutate>),
    Json {
        source: Path,
        target: Option<Path>,
        skip_invalid: bool,
    },
    Kv(Box<Kv>),
    Dissect {
        rules: Vec<(Path, Dissect)>,
        sep: String,
        convert: Vec<(Path, Convert)>,
    },
    Csv {
        source: Path,
        target: Option<Path>,
        columns: Vec<String>,
        sep: char,
        convert: Vec<(String, Convert)>,
        skip_empty: bool,
    },
    Drop(i64),
    Split {
        field: Path,
        target: Path,
        sep: String,
    },
    Clone(Vec<String>),
    Fingerprint {
        source: Vec<Path>,
        target: Path,
    },
    Translate {
        source: Path,
        target: Path,
        dict: HashMap<String, Value>,
        fallback: Option<Template>,
        replace: bool,
        regex: Vec<(regex::Regex, Value)>,
    },
    UrlDecode(Path),
    Cidr {
        address: Vec<Template>,
        nets: Vec<(std::net::IpAddr, u8)>,
    },
    SyslogPri(Path),
    Truncate(Vec<Path>, usize),
    Prune {
        keep: Vec<regex::Regex>,
        drop: Vec<regex::Regex>,
    },
    Remove {
        fields: Vec<Path>,
        strict: bool,
    },
    Append(Path, Vec<Template>),
    Geoip {
        source: Path,
        target: Path,
        db: geoip::Db,
        /// Classic Logstash names instead of those of the ingest processor.
        classic: bool,
        fields: Vec<String>,
    },
    UserAgent {
        source: Path,
        target: Option<Path>,
        classic: bool,
        fields: Vec<String>,
    },
    Ruby {
        init: Option<Script>,
        code: Script,
        /// `@name` variables, and whether `init` has run.
        kept: parking_lot::Mutex<HashMap<String, Value>>,
        started: std::sync::Once,
    },
    Script {
        code: Script,
        params: Value,
    },
    Foreach(Path, Program),
    Pipeline {
        name: Template,
        ignore_missing: bool,
        engine: Weak<Engine>,
    },
    FailWith(Template),
    Enrich(Box<enrich::Adder>),
    Bytes(Path, Path),
    Sort(Path, Path, bool),
    /// Fields with dots in their names become objects.
    Expand(Option<String>),
    /// Only these fields stay.
    Keep(Vec<Path>),
    /// Only where the field has no value yet.
    Default(Path, Box<Kind>),
    /// Unless the text would be empty.
    NonEmpty(Path, Template),
}

pub enum Outcome {
    /// Did its job: the common options (`add_field`, ...) apply.
    Ok,
    /// Nothing to do.
    Skip,
    Drop,
    Fail(String),
    Many(Vec<Event>),
}

pub struct Filter {
    kind: Kind,
    /// Without this field the filter fails.
    required: Option<Path>,
    /// `if` of an ingest processor.
    only: Option<(Script, Value)>,
    add_field: Vec<(Path, Template)>,
    remove_field: Vec<Path>,
    add_tag: Vec<Template>,
    remove_tag: Vec<String>,
    failure_tags: Vec<String>,
}

fn regexes(v: Vec<String>) -> Result<Vec<regex::Regex>> {
    v.iter().map(|s| regex::Regex::new(s).map_err(Into::into)).collect()
}

fn parse_net(s: &str) -> Result<(std::net::IpAddr, u8)> {
    let (a, b) = s.split_once('/').unwrap_or((s, ""));
    let ip: std::net::IpAddr = a.parse().with_context(|| format!("bad network '{s}'"))?;
    let max = if ip.is_ipv4() { 32 } else { 128 };
    let bits = if b.is_empty() { max } else { b.parse()? };
    if bits > max {
        bail!("bad network '{s}'");
    }
    Ok((ip, bits))
}

/// `\n`, `\t` and `\\` in option values, which the configuration language leaves alone.
fn unescape(s: &str) -> String {
    s.replace("\\n", "\n").replace("\\t", "\t").replace("\\r", "\r")
}

const SUPPORTED: &str = "cidr, clone, csv, date, dissect, drop, fingerprint, geoip, grok, json, kv, mutate, prune, ruby, split, syslog_pri, translate, truncate, urldecode, useragent";

impl Filter {
    pub fn new(p: &Plugin, env: &Env) -> Result<Filter> {
        Self::build(&p.name, Opts::new(p.opts.clone()), env)
            .with_context(|| format!("line {}: filter '{}'", p.line, p.name))
    }

    fn build(name: &str, mut o: Opts, env: &Env) -> Result<Filter> {
        o.ignore(&["id", "enable_metric", "periodic_flush"]);
        let message = |o: &mut Opts, k: &str| o.field(k).unwrap_or_else(|| Path::new("message"));
        let mut failure = o.strs("tag_on_failure");
        let mut fail_default = |t: &str| {
            if failure.is_empty() {
                failure.push(t.to_string());
            }
        };
        let kind = match name {
            "grok" => {
                fail_default("_grokparsefailure");
                o.ignore(&["timeout_millis", "tag_on_timeout", "timeout_scope"]);
                classic(&mut o)?;
                let defs =
                    o.pairs("pattern_definitions")?.into_iter().map(|(k, v)| (k, display(&v))).collect();
                let named = o.bool("named_captures_only", true)?;
                let mut rules = Vec::new();
                for (f, p) in o.pairs("match")? {
                    let g = list(p)
                        .iter()
                        .map(|p| Grok::new(&display(p), &defs, named))
                        .collect::<Result<_>>()?;
                    rules.push(((o.path)(&f), g));
                }
                if rules.is_empty() {
                    bail!("missing required option 'match'");
                }
                Kind::Grok {
                    rules,
                    overwrite: o.fields("overwrite"),
                    break_on_match: o.bool("break_on_match", true)?,
                    keep_empty: o.bool("keep_empty_captures", false)?,
                    dotted: false,
                }
            }
            "date" => {
                fail_default("_dateparsefailure");
                o.ignore(&["locale"]);
                let mut m = o.strs("match").into_iter();
                let Some(source) = m.next() else { bail!("missing required option 'match'") };
                let formats = date_formats(m)?;
                let zone = zone(o.str("timezone"))?;
                let target = o.field("target").unwrap_or_else(|| Path::new("@timestamp"));
                Kind::Date { source: (o.path)(&source), formats, target, zone }
            }
            "mutate" => Kind::Mutate(mutate(&mut o)?),
            "json" => {
                fail_default("_jsonparsefailure");
                Kind::Json {
                    source: (o.path)(&o.need("source")?),
                    target: o.field("target"),
                    skip_invalid: o.bool("skip_on_invalid_json", false)?,
                }
            }
            "kv" => {
                fail_default("_kv_filter_error");
                o.ignore(&["whitespace", "include_brackets", "allow_duplicate_values"]);
                let class = |s: String| {
                    format!("[{}]", s.chars().map(|c| regex::escape(&c.to_string())).collect::<String>())
                };
                let split = match o.str("field_split_pattern") {
                    Some(p) => p,
                    None => format!("{}+", class(o.str("field_split").map_or(" ".into(), |s| unescape(&s)))),
                };
                Kind::Kv(Box::new(Kv {
                    source: message(&mut o, "source"),
                    target: o.field("target"),
                    prefix: o.str("prefix").unwrap_or_default(),
                    field_split: regex::Regex::new(&split)?,
                    value_split: o.str("value_split").unwrap_or_else(|| "=".into()),
                    include: o.strs("include_keys"),
                    exclude: o.strs("exclude_keys"),
                    trim_key: o.str("trim_key").unwrap_or_default(),
                    trim_value: o.str("trim_value").unwrap_or_default(),
                }))
            }
            "dissect" => {
                fail_default("_dissectfailure");
                let path = o.path;
                let rules = o
                    .pairs("mapping")?
                    .into_iter()
                    .map(|(f, p)| Ok((path(&f), Dissect::new(&display(&p), path)?)))
                    .collect::<Result<Vec<_>>>()?;
                if rules.is_empty() {
                    bail!("missing required option 'mapping'");
                }
                let convert = o
                    .pairs("convert_datatype")?
                    .into_iter()
                    .map(|(f, t)| Ok((path(&f), Convert::new(&display(&t))?)))
                    .collect::<Result<_>>()?;
                Kind::Dissect { rules, sep: " ".into(), convert }
            }
            "csv" => {
                fail_default("_csvparsefailure");
                let sep = unescape(&o.str("separator").unwrap_or_else(|| ",".into()));
                let Some(sep) = sep.chars().next().filter(|c| sep.len() == c.len_utf8()) else {
                    bail!("separator must be one character")
                };
                let convert = o
                    .pairs("convert")?
                    .into_iter()
                    .map(|(f, t)| Ok((f, Convert::new(&display(&t))?)))
                    .collect::<Result<_>>()?;
                Kind::Csv {
                    source: message(&mut o, "source"),
                    target: o.field("target"),
                    columns: o.strs("columns"),
                    sep,
                    convert,
                    skip_empty: o.bool("skip_empty_columns", false)?,
                }
            }
            "drop" => Kind::Drop(o.num("percentage")?.unwrap_or(100)),
            "split" => {
                fail_default("_split_type_failure");
                let field = message(&mut o, "field");
                Kind::Split {
                    target: o.field("target").unwrap_or_else(|| field.clone()),
                    field,
                    sep: o.str("terminator").map_or("\n".into(), |s| unescape(&s)),
                }
            }
            "clone" => Kind::Clone(o.strs("clones")),
            "fingerprint" => {
                match o.str("method").as_deref() {
                    None | Some("SHA256") => {}
                    Some(m) => bail!("method '{m}' is not supported, only SHA256"),
                }
                o.ignore(&["concatenate_sources"]);
                let mut source = o.fields("source");
                if source.is_empty() {
                    source.push(Path::new("message"));
                }
                Kind::Fingerprint {
                    source,
                    target: o.field("target").unwrap_or_else(|| Path::new("fingerprint")),
                }
            }
            "translate" => {
                o.ignore(&["exact", "refresh_interval"]);
                let source = o
                    .field("source")
                    .or_else(|| o.field("field"))
                    .ok_or_else(|| anyhow!("missing required option 'source'"))?;
                let target = o
                    .field("target")
                    .or_else(|| o.field("destination"))
                    .unwrap_or_else(|| Path::new("translation"));
                let pairs = o.pairs("dictionary")?;
                let rx = o.bool("regex", false)?;
                let regex = if rx {
                    pairs
                        .iter()
                        .map(|(k, v)| Ok((regex::Regex::new(k)?, v.clone())))
                        .collect::<Result<_>>()?
                } else {
                    vec![]
                };
                Kind::Translate {
                    replace: o.bool("override", source == target)?,
                    source,
                    target,
                    dict: if rx { HashMap::new() } else { pairs.into_iter().collect() },
                    fallback: o.str("fallback").map(|s| Template::new(&s)).transpose()?,
                    regex,
                }
            }
            "urldecode" => {
                fail_default("_urldecodefailure");
                Kind::UrlDecode(message(&mut o, "field"))
            }
            "cidr" => Kind::Cidr {
                address: o.strs("address").iter().map(|s| Template::new(s)).collect::<Result<_>>()?,
                nets: o.strs("network").iter().map(|s| parse_net(s)).collect::<Result<_>>()?,
            },
            "syslog_pri" => {
                Kind::SyslogPri(o.field("syslog_pri_field_name").unwrap_or_else(|| Path::new("syslog_pri")))
            }
            "truncate" => {
                let n = o
                    .num("length_bytes")?
                    .ok_or_else(|| anyhow!("missing required option 'length_bytes'"))?;
                let f = o.fields("fields");
                Kind::Truncate(if f.is_empty() { vec![Path::new("message")] } else { f }, n.max(0) as usize)
            }
            "prune" => Kind::Prune {
                keep: regexes(o.strs("whitelist_names"))?,
                drop: regexes(o.strs("blacklist_names"))?,
            },
            "geoip" => {
                fail_default("_geoip_lookup_failure");
                o.ignore(&["cache_size"]);
                classic(&mut o)?;
                let kind = match o.str("default_database_type").as_deref() {
                    None | Some("City") => "GeoLite2-City.mmdb",
                    Some("ASN") => "GeoLite2-ASN.mmdb",
                    Some(t) => bail!("default_database_type => {t}: expected City or ASN"),
                };
                let db = geoip::Db::new(&env.geoip, &o.str("database").unwrap_or_else(|| kind.into()));
                db.check()?;
                Kind::Geoip {
                    source: (o.path)(&o.need("source")?),
                    target: o.field("target").unwrap_or_else(|| Path::new("geoip")),
                    db,
                    classic: true,
                    fields: o.strs("fields").iter().map(|f| f.to_lowercase()).collect(),
                }
            }
            "useragent" => {
                o.ignore(&["lru_cache_size"]);
                classic(&mut o)?;
                Kind::UserAgent {
                    source: (o.path)(&o.need("source")?),
                    target: o.field("target"),
                    classic: true,
                    fields: vec![],
                }
            }
            "ruby" => {
                if failure.is_empty() {
                    failure = o.strs("tag_on_exception");
                }
                if failure.is_empty() {
                    failure.push("_rubyexception".into());
                }
                if o.str("path").is_some() {
                    bail!("script files (path) are not supported, put the code into 'code'");
                }
                let read = |s: String| script::ruby::parse(&s, scripted::RUBY).map_err(anyhow::Error::msg);
                Kind::Ruby {
                    init: o.str("init").map(read).transpose().context("init")?,
                    code: read(o.need("code")?).context("code")?,
                    kept: Default::default(),
                    started: std::sync::Once::new(),
                }
            }
            _ => bail!("not supported. Available: {SUPPORTED}"),
        };
        let f = Filter {
            kind,
            required: None,
            only: None,
            add_field: o
                .templates("add_field")?
                .into_iter()
                .map(|(p, v)| Ok((p, Template::new(&display(&v))?)))
                .collect::<Result<_>>()?,
            remove_field: o.fields("remove_field"),
            add_tag: o.strs("add_tag").iter().map(|s| Template::new(s)).collect::<Result<_>>()?,
            remove_tag: o.strs("remove_tag"),
            failure_tags: failure,
        };
        o.done()?;
        Ok(f)
    }

    fn bare(kind: Kind) -> Filter {
        Filter {
            kind,
            required: None,
            only: None,
            add_field: vec![],
            remove_field: vec![],
            add_tag: vec![],
            remove_tag: vec![],
            failure_tags: vec![],
        }
    }

    /// Applies what the common options ask for after a success.
    pub fn decorate(&self, e: &mut Event) {
        for (p, t) in &self.add_field {
            let v = json!(t.render(e));
            e.append(p, v);
        }
        self.remove_field.iter().for_each(|p| {
            e.remove(p);
        });
        for t in &self.add_tag {
            let t = t.render(e);
            e.tag(&t);
        }
        self.remove_tag.iter().for_each(|t| e.untag(t));
    }

    pub fn run(&self, e: &mut Event) -> Outcome {
        if let Some((s, params)) = &self.only {
            match scripted::condition(s, e, params) {
                Ok(true) => {}
                Ok(false) => return Outcome::Skip,
                Err(m) => return Outcome::Fail(format!("if: {m}")),
            }
        }
        if let Some(p) = self.required.as_ref().filter(|p| e.get(p).is_none_or(Value::is_null)) {
            return Outcome::Fail(format!("field [{}] not present as part of path", p.name()));
        }
        self.kind.run(e)
    }
}

impl Kind {
    fn run(&self, e: &mut Event) -> Outcome {
        match self {
            Kind::Grok { rules, overwrite, break_on_match, keep_empty, dotted } => {
                let mut hit = false;
                for (field, groks) in rules {
                    let texts = match e.get(field) {
                        None | Some(Value::Null) => continue,
                        Some(Value::Array(a)) => a.iter().map(display).collect(),
                        Some(v) => vec![display(v)],
                    };
                    for t in &texts {
                        for g in groks {
                            let Some(found) = g.run(t, *keep_empty) else {
                                continue;
                            };
                            hit = true;
                            for (name, v) in found {
                                let p = if *dotted { Path::dotted(name) } else { Path::new(name) };
                                if *dotted || overwrite.contains(&p) {
                                    e.set(&p, v)
                                } else {
                                    e.append(&p, v)
                                }
                            }
                            if *break_on_match {
                                return Outcome::Ok;
                            }
                        }
                    }
                }
                if hit {
                    Outcome::Ok
                } else {
                    Outcome::Fail("Provided Grok expressions do not match field value".into())
                }
            }
            Kind::Date { source, formats, target, zone } => {
                let Some(s) = e.text(source) else {
                    return Outcome::Skip;
                };
                let ms = formats.iter().find_map(|f| match f.as_str() {
                    "ISO8601" => dates::parse_iso(&s).map(|ms| {
                        if s.ends_with('Z') || s.get(10..).is_some_and(|t| t.contains(['+', '-'])) {
                            ms
                        } else {
                            zone.from_local(ms)
                        }
                    }),
                    "UNIX" => s.parse::<f64>().ok().map(|f| (f * 1000.0).round() as i64),
                    "UNIX_MS" => s.parse().ok(),
                    f => dates::parse_with(&s, f, *zone),
                });
                match ms {
                    Some(ms) => {
                        e.set(target, json!(dates::format_ms(ms)));
                        Outcome::Ok
                    }
                    None => Outcome::Fail(format!("unable to parse date [{s}]")),
                }
            }
            Kind::Mutate(ops) => {
                for op in ops {
                    if let Err(m) = op.run(e) {
                        return Outcome::Fail(m);
                    }
                }
                Outcome::Ok
            }
            Kind::Json { source, target, skip_invalid } => {
                let Some(s) = e.text(source) else {
                    return Outcome::Skip;
                };
                match (serde_json::from_str::<Value>(&s), target) {
                    (Ok(v), Some(t)) => e.set(t, v),
                    (Ok(Value::Object(m)), None) => m.into_iter().for_each(|(k, v)| {
                        if k == "@timestamp" && v.as_str().and_then(dates::parse_iso).is_none() {
                            return e.tag("_timestampparsefailure");
                        }
                        e.data.insert(k, v);
                    }),
                    _ if *skip_invalid => return Outcome::Skip,
                    (Err(err), _) => return Outcome::Fail(format!("invalid JSON: {err}")),
                    (Ok(_), None) => return Outcome::Fail("JSON is not an object, set a target".into()),
                }
                Outcome::Ok
            }
            Kind::Kv(kv) => kv.run(e),
            Kind::Dissect { rules, sep, convert } => {
                for (f, d) in rules {
                    let Some(s) = e.text(f) else {
                        return Outcome::Skip;
                    };
                    if !d.run(&s, sep, e) {
                        return Outcome::Fail(format!(
                            "Unable to find match for dissect pattern against source: {s}"
                        ));
                    }
                }
                for (p, c) in convert {
                    if let Some(v) = e.get(p).and_then(|v| c.run(v)) {
                        e.set(p, v);
                    }
                }
                Outcome::Ok
            }
            Kind::Csv { source, target, columns, sep, convert, skip_empty } => {
                let Some(s) = e.text(source) else {
                    return Outcome::Skip;
                };
                let Some(cells) = split_csv(&s, *sep) else {
                    return Outcome::Fail("unclosed quote in CSV".into());
                };
                let mut m = Map::new();
                for (i, c) in cells.into_iter().enumerate() {
                    if *skip_empty && c.is_empty() {
                        continue;
                    }
                    let name = columns.get(i).cloned().unwrap_or_else(|| format!("column{}", i + 1));
                    let conv = convert.iter().find(|(f, _)| *f == name).and_then(|(_, t)| t.run(&json!(c)));
                    m.insert(name, conv.unwrap_or(Value::String(c)));
                }
                match target {
                    Some(t) => e.set(t, Value::Object(m)),
                    None => m.into_iter().for_each(|(k, v)| e.set(&Path::new(&k), v)),
                }
                Outcome::Ok
            }
            Kind::Drop(pct) => {
                if *pct >= 100
                    || (crate::sketch::mix(dates::now_ms() as u64 ^ e.data.len() as u64) % 100) < *pct as u64
                {
                    Outcome::Drop
                } else {
                    Outcome::Skip
                }
            }
            Kind::Split { field, target, sep } => {
                let parts: Vec<Value> = match e.get(field) {
                    Some(Value::Array(a)) => a.clone(),
                    Some(Value::String(s)) => {
                        s.split(sep.as_str()).filter(|s| !s.is_empty()).map(|s| json!(s)).collect()
                    }
                    _ => return Outcome::Fail("only strings and arrays can be split".into()),
                };
                e.remove(field);
                Outcome::Many(
                    parts
                        .into_iter()
                        .map(|v| {
                            let mut n = e.clone();
                            n.set(target, v);
                            n
                        })
                        .collect(),
                )
            }
            Kind::Clone(types) => {
                let mut out = vec![e.clone()];
                out.extend(types.iter().map(|t| {
                    let mut n = e.clone();
                    n.data.insert("type".into(), json!(t));
                    n
                }));
                Outcome::Many(out)
            }
            Kind::Fingerprint { source, target } => {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                for p in source {
                    h.update(p.name());
                    h.update([0]);
                    h.update(e.text(p).unwrap_or_default());
                    h.update([0]);
                }
                let hex: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
                e.set(target, json!(hex));
                Outcome::Ok
            }
            Kind::Translate { source, target, dict, fallback, replace, regex } => {
                let Some(s) = e.text(source) else {
                    return Outcome::Skip;
                };
                if !replace && e.get(target).is_some() {
                    return Outcome::Skip;
                }
                let hit = dict.get(&s).or_else(|| regex.iter().find(|(r, _)| r.is_match(&s)).map(|(_, v)| v));
                match hit.cloned().or_else(|| fallback.as_ref().map(|f| json!(f.render(e)))) {
                    Some(v) => {
                        e.set(target, v);
                        Outcome::Ok
                    }
                    None => Outcome::Skip,
                }
            }
            Kind::UrlDecode(p) => {
                let Some(s) = e.text(p) else {
                    return Outcome::Skip;
                };
                match url_decode(&s, false) {
                    Some(d) => {
                        e.set(p, json!(d));
                        Outcome::Ok
                    }
                    None => Outcome::Fail("invalid percent-encoding".into()),
                }
            }
            Kind::Cidr { address, nets } => {
                let hit = address
                    .iter()
                    .filter_map(|t| t.render(e).parse().ok())
                    .any(|ip| nets.iter().any(|(n, b)| crate::query::in_net(ip, *n, *b)));
                if hit {
                    Outcome::Ok
                } else {
                    Outcome::Skip
                }
            }
            Kind::SyslogPri(p) => {
                let pri = e.text(p).and_then(|s| s.parse().ok()).unwrap_or(13);
                syslog_labels(pri, "syslog_facility", "syslog_severity", "_code", e);
                Outcome::Ok
            }
            Kind::Truncate(fields, n) => {
                for p in fields {
                    if let Some(Value::String(s)) = e.get(p) {
                        if s.len() > *n {
                            let end = (0..=*n).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0);
                            let v = json!(s[..end]);
                            e.set(p, v);
                        }
                    }
                }
                Outcome::Ok
            }
            Kind::Prune { keep, drop } => {
                e.data.retain(|k, _| {
                    k == "@timestamp"
                        || ((keep.is_empty() || keep.iter().any(|r| r.is_match(k)))
                            && !drop.iter().any(|r| r.is_match(k)))
                });
                Outcome::Ok
            }
            Kind::Remove { fields, strict } => {
                for f in fields {
                    if e.remove(f).is_none() && *strict {
                        return Outcome::Fail(format!("field [{}] not present as part of path", f.name()));
                    }
                }
                Outcome::Ok
            }
            Kind::Append(p, vals) => {
                for t in vals {
                    let v = json!(t.render(e));
                    e.append(p, v);
                }
                if let Some(v) = e.get(p).filter(|v| !v.is_array()).cloned() {
                    e.set(p, json!([v]));
                }
                Outcome::Ok
            }
            Kind::Geoip { source, target, db, classic, fields } => {
                let Some(v) = e.get(source).filter(|v| !v.is_null()).cloned() else {
                    return if *classic { Outcome::Fail("no address".into()) } else { Outcome::Skip };
                };
                if !*classic && !db.exists() {
                    // Documents should not get lost because a database is not there yet.
                    e.tag("_geoip_database_unavailable");
                    return Outcome::Skip;
                }
                let mut found = Map::new();
                for a in list(v) {
                    let text = display(&a);
                    let Ok(ip) = text.trim().parse() else {
                        if *classic {
                            continue;
                        }
                        return Outcome::Fail(format!("'{text}' is not an IP string literal."));
                    };
                    match if *classic { db.logstash(ip) } else { db.lookup(ip) } {
                        Ok(m) => found = m,
                        Err(err) => return Outcome::Fail(format!("{err:#}")),
                    }
                    if !found.is_empty() {
                        break;
                    }
                }
                if !fields.is_empty() {
                    found.retain(|k, _| fields.contains(k));
                } else if !*classic {
                    found.retain(|k, _| db.default_properties().contains(&k.as_str()));
                }
                if found.is_empty() {
                    return if *classic { Outcome::Fail("address not found".into()) } else { Outcome::Skip };
                }
                e.set(target, Value::Object(found));
                Outcome::Ok
            }
            Kind::UserAgent { source, target, classic, fields } => {
                let Some(s) = e.text(source).filter(|s| !s.is_empty()) else {
                    return Outcome::Skip;
                };
                let a = crate::agent::parse(&s);
                let mut m = if *classic { a.logstash() } else { a.ecs(&s) };
                if !fields.is_empty() {
                    m.retain(|k, _| fields.contains(k));
                }
                match target {
                    Some(t) => e.set(t, Value::Object(m)),
                    None => e.data.extend(m),
                }
                Outcome::Ok
            }
            Kind::Ruby { init, code, kept, started } => {
                let mut failed = None;
                started.call_once(|| {
                    if let Some(i) = init {
                        failed = scripted::ruby(i, &mut Event::default(), kept).err();
                    }
                });
                if let Some(m) = failed {
                    eprintln!("error: ruby filter: init: {m}");
                }
                match scripted::ruby(code, e, kept) {
                    Ok(r) if r.more.is_empty() => {
                        if r.cancelled {
                            Outcome::Drop
                        } else {
                            Outcome::Ok
                        }
                    }
                    Ok(mut r) => {
                        if !r.cancelled {
                            r.more.insert(0, std::mem::take(e));
                        }
                        Outcome::Many(r.more)
                    }
                    Err(m) => {
                        use std::sync::atomic::{AtomicU64, Ordering};
                        static SAID: AtomicU64 = AtomicU64::new(0);
                        // The same mistake for every event would fill the disk.
                        if SAID.fetch_add(1, Ordering::Relaxed) < 20 {
                            eprintln!("error: ruby filter: {m}");
                        }
                        Outcome::Fail(m)
                    }
                }
            }
            Kind::Script { code, params } => match scripted::ingest(code, e, params) {
                Ok(()) => Outcome::Ok,
                Err(m) => Outcome::Fail(m),
            },
            Kind::Foreach(p, inner) => {
                let Some(v) = e.get(p).cloned() else { return Outcome::Skip };
                let value = Path::dotted("_ingest._value");
                let mut out = Vec::new();
                let pairs: Vec<Value> = match &v {
                    Value::Array(a) => a.clone(),
                    Value::Object(o) => o.iter().map(|(k, v)| json!({"key": k, "value": v})).collect(),
                    _ => return Outcome::Fail(format!("field [{}] is not a list or object", p.name())),
                };
                for x in pairs {
                    e.set(&value, x);
                    let mut r = Vec::new();
                    if let Err(m) = inner.one(std::mem::take(e), 0, &mut r) {
                        return Outcome::Fail(m);
                    }
                    let Some(n) = r.pop() else { return Outcome::Drop };
                    *e = n;
                    out.extend(e.remove(&value));
                }
                let new = match v {
                    Value::Array(_) => Value::Array(out),
                    _ => out
                        .into_iter()
                        .filter_map(|mut v| Some((display(v.get("key")?), v.get_mut("value")?.take())))
                        .collect::<Map<_, _>>()
                        .into(),
                };
                e.set(p, new);
                Outcome::Ok
            }
            Kind::Pipeline { name, ignore_missing, engine } => {
                thread_local!(static DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
                let name = name.render(e);
                let Some(engine) = engine.upgrade() else { return Outcome::Fail("no pipelines here".into()) };
                if *ignore_missing && engine.state_get("ingest_pipeline", &name).is_none() {
                    return Outcome::Skip;
                }
                let p = match crate::ingest::pipeline(&engine, &name) {
                    Ok(p) => p,
                    Err(m) => return Outcome::Fail(format!("{m:#}")),
                };
                if DEPTH.get() >= 10 {
                    return Outcome::Fail(format!("Cycle detected for pipeline: {name}"));
                }
                DEPTH.set(DEPTH.get() + 1);
                let mut r = Vec::new();
                let done = p.0.one(std::mem::take(e), 0, &mut r);
                DEPTH.set(DEPTH.get() - 1);
                match (done, r.pop()) {
                    (Err(m), _) => Outcome::Fail(m),
                    (_, None) => Outcome::Drop,
                    (_, Some(n)) => {
                        *e = n;
                        Outcome::Ok
                    }
                }
            }
            Kind::Enrich(a) => match a.run(e) {
                Ok(true) => Outcome::Ok,
                Ok(false) => Outcome::Skip,
                Err(m) => Outcome::Fail(m),
            },
            Kind::FailWith(t) => Outcome::Fail(t.render(e)),
            Kind::Bytes(p, to) => {
                let Some(s) = e.text(p) else { return Outcome::Skip };
                let t = s.trim().to_lowercase();
                let n = t.trim_end_matches(|c: char| c.is_ascii_alphabetic());
                let unit = match &t[n.len()..] {
                    "b" | "" => 0,
                    "kb" | "k" => 10,
                    "mb" | "m" => 20,
                    "gb" | "g" => 30,
                    "tb" | "t" => 40,
                    "pb" | "p" => 50,
                    _ => return Outcome::Fail(format!("failed to parse [{s}] as a size")),
                };
                match n.trim().parse::<f64>() {
                    Ok(v) => {
                        e.set(to, json!((v * 2f64.powi(unit)) as i64));
                        Outcome::Ok
                    }
                    Err(_) => Outcome::Fail(format!("failed to parse [{s}] as a size")),
                }
            }
            Kind::Sort(p, to, desc) => {
                let Some(Value::Array(a)) = e.get(p) else {
                    return Outcome::Fail(format!("field [{}] is not a list", p.name()));
                };
                let mut a = a.clone();
                a.sort_by(|x, y| match (x.as_f64(), y.as_f64()) {
                    (Some(x), Some(y)) => x.total_cmp(&y),
                    _ => display(x).cmp(&display(y)),
                });
                if *desc {
                    a.reverse();
                }
                e.set(to, Value::Array(a));
                Outcome::Ok
            }
            Kind::Expand(only) => {
                let dotted: Vec<String> = e
                    .data
                    .keys()
                    .filter(|k| k.contains('.') && only.as_ref().is_none_or(|o| o == *k))
                    .cloned()
                    .collect();
                for k in dotted {
                    if let Some(v) = e.data.shift_remove(&k) {
                        e.append(&Path::dotted(&k), v);
                    }
                }
                Outcome::Ok
            }
            Kind::Keep(fields) => {
                let old = e.clone();
                e.data.clear();
                for f in fields {
                    if let Some(v) = old.get(f) {
                        e.set(f, v.clone());
                    }
                }
                Outcome::Ok
            }
            Kind::Default(p, k) => match e.get(p) {
                None | Some(Value::Null) => k.run(e),
                _ => Outcome::Skip,
            },
            Kind::NonEmpty(p, t) => {
                let s = t.render(e);
                if !s.is_empty() {
                    e.set(p, json!(s));
                }
                Outcome::Ok
            }
        }
    }
}

/// Only the names of fields from before the Elastic Common Schema.
fn classic(o: &mut Opts) -> Result<()> {
    match o.str("ecs_compatibility").as_deref() {
        None | Some("disabled") => Ok(()),
        Some(v) => bail!("ecs_compatibility => {v} is not supported, only the classic field names"),
    }
}

fn zone(name: Option<String>) -> Result<Zone> {
    name.map_or(Ok(Zone::UTC), |z| Zone::parse(&z).ok_or_else(|| anyhow!("unknown timezone '{z}'")))
}

fn date_formats(m: impl Iterator<Item = String>) -> Result<Vec<String>> {
    let f: Vec<String> = m
        .map(|f| match f.as_str() {
            "ISO8601" | "UNIX" | "UNIX_MS" => f,
            _ => dates::joda_to_chrono(&f),
        })
        .collect();
    if f.is_empty() {
        bail!("no date format given");
    }
    Ok(f)
}

/// The operations run in the fixed order Logstash documents.
fn mutate(o: &mut Opts) -> Result<Vec<Mutate>> {
    let mut v = Vec::new();
    let path = o.path;
    v.extend(o.templates("coerce")?.into_iter().map(|(p, d)| Mutate::Coerce(p, d)));
    v.extend(o.pairs("rename")?.into_iter().map(|(a, b)| Mutate::Rename(path(&a), path(&display(&b)))));
    for (p, t) in o.templates("update")? {
        v.push(Mutate::Update(p, Template::new(&display(&t))?));
    }
    for (p, t) in o.templates("replace")? {
        v.push(Mutate::Replace(p, Template::new(&display(&t))?));
    }
    for (p, t) in o.templates("convert")? {
        v.push(Mutate::Convert(p, Convert::new(&display(&t))?));
    }
    let g = o.strs("gsub");
    if g.len() % 3 != 0 {
        bail!("gsub needs groups of field, pattern, replacement");
    }
    // Ruby writes groups as \1, the regex crate as ${1}.
    let groups = regex::Regex::new(r"\\(\d)").unwrap();
    for c in g.chunks(3) {
        let rep = groups.replace_all(&c[2].replace('$', "$$"), "$${$1}").into_owned();
        v.push(Mutate::Gsub(path(&c[0]), regex::Regex::new(&c[1])?, unescape(&rep)));
    }
    type TextFn = fn(&str) -> String;
    let text: [(&str, TextFn); 4] = [
        ("uppercase", |s| s.to_uppercase()),
        ("capitalize", |s| {
            let mut c = s.chars();
            c.next()
                .map_or(String::new(), |f| f.to_uppercase().chain(c.flat_map(char::to_lowercase)).collect())
        }),
        ("lowercase", |s| s.to_lowercase()),
        ("strip", |s| s.trim().to_string()),
    ];
    for (k, f) in text {
        v.extend(o.fields(k).into_iter().map(|p| Mutate::Text(p, f)));
    }
    v.extend(o.templates("split")?.into_iter().map(|(p, s)| Mutate::Split(p, unescape(&display(&s)))));
    v.extend(o.templates("join")?.into_iter().map(|(p, s)| Mutate::Join(p, unescape(&display(&s)))));
    v.extend(o.pairs("merge")?.into_iter().map(|(a, b)| Mutate::Merge(path(&a), path(&display(&b)))));
    v.extend(o.pairs("copy")?.into_iter().map(|(a, b)| Mutate::Copy(path(&a), path(&display(&b)))));
    Ok(v)
}

impl Mutate {
    fn run(&self, e: &mut Event) -> Result<(), String> {
        match self {
            Mutate::Coerce(p, d) => {
                if e.get(p).is_some_and(Value::is_null) {
                    e.set(p, d.clone());
                }
            }
            Mutate::Const(p, v) => e.set(p, v.clone()),
            Mutate::Rename(a, b) => {
                if let Some(v) = e.remove(a) {
                    e.set(b, v);
                }
            }
            Mutate::Copy(a, b) => {
                if let Some(v) = e.get(a).cloned() {
                    e.set(b, v);
                }
            }
            Mutate::Update(p, t) => {
                if e.get(p).is_some() {
                    let v = json!(t.render(e));
                    e.set(p, v);
                }
            }
            Mutate::Replace(p, t) => {
                let v = json!(t.render(e));
                e.set(p, v);
            }
            Mutate::Convert(p, c) => {
                if let Some(v) = e.get(p).filter(|v| !v.is_null()) {
                    let v = c.run(v).ok_or_else(|| format!("cannot convert [{}]: {v}", p.name()))?;
                    e.set(p, v);
                }
            }
            Mutate::Gsub(p, r, to) => Self::each(e, p, |s| r.replace_all(s, to.as_str()).into_owned()),
            Mutate::Text(p, f) => Self::each(e, p, f),
            Mutate::Split(p, sep) => {
                if let Some(Value::String(s)) = e.get(p) {
                    let v = json!(s.split(sep.as_str()).collect::<Vec<_>>());
                    e.set(p, v);
                }
            }
            Mutate::Join(p, sep) => {
                if let Some(Value::Array(a)) = e.get(p) {
                    let v = json!(a.iter().map(display).collect::<Vec<_>>().join(sep));
                    e.set(p, v);
                }
            }
            Mutate::Merge(into, from) => {
                if let Some(v) = e.get(from).cloned() {
                    list(v).into_iter().for_each(|v| e.append(into, v));
                }
            }
        }
        Ok(())
    }

    fn each(e: &mut Event, p: &Path, f: impl Fn(&str) -> String) {
        let v = match e.get(p) {
            Some(Value::String(s)) => json!(f(s)),
            Some(Value::Array(a)) => {
                a.iter().map(|v| v.as_str().map_or(v.clone(), |s| json!(f(s)))).collect()
            }
            _ => return,
        };
        e.set(p, v);
    }
}

pub fn url_decode(s: &str, plus: bool) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                out.push(u8::from_str_radix(s.get(i + 1..i + 3)?, 16).ok()?);
                i += 2;
            }
            b'+' if plus => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn split_csv(s: &str, sep: char) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '"' if quoted && it.peek() == Some(&'"') => {
                cur.push('"');
                it.next();
            }
            '"' if quoted => quoted = false,
            '"' if cur.is_empty() => quoted = true,
            c if c == sep && !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    (!quoted).then_some(out)
}

pub fn syslog_labels(pri: u32, facility: &str, severity: &str, code: &str, e: &mut Event) {
    const F: [&str; 24] = [
        "kernel",
        "user-level",
        "mail",
        "daemon",
        "security/authorization",
        "syslogd",
        "line printer",
        "network news",
        "uucp",
        "clock",
        "security/authorization",
        "ftp",
        "ntp",
        "log audit",
        "log alert",
        "clock",
        "local0",
        "local1",
        "local2",
        "local3",
        "local4",
        "local5",
        "local6",
        "local7",
    ];
    const S: [&str; 8] =
        ["emergency", "alert", "critical", "error", "warning", "notice", "informational", "debug"];
    let (f, s) = ((pri >> 3) as usize, (pri & 7) as usize);
    let label = if code.is_empty() { "_label" } else { "" };
    e.data.insert(format!("{facility}{code}"), json!(f));
    e.data.insert(format!("{severity}{code}"), json!(s));
    e.data.insert(format!("{facility}{label}"), json!(F.get(f).unwrap_or(&"unknown")));
    e.data.insert(format!("{severity}{label}"), json!(S[s]));
}

/// A filter in a program, with what to do when it fails.
enum Step {
    Filter(Box<Filter>, OnFail),
    If(Vec<(Cond, Program)>, Program),
}

enum OnFail {
    /// Logstash: add tags and carry on.
    Tag,
    Ignore,
    /// Ingest pipelines: refuse the document.
    Reject,
    Run(Program),
}

#[derive(Default)]
pub struct Program(Vec<Step>);

impl Program {
    pub fn new(stmts: &[Stmt], env: &Env) -> Result<Program> {
        let mut out = Vec::new();
        for s in stmts {
            out.push(match s {
                Stmt::Plugin(p) => Step::Filter(Box::new(Filter::new(p, env)?), OnFail::Tag),
                Stmt::If(arms, other) => Step::If(
                    arms.iter()
                        .map(|(c, b)| Ok((c.clone(), Program::new(b, env)?)))
                        .collect::<Result<_>>()?,
                    Program::new(other, env)?,
                ),
            });
        }
        Ok(Program(out))
    }

    /// Runs the program. Events may be dropped or multiplied.
    pub fn run(&self, events: Vec<Event>) -> Result<Vec<Event>, String> {
        let mut out = Vec::with_capacity(events.len());
        for e in events {
            self.one(e, 0, &mut out)?;
        }
        Ok(out)
    }

    fn one(&self, mut e: Event, from: usize, out: &mut Vec<Event>) -> Result<(), String> {
        for (i, step) in self.0.iter().enumerate().skip(from) {
            match step {
                Step::Filter(f, on_fail) => match f.run(&mut e) {
                    Outcome::Ok => f.decorate(&mut e),
                    Outcome::Skip => {}
                    Outcome::Drop => return Ok(()),
                    Outcome::Fail(m) => match on_fail {
                        OnFail::Tag => f.failure_tags.iter().for_each(|t| e.tag(t)),
                        OnFail::Ignore => {}
                        OnFail::Reject => return Err(m),
                        OnFail::Run(p) => {
                            e.set(&Path::dotted("_ingest.on_failure_message"), json!(m));
                            let mut v = Vec::new();
                            p.one(e, 0, &mut v)?;
                            for e in v {
                                self.one(e, i + 1, out)?;
                            }
                            return Ok(());
                        }
                    },
                    Outcome::Many(v) => {
                        for mut e in v {
                            f.decorate(&mut e);
                            self.one(e, i + 1, out)?;
                        }
                        return Ok(());
                    }
                },
                Step::If(arms, other) => {
                    let body = arms.iter().find(|(c, _)| eval(c, &e)).map_or(other, |(_, b)| b);
                    let mut v = Vec::new();
                    body.one(e, 0, &mut v)?;
                    // The usual case: one event in, one out.
                    if v.len() != 1 {
                        for e in v {
                            self.one(e, i + 1, out)?;
                        }
                        return Ok(());
                    }
                    e = v.pop().unwrap();
                }
            }
        }
        out.push(e);
        Ok(())
    }
}

pub fn eval(c: &Cond, e: &Event) -> bool {
    match c {
        Cond::And(a, b) => eval(a, e) && eval(b, e),
        Cond::Or(a, b) => eval(a, e) || eval(b, e),
        Cond::Not(a) => !eval(a, e),
        Cond::Truthy(v) => !matches!(value(v, e), None | Some(Value::Null | Value::Bool(false))),
        Cond::Match(v, r) => match value(v, e) {
            Some(Value::Array(a)) => a.iter().any(|v| r.is_match(&display(v))),
            Some(Value::Null) | None => false,
            Some(v) => r.is_match(&display(&v)),
        },
        Cond::In(l, r) => {
            let Some(l) = value(l, e) else { return false };
            match value(r, e) {
                Some(Value::Array(a)) => a.contains(&l),
                Some(Value::String(s)) => l.as_str().is_some_and(|l| s.contains(l)),
                Some(v) => v == l,
                None => false,
            }
        }
        Cond::Cmp(l, op, r) => {
            let (l, r) = (value(l, e), value(r, e));
            let num = |v: &Option<Value>| v.as_ref().and_then(Value::as_f64);
            let ord = match (num(&l), num(&r)) {
                (Some(a), Some(b)) => a.partial_cmp(&b),
                _ => match (&l, &r) {
                    (Some(Value::String(a)), Some(Value::String(b))) => Some(a.cmp(b)),
                    _ => (l == r).then_some(std::cmp::Ordering::Equal),
                },
            };
            match op {
                CmpOp::Eq => ord.is_some_and(|o| o.is_eq()),
                CmpOp::Ne => ord.is_none_or(|o| o.is_ne()),
                CmpOp::Lt => ord.is_some_and(|o| o.is_lt()),
                CmpOp::Le => ord.is_some_and(|o| o.is_le()),
                CmpOp::Gt => ord.is_some_and(|o| o.is_gt()),
                CmpOp::Ge => ord.is_some_and(|o| o.is_ge()),
            }
        }
    }
}

fn value(v: &RVal, e: &Event) -> Option<Value> {
    match v {
        RVal::Field(f) => e.get(&Path::new(f)).cloned(),
        RVal::Lit(v) => Some(v.clone()),
        RVal::List(l) => Some(Value::Array(l.iter().filter_map(|v| value(v, e)).collect())),
    }
}

/// An Elasticsearch ingest pipeline.
pub struct Ingest(Program);

/// A document on its way through ingest pipelines: `_index` and `_id` are in `meta`.
pub fn ingested(doc: Map<String, Value>, index: &str, id: Option<&str>) -> Event {
    let now = dates::format_ms(dates::now_ms());
    let mut meta = Map::new();
    meta.insert("_index".into(), json!(index));
    meta.insert("_id".into(), json!(id));
    meta.insert("_ingest".into(), json!({"timestamp": now}));
    // `Event::from_map` would add a timestamp, which Elasticsearch does not do.
    Event { data: doc, meta }
}

impl Ingest {
    pub fn new(body: &Value, env: &Env) -> Result<Ingest> {
        let Some(list) = body.get("processors").and_then(Value::as_array) else {
            bail!("[processors] required property is missing");
        };
        let mut p = processors(list, env)?;
        if let Some(h) = body.get("on_failure").and_then(Value::as_array) {
            for s in &mut p.0 {
                if let Step::Filter(_, f @ OnFail::Reject) = s {
                    *f = OnFail::Run(processors(h, env)?);
                }
            }
        }
        Ok(Ingest(p))
    }

    /// `None` when the document was dropped.
    pub fn run(&self, doc: Event) -> Result<Option<Event>, String> {
        Ok(self.0.run(vec![doc])?.pop())
    }
}

fn processors(list: &[Value], env: &Env) -> Result<Program> {
    let mut out = Vec::new();
    for p in list {
        let Some((name, body)) = p.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next()) else {
            bail!("each processor must be an object with one key");
        };
        let Some(body) = body.as_object() else { bail!("[{name}] must be an object") };
        out.push(processor(name, body.clone(), env).with_context(|| format!("processor [{name}]"))?);
    }
    Ok(Program(out))
}

/// Compiles a script given in JSON.
fn painless(v: &Value, env: &Env) -> Result<(Script, Value)> {
    let stored = |id: &str| env.engine.upgrade()?.state_get("script", id);
    let g = scripted::given(v, stored).map_err(anyhow::Error::msg)?;
    Ok((script::painless::parse(&g.source, scripted::INGEST, &[]).map_err(anyhow::Error::msg)?, g.params))
}

/// Whether a processor uses what a policy copied, as far as older nodes know such processors.
fn enriches(name: &str) -> bool {
    name == "enrich" && enrich::is_known()
}

/// The processor `enrich`, which is checked like in Elasticsearch.
fn adder(o: &mut Opts, env: &Env, ignore_missing: bool) -> Result<enrich::Adder> {
    let need = |v: Option<Value>, k: &str| match v {
        Some(Value::String(s)) => Ok(s),
        Some(v) => bail!("[{k}] property isn't a string, but [{v}]"),
        None => bail!("[{k}] required property is missing"),
    };
    let policy = need(o.take("policy_name"), "policy_name")?;
    let field = Template::mustache(&need(o.take("field"), "field")?)?;
    let target = Template::mustache(&need(o.take("target_field"), "target_field")?)?;
    let max = match o.take("max_matches") {
        None => 1,
        Some(v) => {
            let n = v.as_i64().or_else(|| v.as_str()?.parse().ok());
            n.ok_or_else(|| {
                anyhow!("[max_matches] property cannot be converted to an int [{}]", display(&v))
            })?
        }
    };
    if !(1..=128).contains(&max) {
        bail!("[max_matches] should be between 1 and 128");
    }
    let replace = o.bool("override", true)?;
    let a = enrich::Adder {
        engine: env.engine.clone(),
        policy,
        field,
        target,
        ignore_missing,
        replace,
        max: max as usize,
    };
    a.check()?;
    Ok(a)
}

fn processor(name: &str, mut body: Map<String, Value>, env: &Env) -> Result<Step> {
    let script = body.clone();
    // These may be templates, which are looked at when it is clear what they are for.
    let mut own = Map::new();
    if enriches(name) {
        own = ["field", "target_field"].iter().filter_map(|k| body.shift_remove_entry(*k)).collect();
    }
    let mut o = Opts { map: body, path: Path::dotted };
    let only = o.take("if").map(|v| painless(&v, env)).transpose().context("if")?;
    o.ignore(&["tag", "description"]);
    let ignore_failure = o.bool("ignore_failure", false)?;
    let on_failure =
        o.take("on_failure").and_then(|v| v.as_array().map(|a| processors(a, env))).transpose()?;
    let ignore_missing = o.bool("ignore_missing", false)?;
    // `remove` takes several.
    let several = if name == "remove" { o.fields("field") } else { vec![] };
    let field = o.field("field");
    let need = || field.clone().ok_or_else(|| anyhow!("[field] required property is missing"));
    let target = o.field("target_field");
    let copy_first = |v: Mutate| -> Result<Kind> {
        let mut ops = vec![];
        if let Some(t) = &target {
            ops.push(Mutate::Copy(need()?, t.clone()));
        }
        ops.push(v);
        Ok(Kind::Mutate(ops))
    };
    let to = || target.clone().map_or_else(need, Ok);
    let kind = match name {
        "set" => {
            o.ignore(&["media_type"]);
            let replace = o.bool("override", true)?;
            let some = o.bool("ignore_empty_value", false)?;
            let k = match (o.take("value"), o.field("copy_from")) {
                (Some(Value::String(s)), None) if some => Kind::NonEmpty(need()?, Template::mustache(&s)?),
                (Some(Value::String(s)), None) => {
                    Kind::Mutate(vec![Mutate::Replace(need()?, Template::mustache(&s)?)])
                }
                (Some(v), None) => Kind::Mutate(vec![Mutate::Const(need()?, v)]),
                (None, Some(c)) => Kind::Mutate(vec![Mutate::Copy(c, need()?)]),
                _ => bail!("[value] required property is missing"),
            };
            if replace {
                k
            } else {
                Kind::Default(need()?, Box::new(k))
            }
        }
        "append" => {
            let vals = list(o.take("value").ok_or_else(|| anyhow!("[value] required property is missing"))?);
            Kind::Append(
                need()?,
                vals.iter().map(|v| Template::mustache(&display(v))).collect::<Result<_>>()?,
            )
        }
        "remove" => {
            let keep = o.fields("keep");
            match (several.is_empty(), keep.is_empty()) {
                (false, true) => Kind::Remove { fields: several, strict: !ignore_missing },
                (true, false) => Kind::Keep(keep),
                _ => bail!("[field] or [keep] is required"),
            }
        }
        "rename" => Kind::Mutate(vec![Mutate::Rename(
            need()?,
            target.clone().ok_or_else(|| anyhow!("[target_field] is missing"))?,
        )]),
        "lowercase" => copy_first(Mutate::Text(to()?, |s| s.to_lowercase()))?,
        "uppercase" => copy_first(Mutate::Text(to()?, |s| s.to_uppercase()))?,
        "trim" => copy_first(Mutate::Text(to()?, |s| s.trim().to_string()))?,
        "convert" => {
            let t = Convert::new(&o.need("type")?)?;
            copy_first(Mutate::Convert(to()?, t))?
        }
        "gsub" => {
            let (p, r) = (regex::Regex::new(&o.need("pattern")?)?, o.need("replacement")?);
            copy_first(Mutate::Gsub(to()?, p, r))?
        }
        "split" => {
            let s = o.need("separator")?;
            copy_first(Mutate::Split(to()?, s))?
        }
        "join" => {
            let s = o.need("separator")?;
            copy_first(Mutate::Join(to()?, s))?
        }
        "drop" => Kind::Drop(100),
        "json" => {
            let root = o.bool("add_to_root", false)?;
            Kind::Json { source: need()?, target: if root { None } else { Some(to()?) }, skip_invalid: false }
        }
        "date" => {
            let f = o.strs("formats").into_iter().map(|f| f.trim_matches('\'').to_string());
            let zone = zone(o.str("timezone"))?;
            o.ignore(&["locale"]);
            Kind::Date {
                source: need()?,
                formats: date_formats(f)?,
                target: target.clone().unwrap_or_else(|| Path::new("@timestamp")),
                zone,
            }
        }
        "grok" => {
            let defs = o.pairs("pattern_definitions")?.into_iter().map(|(k, v)| (k, display(&v))).collect();
            let g = o.strs("patterns").iter().map(|p| Grok::new(p, &defs, true)).collect::<Result<_>>()?;
            Kind::Grok {
                rules: vec![(need()?, g)],
                overwrite: vec![],
                break_on_match: true,
                keep_empty: false,
                dotted: true,
            }
        }
        "dissect" => {
            let d = Dissect::new(&o.need("pattern")?, Path::dotted)?;
            Kind::Dissect {
                rules: vec![(need()?, d)],
                sep: o.str("append_separator").unwrap_or_default(),
                convert: vec![],
            }
        }
        "kv" => Kind::Kv(Box::new(Kv {
            source: need()?,
            target: target.clone(),
            prefix: o.str("prefix").unwrap_or_default(),
            field_split: regex::Regex::new(&o.need("field_split")?)?,
            value_split: o.need("value_split")?,
            include: o.strs("include_keys"),
            exclude: o.strs("exclude_keys"),
            trim_key: o.str("trim_key").unwrap_or_default(),
            trim_value: o.str("trim_value").unwrap_or_default(),
        })),
        "script" => {
            o.ignore(&["source", "inline", "id", "lang", "params"]);
            let (code, params) = painless(&Value::Object(script), env)?;
            Kind::Script { code, params }
        }
        "geoip" | "ip_location" => {
            o.ignore(&["first_only", "download_database_on_pipeline_creation"]);
            let db = geoip::Db::new(
                &env.geoip,
                &o.str("database_file").unwrap_or_else(|| "GeoLite2-City.mmdb".into()),
            );
            Kind::Geoip {
                source: need()?,
                target: target.clone().unwrap_or_else(|| Path::dotted(name)),
                db,
                classic: false,
                fields: o.strs("properties").iter().map(|p| p.to_lowercase()).collect(),
            }
        }
        "user_agent" => {
            o.ignore(&["extract_device_type"]);
            Kind::UserAgent {
                source: need()?,
                target: Some(target.clone().unwrap_or_else(|| Path::dotted("user_agent"))),
                classic: false,
                fields: o.strs("properties").iter().map(|p| p.to_lowercase()).collect(),
            }
        }
        "foreach" => {
            let p = o.take("processor").ok_or_else(|| anyhow!("[processor] required property is missing"))?;
            Kind::Foreach(need()?, processors(&[p], env)?)
        }
        "pipeline" => Kind::Pipeline {
            name: Template::mustache(&o.need("name")?)?,
            ignore_missing: o.bool("ignore_missing_pipeline", false)?,
            engine: env.engine.clone(),
        },
        "fail" => Kind::FailWith(Template::mustache(&o.need("message")?)?),
        "urldecode" => match &target {
            Some(t) => {
                // Decodes a copy.
                let copy = Mutate::Copy(need()?, t.clone());
                let text = Mutate::Text(t.clone(), |s| url_decode(s, false).unwrap_or_else(|| s.into()));
                Kind::Mutate(vec![copy, text])
            }
            None => Kind::UrlDecode(need()?),
        },
        "bytes" => Kind::Bytes(need()?, to()?),
        _ if enriches(name) => {
            o.map.extend(own);
            Kind::Enrich(Box::new(adder(&mut o, env, ignore_missing)?))
        }
        "sort" => {
            let desc = match o.str("order").as_deref() {
                None | Some("asc") => false,
                Some("desc") => true,
                Some(s) => bail!("[order] unknown value [{s}]"),
            };
            Kind::Sort(need()?, to()?, desc)
        }
        "csv" => Kind::Csv {
            source: need()?,
            target: None,
            columns: o.strs("target_fields"),
            sep: o.str("separator").and_then(|s| s.chars().next()).unwrap_or(','),
            convert: vec![],
            skip_empty: o.str("empty_value").is_none(),
        },
        "dot_expander" => {
            o.ignore(&["path", "override"]);
            let f = need()?.name();
            Kind::Expand((f != "*").then(|| f.trim_matches(['[', ']']).replace("][", ".")))
        }
        _ => bail!("No processor type exists with name [{name}]"),
    };
    o.done()?;
    let mut f = Filter::bare(kind);
    f.only = only;
    let own = ["set", "append", "drop", "remove", "script", "pipeline", "fail", "dot_expander", "enrich"];
    if !ignore_missing && !own.contains(&name) {
        f.required = Some(need()?);
    }
    let on_fail = match on_failure {
        Some(p) => OnFail::Run(p),
        None if ignore_failure => OnFail::Ignore,
        None => OnFail::Reject,
    };
    Ok(Step::Filter(Box::new(f), on_fail))
}

/// Compiled ingest pipelines, by name and definition.
pub type IngestCache = parking_lot::Mutex<HashMap<String, (Value, Arc<Ingest>)>>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conf;

    fn env() -> Env {
        let geoip = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        Env { geoip, engine: Weak::new() }
    }

    fn ingest(def: Value, doc: Value) -> Result<Option<Value>, String> {
        let p = Ingest::new(&def, &env()).unwrap();
        let d = p.run(ingested(doc.as_object().unwrap().clone(), "i", Some("1")))?;
        Ok(d.map(|e| Value::Object(e.data)))
    }

    fn run(conf: &str, doc: Value) -> Vec<Value> {
        let c = conf::parse(&format!("filter {{ {conf} }}")).unwrap();
        let p = Program::new(&c.filters, &env()).unwrap();
        let mut d = doc.as_object().unwrap().clone();
        d.entry("@timestamp").or_insert(json!("2024-01-01T00:00:00.000Z"));
        p.run(vec![Event::from_map(d)]).unwrap().into_iter().map(|e| Value::Object(e.data)).collect()
    }

    fn one(conf: &str, doc: Value) -> Value {
        let mut v = run(conf, doc);
        assert_eq!(v.len(), 1);
        v.pop().unwrap()
    }

    #[test]
    fn access_log() {
        let e = one(
            r#"grok { match => { "message" => "%{COMMONAPACHELOG}" } remove_field => ["message"] add_tag => ["web"] }
               date { match => ["timestamp", "dd/MMM/yyyy:HH:mm:ss Z"] remove_field => ["timestamp"] }
               if [response] >= 500 { mutate { add_field => { "alert" => "%{verb} %{response}" } } }"#,
            json!({"message": r#"10.0.0.1 - - [10/Oct/2000:13:55:36 -0700] "GET /x HTTP/1.0" 503 12"#}),
        );
        assert_eq!(e["@timestamp"], "2000-10-10T20:55:36.000Z");
        assert_eq!(e["alert"], "GET 503");
        assert_eq!(e["tags"], json!(["web"]));
        assert!(e.get("message").is_none() && e.get("timestamp").is_none());
        assert_eq!(
            one(r#"grok { match => { "message" => "^%{INT:n}$" } }"#, json!({"message": "x"}))["tags"][0],
            "_grokparsefailure"
        );
    }

    #[test]
    fn mutate_and_friends() {
        let e = one(
            r#"mutate { rename => { "a" => "[x][a]" } convert => { "n" => "integer" } gsub => ["s", "(\d)-", "\1_"]
                        uppercase => ["u"] split => { "l" => "," } copy => { "n" => "m" } }"#,
            json!({"a": 1, "n": "42", "s": "1-2-", "u": "up", "l": "a,b"}),
        );
        assert_eq!((&e["x"]["a"], &e["n"], &e["m"]), (&json!(1), &json!(42), &json!(42)));
        assert_eq!((&e["s"], &e["u"], &e["l"]), (&json!("1_2_"), &json!("UP"), &json!(["a", "b"])));
        let e = one(
            r#"kv { source => "message" target => "kv" }"#,
            json!({"message": "junk a=1 b=\"two words\" c=x"}),
        );
        assert_eq!(e["kv"], json!({"a": "1", "b": "two words", "c": "x"}));
        let e = one(r#"kv { field_split => "&?" }"#, json!({"message": "/p?q=1&r=2"}));
        assert_eq!((&e["q"], &e["r"]), (&json!("1"), &json!("2")));
        let e = one(
            r#"dissect { mapping => { "message" => "%{ts} %{+ts} [%{lvl->}] %{msg}" } }"#,
            json!({"message": "d t [W] a b"}),
        );
        assert_eq!((&e["ts"], &e["lvl"], &e["msg"]), (&json!("d t"), &json!("W"), &json!("a b")));
        let e = one(
            r#"csv { columns => ["a","b"] convert => { "b" => "integer" } }"#,
            json!({"message": "\"x,\"\"y\",7,z"}),
        );
        assert_eq!((&e["a"], &e["b"], &e["column3"]), (&json!("x,\"y"), &json!(7), &json!("z")));
        let e = one(
            r#"translate { source => "c" target => "t" dictionary => { "1" => "one" } fallback => "?" }"#,
            json!({"c": 1}),
        );
        assert_eq!(e["t"], "one");
        let e = one(r#"json { source => "message" } "#, json!({"message": "{\"z\":{\"y\":1}}"}));
        assert_eq!(e["z"]["y"], 1);
        let e = one(
            r#"cidr { address => ["%{ip}"] network => ["10.0.0.0/8"] add_tag => ["in"] }"#,
            json!({"ip": "10.9.8.7"}),
        );
        assert_eq!(e["tags"][0], "in");
    }

    #[test]
    fn drop_split_and_conditions() {
        assert!(run(r#"if "x" in [tags] { drop {} }"#, json!({"tags": ["x"]})).is_empty());
        assert_eq!(run(r#"if [l] not in ["a", "b"] { drop {} }"#, json!({"l": "a"})).len(), 1);
        let v =
            run(r#"split { field => "l" } mutate { add_field => { "k" => "%{l}" } }"#, json!({"l": [1, 2]}));
        assert_eq!((v.len(), &v[1]["k"]), (2, &json!("2")));
        assert_eq!(
            one(
                r#"if [no][field] { drop {} } else if [a] == "1" { mutate { replace => { "a" => "z" } } }"#,
                json!({"a": "1"})
            )["a"],
            "z"
        );
    }

    #[test]
    fn mistakes_are_reported() {
        for (c, m) in [
            ("grok { mtach => {} }", "match"),
            ("mutate { lowercase => ['a'] nope => 1 }", "nope"),
            ("ruby { code => 'x' }", "undefined variable"),
            ("throttle { }", "not supported"),
            ("geoip { source => 'x' database => 'none.mmdb' }", "not found"),
            ("date { match => ['a', 'ISO8601'] timezone => 'Europe/Pariss' }", "timezone"),
        ] {
            let c = conf::parse(&format!("filter {{ {c} }}")).unwrap();
            let e = format!("{:#}", Program::new(&c.filters, &env()).err().unwrap());
            assert!(e.contains(m), "{e}");
        }
    }

    #[test]
    fn ingest_pipeline() {
        let def = json!({"processors": [
            {"grok": {"field": "message", "patterns": ["%{IP:client.ip} %{NUMBER:ms:int}"]}},
            {"set": {"field": "env", "value": "prod-{{client.ip}}"}},
            {"set": {"field": "n", "value": 5}},
            {"rename": {"field": "gone", "target_field": "x", "ignore_missing": true}},
            {"remove": {"field": "message"}}
        ]});
        assert_eq!(
            ingest(def.clone(), json!({"message": "10.0.0.1 55"})).unwrap().unwrap(),
            json!({"client": {"ip": "10.0.0.1"}, "ms": 55, "env": "prod-10.0.0.1", "n": 5})
        );
        assert!(ingest(def, json!({"message": "nope"})).is_err());
        assert!(Ingest::new(&json!({"processors": [{"script": {}}]}), &env()).is_err());
        let def = json!({"processors": [{"json": {"field": "m"}}], "on_failure": [{"set": {"field": "err", "value": "bad {{_ingest.on_failure_message}}"}}]});
        let d = ingest(def, json!({"m": "{"})).unwrap().unwrap();
        assert!(d["err"].as_str().unwrap().starts_with("bad invalid JSON"), "{d}");
    }

    #[test]
    fn more_processors() {
        let run = |p: Value, d: Value| ingest(json!({"processors": [p]}), d).unwrap();
        assert_eq!(
            run(
                json!({"script": {"source": "ctx.b = ctx.a * params.f; ctx.remove('a'); ctx._index = 'x'", "params": {"f": 3}}}),
                json!({"a": 2})
            ),
            Some(json!({"b": 6}))
        );
        let only = json!({"set": {"if": "ctx.user?.name == 'ada' && ctx.containsKey('n')", "field": "hit", "value": true}});
        assert_eq!(run(only.clone(), json!({"user": {"name": "ada"}, "n": 1})).unwrap()["hit"], true);
        assert_eq!(run(only, json!({"n": 1})), Some(json!({"n": 1})));
        assert_eq!(run(json!({"drop": {"if": "ctx.n > 5"}}), json!({"n": 6})), None);
        assert_eq!(
            run(
                json!({"foreach": {"field": "l", "processor": {"uppercase": {"field": "_ingest._value"}}}}),
                json!({"l": ["a", "b"]})
            ),
            Some(json!({"l": ["A", "B"]}))
        );
        assert_eq!(
            run(
                json!({"foreach": {"field": "l", "processor": {"remove": {"field": "_ingest._value.x"}}}}),
                json!({"l": [{"x": 1, "y": 2}]})
            ),
            Some(json!({"l": [{"y": 2}]}))
        );
        assert_eq!(
            run(json!({"set": {"field": "a", "value": 1, "override": false}}), json!({"a": 5})),
            Some(json!({"a": 5}))
        );
        assert_eq!(
            run(json!({"set": {"field": "a", "value": "{{b}}", "ignore_empty_value": true}}), json!({})),
            Some(json!({}))
        );
        assert_eq!(
            run(json!({"remove": {"field": ["a", "b"]}}), json!({"a": 1, "b": 1, "c": 1})),
            Some(json!({"c": 1}))
        );
        assert_eq!(
            run(json!({"remove": {"keep": ["a.x"]}}), json!({"a": {"x": 1, "y": 2}, "b": 1})),
            Some(json!({"a": {"x": 1}}))
        );
        assert_eq!(run(json!({"bytes": {"field": "s"}}), json!({"s": "1.5kb"})), Some(json!({"s": 1536})));
        assert_eq!(
            run(json!({"sort": {"field": "l", "order": "desc"}}), json!({"l": [1, 10, 9]})),
            Some(json!({"l": [10, 9, 1]}))
        );
        assert_eq!(
            run(json!({"dot_expander": {"field": "a.b"}}), json!({"a.b": 1})),
            Some(json!({"a": {"b": 1}}))
        );
        assert_eq!(
            run(json!({"csv": {"field": "m", "target_fields": ["a", "b"]}}), json!({"m": "1,x"})),
            Some(json!({"m": "1,x", "a": "1", "b": "x"}))
        );
        let e = ingest(json!({"processors": [{"fail": {"message": "no {{a}}"}}]}), json!({"a": 1}));
        assert_eq!(e.unwrap_err(), "no 1");
        let d = run(json!({"geoip": {"field": "ip"}}), json!({"ip": "89.160.20.112"})).unwrap();
        assert_eq!((&d["geoip"]["country_iso_code"], d["geoip"].get("timezone")), (&json!("SE"), None));
        let d = run(
            json!({"geoip": {"field": "ip", "database_file": "missing.mmdb"}}),
            json!({"ip": "89.160.20.112"}),
        );
        assert_eq!(d.unwrap()["tags"][0], "_geoip_database_unavailable");
        assert_eq!(
            run(json!({"geoip": {"field": "ip"}}), json!({"ip": "10.0.0.1"})),
            Some(json!({"ip": "10.0.0.1"}))
        );
        let d = run(
            json!({"user_agent": {"field": "ua"}}),
            json!({"ua": "Mozilla/5.0 (X11; Linux x86_64; rv:120.0) Gecko/20100101 Firefox/120.0"}),
        )
        .unwrap();
        assert_eq!(
            (&d["user_agent"]["name"], &d["user_agent"]["version"]),
            (&json!("Firefox"), &json!("120.0"))
        );
    }

    #[test]
    fn geoip_and_useragent() {
        let e = one(r#"geoip { source => "ip" }"#, json!({"ip": "89.160.20.112"}));
        assert_eq!(
            (&e["geoip"]["city_name"], &e["geoip"]["country_code2"]),
            (&json!("Linköping"), &json!("SE"))
        );
        let e = one(
            r#"geoip { source => "ip" target => "g" fields => ["city_name"] }"#,
            json!({"ip": "89.160.20.112"}),
        );
        assert_eq!(e["g"], json!({"city_name": "Linköping"}));
        let e =
            one(r#"geoip { source => "ip" default_database_type => "ASN" }"#, json!({"ip": "89.160.20.112"}));
        assert_eq!(e["geoip"]["asn"], 29518);
        assert_eq!(
            one(r#"geoip { source => "ip" }"#, json!({"ip": "10.0.0.1"}))["tags"][0],
            "_geoip_lookup_failure"
        );
        let e = one(r#"useragent { source => "ua" target => "b" }"#, json!({"ua": "curl/8.5.0"}));
        assert_eq!((&e["b"]["name"], &e["b"]["major"]), (&json!("curl"), &json!("8")));
    }

    #[test]
    fn ruby() {
        let e = one(
            r#"ruby { init => "@n = 10" code => "
                 @n += 1
                 event.set('total', event.get('[a][b]').to_i * 2 + @n)
                 event.remove('x')
                 event.tag('seen') if event.get('total') > 5
                 event.set('age', event.timestamp.year)
               " add_field => { "ok" => "yes" } }"#,
            json!({"a": {"b": "4"}, "x": 1}),
        );
        assert_eq!((&e["total"], &e["age"], &e["ok"]), (&json!(19), &json!(2024), &json!("yes")));
        assert!(e.get("x").is_none() && e["tags"][0] == "seen");
        assert!(run(r#"ruby { code => "event.cancel if event.get('n') == 1" }"#, json!({"n": 1})).is_empty());
        let v = run(
            r#"ruby { code => "event.get('l').each { |x| e = event.clone; e.set('l', x); new_event_block.call(e) }; event.cancel" }
               mutate { add_field => { "k" => "%{l}" } }"#,
            json!({"l": [1, 2]}),
        );
        assert_eq!((v.len(), &v[1]["k"]), (2, &json!("2")));
        let e = one(r#"ruby { code => "event.set('y', event.get('nope') + 1)" }"#, json!({"z": 1}));
        assert_eq!((&e["tags"][0], &e["z"]), (&json!("_rubyexception"), &json!(1)));
    }
}
