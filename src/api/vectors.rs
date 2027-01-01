//! `_termvectors` and `_mtermvectors`: the words of documents, where they are, and how common they are.

use super::*;
use crate::error::token;
use crate::fields;
use crate::search::vectors::{self, Asking, Common, Taste, Vector, Wanted};

/// How many documents are in memory at the same time.
const AT_ONCE: usize = 32;

const BOTH: &str = "either [id] or [doc] can be specified, but not both!";

fn illegal(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

fn broken(m: impl std::fmt::Display) -> EsError {
    EsError::bad("parse_exception", format!("failed to parse term vectors request. {m}"))
}

fn invalid(l: &[String]) -> EsError {
    let l: String = l.iter().enumerate().map(|(i, m)| format!("{}: {m};", i + 1)).collect();
    EsError::bad("action_request_validation_exception", format!("Validation Failed: {l}"))
}

/// A text, or what can be written as one.
fn told(v: &Value) -> Result<String, EsError> {
    match v {
        Value::Null | Value::Array(_) | Value::Object(_) => {
            Err(illegal(format!("Expected text but found {}", token(v))))
        }
        v => Ok(fields::text(v)),
    }
}

fn on(s: &str) -> Result<bool, EsError> {
    match s {
        "true" => Ok(true),
        "false" => Ok(false),
        s => Err(illegal(format!("Failed to parse value [{s}] as only [true] or [false] are allowed."))),
    }
}

fn version(s: &str) -> Result<u64, EsError> {
    s.parse().map_err(|_| illegal(format!("For input string: \"{s}\"")))
}

fn version_type(s: &str) -> Result<(), EsError> {
    match s {
        "internal" | "external" | "external_gte" => Ok(()),
        s => Err(illegal(format!("No version type match [{s}]"))),
    }
}

/// What is asked about one document.
#[derive(Clone)]
struct Options {
    index: Option<String>,
    id: Option<String>,
    /// One that is in no index.
    doc: Option<Value>,
    routing: Option<String>,
    version: Option<u64>,
    wanted: Wanted,
    places: bool,
    ranges: bool,
    /// How many words the fields have in all documents, and how common each word is.
    sums: bool,
    common: bool,
    taste: Option<Taste>,
}

impl Options {
    fn new(index: Option<&str>) -> Options {
        Options {
            index: index.map(str::to_string),
            id: None,
            doc: None,
            routing: None,
            version: None,
            wanted: Wanted::default(),
            places: true,
            ranges: true,
            sums: true,
            common: false,
            taste: None,
        }
    }

    /// What the URL says.
    fn url(&mut self, c: &Call) -> Result<(), EsError> {
        for (k, to) in [
            ("positions", &mut self.places),
            ("offsets", &mut self.ranges),
            ("field_statistics", &mut self.sums),
            ("term_statistics", &mut self.common),
            // There are none, but what is wrong is said.
            ("payloads", &mut false),
            ("realtime", &mut false),
        ] {
            match c.param(k) {
                None => {}
                Some("") => *to = true,
                Some(s) => *to = on(s)?,
            }
        }
        let fields = c.param("fields").into_iter().flat_map(|l| l.split(','));
        self.wanted.fields.extend(fields.map(str::trim).filter(|f| !f.is_empty()).map(str::to_string));
        if let Some(r) = c.routing() {
            self.routing = Some(r);
        }
        if let Some(v) = c.param("version") {
            self.version = Some(version(v)?);
        }
        c.param("version_type").map_or(Ok(()), version_type)
    }

    /// What a body says, or one of the documents in it.
    fn read(&mut self, o: &Map<String, Value>) -> Result<(), EsError> {
        let truth = |v: &Value| match v {
            Value::Bool(b) => Ok(*b),
            Value::String(s) => on(s),
            v => Err(EsError::parsing(format!("Current token ({}) not of boolean type", token(v)))),
        };
        for (k, v) in o {
            match k.as_str() {
                "_index" => self.index = Some(told(v)?),
                "_id" => self.id = Some(told(v)?),
                "doc" if v.is_object() => self.doc = Some(v.clone()),
                "doc" => return Err(illegal(format!("[doc] has to be an object, not {}", token(v)))),
                "routing" => self.routing = Some(told(v)?),
                "version" => self.version = Some(version(&told(v)?)?),
                "version_type" => version_type(&told(v)?)?,
                "fields" => {
                    let Value::Array(l) = v else {
                        return Err(broken("field [fields] must be an array"));
                    };
                    let l = l.iter().map(told).collect::<Result<Vec<_>, _>>()?;
                    // None at all is as if nothing was said.
                    if !l.is_empty() {
                        self.wanted.fields = l;
                    }
                }
                "offsets" => self.ranges = truth(v)?,
                "positions" => self.places = truth(v)?,
                "payloads" => _ = truth(v)?,
                "field_statistics" | "fieldStatistics" => self.sums = truth(v)?,
                "term_statistics" | "termStatistics" => self.common = truth(v)?,
                "per_field_analyzer" | "perFieldAnalyzer" => {
                    let l = match v {
                        Value::Object(o) => o.clone(),
                        Value::Null => Map::new(),
                        v => {
                            let m = "[per_field_analyzer] has to be an object with the names of analyzers";
                            return Err(illegal(format!("{m}, not {}", token(v))));
                        }
                    };
                    if let Some((f, v)) = l.iter().find(|(_, v)| !v.is_string()) {
                        let m =
                            format!("expecting the analyzer at [{f}] to be a String, but found {}", token(v));
                        return Err(illegal(m));
                    }
                    self.wanted.analyzers = l;
                }
                "filter" => self.taste = Some(taste(v)?),
                "dfs" => {
                    return Err(illegal("distributed frequencies is not supported anymore for term vectors"))
                }
                k => return Err(broken(format!("unknown field [{k}]"))),
            }
        }
        Ok(())
    }

    /// Adds what is missing.
    fn check(&self, out: &mut Vec<String>) {
        if self.index.is_none() {
            out.push("index is missing".into());
        }
        if self.id.is_none() && self.doc.is_none() {
            out.push("id or doc is missing".into());
        }
    }
}

/// Which words are shown, if not all.
fn taste(v: &Value) -> Result<Taste, EsError> {
    let Value::Object(o) = v else {
        return Err(illegal(format!("[filter] has to be an object, not {}", token(v))));
    };
    let mut t = Taste::default();
    for (k, v) in o {
        let n = match v {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::String(s) => s.parse().ok(),
            v => return Err(EsError::parsing(format!("Current token ({}) not numeric in [{k}]", token(v)))),
        };
        let n = n.ok_or_else(|| {
            EsError::bad("number_format_exception", format!("For input string: \"{}\"", fields::text(v)))
        })?;
        match k.as_str() {
            "max_num_terms" if n > 0 => t.most = n as usize,
            "max_num_terms" => return Err(illegal("[max_num_terms] must be greater than 0")),
            "min_term_freq" => t.times.0 = n,
            "max_term_freq" => t.times.1 = n,
            "min_doc_freq" => t.docs.0 = n,
            "max_doc_freq" => t.docs.1 = n,
            "min_word_length" => t.length.0 = n,
            "max_word_length" => t.length.1 = n,
            k => {
                let m = format!("the field [{k}] is not valid for filter parameter for term vector request");
                return Err(broken(m));
            }
        }
    }
    Ok(t)
}

/// A document as far as it is known.
struct Seen {
    idx: Arc<Idx>,
    /// Whether the asker may not see all documents of the index.
    limited: bool,
    /// None if there is no such document.
    version: Option<u64>,
    fields: Vec<Vector>,
    common: Vec<Common>,
}

impl Seen {
    fn asking(&self, o: &Options) -> Asking {
        let words = o.common || o.taste.is_some();
        let list = |v: &Vector| if words { v.words.keys().cloned().collect() } else { vec![] };
        let fields = match words || o.sums && !self.limited {
            true => self.fields.iter().map(|v| (v.name.clone(), list(v))).collect(),
            false => vec![],
        };
        Asking { fields, sums: o.sums, times: o.common }
    }

    /// Whether the index does not know all of the document yet, because it was written a moment ago.
    fn is_new(&self) -> bool {
        let unknown = |(v, c): (&Vector, &Common)| v.own && (c.docs == 0 || c.words.iter().any(|w| w.0 == 0));
        self.fields.iter().zip(&self.common).any(unknown)
    }

    fn write(&self, o: &Options, began: Instant, out: &mut String) {
        use std::fmt::Write as _;
        let text = |s: &str| Value::from(s).to_string();
        *out += &format!("{{\"_index\":{}", text(&self.idx.name));
        if let Some(id) = &o.id {
            *out += &format!(",\"_id\":{}", text(id));
        }
        let (v, found) = (self.version.unwrap_or(0), self.version.is_some());
        let took = began.elapsed().as_millis();
        _ = write!(out, ",\"_version\":{v},\"found\":{found},\"took\":{took}");
        if !found {
            out.push('}');
            return;
        }
        *out += ",\"term_vectors\":{";
        let none = Common::default();
        for (n, v) in self.fields.iter().enumerate() {
            let c = self.common.get(n).unwrap_or(&none);
            *out += if n > 0 { "," } else { "" };
            *out += &format!("{}:{{", text(&v.name));
            if o.sums && !self.limited {
                let Common { docs, pairs, times, .. } = c;
                _ = write!(
                    out,
                    "\"field_statistics\":{{\"sum_doc_freq\":{pairs},\"doc_count\":{docs},\"sum_ttf\":{times}}},"
                );
            }
            *out += "\"terms\":{";
            let best = o.taste.as_ref().map(|t| t.choose(v, c));
            let mut first = true;
            for (i, (word, spots)) in v.words.iter().enumerate() {
                let score = best.as_ref().map(|b| b.get(word));
                if score == Some(None) {
                    continue;
                }
                *out += if first { "" } else { "," };
                first = false;
                *out += &format!("{}:{{", text(word));
                let (docs, times) = c.words.get(i).copied().unwrap_or_default();
                if o.common && docs > 0 {
                    _ = write!(out, "\"doc_freq\":{docs},\"ttf\":{times},");
                }
                _ = write!(out, "\"term_freq\":{}", spots.len());
                let (places, ranges) = (v.places && o.places, v.ranges && o.ranges);
                if places || ranges {
                    *out += ",\"tokens\":[";
                    for (n, s) in spots.iter().enumerate() {
                        *out += if n > 0 { ",{" } else { "{" };
                        if places {
                            _ = write!(out, "\"position\":{}", s.place);
                        }
                        if ranges {
                            let more = if places { "," } else { "" };
                            _ = write!(out, "{more}\"start_offset\":{},\"end_offset\":{}", s.start, s.end);
                        }
                        out.push('}');
                    }
                    out.push(']');
                }
                if let Some(s) = score.flatten() {
                    _ = write!(out, ",\"score\":{s:?}");
                }
                out.push('}');
            }
            *out += "}}";
        }
        *out += "}}";
    }
}

impl Call<'_> {
    pub(super) fn vectors(&self, app: &App, index: &str, id: Option<&str>) -> Result<Reply> {
        let mut o = Options::new(Some(index));
        o.id = id.map(str::to_string);
        match self.json()? {
            Value::Null => {}
            Value::Object(b) => o.read(&b)?,
            b => return Err(broken(format!("expected an object but found {}", token(&b))).into()),
        }
        let asked = std::mem::take(&mut o.wanted.fields);
        o.url(self)?;
        for f in asked {
            if !o.wanted.fields.contains(&f) {
                o.wanted.fields.push(f);
            }
        }
        if o.id.is_some() && o.doc.is_some() {
            return Err(broken(BOTH).into());
        }
        let mut missing = Vec::new();
        o.check(&mut missing);
        if !missing.is_empty() {
            return Err(invalid(&missing).into());
        }
        let (mut out, mut taken) = (String::new(), app.engine.room.start());
        self.write_vectors(app, &[o], &mut out, &mut taken)?.map_or(Ok(()), Err)?;
        raw(200, out)
    }

    pub(super) fn many_vectors(&self, app: &App, index: Option<&str>) -> Result<Reply> {
        let mut said = Options::new(index);
        said.url(self)?;
        let (mut list, mut ids) = (Vec::new(), Vec::new());
        let b = match self.json()? {
            Value::Null => Map::new(),
            Value::Object(b) => b,
            b => return Err(broken(format!("expected an object but found {}", token(&b))).into()),
        };
        for (k, v) in &b {
            match (k.as_str(), v) {
                ("docs", Value::Array(l)) => {
                    for d in l {
                        let Value::Object(d) = d else {
                            return Err(illegal("docs array element should include an object").into());
                        };
                        // Parameters that come before the documents count for them too.
                        let mut o = said.clone();
                        o.read(d)?;
                        if o.id.is_some() && o.doc.is_some() {
                            return Err(broken(BOTH).into());
                        }
                        list.push(o);
                    }
                }
                ("ids", Value::Array(l)) => {
                    let id =
                        |v: &Value| told(v).map_err(|_| illegal("ids array element should only contain ids"));
                    ids = l.iter().map(id).collect::<Result<_, _>>()?;
                }
                ("parameters", Value::Object(o)) => said.read(o)?,
                (k, Value::Array(_) | Value::Object(_)) => {
                    let t = if v.is_array() { "ARRAY" } else { "OBJECT" };
                    let m = format!("no parameter named [{k}] and type {t}");
                    return Err(EsError::bad("parse_exception", m).into());
                }
                (k, _) => {
                    let m = format!("_mtermvectors: Parameter [{k}] not supported");
                    return Err(EsError::bad("parse_exception", m).into());
                }
            }
        }
        let more = self.param("ids").into_iter().flat_map(|l| l.split(','));
        ids.extend(more.map(str::trim).filter(|i| !i.is_empty()).map(str::to_string));
        let mut seen = HashSet::new();
        ids.retain(|id| seen.insert(id.clone()));
        list.extend(ids.into_iter().map(|id| Options { id: Some(id), doc: None, ..said.clone() }));
        let mut missing = Vec::new();
        for (n, o) in list.iter().enumerate() {
            let before = missing.len();
            o.check(&mut missing);
            if missing.len() > before {
                missing.push(format!("at multi term vectors for doc {n}"));
            }
        }
        if list.is_empty() {
            missing.push("multi term vectors: no documents requested".into());
        }
        if !missing.is_empty() {
            return Err(invalid(&missing).into());
        }
        let (mut out, mut taken) = (String::from("{\"docs\":["), app.engine.room.start());
        for (n, l) in list.chunks(AT_ONCE).enumerate() {
            out += if n > 0 { "," } else { "" };
            self.write_vectors(app, l, &mut out, &mut taken)?;
        }
        out += "]}";
        raw(200, out)
    }

    /// Writes the words of some documents, one after the other. Returns what went wrong with the last of them, which
    /// is there instead of it.
    fn write_vectors(
        &self,
        app: &App,
        l: &[Options],
        out: &mut String,
        taken: &mut Taken,
    ) -> Result<Option<anyhow::Error>> {
        let began = Instant::now();
        // The words are only needed until they are written.
        let mut room = app.engine.room.start();
        let mut seen: Vec<Result<Seen>> = self.with_words(app, l, &mut room)?;
        // What is asked about the same index, which may not look the same for everything.
        let mut groups: Vec<(Arc<Idx>, Vec<usize>)> = Vec::new();
        for (n, s) in seen.iter().enumerate() {
            let Ok(s) = s else { continue };
            let same = |i: &Idx| i.uuid == s.idx.uuid && i.mapping.read().hides_like(&s.idx.mapping.read());
            match groups.iter_mut().find(|g| same(&g.0)) {
                Some(g) => g.1.push(n),
                None => groups.push((s.idx.clone(), vec![n])),
            }
        }
        for (idx, members) in groups {
            self.know(app, &idx, &members, l, &mut seen)?;
            if members.iter().any(|n| seen[*n].as_ref().is_ok_and(Seen::is_new)) {
                self.refresh_one(app, &idx)?;
                self.know(app, &idx, &members, l, &mut seen)?;
            }
        }
        let mut last = None;
        for (n, (s, o)) in seen.into_iter().zip(l).enumerate() {
            let before = out.len();
            *out += if n > 0 { "," } else { "" };
            last = match s {
                Ok(s) => {
                    s.write(o, began, out);
                    None
                }
                Err(e) => {
                    let mut v = json!({"_index": o.index});
                    if let Some(id) = &o.id {
                        v["_id"] = json!(id);
                    }
                    v["error"] = error_json(&to_es(&e));
                    *out += &v.to_string();
                    Some(e)
                }
            };
            taken.add(out.len() - before)?;
        }
        Ok(last)
    }

    /// Reads documents and finds their words.
    fn with_words(&self, app: &App, l: &[Options], taken: &mut Taken) -> Result<Vec<Result<Seen>>> {
        let place = |o: &Options| -> Result<_> {
            let name = o.index.as_deref().unwrap_or_default();
            let (idx, sights) = self.single(app, name)?;
            if sights.is_some() && (o.common || o.taste.is_some()) {
                let m = "[term_statistics] and [filter] need the right to see all documents of the index";
                return Err(EsError::new(403, "security_exception", m).into());
            }
            let routing = match &o.id {
                Some(id) => Self::routing_of(app, name, &idx, id, o.routing.as_deref())?,
                None => o.routing.clone(),
            };
            Ok((idx, routing, sights))
        };
        let places: Vec<Result<_>> = l.iter().map(place).collect();
        let asked = places.iter().zip(l).filter_map(|(p, o)| {
            let (idx, routing, sights) = p.as_ref().ok()?;
            let (idx, sights) = (idx.clone(), sights.clone());
            Some(Asked { idx, id: o.id.as_deref()?, routing: routing.clone(), sights })
        });
        let mut docs = self.docs(app, &asked.collect::<Vec<_>>())?.into_iter();
        let mut out = Vec::with_capacity(l.len());
        for (p, o) in places.into_iter().zip(l) {
            let (idx, routing, sights) = match p {
                Ok(p) => p,
                Err(e) => {
                    out.push(Err(e));
                    continue;
                }
            };
            let row = o.id.as_ref().and_then(|_| docs.next().flatten());
            let limited = sights.is_some();
            let mut s = Seen { idx, limited, version: None, fields: vec![], common: vec![] };
            let mut find = |doc: &Value, routing: Option<&str>| {
                let m = s.idx.mapping.read().clone();
                vectors::vectors(&m, doc, (routing, o.doc.is_some()), &o.wanted, taken)
            };
            let found = match (&o.doc, &row) {
                (Some(d), _) => find(d, routing.as_deref()).map(|l| (Some(0), l)),
                (None, None) => Ok((None, vec![])),
                (None, Some(r)) => match Self::is_version(&s.idx, &r.id, r.version, o.version) {
                    Err(e) => Err(e.into()),
                    Ok(()) if r.source.is_empty() => Ok((Some(r.version), vec![])),
                    Ok(()) => find(&serde_json::from_str(&r.source)?, r.routing.as_deref())
                        .map(|l| (Some(r.version), l)),
                },
            };
            out.push(found.map(|(version, fields)| {
                (s.version, s.fields) = (version, fields);
                s
            }));
        }
        Ok(out)
    }

    /// Finds out how common the words of some documents of an index are.
    fn know(
        &self,
        app: &App,
        idx: &Arc<Idx>,
        members: &[usize],
        l: &[Options],
        seen: &mut [Result<Seen>],
    ) -> Result<()> {
        // Those that want the same can be asked about together.
        let mut ask: BTreeMap<(bool, bool), (Vec<usize>, Asking)> = BTreeMap::new();
        for n in members {
            let Ok(s) = &seen[*n] else { continue };
            let a = s.asking(&l[*n]);
            if a.fields.is_empty() {
                continue;
            }
            let (of, all) = ask.entry((a.sums, a.times)).or_default();
            of.extend(a.fields.iter().map(|_| *n));
            let fields = all.fields.drain(..).chain(a.fields).collect();
            *all = Asking { fields, ..a };
        }
        if ask.is_empty() {
            return Ok(());
        }
        let snap = search::snapshot(&app.engine, vec![idx.clone()], &Routes::default())?;
        members.iter().for_each(|n| {
            if let Ok(s) = &mut seen[*n] {
                s.common.clear();
            }
        });
        for (of, a) in ask.into_values() {
            for (n, c) in of.into_iter().zip(vectors::everywhere(&snap, &a)?) {
                if let Ok(s) = &mut seen[n] {
                    s.common.push(c);
                }
            }
        }
        Ok(())
    }

    /// Makes what was written to an index known to searches.
    fn refresh_one(&self, app: &App, idx: &Arc<Idx>) -> Result<()> {
        if idx.groups().is_none() && idx.abroad.is_none() {
            idx.refresh()?;
        }
        self.on_parts(app, std::slice::from_ref(idx), || Work::Refresh)?;
        Ok(())
    }
}
