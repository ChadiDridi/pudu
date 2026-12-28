//! Requests for many documents: `_bulk` and `_mget`.

use super::*;
use crate::error::token;

/// What may be said about a document in `_bulk`, next to what is to be done with it.
const KNOWN: [&str; 14] = [
    "_index",
    "_id",
    "routing",
    "op_type",
    "version",
    "version_type",
    "if_seq_no",
    "if_primary_term",
    "retry_on_conflict",
    "pipeline",
    "_source",
    "require_alias",
    "require_data_stream",
    "list_executed_pipelines",
];

fn bad(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

/// What line `at` of a `_bulk` request says is to be done, and with what document. What is not known is refused:
/// the document would go to another place than was asked for.
fn action(a: &Map<String, Value>, at: usize) -> Result<(&'static str, &Map<String, Value>), EsError> {
    let malformed = |m: String| bad(format!("Malformed action/metadata line [{at}], {m}"));
    let Some((name, meta)) = a.iter().next() else {
        return Err(malformed("expected FIELD_NAME but found [END_OBJECT]".into()));
    };
    let Value::Object(meta) = meta else {
        return Err(malformed(format!("expected START_OBJECT or END_OBJECT but found [{}]", token(meta))));
    };
    let name = match name.as_str() {
        "index" => "index",
        "create" => "create",
        "update" => "update",
        "delete" => "delete",
        o => {
            let m = format!("expected field [create], [delete], [index] or [update] but found [{o}]");
            return Err(malformed(m));
        }
    };
    for (k, v) in meta {
        match k.as_str() {
            "dynamic_templates" if v.is_object() => {}
            // Clients for Elasticsearch 7 still say it.
            "_type" => {}
            k if !KNOWN.contains(&k) => {
                return Err(bad(format!("Action/metadata line [{at}] contains an unknown parameter [{k}]")));
            }
            _ if matches!(v, Value::Array(_) | Value::Object(_)) => {
                let m = format!("expected a simple value for field [{k}] but found [{}]", token(v));
                return Err(malformed(m));
            }
            _ => {}
        }
    }
    let creates = name == "index" && meta.get("op_type").is_some_and(|t| t == "create");
    Ok((if creates { "create" } else { name }, meta))
}

/// Refuses what an update does not know. It would not be seen that it did something else.
pub(super) fn check_update(b: &Value) -> Result<(), EsError> {
    let wrong = |m: String| EsError::bad("x_content_parse_exception", format!("[UpdateRequest] {m}"));
    let invalid =
        |m: &str| EsError::bad("action_request_validation_exception", format!("Validation Failed: 1: {m};"));
    let Some(o) = b.as_object() else { return Err(wrong("needs an object".into())) };
    for (k, v) in o {
        let good = match k.as_str() {
            "doc" | "upsert" => v.is_object(),
            "script" => v.is_object() || v.is_string(),
            "doc_as_upsert" | "scripted_upsert" | "detect_noop" => crate::fields::is_true(v).is_some(),
            "_source" => !v.is_number(),
            "if_seq_no" | "if_primary_term" => crate::fields::text(v).parse::<u64>().is_ok(),
            k => return Err(wrong(format!("unknown field [{k}]"))),
        };
        if !good {
            return Err(wrong(format!("{k} doesn't support values of type: {}", token(v))));
        }
    }
    match (o.contains_key("script"), o.contains_key("doc")) {
        (true, true) => Err(invalid("can't provide both script and doc")),
        (false, false) => Err(invalid("script or doc is missing")),
        _ => Ok(()),
    }
}

/// The documents that a `_mget` request is about.
fn wanted(b: &Value, has_index: bool) -> Result<Vec<Value>, EsError> {
    let invalid =
        |m: &str| EsError::bad("action_request_validation_exception", format!("Validation Failed: 1: {m};"));
    let mut out = Vec::new();
    for (k, v) in b.as_object().into_iter().flatten() {
        let Value::Array(l) = v else {
            let found = token(v);
            let m = format!("unexpected token [{found}], expected [FIELD_NAME] or [START_ARRAY]");
            return Err(EsError::parsing(m));
        };
        match k.as_str() {
            "docs" => out.extend(l.iter().cloned()),
            "ids" => out.extend(l.iter().map(|i| json!({ "_id": i }))),
            _ => return Err(EsError::parsing(format!("unknown key [{k}] for a START_ARRAY"))),
        }
    }
    if out.is_empty() {
        return Err(invalid("no documents to get"));
    }
    for (n, d) in out.iter().enumerate() {
        let Value::Object(o) = d else {
            return Err(bad("docs array element should include an object"));
        };
        for k in o.keys() {
            match k.as_str() {
                "_index" | "_id" | "routing" | "stored_fields" | "version" | "version_type" | "_source" => {}
                // Clients for Elasticsearch 7 still say it.
                "_type" => {}
                "fields" => {
                    let m = "Unsupported field [fields] used, expected [stored_fields] instead";
                    return Err(EsError::parsing(m));
                }
                k => {
                    let m = format!("failed to parse multi get request. unknown field [{k}]");
                    return Err(EsError::bad("parse_exception", m));
                }
            }
        }
        if !has_index && !o.contains_key("_index") {
            return Err(invalid(&format!("index is missing for doc {n}")));
        }
        if o.get("_id").is_none_or(Value::is_null) {
            return Err(invalid(&format!("id is missing for doc {n}")));
        }
    }
    Ok(out)
}

/// Index, pipeline, and whether the index has to be an alias.
type Key = (String, Option<String>, bool);
/// Position in the request, action name, operation.
type Item = (usize, &'static str, Op);

/// What is to be done, with what is done in the same way together. What is about the same document stays in its order.
#[derive(Default)]
struct Groups {
    list: Vec<(Key, Vec<Item>)>,
    of: HashMap<Key, usize>,
    /// The last group in which each document is. Only if there is more than one for the same index.
    last: Option<HashMap<(String, String), usize>>,
}

impl Groups {
    fn add(&mut self, key: Key, item: Item) {
        let mut to = self.of.get(&key).copied();
        if to.is_none() && self.last.is_none() && self.list.iter().any(|g| g.0 .0 == key.0) {
            let mut last = HashMap::new();
            for (n, (k, l)) in self.list.iter().enumerate() {
                let ids = l.iter().filter_map(|i| i.2.id());
                last.extend(ids.map(|id| ((k.0.clone(), id.to_string()), n)));
            }
            self.last = Some(last);
        }
        let doc = self.last.as_ref().and_then(|_| Some((key.0.clone(), item.2.id()?.to_string())));
        if let (Some(last), Some(d)) = (&self.last, &doc) {
            to = to.filter(|to| last.get(d).is_none_or(|n| n <= to));
        }
        let to = to.unwrap_or_else(|| {
            self.list.push((key.clone(), vec![]));
            self.of.insert(key, self.list.len() - 1);
            self.list.len() - 1
        });
        self.list[to].1.push(item);
        if let (Some(last), Some(d)) = (&mut self.last, doc) {
            last.insert(d, to);
        }
    }
}

impl Call<'_> {
    pub(super) fn bulk(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let t = Instant::now();
        let lines = self.text()?.split('\n').map(str::trim).enumerate();
        let mut lines = lines.map(|(n, l)| (n + 1, l)).filter(|(_, l)| !l.is_empty());
        let mut groups = Groups::default();
        let shows = self.param("_source").is_some_and(|s| s != "false");
        // Those that are to be shown, with the routing they were asked for with.
        let mut shown: BTreeMap<usize, (Value, Option<String>)> = BTreeMap::new();
        let usual = self.pipeline()?;
        let alias = matches!(self.param("require_alias"), Some("" | "true"));
        let mut n = 0;
        while let Some((at, l)) = lines.next() {
            let bad = |m: String| EsError::bad("illegal_argument_exception", m);
            let a: Map<String, Value> = serde_json::from_str(l)
                .map_err(|e| bad(format!("Malformed action/metadata line [{at}]: {e}")))?;
            let (name, meta) = action(&a, at)?;
            let s = |k: &str| meta.get(k).filter(|v| !v.is_null()).map(crate::fields::text);
            let Some(index) = s("_index").or_else(|| default.map(str::to_string)) else {
                return Err(EsError::bad("action_request_validation_exception", "index is missing").into());
            };
            let id = s("_id");
            if name == "update" && meta.get("version").is_some_and(|v| !v.is_null()) {
                let m = "Update requests do not support versioning. Please use `if_seq_no` and \
                         `if_primary_term` instead";
                return Err(bad(m.into()).into());
            }
            let check = Check::from(s)?;
            let routing = s("routing").map_or_else(|| self.routing(), |r| Some(r).filter(|r| !r.is_empty()));
            let mut body = || {
                lines
                    .next()
                    .map(|(_, l)| l)
                    .ok_or_else(|| bad("The bulk request must be terminated by a newline [\\n]".into()))
            };
            let need = |id: Option<String>| {
                id.ok_or_else(|| EsError::bad("action_request_validation_exception", "id is missing"))
            };
            let op = match name {
                "delete" => Op::Delete { id: need(id)?, check, routing },
                "update" => {
                    let mut b = serde_json::from_str(body()?).map_err(|e| bad(e.to_string()))?;
                    check_update(&b)?;
                    app.inline(&mut b)?;
                    let mut check = check;
                    check.seq = check.seq.or_else(|| crate::fields::text(b.get("if_seq_no")?).parse().ok());
                    let source = b.get("_source").or(meta.get("_source")).cloned();
                    let source = source.or_else(|| self.source_param().filter(|_| shows));
                    if let Some(f) = source.filter(|f| *f != false && *f != "false") {
                        shown.insert(n, (f, routing.clone()));
                    }
                    Op::Update { id: need(id)?, body: b, check, routing, moves: false }
                }
                _ => {
                    let source = body()?.to_string();
                    Op::Index { id, source, create: name == "create", check, routing }
                }
            };
            let alias = meta.get("require_alias").map_or(alias, |v| *v == true || *v == "true");
            // Only new documents can have one of their own.
            let own = s("pipeline").filter(|_| matches!(name, "index" | "create"));
            groups.add((index, own.or_else(|| usual.clone()), alias), (n, name, op));
            n += 1;
        }
        if n == 0 {
            return Err(EsError::bad("action_request_validation_exception", "no requests added").into());
        }
        let mut items: Vec<Value> = vec![Value::Null; n];
        let mut errors = false;
        let mut batches = Vec::with_capacity(groups.list.len());
        let mut places = Vec::with_capacity(groups.list.len());
        for ((index, pipeline, alias), ops) in groups.list {
            let (mut place, mut list) = (Vec::with_capacity(ops.len()), Vec::with_capacity(ops.len()));
            for (i, name, op) in ops {
                place.push((i, name, op.id().map(str::to_string)));
                list.push(op);
            }
            places.push((index.clone(), place));
            batches.push(ingest::Batch { alias, ..ingest::Batch::new(&index, pipeline, list) });
        }
        let written = ingest::write_all(&app.engine, &self.who, batches, self.refreshes())?;
        for ((index, place), w) in places.into_iter().zip(written) {
            let mut fail = |id: &Option<String>, e: &EsError| {
                errors = true;
                let e = of_index(e.clone(), &index);
                json!({"_index": index, "_id": id, "status": e.status, "error": error_json(&e)})
            };
            match w {
                Ok((name, l)) => {
                    for ((i, action, id), r) in place.into_iter().zip(l) {
                        let v = match r {
                            Ok(d) => {
                                let mut v = result_json(&name, &d, self.forces());
                                if let Some((f, routing)) = shown.remove(&i) {
                                    if let Some(got) = self.now(app, (&index, &name), &d, routing, &f)? {
                                        v["get"] = got;
                                    }
                                }
                                v["status"] = json!(status_of(d.outcome));
                                v
                            }
                            Err(e) => fail(&id, &e),
                        };
                        items[i] = json!({ action: v });
                    }
                }
                Err(e) => place.into_iter().for_each(|(i, a, id)| items[i] = json!({ a: fail(&id, &e) })),
            }
        }
        ok(json!({"took": t.elapsed().as_millis() as u64, "errors": errors, "items": items}))
    }

    pub(super) fn mget(&self, app: &App, default: Option<&str>) -> Result<Reply> {
        let b = self.json()?;
        let docs = wanted(&b, default.is_some())?;
        let usual = self.stored_param();
        let asked = docs.into_iter().map(|d| {
            let index = d["_index"].as_str().or(default).unwrap_or("").to_string();
            let stored = match d.get("stored_fields") {
                Some(Value::String(s)) => Some(vec![s.clone()]),
                Some(Value::Array(l)) => Some(l.iter().map(crate::fields::text).collect()),
                _ => usual.clone(),
            };
            // The one of the request does not count for a document that says what it wants.
            let source = d.get("_source").cloned().or_else(|| self.source_param());
            let version = d.get("version").and_then(Value::as_u64);
            let id = crate::event::display(&d["_id"]);
            let routing = match d.get("routing") {
                None | Some(Value::Null) => self.routing(),
                Some(r) => Some(crate::event::display(r)),
            };
            let found = self.single(app, &index).and_then(|(i, sights)| {
                let routing = Self::routing_of(app, &index, &i, &id, routing.as_deref())?;
                Ok((i, routing, sights))
            });
            (found, index, id, (source, stored, version))
        });
        let asked: Vec<_> = asked.collect();
        let there = asked.iter().filter_map(|(i, _, id, _)| {
            let (i, routing, sights) = i.as_ref().ok()?;
            Some(Asked { idx: i.clone(), id, routing: routing.clone(), sights: sights.clone() })
        });
        let there: Vec<_> = there.collect();
        // Not all at once, because they can be large.
        let mut later = there.chunks(100);
        let mut found = Vec::new().into_iter();
        let mut out = Vec::with_capacity(asked.len());
        let mut taken = app.engine.room.start();
        for (idx, index, id, (source, stored, version)) in &asked {
            let shown = match idx {
                Ok((i, ..)) => {
                    if found.len() == 0 {
                        found = self.docs(app, later.next().unwrap_or_default())?.into_iter();
                    }
                    let doc = found.next().flatten();
                    let own = doc.as_ref().map(|d| d.version);
                    match own.map_or(Ok(()), |own| Self::is_version(i, id, own, *version)) {
                        Ok(()) => Self::show_doc(i, id, doc, source, stored.as_deref())?,
                        Err(e) => json!({"_index": i.name, "_id": id, "error": error_json(&e)}),
                    }
                }
                Err(e) => json!({"_index": index, "_id": id, "error": error_json(&to_es(e))}),
            };
            taken.add_value(&shown)?;
            out.push(shown);
        }
        ok(json!({"docs": out}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_order_of_what_is_done_with_a_document() {
        let mut g = Groups::default();
        let mut n = 0;
        let mut add = |index: &str, pipeline: Option<&str>, id: &str| {
            let op = Op::Delete { id: id.into(), check: Check::default(), routing: None };
            g.add((index.into(), pipeline.map(Into::into), false), (n, "delete", op));
            n += 1;
        };
        add("a", None, "1");
        add("b", None, "1");
        add("a", Some("p"), "1");
        add("a", None, "2");
        add("a", None, "1");
        add("a", Some("p"), "2");
        add("a", None, "3");
        add("b", None, "1");
        let l: Vec<Vec<usize>> = g.list.iter().map(|g| g.1.iter().map(|i| i.0).collect()).collect();
        assert_eq!(l, [vec![0, 3], vec![1, 7], vec![2, 5], vec![4, 6]]);
    }

    #[test]
    fn updates() {
        let read = |v: Value| check_update(&v).map_err(|e| e.reason.to_string());
        assert_eq!(read(json!({"doc": {}, "detect_noop": "true", "_source": ["a"]})), Ok(()));
        assert_eq!(read(json!({"docs": {}})), Err("[UpdateRequest] unknown field [docs]".into()));
        assert_eq!(
            read(json!({"doc": 5})),
            Err("[UpdateRequest] doc doesn't support values of type: VALUE_NUMBER".into())
        );
        assert!(read(json!({"doc": {}, "script": "1"})).is_err());
        assert!(read(json!({"upsert": {}})).is_err());
    }

    #[test]
    fn lines_of_bulk_requests() {
        let read = |v: Value| match action(v.as_object().unwrap(), 3) {
            Ok((name, _)) => name.to_string(),
            Err(e) => e.reason.to_string(),
        };
        assert_eq!(read(json!({"index": {"_id": 1, "routing": null, "_type": "_doc"}})), "index");
        assert_eq!(read(json!({"index": {"op_type": "create"}})), "create");
        assert_eq!(read(json!({"create": {"op_type": "index"}})), "create");
        assert_eq!(
            read(json!({"index": {"_routing": "a"}})),
            "Action/metadata line [3] contains an unknown parameter [_routing]"
        );
        assert_eq!(
            read(json!({"delete": {"_id": ["a"]}})),
            "Malformed action/metadata line [3], expected a simple value for field [_id] but found [START_ARRAY]"
        );
        assert_eq!(
            read(json!({"index": "a"})),
            "Malformed action/metadata line [3], expected START_OBJECT or END_OBJECT but found [VALUE_STRING]"
        );
        assert!(read(json!({})).ends_with("expected FIELD_NAME but found [END_OBJECT]"));
        assert!(read(json!({"put": {}})).ends_with("or [update] but found [put]"));
    }
}
