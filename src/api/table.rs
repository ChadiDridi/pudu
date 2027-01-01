//! Queries whose answer is a table: `_query` for ES|QL and `_sql`.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{limited, ok, raw, App, Call, Cursor, Reply};
use crate::dates::{now_ms, Zone};
use crate::enrich::{self, Points};
use crate::error::EsError;
use crate::mapping::family;
use crate::search::{self, Snapshot};
use crate::security::denied;
use crate::security::rights::cluster;
use crate::storage::{blocks, Idx, Resolved, Scope};
use crate::table::bind::{self, Other, Policy, Seen, World};
use crate::table::funcs::{self, Cx};
use crate::table::lex::Param;
use crate::table::plan::{Column, Field, Find, Plan, Scan, Step};
use crate::table::sql::{self, Said};
use crate::table::val::{Ty, Val};
use crate::table::{esql, read};

/// More rows of another index cannot be joined.
const JOINED: usize = 1_000_000;

/// What a query sees of the indices here.
struct Here<'a> {
    call: &'a Call<'a>,
    app: &'a App,
    /// The indices that the query is about, and what may be seen of them.
    from: RefCell<Option<Resolved>>,
}

fn unknown(name: &str) -> EsError {
    EsError::bad("verification_exception", format!("Unknown index [{name}]"))
}

/// The fields that a query can use, with their types.
fn fields_of(i: &Idx) -> Vec<(String, String)> {
    let m = i.mapping.read();
    let nested = m.nested_paths();
    let inside =
        |f: &str| nested.iter().any(|p| f.strip_prefix(p.as_str()).is_some_and(|r| r.starts_with('.')));
    let l = m.list().into_iter().filter(|f| !matches!(f.1.as_str(), "object" | "nested") && !inside(&f.0));
    let mut l: Vec<(String, String)> = l.map(|f| (f.0, family(&f.1).to_string())).collect();
    for r in m.runtime.values() {
        l.retain(|f| f.0 != r.name);
        l.push((r.name.clone(), r.type_name().into()));
    }
    l
}

impl Here<'_> {
    fn look(&self, names: &str) -> Result<Resolved, EsError> {
        let r = self.call.look(self.app, names).map_err(|e| match EsError::of(&e) {
            // One of several is told like anywhere else.
            e if e.kind == "index_not_found_exception" && !names.contains(',') => unknown(names),
            e if e.kind == "index_closed_exception" => self.closed(names).unwrap_or(e),
            e => e,
        })?;
        // Nobody would see that something is missing in a table.
        match r.clusters.as_ref().and_then(|c| c.failure()) {
            Some(e) if e.kind == "index_not_found_exception" && r.list.is_empty() => {
                return Err(unknown(names))
            }
            Some(e) => return Err(e.clone()),
            None => {}
        }
        if r.list.is_empty() {
            return Err(unknown(names));
        }
        Ok(r)
    }

    /// Why nothing can be read if one of some indices is closed. Here, that is like a block.
    fn closed(&self, names: &str) -> Option<EsError> {
        let scope = self.call.scope();
        let l = self.call.look_as(self.app, names, Scope { does: 0, ..scope }).ok()?.list;
        blocks::check_closed(l.iter().map(|i| &**i), scope.does).err()
    }

    /// Some columns of an index that is small enough.
    fn columns(&self, name: &str, from: Resolved, order: &[(String, Ty)]) -> Result<read::Table, EsError> {
        let at = |n: usize| n as u32;
        let plan = Plan {
            zone: "UTC".into(),
            now: now_ms(),
            fields: order
                .iter()
                .enumerate()
                .map(|(n, (name, ty))| Field { slot: at(n), name: name.clone(), ty: *ty })
                .collect(),
            out: order.iter().enumerate().map(|(n, (name, ty))| Column::new(name, *ty, at(n))).collect(),
            steps: vec![Step::Limit(JOINED + 1)],
            ..Default::default()
        };
        let b = json!({});
        let b = limited(&b, from.sights.as_ref());
        let find = || -> Result<read::Table> {
            let snap = search::snapshot(&self.app.engine, from.list, &from.routes)?;
            read::run(Some(&snap), &plan, &b["query"])
        };
        let t = find().map_err(|e| EsError::of(&e))?;
        if t.rows > JOINED {
            let m = format!("[{name}] has more than [{JOINED}] documents, which is too many for a join");
            return Err(EsError::bad("illegal_argument_exception", m));
        }
        Ok(t)
    }

    /// All rows of an index that is small enough.
    fn rows(&self, name: &str, on: &[String]) -> Result<Other, EsError> {
        let from = self.look(name)?;
        let mut types: BTreeMap<String, Ty> = BTreeMap::new();
        for i in &from.list {
            for (f, t) in fields_of(i) {
                let t = Ty::of(&t);
                types
                    .entry(f)
                    .and_modify(|o| {
                        if *o != t {
                            *o = Ty::Unsupported
                        }
                    })
                    .or_insert(t);
            }
        }
        let mut order: Vec<(String, Ty)> = Vec::new();
        for f in on {
            match types.remove(f) {
                Some(t) => order.push((f.clone(), t)),
                None => {
                    let m = format!("Unknown column [{f}] in right side of join");
                    return Err(EsError::bad("verification_exception", m));
                }
            }
        }
        order.extend(types.into_iter().filter(|t| t.1 != Ty::Unsupported));
        let t = self.columns(name, from, &order)?;
        let row = |i: usize| {
            let mut l = t.columns.iter().map(|c| c[i].clone());
            let key: Vec<Val> = l.by_ref().take(on.len()).collect();
            (key, l.collect())
        };
        let rows = (0..t.rows).map(row).collect();
        let on = order.drain(..on.len()).map(|c| c.1).collect();
        Ok(Other { on, columns: order, rows })
    }
}

impl World for Here<'_> {
    fn fields(&self, names: &str) -> Result<BTreeMap<String, Seen>, EsError> {
        let r = self.look(names)?;
        let mut out: BTreeMap<String, Seen> = BTreeMap::new();
        for i in &r.list {
            for (f, t) in fields_of(i) {
                out.entry(f).or_default().types.entry(t).or_default().push(i.name.clone());
            }
        }
        *self.from.borrow_mut() = Some(r);
        Ok(out)
    }

    fn other(&self, index: &str, on: &[String]) -> Result<Other, EsError> {
        self.rows(index, on)
    }

    fn policy(&self, name: &str) -> Result<Policy, EsError> {
        let verify = |m: String| EsError::bad("verification_exception", m);
        if !self.call.who.cluster(cluster::ENRICH | cluster::ENRICH_READ) {
            denied(name);
            let m = "ENRICH needs the cluster privilege [monitor_enrich] or [manage_enrich]";
            return Err(EsError::new(403, "security_exception", m));
        }
        let e = &self.app.engine;
        let Some(p) = enrich::Policy::get(e, name) else {
            let all = e.state_list(enrich::POLICIES);
            let hint = bind::hint(&bind::similar(name, all.keys().map(String::as_str)));
            return Err(verify(format!("cannot find enrich policy [{name}]{hint}")));
        };
        let Some(idx) = enrich::current(e, name) else {
            let m = format!("reason [Unknown index [{}]]", p.alias());
            return Err(verify(format!("failed to resolve enrich policy [{name}]; {m}")));
        };
        let m = idx.mapping.read();
        let mut columns: Vec<(String, Ty)> = Vec::new();
        for f in &p.enrich_fields {
            // What was copied to look for it is a text now.
            let ty = if *f == p.match_field && p.kind == enrich::Kind::Match {
                Ty::Keyword
            } else {
                Ty::of(m.type_name(f))
            };
            if ty != Ty::Unsupported && m.definition(f) != Value::Null && !columns.iter().any(|c| c.0 == *f) {
                columns.push((f.clone(), ty));
            }
        }
        let points = match p.kind {
            enrich::Kind::Geo => Some(Points { ty: "geo_shape".into(), format: None }),
            _ => Points::of(&m, &p.match_field),
        };
        drop(m);
        Ok(Policy { name: name.into(), field: p.match_field, points, columns })
    }

    fn copied(&self, p: &Policy, fields: &[(String, Ty)]) -> Result<(Find, Vec<Vec<Val>>), EsError> {
        let e = &self.app.engine;
        let copy = e.copies.get(e, &p.name).map_err(|e| EsError::of(&e))?;
        let mut order = vec![("_seq_no".to_string(), Ty::Long)];
        order.extend(fields.iter().cloned());
        let mut t = self.columns(&p.name, Resolved::new(vec![copy.idx.clone()], None), &order)?;
        // The numbers of the documents, which are also those of the rows.
        let ids: Vec<usize> = t.columns[0].iter().filter_map(|v| usize::try_from(v.as_int()?).ok()).collect();
        if ids.len() < t.rows || ids.iter().any(|n| *n > JOINED) {
            let m = format!("the copy of enrich policy [{}] is damaged, execute the policy again", p.name);
            return Err(EsError::new(500, "illegal_state_exception", m));
        }
        let find = match &p.points {
            None => Find::Same(copy.words().map_err(|e| EsError::of(&e))?),
            Some(_) if p.is_geo() => {
                let l = copy.areas().map_err(|e| EsError::of(&e))?.into_iter().map(|(n, d)| (n, d.store()));
                Find::Shapes(l.map(|(n, s)| (n, s.parts, s.dots)).collect())
            }
            Some(p) => {
                let l = copy.ranges().map_err(|e| EsError::of(&e))?;
                Find::Around(p.clone(), (*l).clone())
            }
        };
        let mut rows = vec![vec![]; ids.iter().max().map_or(0, |n| n + 1)];
        for (i, n) in ids.into_iter().enumerate() {
            rows[n] = t.columns[1..].iter_mut().map(|c| std::mem::take(&mut c[i])).collect();
        }
        rows.iter_mut().for_each(|r: &mut Vec<Val>| r.resize(fields.len(), Val::Null));
        Ok((find, rows))
    }
}

/// A result, and how it is to be shown.
struct Shown {
    columns: Vec<Column>,
    table: read::Table,
    zone: Zone,
    warnings: Vec<String>,
    took: u128,
    sql: bool,
    /// Where the next rows are.
    cursor: Option<String>,
    /// Whether these are the first ones, which tell what the columns are.
    first: bool,
}

/// Tells which names are wanted.
type Fits = Box<dyn Fn(&str) -> bool>;

/// How many rows of SQL are shown at once, if nothing else is asked for, and at most.
const PAGE: usize = 1000;
const MOST: usize = 10_000;
/// All results that wait to be read on take no more than this.
const WAITING: usize = 128 << 20;
/// And there are no more than this.
const CURSORS: usize = 500;

/// A result that is read page by page.
pub(super) struct Paged {
    columns: Vec<Column>,
    zone: Zone,
    columnar: bool,
    size: usize,
    rest: Rest,
}

/// What nobody has seen yet.
enum Rest {
    /// What had to be sorted or put together is there as a whole.
    Rows { table: read::Table, at: usize, bytes: usize },
    /// Everything else is read when it is asked for, from the indices as they were.
    Scan { snap: Arc<Snapshot>, plan: Box<Plan>, base: Value, scan: Scan, left: usize },
}

impl Rest {
    fn bytes(&self) -> usize {
        match self {
            Rest::Rows { bytes, .. } => *bytes,
            Rest::Scan { .. } => 1 << 10,
        }
    }

    /// The next rows, and whether there may be more after them.
    fn next(&mut self, size: usize) -> Result<(read::Table, bool)> {
        match self {
            Rest::Rows { table, at, .. } => {
                let end = (*at + size).min(table.rows);
                let mut out = read::Table { rows: end - *at, ..Default::default() };
                out.columns = table.columns.iter().map(|c| c[*at..end].to_vec()).collect();
                *at = end;
                Ok((out, end < table.rows))
            }
            Rest::Scan { snap, plan, base, scan, left } => {
                let mut out = read::Table { columns: vec![vec![]; plan.out.len()], ..Default::default() };
                let places = snap.places() as u32;
                while out.rows < size && *left > 0 && scan.place < places {
                    let want = (size - out.rows).min(*left);
                    let mut p = (**plan).clone();
                    p.scan = Some(*scan);
                    p.steps.push(Step::Limit(want));
                    let t = read::run(Some(snap), &p, base)?;
                    for (a, b) in out.columns.iter_mut().zip(t.columns) {
                        a.extend(b);
                    }
                    out.warned.extend(t.warned);
                    out.rows += t.rows;
                    *left -= t.rows;
                    match t.last {
                        Some(l) if t.rows >= want => scan.after = Some(l),
                        _ => *scan = Scan { place: scan.place + 1, after: None },
                    }
                }
                Ok((out, *left > 0 && scan.place < places))
            }
        }
    }
}

/// A value of a request and its type.
fn param(v: &Value) -> Result<(Val, Ty)> {
    Ok(match v {
        Value::Null => (Val::Null, Ty::Null),
        Value::Bool(b) => (Val::Bool(*b), Ty::Bool),
        Value::String(s) => (Val::str(s), Ty::Keyword),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) if i32::try_from(i).is_ok() => (Val::Int(i), Ty::Int),
            (Some(i), _) => (Val::Int(i), Ty::Long),
            (_, f) => (f.map_or(Val::Null, Val::Num), Ty::Double),
        },
        Value::Array(l) => {
            let l = l.iter().map(param).collect::<Result<Vec<_>>>()?;
            let ty = l.iter().fold(Ty::Null, |a, b| a.with(b.1).unwrap_or(Ty::Unsupported));
            if ty == Ty::Unsupported {
                return Err(EsError::parsing("the values of a list in [params] have different types").into());
            }
            (Val::many(l.into_iter().map(|v| v.0).collect()), ty)
        }
        Value::Object(_) => return Err(EsError::parsing(format!("cannot use [{v}] as a parameter")).into()),
    })
}

fn params(v: &Value) -> Result<Vec<Param>> {
    let l = match v {
        Value::Null => return Ok(vec![]),
        Value::Array(l) => l,
        _ => return Err(EsError::parsing("[params] must be a list").into()),
    };
    let mut out = Vec::new();
    for v in l {
        let Value::Object(o) = v else {
            let (value, ty) = param(v)?;
            out.push(Param { name: None, value, ty });
            continue;
        };
        for (name, v) in o {
            // Names of fields and functions have it said.
            let v = v.get("identifier").or(v.get("pattern")).or(v.get("value")).unwrap_or(v);
            let (value, ty) = param(v)?;
            out.push(Param { name: Some(name.clone()), value, ty });
        }
    }
    Ok(out)
}

/// SQL has values, maybe with the type that they are to have.
fn sql_params(v: &Value) -> Result<Vec<Param>> {
    let l = match v {
        Value::Null => return Ok(vec![]),
        Value::Array(l) => l,
        _ => return Err(EsError::parsing("[params] must be a list").into()),
    };
    let one = |v: &Value| {
        let Value::Object(o) = v else {
            let (value, ty) = param(v)?;
            return Ok(Param { name: None, value, ty });
        };
        let (value, from) = param(o.get("value").unwrap_or(&Value::Null))?;
        let Some(name) = o.get("type").and_then(Value::as_str) else {
            return Err(
                EsError::parsing(format!("a parameter needs a [type] and a [value], not [{v}]")).into()
            );
        };
        let ty = Ty::parse(&name.to_ascii_lowercase())
            .ok_or_else(|| EsError::parsing(format!("invalid parameter data type [{name}]")))?;
        let cx = Cx { now: now_ms(), zone: Zone::UTC, sql: true };
        match funcs::can_cast(from, ty, true).then(|| funcs::cast(&value, from, ty, &cx)) {
            Some(Ok(value)) => Ok(Param { name: None, value, ty }),
            _ => {
                Err(EsError::parsing(format!("Failed to cast value [{}] to data type [{name}]", o["value"]))
                    .into())
            }
        }
    };
    l.iter().map(one).collect()
}

fn only(b: &Value, keys: &[&str]) -> Result<()> {
    let Some(o) = b.as_object() else { return Err(EsError::parsing("the request needs a body").into()) };
    match o.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => Err(EsError::parsing(format!("unknown field [{k}]")).into()),
        None => Ok(()),
    }
}

fn zone_of(b: &Value) -> Result<(Zone, String)> {
    let name = b["time_zone"].as_str().unwrap_or("UTC");
    match Zone::parse(name) {
        Some(z) => Ok((z, name.into())),
        None => Err(EsError::parsing(format!("Unknown time-zone ID: {name}")).into()),
    }
}

impl Call<'_> {
    /// Everything with a table as its answer. `None` if it is something else.
    pub(super) fn tables(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        Some(match (m, p) {
            ("POST", ["_query"]) => self.esql(app, false),
            ("POST", ["_query", "async"]) => self.esql(app, true),
            ("GET", ["_query" | "_sql", "async", id]) => self.async_get(app, id, false),
            ("GET", ["_sql", "async", "status", id]) => self.async_get(app, id, true),
            ("DELETE", ["_query", "async", id] | ["_sql", "async", "delete", id]) => {
                self.async_delete(app, id)
            }
            ("POST" | "GET", ["_sql"]) => self.sql(app),
            ("POST", ["_sql", "close"]) => self.sql_close(app),
            ("POST" | "GET", ["_sql", "translate"]) => {
                let m = "SQL does not become a search here, so there is nothing to show";
                Err(EsError::bad("illegal_argument_exception", m).into())
            }
            _ => return None,
        })
    }

    /// The indices of a query and what may be seen of them, with the filter of the request.
    fn seen(
        &self,
        app: &App,
        from: Option<Resolved>,
        filter: Option<&Value>,
    ) -> Result<(Option<Snapshot>, Value)> {
        let Some(Resolved { list, sights, routes, .. }) = from else { return Ok((None, Value::Null)) };
        let mut b = json!({});
        if let Some(q) = filter.filter(|q| !q.is_null()) {
            b["query"] = q.clone();
        }
        app.inline_all(&mut b)?;
        self.look_up(app, &mut b, || Ok(Resolved::new(list.clone(), sights.clone())))?;
        let b: Cow<'_, Value> = limited(&b, sights.as_ref());
        Ok((Some(search::snapshot(&app.engine, list, &routes)?), b["query"].clone()))
    }

    fn esql(&self, app: &App, later: bool) -> Result<Reply> {
        let (start, b) = (now_ms(), self.json()?);
        let keys = [
            "query",
            "params",
            "filter",
            "columnar",
            "drop_null_columns",
            "locale",
            "time_zone",
            "version",
            "profile",
            "accept_pragma_risks",
            "pragma",
            "include_ccs_metadata",
            "allow_partial_results",
            "wait_for_completion_timeout",
            "keep_on_completion",
            "keep_alive",
        ];
        only(&b, &keys)?;
        let s = self.run_esql(app, &b)?;
        let r = self.show(&b, s)?;
        if !later || r.ctype != "application/json" {
            return Ok(r);
        }
        let k = self.finished(app, start, String::from_utf8(r.body)?, true)?;
        Ok(Reply { more: r.more, ..k })
    }

    fn run_esql(&self, app: &App, b: &Value) -> Result<Shown> {
        let t = Instant::now();
        let Some(text) = b["query"].as_str().filter(|s| !s.trim().is_empty()) else {
            return Err(EsError::bad("action_request_validation_exception", "[query] is required").into());
        };
        let q = esql::parse(text, params(&b["params"])?)?;
        let (zone, name) = zone_of(b)?;
        let cx = Cx { now: now_ms(), zone, sql: false };
        let here = Here { call: self, app, from: RefCell::new(None) };
        let mut warnings = Vec::new();
        let plan = bind::bind(&q, &here, &cx, &name, &mut warnings)?;
        let (snap, base) = self.seen(app, here.from.take(), b.get("filter"))?;
        let table = read::run(snap.as_ref(), &plan, &base)?;
        for (at, m) in &table.warned.0 {
            for w in bind::warn(&plan, *at, m) {
                if !warnings.contains(&w) {
                    warnings.push(w);
                }
            }
        }
        let took = t.elapsed().as_millis();
        Ok(Shown { columns: plan.out, table, zone, warnings, took, sql: false, cursor: None, first: true })
    }

    fn sql(&self, app: &App) -> Result<Reply> {
        let (start, mut b) = (now_ms(), self.json()?);
        let keys = [
            "query",
            "params",
            "filter",
            "fetch_size",
            "time_zone",
            "columnar",
            "field_multi_value_leniency",
            "request_timeout",
            "page_timeout",
            "cursor",
            "mode",
            "client_id",
            "version",
            "binary_format",
            "index_include_frozen",
            "runtime_mappings",
            "catalog",
            "wait_for_completion_timeout",
            "keep_on_completion",
            "keep_alive",
            "allow_partial_search_results",
        ];
        only(&b, &keys)?;
        if let Some(id) = b["cursor"].as_str() {
            let id = id.to_string();
            let mut all = app.tables.lock();
            let there = |c: &Cursor<Paged>| c.owner == self.who.mark() && c.expires > Instant::now();
            let mine = all.get(&id).is_some_and(there);
            let Some(c) = mine.then(|| all.remove(&id)).flatten() else {
                let m = format!("No search context found for id [{id}]");
                return Err(EsError::new(404, "search_context_missing_exception", m).into());
            };
            drop(all);
            b["columnar"] = json!(c.state.columnar);
            let s = self.page(app, c.state, c.ttl, Some(id), 0)?;
            return self.show(&b, s);
        }
        // What drivers send and expect is not JSON, or has more in it.
        if b["binary_format"] == true || matches!(b["mode"].as_str(), Some("jdbc" | "odbc")) {
            let m = "drivers for JDBC and ODBC are not supported, only what the REST API has";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        if b["runtime_mappings"].as_object().is_some_and(|m| !m.is_empty()) {
            let m = "[runtime_mappings] is not supported here, put them into the mapping of the index";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let s = self.run_sql(app, &b)?;
        let r = self.show(&b, s)?;
        let later = !b["wait_for_completion_timeout"].is_null() || !b["keep_on_completion"].is_null();
        if !later || r.ctype != "application/json" {
            return Ok(r);
        }
        let k = self.finished(app, start, String::from_utf8(r.body)?, true)?;
        Ok(Reply { more: r.more, ..k })
    }

    fn sql_close(&self, app: &App) -> Result<Reply> {
        let b = self.json()?;
        let Some(id) = b["cursor"].as_str() else {
            return Err(EsError::parsing("[cursor] is required").into());
        };
        let mut all = app.tables.lock();
        let mine = all.get(id).is_some_and(|c| c.owner == self.who.mark());
        let old = mine.then(|| all.remove(id)).flatten();
        drop(all);
        if let Some(Rest::Scan { snap, .. }) = old.as_ref().map(|c| &c.state.rest) {
            snap.close();
        }
        ok(json!({"succeeded": old.is_some()}))
    }

    fn run_sql(&self, app: &App, b: &Value) -> Result<Shown> {
        let t = Instant::now();
        let Some(text) = b["query"].as_str().filter(|s| !s.trim().is_empty()) else {
            let m = "one of [query] or [cursor] is required";
            return Err(EsError::bad("action_request_validation_exception", m).into());
        };
        let size = match &b["fetch_size"] {
            Value::Null => PAGE,
            n => match n.as_u64() {
                Some(n) if n > 0 => (n as usize).min(MOST),
                _ => {
                    return Err(
                        EsError::bad("illegal_argument_exception", "fetch_size must be more than 0").into()
                    )
                }
            },
        };
        let (zone, name) = zone_of(b)?;
        let user = &self.who.login.name;
        let about = sql::About { cluster: "pudu", user: (!user.is_empty()).then_some(user) };
        let said = sql::parse(text, sql_params(&b["params"])?, &about)?;
        let Said::Query(q) = said else { return self.sql_about(app, &said, zone) };
        let cx = Cx { now: now_ms(), zone, sql: true };
        let here = Here { call: self, app, from: RefCell::new(None) };
        let mut plan = bind::bind(&q, &here, &cx, &name, &mut vec![])?;
        plan.lenient = b["field_multi_value_leniency"] == true;
        let (snap, base) = self.seen(app, here.from.take(), b.get("filter"))?;
        let ttl = match &b["page_timeout"] {
            Value::Null => Duration::from_secs(45),
            _ => self.ttl("page_timeout")?,
        };
        // What is neither sorted nor put together can be read bit by bit.
        let breaks: Vec<usize> = (0..plan.steps.len()).filter(|i| plan.steps[*i].is_break()).collect();
        let left = match (&breaks[..], plan.steps.get(breaks.first().copied().unwrap_or(0))) {
            ([], _) => Some(usize::MAX),
            ([_], Some(Step::Limit(n))) if *n > size => Some(*n),
            _ => None,
        };
        let columns = plan.out.clone();
        let rest = match (left, snap) {
            (Some(left), Some(mut snap)) => {
                breaks.iter().for_each(|i| {
                    plan.steps.remove(*i);
                });
                snap.keep(ttl)?;
                let scan = Scan { place: 0, after: None };
                Rest::Scan { snap: Arc::new(snap), plan: plan.into(), base, scan, left }
            }
            (_, snap) => {
                let table = read::run(snap.as_ref(), &plan, &base)?;
                sure(&table)?;
                let bytes = table.columns.iter().flatten().map(Val::size).sum();
                Rest::Rows { table, at: 0, bytes }
            }
        };
        let p = Paged { columns, zone, columnar: b["columnar"] == true, size, rest };
        let took = t.elapsed().as_millis();
        self.page(app, p, ttl, None, took)
    }

    /// The next rows of a result. The rest of them is kept.
    fn page(&self, app: &App, mut p: Paged, ttl: Duration, id: Option<String>, took: u128) -> Result<Shown> {
        let first = id.is_none();
        let (table, more) = p.rest.next(p.size)?;
        sure(&table)?;
        let (columns, zone) = (p.columns.clone(), p.zone);
        let mut cursor = None;
        if more {
            let id = id.unwrap_or_else(|| app.own_id());
            let mut all = app.tables.lock();
            let used: usize = all.values().map(|c| c.state.rest.bytes()).sum();
            if all.len() >= CURSORS || used + p.rest.bytes() > WAITING {
                let m = "too many results of SQL wait to be read, close their cursors, or use LIMIT";
                return Err(EsError::new(429, "circuit_breaking_exception", m).into());
            }
            let c = Cursor { expires: Instant::now() + ttl, ttl, state: p, owner: self.who.mark() };
            all.insert(id.clone(), c);
            cursor = Some(id);
        } else if let Rest::Scan { snap, .. } = &p.rest {
            snap.close();
        }
        Ok(Shown { columns, table, zone, warnings: vec![], took, sql: true, cursor, first })
    }

    /// What there is, and not what is in it.
    fn sql_about(&self, app: &App, said: &Said, zone: Zone) -> Result<Shown> {
        let fits = |p: &Option<String>| -> Result<Fits> {
            Ok(match p {
                Some(p) => {
                    let re = crate::query::wildcard(p, true)?.0;
                    Box::new(move |s: &str| re.is_match(s))
                }
                None => Box::new(|_: &str| true),
            })
        };
        let (names, rows): (&[&str], Vec<Vec<String>>) = match said {
            Said::Tables(p) => {
                let (fits, all) = (fits(p)?, self.resolved(app, "*"));
                let mut l = Vec::new();
                for (list, ty, kind) in [
                    ("indices", "TABLE", "INDEX"),
                    ("data_streams", "TABLE", "INDEX"),
                    ("aliases", "VIEW", "ALIAS"),
                ] {
                    let names = all[list].as_array().into_iter().flatten().filter_map(|i| i["name"].as_str());
                    l.extend(
                        names
                            .filter(|n| fits(n))
                            .map(|n| vec!["pudu".into(), n.to_string(), ty.to_string(), kind.to_string()]),
                    );
                }
                l.sort();
                (&["catalog", "name", "type", "kind"], l)
            }
            Said::Columns(table) => {
                // Nothing is known about an index that is not there.
                let list = match self.look(app, table) {
                    Ok(r) => {
                        let why = r.clusters.as_ref().and_then(|c| c.failure());
                        if let Some(e) = why.filter(|e| e.kind != "index_not_found_exception") {
                            return Err(e.clone().into());
                        }
                        r.list
                    }
                    Err(e) if EsError::of(&e).kind == "index_not_found_exception" => vec![],
                    Err(e) => return Err(e),
                };
                let mut all: BTreeMap<String, String> = BTreeMap::new();
                for i in &list {
                    let m = i.mapping.read();
                    let runtime = m.runtime.values().map(|r| (r.name.clone(), r.type_name().to_string()));
                    for (f, t) in m.list().into_iter().map(|f| (f.0, family(&f.1).to_string())).chain(runtime)
                    {
                        // One name for different things is of no use.
                        all.entry(f)
                            .and_modify(|o| {
                                if *o != t {
                                    *o = "unsupported".into()
                                }
                            })
                            .or_insert(t);
                    }
                }
                let row = |(f, t): (String, String)| {
                    let (sql, t) = sql_type(&t);
                    vec![f, sql.into(), t.into()]
                };
                (&["column", "type", "mapping"], all.into_iter().map(row).collect())
            }
            Said::Functions(p) => {
                let fits = fits(p)?;
                let l = sql::functions().into_iter().filter(|f| fits(&f.0));
                (&["name", "type"], l.map(|f| vec![f.0, f.1.into()]).collect())
            }
            _ => (&["name", "type"], vec![vec!["pudu".into(), "local".into()]]),
        };
        let columns: Vec<Column> =
            names.iter().enumerate().map(|(i, n)| Column::new(*n, Ty::Keyword, i as u32)).collect();
        let table = read::Table {
            columns: (0..names.len()).map(|i| rows.iter().map(|r| Val::str(&r[i])).collect()).collect(),
            rows: rows.len(),
            ..Default::default()
        };
        Ok(Shown { columns, table, zone, warnings: vec![], took: 0, sql: true, cursor: None, first: true })
    }

    /// Writes a table in the form that is asked for.
    fn show(&self, b: &Value, mut s: Shown) -> Result<Reply> {
        let format = self.param("format").unwrap_or("json");
        let mut more: Vec<(&'static str, String)> = Vec::new();
        // As headers have them: `299 Elasticsearch-8.. "text"`.
        more.extend(s.warnings.iter().map(|w| {
            let w: String =
                w.chars().map(|c| if c.is_ascii() && !c.is_control() { c } else { '?' }).collect();
            let w = w.replace('\\', "\\\\").replace('"', "\\\"");
            ("Warning", format!("299 Elasticsearch-{}-pudu \"{w}\"", super::ES_VERSION))
        }));
        let sql = s.sql;
        match format {
            "json" => {}
            "csv" | "tsv" | "txt" => {
                let header = s.first && self.param("header") != Some("absent");
                let text = as_text(&s, format, self.param("delimiter"), header)?;
                let ctype = match (format, header) {
                    ("csv", true) => "text/csv; charset=utf-8; header=present",
                    ("csv", false) => "text/csv; charset=utf-8; header=absent",
                    ("tsv", _) => "text/tab-separated-values; charset=utf-8",
                    _ => "text/plain; charset=utf-8",
                };
                more.extend(s.cursor.map(|c| ("Cursor", c)));
                return Ok(Reply { status: 200, ctype, body: text.into_bytes(), csp: false, more });
            }
            f => {
                let m = format!("the format [{f}] is not supported, there are json, csv, tsv and txt");
                return Err(EsError::bad("illegal_argument_exception", m).into());
            }
        }
        let mut o = Map::new();
        if !sql {
            o.insert("took".into(), json!(s.took as u64));
        }
        let kind = |c: &Column| json!({"name": c.name, "type": type_name(c, sql)});
        let drop = b["drop_null_columns"] == true || self.flag("drop_null_columns");
        if drop && !sql {
            o.insert("all_columns".into(), s.columns.iter().map(kind).collect());
            let keep: Vec<bool> = s.table.columns.iter().map(|c| !c.iter().all(Val::is_null)).collect();
            let mut k = keep.iter();
            s.table.columns.retain(|_| *k.next().unwrap_or(&true));
            let mut k = keep.iter();
            s.columns.retain(|_| *k.next().unwrap_or(&true));
        }
        if s.first {
            o.insert("columns".into(), s.columns.iter().map(kind).collect());
        }
        // Written piece by piece, since it can be large.
        let mut out = Value::Object(o).to_string();
        out.pop();
        if out.len() > 1 {
            out.push(',');
        }
        out.push_str(if sql && b["columnar"] != true { "\"rows\":[" } else { "\"values\":[" });
        let zone = s.zone;
        let cell = |out: &mut String, v: &Val, ty: Ty| match v {
            Val::Null => out.push_str("null"),
            Val::Int(i) if ty != Ty::Date => out.push_str(&i.to_string()),
            Val::Str(t) if ty == Ty::Source => out.push_str(t),
            Val::Int(_) if sql => out.push_str(&json!(v.text(ty, zone)).to_string()),
            Val::Span(..) if sql => out.push_str(&json!(v.span()).to_string()),
            v => out.push_str(&v.json(ty).to_string()),
        };
        let (columns, t) = (&s.columns, &s.table);
        if b["columnar"] == true {
            for (n, (c, l)) in columns.iter().zip(&t.columns).enumerate() {
                out.push_str(if n > 0 { ",[" } else { "[" });
                for (i, v) in l.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    cell(&mut out, v, c.ty);
                }
                out.push(']');
            }
        } else {
            for i in 0..t.rows {
                out.push_str(if i > 0 { ",[" } else { "[" });
                for (n, (c, l)) in columns.iter().zip(&t.columns).enumerate() {
                    if n > 0 {
                        out.push(',');
                    }
                    cell(&mut out, &l[i], c.ty);
                }
                out.push(']');
            }
        }
        out.push(']');
        if let Some(c) = &s.cursor {
            out.push_str(&format!(",\"cursor\":{}", json!(c)));
        }
        out.push('}');
        let mut r = raw(200, out)?;
        r.more = more;
        Ok(r)
    }
}

fn type_name(c: &Column, sql: bool) -> &str {
    match (&c.label, c.ty) {
        (Some(l), _) => l,
        (None, Ty::Date) if sql => "datetime",
        (None, t) => t.name(),
    }
}

/// SQL gives up where ES|QL has a null and a warning.
fn sure(t: &read::Table) -> Result<()> {
    // Those that are no number are shown as null.
    match t.warned.0.iter().find(|w| !["finite", "Log of"].iter().any(|m| w.1.contains(m))) {
        Some((_, m)) => Err(EsError::bad("invalid_argument_exception", m.to_string()).into()),
        None => Ok(()),
    }
}

/// What SQL calls the type of a field, and what it is here.
fn sql_type(t: &str) -> (&'static str, &str) {
    match t {
        "boolean" => ("BOOLEAN", t),
        "byte" => ("TINYINT", t),
        "short" => ("SMALLINT", t),
        "integer" => ("INTEGER", t),
        "long" => ("BIGINT", t),
        "unsigned_long" => ("NUMERIC", t),
        "double" | "scaled_float" => ("DOUBLE", t),
        "float" => ("REAL", t),
        "half_float" => ("FLOAT", t),
        "keyword" | "text" | "ip" | "version" | "constant_keyword" | "wildcard" => ("VARCHAR", t),
        "date" | "date_nanos" => ("TIMESTAMP", "datetime"),
        "object" | "nested" => ("STRUCT", t),
        "geo_point" | "geo_shape" => ("GEOMETRY", t),
        _ => ("OTHER", "unsupported"),
    }
}

/// A table as text: with separators, or for people.
fn as_text(s: &Shown, format: &str, by: Option<&str>, header: bool) -> Result<String> {
    let cell = |c: &Column, v: &Val| match (c.ty, v) {
        (Ty::Date, _) => v.text(c.ty, s.zone),
        (_, Val::Span(..)) if s.sql => v.span(),
        (ty, v) => v.text(ty, Zone::UTC),
    };
    let mut out = String::new();
    if format == "txt" {
        let text = |c: &Column, v: &Val| if v.is_null() { "null".into() } else { cell(c, v) };
        let rows: Vec<Vec<String>> = (0..s.table.rows)
            .map(|i| s.columns.iter().zip(&s.table.columns).map(|(c, l)| text(c, &l[i])).collect())
            .collect();
        let long = |t: &str| t.chars().count();
        let width: Vec<usize> = s
            .columns
            .iter()
            .enumerate()
            .map(|(n, c)| rows.iter().map(|r| long(&r[n])).chain([long(&c.name), 13]).max().unwrap_or(13) + 2)
            .collect();
        let last = width.len().saturating_sub(1);
        for (n, c) in s.columns.iter().enumerate() {
            let left = width[n].saturating_sub(long(&c.name));
            out.push_str(&" ".repeat(left / 2));
            out.push_str(&c.name);
            out.push_str(&" ".repeat(left - left / 2));
            out.push_str(if n < last { "|" } else { "\n" });
        }
        for (n, w) in width.iter().enumerate() {
            out.push_str(&"-".repeat(*w));
            out.push_str(if n < last { "+" } else { "\n" });
        }
        for r in rows {
            for (n, t) in r.iter().enumerate() {
                out.push_str(t);
                out.push_str(&" ".repeat(width[n].saturating_sub(long(t))));
                out.push_str(if n < last { "|" } else { "\n" });
            }
        }
        return Ok(out);
    }
    let (by, end) = match (format, by) {
        ("tsv", None) => ('\t', "\n"),
        (_, None) => (',', "\r\n"),
        ("csv", Some(d)) if d.chars().count() == 1 && !d.contains(['"', '\n', '\r', '\t']) => {
            (d.chars().next().unwrap_or(','), "\r\n")
        }
        _ => return Err(EsError::bad("illegal_argument_exception", "a bad delimiter").into()),
    };
    let quote = |t: String| match format {
        "tsv" => t.replace('\\', "\\\\").replace('\n', "\\n").replace('\t', "\\t"),
        _ if t.contains([by, '"', '\n', '\r']) => format!("\"{}\"", t.replace('"', "\"\"")),
        _ => t,
    };
    let mut line = |l: Vec<String>| {
        out.push_str(&l.into_iter().map(quote).collect::<Vec<_>>().join(&by.to_string()));
        out.push_str(end);
    };
    if header {
        line(s.columns.iter().map(|c| c.name.clone()).collect());
    }
    for i in 0..s.table.rows {
        line(s.columns.iter().zip(&s.table.columns).map(|(c, l)| cell(c, &l[i])).collect());
    }
    Ok(out)
}
