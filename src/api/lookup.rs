//! Queries that need documents: `terms` can take its values from one, `more_like_this` looks for others like
//! it, `percolate` asks stored queries about it, and `geo_shape` compares with a shape in it. What they need is put
//! into the request before anything else sees it, so that it is read once, and with the rights of whoever asks.

use super::*;
use crate::query::similar::{Item, WORDS};

/// How many documents and places in them one request may name.
const MOST_PLACES: usize = 1024;
/// How many values one of them may have.
const MOST_VALUES: usize = 65_536;
/// How much all the values that are put into a request may need.
const MOST_BYTES: usize = 32 << 20;
/// How many documents are in memory at the same time.
const AT_ONCE: usize = 32;

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone)]
struct Place {
    index: String,
    id: String,
    path: String,
    routing: Option<String>,
}

impl Place {
    /// `None` if it is something else, or wrong. The query says what is wrong with it then.
    fn read(v: &Value) -> Option<Place> {
        let o = v.as_object()?;
        if o.keys().any(|k| !matches!(k.as_str(), "index" | "id" | "path" | "routing")) {
            return None;
        }
        let text = |k: &str| Some(o.get(k)?.as_str()?.to_string());
        let routing = match o.get("routing") {
            None => None,
            Some(v) => Some(v.as_str()?.to_string()),
        };
        Some(Place { index: text("index")?, id: text("id")?, path: text("path")?, routing })
    }
}

/// A document for `percolate`.
struct Whole {
    index: String,
    id: String,
    routing: Option<String>,
    /// Which one it has to be.
    version: Option<u64>,
}

impl Whole {
    /// `None` if none is wanted, or if something is wrong with it.
    fn read(o: &Map<String, Value>) -> Option<Whole> {
        let others = ["document", "documents"];
        let texts = ["field", "name", "index", "id", "routing", "preference"];
        let wrong = |(k, v): (&String, &Value)| {
            let k = k.as_str();
            others.contains(&k) || texts.contains(&k) && !v.is_string()
        };
        if o.iter().any(wrong) {
            return None;
        }
        let text = |k: &str| Some(o.get(k)?.as_str()?.to_string());
        let version = match o.get("version") {
            None => None,
            Some(v) => Some(v.as_u64().or_else(|| v.as_str()?.parse().ok())?),
        };
        Some(Whole { index: text("index")?, id: text("id")?, routing: text("routing"), version })
    }
}

fn has(v: &Value, keys: &[&str]) -> bool {
    keys.iter().any(|k| v.get(k).is_some())
}

/// What a request leaves to be read.
enum Hole<'a> {
    /// Where the values go.
    Values(Place, &'a mut Value),
    /// A document that others should be like, which gets its words.
    Words(Box<Item>, &'a mut Map<String, Value>),
    /// A document that `percolate` asks about.
    Whole(Whole, &'a mut Map<String, Value>),
    /// A shape for `geo_shape`.
    Shape(Place, &'a mut Map<String, Value>),
}

/// Finds them all. What is wrong in any way stays as it is, and the query says what that is.
fn find<'a>(v: &'a mut Value, out: &mut Vec<Hole<'a>>) {
    let o = match v {
        Value::Object(o) => o,
        Value::Array(a) => return a.iter_mut().for_each(|v| find(v, out)),
        _ => return,
    };
    for (k, v) in o {
        match k.as_str() {
            // What is in there belongs to somebody else.
            "script" if has(v, &["source", "id", "inline"]) => {}
            "more_like_this" if has(v, &["like"]) => find_like(v, out),
            "percolate" if has(v, &["field"]) => {
                let o = v.as_object_mut().and_then(|o| Some((Whole::read(o)?, o)));
                out.extend(o.map(|(w, o)| Hole::Whole(w, o)));
            }
            "terms" if v.is_object() => {
                for v in v.as_object_mut().into_iter().flat_map(Map::values_mut) {
                    match Place::read(v) {
                        Some(p) => out.push(Hole::Values(p, v)),
                        None => find(v, out),
                    }
                }
            }
            "geo_shape" if v.is_object() => {
                for v in v.as_object_mut().into_iter().flat_map(Map::values_mut) {
                    if let Some(p) = v.get("indexed_shape").filter(|_| !has(v, &["shape"])).and_then(shape) {
                        out.extend(v.as_object_mut().map(|o| Hole::Shape(p, o)));
                    }
                }
            }
            _ => find(v, out),
        }
    }
}

/// Where a shape is. Elasticsearch has a usual index and field for them.
fn shape(v: &Value) -> Option<Place> {
    let mut v = v.as_object()?.clone();
    v.entry("index").or_insert("shapes".into());
    v.entry("path").or_insert("shape".into());
    Place::read(&v.into())
}

/// The first value at a path that is there, whatever it is.
fn first<'v>(v: &'v Value, path: &str) -> Option<&'v Value> {
    if path.is_empty() {
        return Some(v).filter(|v| !v.is_null());
    }
    match v {
        Value::Array(a) => a.iter().find_map(|v| first(v, path)),
        Value::Object(o) => o.iter().find_map(|(k, v)| {
            let rest = path.strip_prefix(k.as_str())?;
            let rest = if rest.is_empty() { rest } else { rest.strip_prefix('.')? };
            first(v, rest)
        }),
        _ => None,
    }
}

/// The same in a `more_like_this`.
fn find_like<'a>(v: &'a mut Value, out: &mut Vec<Hole<'a>>) {
    let fields = v["fields"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let fields: Vec<String> = fields.map(str::to_string).collect();
    let sides =
        v.as_object_mut().into_iter().flatten().filter(|(k, _)| matches!(k.as_str(), "like" | "unlike"));
    for (_, v) in sides {
        let l = match v {
            Value::Array(l) => l.as_mut_slice(),
            v => std::slice::from_mut(v),
        };
        for o in l.iter_mut().filter_map(Value::as_object_mut) {
            // Only this module may say that. The query does not know the other name.
            if let Some(v) = o.remove(WORDS) {
                o.insert(format!("{WORDS} "), v);
            }
            let Ok(mut i) = Item::parse(o) else { continue };
            if i.fields.is_empty() && i.doc.is_none() {
                i.fields.clone_from(&fields);
            }
            out.push(Hole::Words(Box::new(i), o));
        }
    }
}

/// The values at a path. Every way to divide it into names counts, as names can have dots.
fn dig(v: &Value, path: &str, out: &mut Vec<Value>) {
    match v {
        Value::Array(a) => a.iter().for_each(|v| dig(v, path, out)),
        Value::Object(o) if !path.is_empty() => {
            for (k, v) in o {
                match path.strip_prefix(k.as_str()) {
                    Some("") => dig(v, "", out),
                    Some(rest) => {
                        if let Some(rest) = rest.strip_prefix('.') {
                            dig(v, rest, out);
                        }
                    }
                    None => {}
                }
            }
        }
        Value::Object(_) | Value::Null => {}
        v if path.is_empty() => out.push(v.clone()),
        _ => {}
    }
}

/// An index with what may be seen of it.
type Seen = (Arc<Idx>, Option<Value>);

/// The documents that a request needs, by the name of the index that it says and their ids, with the numbers
/// of the holes that they are for.
type Docs<'a> = BTreeMap<(&'a str, &'a str, Option<&'a str>), Vec<usize>>;

/// Keeps count of how much is put into a request.
struct Room(usize);

impl Room {
    fn take(&mut self, n: usize) -> Result<()> {
        self.0 = self.0.checked_sub(n).ok_or_else(|| {
            let m = format!("what a request looks up in documents needs more than {} MB", MOST_BYTES >> 20);
            EsError::bad("illegal_argument_exception", m)
        })?;
        Ok(())
    }
}

/// About how much memory a value needs.
fn size(v: &Value) -> usize {
    32 + match v {
        Value::String(s) => s.len(),
        Value::Array(l) => l.iter().map(size).sum(),
        Value::Object(o) => o.iter().map(|(k, v)| 32 + k.len() + size(v)).sum(),
        _ => 0,
    }
}

/// Whether a query needs other documents.
pub(super) fn is_needed(query: &Value) -> bool {
    let (mut query, mut holes) = (query.clone(), Vec::new());
    find(&mut query, &mut holes);
    !holes.is_empty()
}

impl Call<'_> {
    /// Puts what queries refer to in documents into a request: the values for `terms`, and the words for
    /// `more_like_this`. `around` are the indices that the request is about.
    pub(super) fn look_up(
        &self,
        app: &App,
        b: &mut Value,
        around: impl FnOnce() -> Result<Resolved>,
    ) -> Result<()> {
        // What the server asks itself, like the query of an alert, has no rights of its own that could
        // be checked. The query refuses what is left as it is.
        if self.who.is_system() && app.users.is_on() {
            return Ok(());
        }
        let mut holes = Vec::new();
        find(b, &mut holes);
        if holes.is_empty() {
            return Ok(());
        }
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let is_own = |h: &Hole| matches!(h, Hole::Words(i, _) if i.index.is_none());
        let around = if holes.iter().any(is_own) { Some(around()?) } else { None };
        let around: Vec<Seen> = around.map_or(vec![], |r| {
            let sights = r.sights;
            r.list.into_iter().map(|i| (i, sights.clone())).collect()
        });
        let may = |n: &str| self.who.on(n, rights::index::READ);
        let mut named: BTreeMap<String, Option<Seen>> = BTreeMap::new();
        for h in &holes {
            let (name, id, routing, must) = match h {
                Hole::Values(p, _) | Hole::Shape(p, _) => {
                    (p.index.as_str(), Some(p.id.as_str()), &p.routing, true)
                }
                Hole::Words(i, _) => match &i.index {
                    Some(n) => (n.as_str(), i.id.as_deref(), &i.routing, false),
                    None => continue,
                },
                Hole::Whole(w, _) => (w.index.as_str(), Some(w.id.as_str()), &w.routing, true),
            };
            if !named.contains_key(name) {
                let many =
                    name.is_empty() || name == "_all" || name.starts_with('-') || name.contains(['*', ',']);
                let found = match many {
                    true => Err(EsError::index_not_found(name).into()),
                    false => Self::the_one(app, name, &may),
                };
                // An index that is not there has no documents that others could be like.
                named.insert(name.to_string(), if must { Some(found?) } else { found.ok() });
            }
            if must && named[name].is_none() {
                Self::the_one(app, name, &may)?;
            }
            if let (Some(id), Some((idx, _))) = (id, &named[name]) {
                Self::routing_of(app, name, idx, id, routing.as_deref())?;
            }
        }
        // Which documents are needed for what.
        let (mut docs, mut places, mut count): (Docs, _, _) = (BTreeMap::new(), BTreeSet::new(), 0);
        for (n, h) in holes.iter().enumerate() {
            match h {
                Hole::Values(p, _) | Hole::Shape(p, _) => {
                    docs.entry((&p.index, &p.id, p.routing.as_deref())).or_default().push(n);
                    count += usize::from(places.insert(p));
                }
                Hole::Whole(w, _) => {
                    docs.entry((&w.index, &w.id, w.routing.as_deref())).or_default().push(n);
                    count += 1;
                }
                Hole::Words(i, _) => {
                    let l: Vec<&str> = match &i.index {
                        Some(name) => vec![name],
                        None => around.iter().map(|s| s.0.name.as_str()).collect(),
                    };
                    count += l.len();
                    if let Some(id) = &i.id {
                        let routing = i.routing.as_deref();
                        l.iter().for_each(|name| docs.entry((name, id, routing)).or_default().push(n));
                    }
                }
            }
        }
        if count > MOST_PLACES {
            let m = format!("a request can look up {MOST_PLACES} documents and places in them, not {count}");
            return Err(bad(m).into());
        }
        let index = |name: &str| -> Option<&Seen> {
            named.get(name).and_then(Option::as_ref).or_else(|| around.iter().find(|s| s.0.name == name))
        };
        let mut room = Room(MOST_BYTES);
        // The same values can be wanted more than once.
        let mut found: Vec<Value> = holes.iter().map(|_| Value::Null).collect();
        for (h, found) in holes.iter().zip(&mut found) {
            let Hole::Words(i, _) = h else { continue };
            let Some(doc) = &i.doc else { continue };
            let l: Vec<(&str, &Seen)> = match &i.index {
                Some(n) => index(n).map(|s| ("", s)).into_iter().collect(),
                None => around.iter().map(|s| (s.0.name.as_str(), s)).collect(),
            };
            for (name, (idx, _)) in l {
                if let Some(w) = i.words(&idx.mapping.read(), doc) {
                    room.take(size(&w))?;
                    found[name] = w;
                }
            }
        }
        let docs: Vec<_> =
            docs.iter().filter_map(|((name, id, r), l)| Some((*name, (*id, *r), index(name)?, l))).collect();
        for l in docs.chunks(AT_ONCE) {
            let ask = l.iter().map(|(name, (id, r), (idx, sights), _)| {
                let routing = app.engine.routing_for(name, idx, *r)?;
                Ok(Asked { idx: idx.clone(), id, routing, sights: sights.clone() })
            });
            let rows = self.docs(app, &ask.collect::<Result<Vec<_>, EsError>>()?)?;
            for ((name, _, (idx, _), l), row) in l.iter().zip(rows) {
                let Some(row) = row else { continue };
                for n in *l {
                    let Hole::Whole(w, _) = &holes[*n] else { continue };
                    if let Some(v) = w.version.filter(|v| *v != row.version) {
                        let m = format!(
                            "[{}]: version conflict, current version [{}] is different than the one provided [{v}]",
                            w.id, row.version
                        );
                        return Err(EsError::new(409, "version_conflict_engine_exception", m).into());
                    }
                    if row.source.is_empty() {
                        return Err(
                            bad(format!("indexed document [{}/{}] source disabled", w.index, w.id)).into()
                        );
                    }
                }
                if row.source.is_empty() {
                    continue;
                }
                let doc: Value = serde_json::from_str(&row.source)?;
                for n in *l {
                    match &holes[*n] {
                        Hole::Whole(..) => {
                            room.take(size(&doc))?;
                            found[*n] = doc.clone();
                        }
                        Hole::Shape(p, _) => {
                            let Some(s) = first(&doc, p.path.trim_end_matches('.')) else {
                                let m =
                                    format!("Shape with name [{}] found but missing {} field", p.id, p.path);
                                return Err(EsError::new(500, "illegal_state_exception", m).into());
                            };
                            room.take(size(s))?;
                            found[*n] = s.clone();
                        }
                        Hole::Values(p, _) => {
                            let mut out = Vec::new();
                            dig(&doc, p.path.trim_end_matches('.'), &mut out);
                            if out.len() > MOST_VALUES {
                                let m = format!(
                                    "The number of terms [{}] used in the Terms Query request has exceeded the \
                                     allowed maximum of [{MOST_VALUES}].",
                                    out.len()
                                );
                                return Err(bad(m).into());
                            }
                            found[*n] = Value::Array(out);
                            room.take(size(&found[*n]))?;
                        }
                        Hole::Words(i, _) => {
                            if i.version.is_some_and(|v| v != row.version) {
                                continue;
                            }
                            if let Some(w) = i.words(&idx.mapping.read(), &doc) {
                                room.take(size(&w))?;
                                found[*n][if i.index.is_some() { "" } else { name }] = w;
                            }
                        }
                    }
                }
            }
        }
        for (h, found) in holes.into_iter().zip(found) {
            match h {
                // A document that is not there has no values.
                Hole::Values(_, v) => *v = if found.is_null() { json!([]) } else { found },
                Hole::Shape(p, _) if found.is_null() => {
                    return Err(bad(format!("Shape with ID [{}] not found", p.id)).into());
                }
                Hole::Shape(_, o) => {
                    o.shift_remove("indexed_shape");
                    o.insert("shape".into(), found);
                }
                Hole::Whole(w, _) if found.is_null() => {
                    let m = format!("indexed document [{}/{}] couldn't be found", w.index, w.id);
                    return Err(EsError::new(404, "resource_not_found_exception", m).into());
                }
                Hole::Whole(_, o) => {
                    o.retain(|k, _| {
                        !matches!(k.as_str(), "index" | "id" | "routing" | "preference" | "version")
                    });
                    o.insert("document".into(), found);
                }
                Hole::Words(_, o) => {
                    o.insert(WORDS.into(), if found.is_null() { json!({}) } else { found });
                }
            }
        }
        Ok(())
    }

    /// The indices that a search is about.
    pub(super) fn around(&self, app: &App, pit: Option<&str>, expr: &str) -> Result<Resolved> {
        let read = |n: &str| self.who.on(n, rights::index::READ);
        let expr = match pit {
            None => expr.to_string(),
            Some(id) => {
                let p = app.pits.lock();
                let mine = p.get(id).filter(|c| c.owner == self.who.mark());
                mine.map_or(vec![], |c| c.state.snap.indices().collect()).join(",")
            }
        };
        if pit.is_some() && expr.is_empty() {
            return Ok(Resolved::new(vec![], None));
        }
        if super::remote::is_abroad(&expr) {
            return self.look_abroad(app, &expr, true);
        }
        app.engine.look(&expr, Scope::docs(true, self.scope().hidden || pit.is_some()), &read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(v: &Value, path: &str) -> Value {
        let mut out = vec![];
        dig(v, path, &mut out);
        Value::Array(out)
    }

    #[test]
    fn values_at_a_path() {
        let v = json!({
            "one": "b", "list": ["a", null, ["d"], {"x": 1}], "o": {"p": ["a"], "l": [{"q": "a"}, {"q": ["b", "c"]}, {"r": 1}]},
            "a.b": [true, 1.5], "n": {"a": null, "a.b": "x", "c": {"d": 1}, "c.d": 2}, "none": null
        });
        for (path, l) in [
            ("one", json!(["b"])),
            ("list", json!(["a", "d"])),
            ("list.x", json!([1])),
            ("o.p", json!(["a"])),
            ("o.l.q", json!(["a", "b", "c"])),
            ("o.l", json!([])),
            ("a.b", json!([true, 1.5])),
            ("n.a.b", json!(["x"])),
            ("n.c.d", json!([1, 2])),
            ("one.x", json!([])),
            ("on", json!([])),
            ("none", json!([])),
            ("", json!([])),
            (".one", json!([])),
        ] {
            assert_eq!(at(&v, path), l, "{path}");
        }
    }

    #[test]
    fn places_in_a_request() {
        let far = json!({"index": "i", "id": "1", "path": "p"});
        let count = |mut v: Value| {
            let mut out = vec![];
            find(&mut v, &mut out);
            out.len()
        };
        assert_eq!(
            count(json!({"query": {"bool": {"must": [{"terms": {"k": far}}, {"terms": {"n": far}}]}}})),
            2
        );
        assert_eq!(count(json!({"aggs": {"terms": {"filter": {"terms": {"k": far}}}}})), 1);
        let like = json!({"more_like_this": {"like": ["a", {"doc": {"terms": {"k": far}}}, {"_id": "1"}]}});
        assert_eq!(count(like), 2);
        assert_eq!(count(json!({"more_like_this": {"like": {"_id": "1", "_words": {}}}})), 0);
        for name in ["script", "more_like_this", "like"] {
            assert_eq!(count(json!({"filters": {name: {"terms": {"k": far}}}})), 1);
        }
        let more = json!({"index": "i", "id": "1", "path": "p", "routing": "r"});
        assert_eq!(count(json!({"terms": {"k": more, "boost": 2}})), 1);
        // Something else, or wrong.
        for v in [
            json!({"terms": {"k": ["a"]}}),
            json!({"terms": {"k": {"index": "i", "id": 1, "path": "p"}}}),
            json!({"terms": {"k": {"index": "i", "id": "1"}}}),
            json!({"terms": {"k": {"index": "i", "id": "1", "path": "p", "x": 1}}}),
            json!({"aggs": {"terms": {"aggs": {"index": {}, "id": {}, "path": {}}}}}),
            json!({"script": {"source": "1", "params": {"terms": {"k": far}}}}),
        ] {
            assert_eq!(count(v.clone()), 0, "{v}");
        }
    }
}
