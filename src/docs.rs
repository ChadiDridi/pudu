//! Documents as scripts see them: `doc['field']`, `params`, `_score`, and what is computed with
//! those: runtime fields, and the values that aggregations and sorting take from a script.

use std::cell::{Cell, OnceCell, RefCell};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use indexmap::IndexSet;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tantivy::store::StoreReader;
use tantivy::{DocId, SegmentReader};

use crate::columns::Col;
use crate::dates::{self, Fine, Zone};
use crate::error::EsError;
use crate::fields::Rules;
use crate::mapping::{Mapping, Target};
use crate::query::shapes::Drawings;
use crate::scan::Numbers;
use crate::script::{self, event::given, times::When, Host, Script, V};
use crate::storage::row::Row;
use crate::storage::Fields;
use crate::{geo, vector};

/// How long all scripts of one search may run on a segment.
const PATIENCE: Duration = Duration::from_secs(60);

/// What stays the same for all scripts of a request on one index.
pub struct Env {
    pub mapping: Arc<Mapping>,
    pub fields: Fields,
    pub now: i64,
    /// The first thing that went wrong. Scripts run where errors cannot be returned.
    pub failure: Failure,
}

#[derive(Clone, Default)]
pub struct Failure(Arc<Mutex<Option<String>>>, bool);

impl Failure {
    /// One that does not say what is wrong if `quiet`: it may be about documents that the one who
    /// asks cannot see.
    pub fn new(quiet: bool) -> Failure {
        Failure(Default::default(), quiet)
    }

    pub fn set(&self, e: String) {
        let e = if self.1 { "a script failed".to_string() } else { e };
        self.0.lock().get_or_insert(e);
    }

    /// Like `check`, and forgets about it.
    pub fn take(&self) -> Result<()> {
        let r = self.check();
        *self.0.lock() = None;
        r
    }

    pub fn is_set(&self) -> bool {
        self.0.lock().is_some()
    }

    pub fn check(&self) -> Result<()> {
        match &*self.0.lock() {
            Some(e) => Err(EsError::bad("script_exception", format!("runtime error: {e}")).into()),
            None => Ok(()),
        }
    }
}

/// What kind of values a script gives.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Type {
    Long,
    Double,
    Date,
    Bool,
    Text,
    Geo,
}

impl Type {
    pub fn parse(s: &str) -> Result<Type> {
        Ok(match s {
            "long" | "integer" | "number" => Type::Long,
            "double" | "float" => Type::Double,
            "date" => Type::Date,
            "boolean" => Type::Bool,
            "keyword" | "string" | "ip" | "version" => Type::Text,
            "geo_point" => Type::Geo,
            t => {
                let m = format!("runtime fields of type [{t}] are not supported");
                return Err(EsError::parsing(m).into());
            }
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Type::Long => "long",
            Type::Double => "double",
            Type::Date => "date",
            Type::Bool => "boolean",
            Type::Text => "keyword",
            Type::Geo => "geo_point",
        }
    }
}

/// A script with its parameters.
#[derive(Clone)]
pub struct Program {
    pub script: Arc<Script>,
    params: Value,
    /// Whether it may look at the source, which has to be read and parsed for each document.
    source: bool,
}

impl Program {
    pub fn new(v: &Value) -> Result<Program> {
        const GLOBALS: [&str; 8] =
            ["doc", "params", "_score", "_value", "_source", "state", "states", "values"];
        const FNS: [&str; 22] = [
            "emit",
            "field",
            "cosineSimilarity",
            "dotProduct",
            "l1norm",
            "l2norm",
            "hamming",
            "saturation",
            "sigmoid",
            "randomScore",
            "decayNumericLinear",
            "decayNumericExp",
            "decayNumericGauss",
            "decayDateLinear",
            "decayDateExp",
            "decayDateGauss",
            "decayGeoLinear",
            "decayGeoExp",
            "decayGeoGauss",
            "grok",
            "dissect",
            "cosineSimilaritySparse",
        ];
        Program::with("search", v, &GLOBALS, &FNS)
    }

    /// A script that is about something else than a document. `kind` is what it knows by name.
    pub fn about(kind: &'static str, v: &Value) -> Result<Program> {
        Program::with(kind, v, &[kind], &[])
    }

    fn with(kind: &'static str, v: &Value, globals: &[&str], fns: &[&str]) -> Result<Program> {
        let bad = |m: String| EsError::bad("script_exception", format!("compile error: {m}"));
        let g = given(v, |_| None).map_err(bad)?;
        let script =
            script::compile(kind, &g.source, |s| script::painless::parse(s, globals, fns)).map_err(bad)?;
        Ok(Program { script, source: g.source.contains("_source"), params: g.params })
    }
}

/// Names and their values, for scripts that are not about a document.
struct Vars(Vec<(&'static str, V)>);

impl Host for Vars {
    fn global(&self, name: &str) -> Option<V> {
        self.0.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone())
    }
}

impl Program {
    /// Runs a script that is not about a document.
    pub fn eval(&self, params: Vec<(String, V)>, mut vars: Vec<(&'static str, V)>) -> Result<V, String> {
        let own = V::from(&self.params);
        if let V::Map(m) = &own {
            m.borrow_mut().extend(params);
        }
        vars.push(("params", own));
        self.script.run(&Vars(vars))
    }
}

/// A field whose values come from a script, or straight from the source.
pub struct Runtime {
    pub name: String,
    pub ty: Type,
    pub def: Value,
    program: Option<Program>,
    rules: Arc<Rules>,
    /// Whether a document in which the script fails has no value, instead of failing the search.
    quiet: bool,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Runtime({}: {:?})", self.name, self.ty)
    }
}

impl Runtime {
    pub fn new(name: &str, def: &Value) -> Result<Runtime> {
        let ty = def.get("type").and_then(Value::as_str).unwrap_or("keyword");
        let program = match def.get("script") {
            Some(s) => Some(Program::new(s)?),
            None => None,
        };
        let mut def = def.clone();
        // Shown the way Elasticsearch writes it.
        if let Some(s) = def.get_mut("script") {
            if s.is_string() {
                *s = json!({ "source": s.take() });
            }
            if let Some(s) = s.as_object_mut() {
                s.entry("lang").or_insert(json!("painless"));
            }
        }
        let ty = Type::parse(ty)?;
        let mut own = def.as_object().cloned().unwrap_or_default();
        own.insert("type".into(), json!(ty.name()));
        let quiet = def.get("on_script_error").is_some_and(|v| v == "continue");
        Ok(Runtime { name: name.into(), ty, def, program, rules: Arc::new(Rules::new(&own)), quiet })
    }

    /// A field of a mapping with a `script`. Elasticsearch computes it when a document comes, and
    /// refuses the document if that fails. Here it is too late for that.
    pub fn of_mapping(name: &str, def: &Map<String, Value>) -> Result<Runtime> {
        let mut own = def.clone();
        if def.get("type").is_some_and(|t| t == "date_nanos") {
            own.insert("type".into(), json!("date"));
        }
        let r = Runtime::new(name, &Value::Object(own))?;
        Ok(Runtime { quiet: true, ..r })
    }

    pub fn parse_all(v: Option<&Value>) -> Result<Vec<Arc<Runtime>>> {
        let l = v.and_then(Value::as_object).into_iter().flatten();
        l.map(|(k, d)| Ok(Arc::new(Runtime::new(k, d)?))).collect()
    }

    pub fn type_name(&self) -> &str {
        self.def.get("type").and_then(Value::as_str).unwrap_or(self.ty.name())
    }
}

/// Values computed by a script, with what it needs to run.
pub struct Bound {
    pub name: String,
    pub ty: Type,
    program: Option<Program>,
    /// `_value` in the script comes from here.
    of: Option<Target>,
    pub env: Arc<Env>,
    /// How the values that it is compared with are read.
    pub rules: Arc<Rules>,
    quiet: bool,
}

impl std::fmt::Debug for Bound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Bound({}: {:?})", self.name, self.ty)
    }
}

impl Bound {
    /// With `loud`, a script that fails is never passed over.
    pub fn runtime(r: &Runtime, env: Arc<Env>, loud: bool) -> Bound {
        let (rules, quiet) = (r.rules.clone(), r.quiet && !loud);
        Bound { name: r.name.clone(), ty: r.ty, program: r.program.clone(), of: None, env, rules, quiet }
    }

    pub fn script(p: Program, ty: Type, of: Option<Target>, env: Arc<Env>) -> Bound {
        let own = Map::from_iter([("type".to_string(), json!(ty.name()))]);
        let rules = Arc::new(Rules::new(&own));
        Bound { name: "script".into(), ty, program: Some(p), of, env, rules, quiet: false }
    }
}

/// A document of a segment, for scripts.
pub struct DocHost {
    env: Arc<Env>,
    reader: SegmentReader,
    store: RefCell<Option<StoreReader>>,
    cols: RefCell<HashMap<String, Rc<(Target, Col)>>>,
    vectors: RefCell<HashMap<String, (vector::Kind, vector::Reader)>>,
    shapes: RefCell<HashMap<String, Rc<Drawings>>>,
    /// The list a vector function got last, as a query. The list is held, so it stays what it is.
    query: RefCell<Option<(V, Rc<vector::Query>)>>,
    doc: Cell<DocId>,
    pub score: Cell<f64>,
    pub value: RefCell<V>,
    /// What a `scripted_metric` remembers.
    pub state: RefCell<V>,
    params: V,
    with_source: bool,
    source: RefCell<Option<(DocId, V)>>,
    emitted: RefCell<Vec<V>>,
    started: Instant,
    runs: Cell<u32>,
    script: Option<Arc<Script>>,
    /// Failures are kept here instead of being reported, if it is not `None`.
    quiet: RefCell<Option<Option<String>>>,
    /// `None` if they cannot be read.
    numbers: OnceCell<Option<Numbers>>,
}

/// The source of a document, for the objects of `nested` fields too.
fn root_of(r: &SegmentReader, env: &Env, store: &StoreReader, d: DocId) -> Option<Value> {
    // Only the root has one, and it comes after the objects in it.
    (d..r.max_doc()).take(100_000).find_map(|d| {
        let b = store.get::<Row>(d).ok()?.source()?;
        // An index may not keep it.
        let v = if b.is_empty() { json!({}) } else { serde_json::from_slice(&b).unwrap_or_default() };
        Some(env.mapping.value_seen(v))
    })
}

/// The texts in some fields of a document, read from the document itself.
pub struct Lines {
    env: Arc<Env>,
    reader: SegmentReader,
    store: StoreReader,
    paths: Vec<String>,
    last: Option<(DocId, Rc<Vec<String>>)>,
}

impl Lines {
    /// Fields that are filled from others are read there.
    pub fn new(env: Arc<Env>, r: &SegmentReader, fields: &[String]) -> tantivy::Result<Lines> {
        let m = &env.mapping;
        let mut paths = Vec::new();
        for f in fields {
            let f = m.real(f);
            let from = m.fields.keys().filter(|x| m.copies(x).any(|c| c == f)).cloned();
            paths.extend(from.chain([f.to_string()]));
        }
        Ok(Lines { store: r.get_store_reader(4)?, env, reader: r.clone(), paths, last: None })
    }

    pub fn of(&mut self, d: DocId) -> Rc<Vec<String>> {
        if let Some((_, l)) = self.last.as_ref().filter(|l| l.0 == d) {
            return l.clone();
        }
        let mut out = Vec::new();
        if let Some(v) = root_of(&self.reader, &self.env, &self.store, d) {
            crate::search::flat(&v, "", &mut |p, v| {
                if self.paths.iter().any(|x| x == p) {
                    out.push(v.as_str().map_or_else(|| v.to_string(), str::to_string));
                }
            });
        }
        let out = Rc::new(out);
        self.last = Some((d, out.clone()));
        out
    }
}

impl DocHost {
    pub fn new(env: Arc<Env>, r: &SegmentReader, p: Option<&Program>) -> DocHost {
        DocHost {
            env,
            reader: r.clone(),
            store: RefCell::default(),
            cols: RefCell::default(),
            vectors: RefCell::default(),
            shapes: RefCell::default(),
            query: RefCell::default(),
            doc: Cell::new(0),
            score: Cell::new(0.0),
            value: RefCell::new(V::Null),
            state: RefCell::new(V::Null),
            params: p.map_or(V::Null, |p| (&p.params).into()),
            with_source: p.is_some_and(|p| p.source),
            source: RefCell::default(),
            emitted: RefCell::default(),
            started: Instant::now(),
            runs: Cell::new(0),
            script: p.map(|p| p.script.clone()),
            quiet: RefCell::default(),
            numbers: OnceCell::new(),
        }
    }

    /// The number of the document, as far as somebody may know it.
    fn number(&self) -> DocId {
        let open = || Numbers::open(&self.reader, self.env.fields.names, &self.env.mapping.hidden_objects());
        self.numbers.get_or_init(|| open().ok()).as_ref().map_or(0, |n| n.of(self.doc.get()))
    }

    /// Runs the script for a document. After a failure it does nothing any more.
    pub fn run(&self, d: DocId) -> Option<V> {
        let s = self.script.as_ref()?;
        self.doc.set(d);
        self.emitted.borrow_mut().clear();
        let n = self.runs.get().wrapping_add(1);
        self.runs.set(n);
        if n % 256 == 0 {
            if self.env.failure.is_set() {
                return None;
            }
            if self.started.elapsed() > PATIENCE {
                self.env.failure.set("the scripts of this search take too long".into());
                return None;
            }
        }
        if self.with_source {
            if let V::Map(m) = &self.params {
                m.borrow_mut().insert("_source".into(), self.source());
            }
        }
        // Runtime fields can use each other, and themselves by mistake.
        thread_local!(static DEPTH: Cell<u32> = const { Cell::new(0) });
        if DEPTH.get() >= 6 {
            self.env.failure.set("runtime fields use each other in a circle, or too deeply".into());
            return None;
        }
        DEPTH.set(DEPTH.get() + 1);
        let r = s.run(self);
        DEPTH.set(DEPTH.get() - 1);
        match r {
            Ok(v) => Some(v),
            Err(e) => {
                match &mut *self.quiet.borrow_mut() {
                    Some(q) => *q = Some(e),
                    None => self.env.failure.set(e),
                }
                None
            }
        }
    }

    fn source(&self) -> V {
        let d = self.doc.get();
        if let Some((at, v)) = &*self.source.borrow() {
            if *at == d {
                return v.clone();
            }
        }
        let mut store = self.store.borrow_mut();
        if store.is_none() {
            *store = self.reader.get_store_reader(1).ok();
        }
        let v = store.as_ref().and_then(|s| root_of(&self.reader, &self.env, s, d));
        let v = v.as_ref().map_or(V::Null, V::from);
        *self.source.borrow_mut() = Some((d, v.clone()));
        v
    }

    fn resolve(&self, name: &str) -> Target {
        match self.env.mapping.runtime.get(name) {
            Some(r) => Target::Runtime(Arc::new(Bound::runtime(r, self.env.clone(), false))),
            None => self.env.mapping.column(name),
        }
    }

    fn field(&self, name: &str) -> Result<V, String> {
        let known = self.cols.borrow().get(name).cloned();
        let c = match known {
            Some(c) => c,
            None => {
                let t = self.resolve(name);
                match &t {
                    Target::Unmapped => return Err(format!("No field found for [{name}] in mapping")),
                    Target::Text(_) => {
                        return Err(format!("Fielddata is disabled on [{name}]. Use a keyword field instead"))
                    }
                    Target::Vector(..) => return self.vector_field(name),
                    Target::Shape(p) => return self.shape_field(name, p),
                    Target::Weights(..) | Target::Completion(_) | Target::Queries(_) => {
                        self.env.mapping.sorts(name)?
                    }
                    _ => {}
                }
                let t = self.env.mapping.exact(t);
                let col = Col::open(&self.reader, &t).map_err(|e| e.to_string())?;
                let c = Rc::new((t, col));
                self.cols.borrow_mut().insert(name.into(), c.clone());
                c
            }
        };
        Ok(V::Field(name.into(), Rc::new(values(&c.1, &c.0, self.doc.get()))))
    }

    /// All shapes of a document are one value.
    fn shape_field(&self, name: &str, path: &str) -> Result<V, String> {
        let mut all = self.shapes.borrow_mut();
        let c = match all.get(path) {
            Some(c) => c.clone(),
            None => {
                let c = Drawings::open(&self.reader, path).map_err(|e| e.to_string())?;
                all.entry(path.into()).or_insert(Rc::new(c)).clone()
            }
        };
        let place = |(lat, lon): geo::Point| {
            V::map([("lat".to_string(), V::Float(lat)), ("lon".to_string(), V::Float(lon))].into())
        };
        let value = c.read(self.doc.get()).middle().map(|m| {
            let ((bottom, left), (top, right)) = c.frame(self.doc.get()).corners();
            let (a, b) = (geo::mercator((bottom, left)), geo::mercator((top, right)));
            let edges = [("topLeft", place((top, left))), ("bottomRight", place((bottom, right)))];
            let all = [
                ("boundingBox", V::map(edges.map(|(k, v)| (k.to_string(), v)).into())),
                ("centroid", place(geo::unpack(geo::pack((m.lat, m.lon))))),
                ("dimensionalType", V::Int(m.dimensions.into())),
                ("mercatorWidth", V::Float(b.0 - a.0)),
                ("mercatorHeight", V::Float(b.1 - a.1)),
            ];
            V::map(all.map(|(k, v)| (k.to_string(), v)).into())
        });
        Ok(V::Field(name.into(), Rc::new(value.into_iter().collect())))
    }

    fn vector_field(&self, name: &str) -> Result<V, String> {
        let l = self.with_vector(name, |v, norm, _| {
            let l = v.iter().map(|x| V::Float(f64::from(*x))).collect();
            V::map(
                [("vectorValue".to_string(), V::list(l)), ("magnitude".to_string(), V::Float(norm.into()))]
                    .into(),
            )
        });
        Ok(V::Field(name.into(), Rc::new(l.into_iter().collect())))
    }

    fn with_vector<T>(
        &self,
        name: &str,
        f: impl FnOnce(&[f32], f32, &vector::Kind) -> T,
    ) -> Result<T, String> {
        let mut all = self.vectors.borrow_mut();
        if !all.contains_key(name) {
            let Target::Vector(p, k) = self.env.mapping.resolve(name) else {
                return Err(format!("[{name}] is not a [dense_vector] field"));
            };
            let t = Target::Vector(p, k.clone());
            if let Col::I(c) = Col::open(&self.reader, &t).map_err(|e| e.to_string())? {
                let r = vector::Reader::new(c, &k);
                all.insert(name.into(), (k, r));
            }
        }
        let missing = || format!("A document doesn't have a value for a vector field: [{name}]");
        let (k, r) = all.get_mut(name).ok_or_else(missing)?;
        let (v, norm) = r.get(self.doc.get()).ok_or_else(missing)?;
        Ok(f(v, norm, k))
    }

    fn similarity(&self, what: &str, args: &[V]) -> Result<V, String> {
        let [q, V::Str(field)] = args else {
            return Err(format!("{what} takes a vector and the name of a field"));
        };
        let same = |a: &V| match (a, q) {
            (V::List(a), V::List(b)) => a.is(b),
            _ => false,
        };
        let known = self.query.borrow().as_ref().filter(|(v, _)| same(v)).map(|(_, q)| q.clone());
        let query = match known {
            Some(q) => q,
            None => {
                let v = vector::parse(&q.json()).map_err(|e| e.to_string())?;
                let new = Rc::new(vector::Query::new(v));
                *self.query.borrow_mut() = Some((q.clone(), new.clone()));
                new
            }
        };
        self.with_vector(field, |v, norm, k| {
            if query.v.len() != k.dims {
                return Err(format!(
                    "The query vector has a different number of dimensions [{}] than the document vectors [{}].",
                    query.v.len(),
                    k.dims
                ));
            }
            let pairs = || query.v.iter().zip(v);
            Ok(V::Float(f64::from(match what {
                "dotProduct" => vector::dot(&query.v, v),
                "cosineSimilarity" => (vector::dot(&query.v, v) / (query.norm * norm)).clamp(-1.0, 1.0),
                "l1norm" => pairs().map(|(a, b)| (a - b).abs()).sum(),
                "hamming" => pairs().map(|(a, b)| (*a as i8 ^ b.round() as i8).count_ones() as f32).sum(),
                _ => pairs().map(|(a, b)| (a - b) * (a - b)).sum::<f32>().sqrt(),
            })))
        })?
    }
}

/// How much is left of a score at a distance from where it is best.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decay {
    Linear,
    Exp,
    Gauss,
}

impl Decay {
    pub fn at(self, distance: f64, scale: f64, offset: f64, decay: f64) -> f64 {
        let d = (distance.abs() - offset).max(0.0);
        match self {
            Decay::Linear => {
                let s = scale / (1.0 - decay);
                ((s - d) / s).max(0.0)
            }
            Decay::Exp => (decay.ln() / scale * d).exp(),
            Decay::Gauss => (0.5 * d * d / (scale * scale / (2.0 * decay.ln()))).exp(),
        }
    }
}

/// A number from 0 to 1 that depends on two others in no obvious way.
pub fn random(seed: u64, n: u64) -> f64 {
    let mut x = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ n.wrapping_mul(0xd6e8_feb8_6659_fd93);
    x = (x ^ (x >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
    x = (x ^ (x >> 32)).wrapping_mul(0xd6e8_feb8_6659_fd93);
    ((x ^ (x >> 32)) >> 40) as f64 / (1u64 << 24) as f64
}

impl Host for DocHost {
    fn global(&self, name: &str) -> Option<V> {
        Some(match name {
            "doc" => V::Obj("doc", 0),
            "params" => self.params.clone(),
            "_score" => V::Float(self.score.get()),
            "_value" => self.value.borrow().clone(),
            "_source" => self.source(),
            "state" => self.state.borrow().clone(),
            _ => return None,
        })
    }

    fn call(&self, obj: &str, _: u32, name: &str, args: &[V]) -> Result<V, String> {
        let n = |i: usize| args.get(i).and_then(V::num).ok_or_else(|| format!("{name} needs more numbers"));
        match (obj, name, args) {
            ("doc", "[]" | "get", [f]) => self.field(&f.text()),
            ("doc", "containsKey", [f]) => Ok(V::Bool(!matches!(self.resolve(&f.text()), Target::Unmapped))),
            ("", "field", [f]) => match self.resolve(&f.text()) {
                Target::Unmapped => Ok(V::Field(f.text().into(), Rc::default())),
                _ => self.field(&f.text()),
            },
            ("", "emit", [lat, lon]) => {
                let m = [("lat".to_string(), lat.clone()), ("lon".to_string(), lon.clone())];
                self.emitted.borrow_mut().push(V::map(m.into()));
                Ok(V::Null)
            }
            ("", "emit", [v]) => {
                let mut l = self.emitted.borrow_mut();
                if l.len() >= 100 {
                    return Err("Runtime field is emitting more than 100 values".into());
                }
                l.push(v.clone());
                Ok(V::Null)
            }
            ("", "cosineSimilarity" | "dotProduct" | "l1norm" | "l2norm" | "hamming", _) => {
                self.similarity(name, args)
            }
            ("", "saturation", _) => Ok(V::Float(n(0)? / (n(0)? + n(1)?))),
            ("", "sigmoid", _) => {
                let v = n(0)?.powf(n(2)?);
                Ok(V::Float(v / (n(1)?.powf(n(2)?) + v)))
            }
            ("", "randomScore", _) => {
                let d = u64::from(self.number());
                let salt = args.get(1).map(|f| self.field(&f.text())).transpose()?;
                let salt = match &salt {
                    Some(V::Field(_, l)) => {
                        l.first().map_or(d, |v| crate::sketch::hash_bytes(v.text().as_bytes()))
                    }
                    _ => d,
                };
                Ok(V::Float(random(n(0)? as u64, salt)))
            }
            ("", f, [origin, scale, offset, decay, v]) if f.starts_with("decay") => {
                let kind = match f {
                    f if f.ends_with("Linear") => Decay::Linear,
                    f if f.ends_with("Exp") => Decay::Exp,
                    _ => Decay::Gauss,
                };
                let bad = || format!("{f} got an argument it does not understand");
                let (d, scale, offset) = if f.starts_with("decayNumeric") {
                    (n(4)? - n(0)?, n(1)?, n(2)?)
                } else if f.starts_with("decayDate") {
                    let V::Time(t) = v else { return Err(bad()) };
                    let from = dates::parse_math(&origin.text(), self.env.now, false).ok_or_else(bad)?;
                    let span = |v: &V| match v.num() {
                        Some(0.0) => Some(0.0),
                        _ => dates::parse_duration(&v.text()).map(|n| n as f64),
                    };
                    ((t.at.ms - from) as f64, span(scale).ok_or_else(bad)?, span(offset).ok_or_else(bad)?)
                } else {
                    let p = |v: &V| geo::point(&v.json()).ok_or_else(bad);
                    let len = |v: &V| geo::length(&v.json()).ok_or_else(bad);
                    (geo::distance(p(origin)?, p(v)?), len(scale)?, len(offset)?)
                };
                Ok(V::Float(kind.at(d, scale, offset, decay.num().ok_or_else(bad)?)))
            }
            ("", n, _) => Err(format!("{n} is not supported, or got the wrong arguments")),
            (o, n, _) => Err(format!("{o}.{n} is not supported")),
        }
    }
}

/// All values of a column for one document.
pub fn values(col: &Col, t: &Target, d: DocId) -> Vec<V> {
    let ty = match t {
        Target::Runtime(b) => Some(b.ty),
        _ => None,
    };
    let mut raw = Vec::new();
    col.each_number(&[d], |_, r| raw.push(r));
    let show = |r: u64| match (t, ty) {
        (Target::Date(_), _) | (_, Some(Type::Date)) => When::of_field(col.as_i64(r).into()).into(),
        (Target::Nanos(_), _) => When::of_field(Fine::of(col.as_i64(r))).into(),
        (Target::Geo(_), _) | (_, Some(Type::Geo)) => {
            let (lat, lon) = geo::unpack(r as i64);
            V::map([("lat".to_string(), V::Float(lat)), ("lon".to_string(), V::Float(lon))].into())
        }
        (Target::Bool(_), _) | (_, Some(Type::Bool)) => V::Bool(r == 1),
        (Target::Double(_), _) | (_, Some(Type::Double)) => V::Float(col.as_f64(r)),
        _ if col.is_text() => col.string(r).into(),
        _ => V::Int(col.as_i64(r)),
    };
    // The smallest first, which is the one that `value` is.
    match raw.len() {
        0 | 1 => {}
        _ if col.is_float() => raw.sort_by(|a, b| f64::from_bits(*a).total_cmp(&f64::from_bits(*b))),
        _ if col.is_text() => raw.sort_by_cached_key(|r| col.string(*r)),
        _ => raw.sort_by_key(|r| *r as i64),
    }
    raw.into_iter().map(show).collect()
}

/// Scripts that failed for documents nobody may ever ask for.
pub struct Late {
    failed: HashMap<DocId, String>,
    failure: Failure,
}

impl Late {
    /// Reports the failure, now that the document matters.
    pub fn check(&self, d: DocId) {
        if let Some(e) = self.failed.get(&d) {
            self.failure.set(e.clone());
        }
    }
}

/// The values at a path of a source, where a dot can be in a name or lead into an object. Only
/// points are objects themselves.
fn at(v: Value, path: &str, points: bool, out: &mut Vec<Value>) {
    match v {
        Value::Null => {}
        Value::Array(a) if points && path.is_empty() && a.first().is_some_and(Value::is_number) => {
            out.push(Value::Array(a))
        }
        Value::Array(a) => a.into_iter().for_each(|v| at(v, path, points, out)),
        Value::Object(mut o) if !path.is_empty() => {
            if let Some(v) = o.remove(path) {
                at(v, "", points, out);
            }
            for (i, _) in path.match_indices('.') {
                if let Some(v) = o.remove(&path[..i]) {
                    at(v, &path[i + 1..], points, out);
                }
            }
        }
        Value::Object(o) if points => out.push(Value::Object(o)),
        Value::Object(_) => {}
        v if path.is_empty() => out.push(v),
        _ => {}
    }
}

/// A column that a script computes.
pub struct Calc {
    host: DocHost,
    ty: Type,
    name: String,
    rules: Arc<Rules>,
    of: Option<(Target, Col)>,
    /// Texts seen so far. Their raw value is the position.
    texts: RefCell<IndexSet<String>>,
}

impl Calc {
    pub fn open(b: &Bound, r: &SegmentReader) -> tantivy::Result<Calc> {
        let of = match &b.of {
            Some(t) => Some((t.clone(), Col::open(r, t)?)),
            None => None,
        };
        let host = DocHost::new(b.env.clone(), r, b.program.as_ref());
        if b.quiet {
            *host.quiet.borrow_mut() = Some(None);
        }
        Ok(Calc {
            host,
            ty: b.ty,
            name: b.name.clone(),
            rules: b.rules.clone(),
            of,
            texts: RefCell::default(),
        })
    }

    pub fn ty(&self) -> Type {
        self.ty
    }

    pub fn each(&self, d: DocId, f: &mut dyn FnMut(u64)) {
        let mut out: Vec<u64> = Vec::new();
        let mut take = |v: V| match v {
            V::List(l) => l.borrow().iter().for_each(|v| out.extend(self.raw(v))),
            v => out.extend(self.raw(&v)),
        };
        if self.host.script.is_none() {
            // Without a script the value is the one in the source.
            self.host.doc.set(d);
            let mut found = Vec::new();
            let source = self.host.source().whole().unwrap_or_default();
            at(source, &self.name, self.ty == Type::Geo, &mut found);
            let exactly = self.host.env.mapping.reject_malformed;
            for v in &found {
                match self.ty {
                    Type::Date => out.extend(self.rules.date(v, exactly).map(|t| t.ms as u64)),
                    _ => out.extend(self.raw(&V::from(v))),
                }
            }
        } else if let Some((t, c)) = &self.of {
            for v in values(c, t, d) {
                *self.host.value.borrow_mut() = v;
                self.host.run(d).into_iter().for_each(&mut take);
            }
        } else if let Some(v) = self.host.run(d) {
            let emitted = std::mem::take(&mut *self.host.emitted.borrow_mut());
            if emitted.is_empty() {
                take(v);
            } else {
                emitted.into_iter().for_each(&mut take);
            }
        }
        out.into_iter().for_each(f);
    }

    fn raw(&self, v: &V) -> Option<u64> {
        let v = match v {
            V::Null => return None,
            V::Field(_, l) => l.first()?,
            v => v,
        };
        let num = || v.num().or_else(|| v.text().trim().parse().ok());
        Some(match self.ty {
            Type::Text => self.texts.borrow_mut().insert_full(v.text()).0 as u64,
            Type::Bool => match v {
                V::Bool(b) => u64::from(*b),
                v => u64::from(v.text() == "true"),
            },
            Type::Double => match v {
                V::Time(t) => (t.at.ms as f64).to_bits(),
                V::Bool(b) => f64::from(u8::from(*b)).to_bits(),
                _ => num()?.to_bits(),
            },
            Type::Long => match v {
                V::Int(i) => *i as u64,
                V::Time(t) => t.at.ms as u64,
                _ => num()? as i64 as u64,
            },
            Type::Date => match v {
                V::Int(i) => *i as u64,
                V::Time(t) => t.at.ms as u64,
                V::Float(f) => *f as i64 as u64,
                v => dates::parse_date(&v.text())? as u64,
            },
            Type::Geo => geo::pack(geo::point(&v.json())?) as u64,
        })
    }

    pub fn text(&self, raw: u64) -> String {
        self.texts.borrow().get_index(raw as usize).cloned().unwrap_or_default()
    }

    /// The text column with raw values in order, which sorting needs. Runs the script for all documents that may
    /// be asked for.
    pub fn sorted(
        self,
        max: DocId,
        highest: bool,
        by: fn(&str, &str) -> Ordering,
        wanted: impl Fn(DocId) -> bool,
    ) -> Col {
        let order = |l: &IndexSet<String>, a: usize, b: usize| match (l.get_index(a), l.get_index(b)) {
            (Some(a), Some(b)) => by(a, b),
            (a, b) => a.is_some().cmp(&b.is_some()),
        };
        let mut ords = Vec::with_capacity(max as usize);
        let mut failed = HashMap::new();
        let quiet = self.host.quiet.replace(Some(None)).is_some();
        for d in 0..max {
            let mut best: Option<u64> = None;
            if !wanted(d) {
                ords.push(u32::MAX);
                continue;
            }
            self.each(d, &mut |r| {
                let texts = self.texts.borrow();
                let better = best.is_none_or(|b| {
                    let c = order(&texts, r as usize, b as usize);
                    if highest {
                        c.is_gt()
                    } else {
                        c.is_lt()
                    }
                });
                if better {
                    best = Some(r);
                }
            });
            ords.push(best.map_or(u32::MAX, |b| b as u32));
            if let Some(e) = self.host.quiet.borrow_mut().as_mut().and_then(Option::take) {
                failed.insert(d, e);
            }
        }
        let texts = self.texts.into_inner();
        let mut all: Vec<u32> = (0..texts.len() as u32).collect();
        all.sort_unstable_by(|a, b| order(&texts, *a as usize, *b as usize));
        let mut rank = vec![0u32; texts.len()];
        all.iter().enumerate().for_each(|(n, i)| rank[*i as usize] = n as u32);
        ords.iter_mut().filter(|o| **o != u32::MAX).for_each(|o| *o = rank[*o as usize]);
        let dict = all.iter().filter_map(|i| texts.get_index(*i as usize).cloned()).collect();
        let late = (!failed.is_empty() && !quiet)
            .then(|| Box::new(Late { failed, failure: self.host.env.failure.clone() }));
        Col::Sorted(ords, dict, late)
    }
}

/// The result of a script as it appears in `fields`.
pub fn shown(v: &V) -> Value {
    match v {
        V::List(_) => v.json(),
        V::Field(..) => v.json(),
        v => json!([v.json()]),
    }
}

/// A value of a runtime field as it appears in `fields`.
pub fn show(b: &Bound, raw: u64, c: &Col) -> Value {
    match b.ty {
        Type::Long => json!(raw as i64),
        Type::Double => json!(f64::from_bits(raw)),
        Type::Date => json!(b.rules.format().write(raw as i64, Zone::UTC)),
        Type::Bool => json!(raw == 1),
        Type::Text => json!(c.string(raw)),
        Type::Geo => {
            let (lat, lon) = geo::unpack(raw as i64);
            Value::Object(Map::from_iter([
                ("type".to_string(), json!("Point")),
                ("coordinates".to_string(), json!([lon, lat])),
            ]))
        }
    }
}
