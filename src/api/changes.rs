//! Requests that change many documents: `_update_by_query`, `_delete_by_query` and `_reindex`.

use std::time::Instant;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{error_json, limited, ok, sliced, with, App, Call, Reply};
use crate::error::EsError;
use crate::ingest::{self, Batch};
use crate::query::slice::slices;
use crate::search::{Pages, SourceFilter};
use crate::shards::read::Row;
use crate::storage::{Check, Done, Op, Outcome, Resolved, BY_QUERY};

/// How many documents are changed at once.
const PAGE: usize = 1000;
/// The most that can be asked for.
const LARGEST: usize = 10_000;
/// What a script that failed is told with.
const SCRIPT: &str = "failed to execute script: ";
/// The most failures that are told.
const FAILURES: usize = 100;

fn bad(m: impl Into<String>) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

fn invalid(m: &str) -> EsError {
    EsError::bad("action_request_validation_exception", format!("Validation Failed: 1: {m};"))
}

/// What became of the documents.
#[derive(Default)]
struct Tally {
    total: usize,
    batches: usize,
    created: usize,
    updated: usize,
    deleted: usize,
    noops: usize,
    conflicts: usize,
    failures: Vec<Value>,
    /// The worst of the failures.
    status: u16,
    /// Whether it goes on if somebody else changed a document.
    go_on: bool,
}

impl Tally {
    /// Counts some writes to an index. Whether all is well is said by `is_fine`. That a script does not work is not
    /// about one document.
    fn add(&mut self, index: &str, ids: Vec<Option<String>>, l: Vec<Result<Done, EsError>>) -> Result<()> {
        for (id, r) in ids.into_iter().zip(l) {
            let e = match r {
                Ok(d) => {
                    *match d.outcome {
                        Outcome::Created => &mut self.created,
                        Outcome::Updated => &mut self.updated,
                        Outcome::Deleted => &mut self.deleted,
                        Outcome::Noop | Outcome::NotFound => &mut self.noops,
                    } += 1;
                    continue;
                }
                Err(e) => e,
            };
            if e.reason.starts_with(SCRIPT) {
                return Err(e.into());
            }
            if e.status == 409 {
                self.conflicts += 1;
                if self.go_on {
                    continue;
                }
            }
            self.status = self.status.max(e.status);
            if self.failures.len() < FAILURES {
                let cause = error_json(&e);
                self.failures.push(json!({"index": index, "id": id, "cause": cause, "status": e.status}));
            }
        }
        Ok(())
    }

    fn is_fine(&self) -> bool {
        self.status == 0
    }

    /// The answer, with those of the counts that belong to a request.
    fn json(&self, begin: Instant, counts: &[&str]) -> Value {
        let mut o =
            json!({"took": begin.elapsed().as_millis() as u64, "timed_out": false, "total": self.total});
        for k in counts {
            o[*k] = json!(match *k {
                "created" => self.created,
                "updated" => self.updated,
                _ => self.deleted,
            });
        }
        let rest = json!({
            "batches": self.batches, "version_conflicts": self.conflicts, "noops": self.noops,
            "retries": {"bulk": 0, "search": 0}, "throttled_millis": 0, "requests_per_second": -1.0,
            "throttled_until_millis": 0, "failures": self.failures
        });
        o.as_object_mut().into_iter().for_each(|o| o.extend(rest.as_object().cloned().unwrap_or_default()));
        o
    }
}

/// How the documents of `_reindex` are to be written.
struct Dest<'a> {
    index: &'a str,
    pipeline: Option<String>,
    create: bool,
    /// They keep their versions, and whether they may replace one with the same version.
    external: Option<bool>,
    /// `None` to keep the one that each of them has.
    routing: Option<Option<String>>,
}

impl Dest<'_> {
    fn read(b: &Value) -> Result<Dest<'_>, EsError> {
        let o = &b["dest"];
        let Some(index) = o["index"].as_str() else { return Err(invalid("index must be specified")) };
        let text = |k: &str| match o.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(v) => {
                let kind = crate::error::token(v);
                let m = format!("[dest] {k} doesn't support values of type: {kind}");
                Err(EsError::bad("x_content_parse_exception", m))
            }
        };
        let create = match text("op_type")? {
            None | Some("index") => false,
            Some("create") => true,
            Some(t) => return Err(bad(format!("opType must be 'create' or 'index', found: [{t}]"))),
        };
        let external = match text("version_type")? {
            None | Some("internal") => None,
            Some("external" | "external_gt") => Some(false),
            Some("external_gte") => Some(true),
            Some(t) => return Err(bad(format!("No version type match [{t}]"))),
        };
        if create && external.is_some() {
            return Err(invalid("create operations only support internal versioning. use index instead"));
        }
        let routing = match text("routing")? {
            None | Some("keep") => None,
            Some("discard") => Some(None),
            Some(r) => match r.strip_prefix('=') {
                Some(r) => Some(Some(r.to_string()).filter(|r| !r.is_empty())),
                None => {
                    let m = "routing must be unset, [keep], [discard] or [=<some new value>]";
                    return Err(invalid(m));
                }
            },
        };
        Ok(Dest { index, pipeline: text("pipeline")?.map(str::to_string), create, external, routing })
    }

    fn check(&self, version: u64) -> Check {
        Check { seq: None, external: self.external.map(|same| (version, same)) }
    }

    /// The routing of the copy of a document that has this one.
    fn routing(&self, own: Option<String>) -> Option<String> {
        self.routing.clone().unwrap_or(own)
    }

    /// What a script makes of a document of the index `from`: where it goes, and what is done there. `None` if
    /// nothing is.
    fn change(&self, script: &Value, from: &str, d: Row) -> Result<Option<(String, Op)>> {
        let failed = |m: String| bad(format!("{SCRIPT}{m}"));
        let version = if self.external.is_some() { json!(d.version) } else { json!(-1) };
        let meta = json!({
            "_index": from, "_id": d.id, "_routing": d.routing, "_version": version, "op": "index",
            "_now": crate::dates::now_ms()
        });
        let meta = meta.as_object().cloned().unwrap_or_default();
        let source: Value = serde_json::from_str(&d.source)?;
        let free = ["_index", "_id", "_routing", "_version"];
        let c = crate::script::event::change(script, meta, &source, &free, true).map_err(failed)?;
        let get = |k: &str| c.meta.get(k).filter(|v| !v.is_null());
        let index = match get("_index") {
            // What it leaves as it is goes where the request says.
            Some(Value::String(s)) if s == from => self.index.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => return Err(failed("_index cannot be null".into()).into()),
        };
        let id = get("_id").map(crate::fields::text);
        let routing = match get("_routing") {
            r if r.and_then(Value::as_str) == d.routing.as_deref() => self.routing(d.routing),
            None => None,
            Some(Value::String(s)) => Some(s.clone()).filter(|r| !r.is_empty()),
            Some(v) => {
                let kind = ingest::doc::class(v);
                let m = format!(
                    "_routing [{v}] is wrong type, expected assignable to [java.lang.String], not [{kind}]"
                );
                return Err(failed(m).into());
            }
        };
        let external = match (get("_version"), self.external) {
            (None, _) => None,
            (Some(v), Some(same)) => match v.as_u64() {
                Some(n) => Some((n, same)),
                None => {
                    let (v, kind) = (crate::event::display(v), ingest::doc::class(v));
                    let m = format!(
                        "_version [{v}] is wrong type, expected assignable to [java.lang.Number], not [{kind}]"
                    );
                    return Err(failed(m).into());
                }
            },
            (Some(v), None) if *v == -1 => None,
            _ => {
                return Err(invalid(
                    "internal versioning can not be used for optimistic concurrency control. Please use \
                     `if_seq_no` and `if_primary_term` instead",
                )
                .into())
            }
        };
        let check = Check { seq: None, external: external.filter(|_| id.is_some()) };
        Ok(match (c.op.as_str(), id) {
            ("index", id) => {
                let source = c.source.to_string();
                Some((index, Op::Index { id, source, create: self.create, check, routing }))
            }
            ("delete", Some(id)) => Some((index, Op::Delete { id, check, routing })),
            _ => None,
        })
    }
}

impl Call<'_> {
    /// Changes documents with a script, or writes them again as they are: for a new mapping.
    pub(super) fn update_by_query(&self, app: &App, index: &str) -> Result<Reply> {
        slices(self.param("slices"))?;
        let mut b = self.search_body(app)?;
        app.inline(&mut b)?;
        self.change_by_query(app, index, b, false)
    }

    /// Whether only some of the documents that a query matches are to be deleted. Those are read first, by the node
    /// that was asked, and then deleted one by one.
    pub(super) fn deletes_some(&self, app: &App, index: &str, b: &Value) -> Result<bool> {
        slices(self.param("slices"))?;
        if b.get("query").is_none() {
            return Err(EsError::bad("action_request_validation_exception", "query is missing").into());
        }
        let known = ["query", "slice", "conflicts", "max_docs"];
        if let Some(k) = b.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
            return Err(EsError::parsing(format!("[_delete_by_query] does not support [{k}]")).into());
        }
        let some =
            self.param("max_docs").is_some() || ["max_docs", "slice"].iter().any(|k| b.get(*k).is_some());
        let found = self.look(app, index)?;
        // The log does not say which fields somebody may ask about.
        Ok(some || found.is_routed() || found.list.iter().any(|i| i.whole.is_some()))
    }

    pub(super) fn delete_by_query(&self, app: &App, index: &str) -> Result<Reply> {
        let b = self.search_body(app)?;
        // Only versions before 0.12 put into the log that it should be some, but then delete all of them. Every node
        // has to do the same.
        if crate::entry::index() == 0 && self.deletes_some(app, index, &b)? {
            return self.change_by_query(app, index, b, true);
        }
        let Some(q) = b.get("query") else {
            return Err(EsError::bad("action_request_validation_exception", "query is missing").into());
        };
        let begin = Instant::now();
        let mut n = 0;
        let Resolved { list, sights, .. } = self.look(app, index)?;
        let b = json!({ "query": q });
        let q = limited(&b, sights.as_ref());
        for idx in list {
            n += idx.delete_by_query(&q["query"])?;
        }
        let t = Tally { total: n, deleted: n, batches: n.div_ceil(PAGE), ..Tally::default() };
        self.finish(app, "indices:data/write/delete/byquery", 200, t.json(begin, &["deleted"]))
    }

    /// How many documents it is about at most.
    fn max_docs(&self, b: &Value) -> Result<usize> {
        let whole = || bad("[max_docs] must be a whole number that is not negative");
        let asked = self.param("max_docs").map(|n| n.parse::<u64>().map_err(|_| whole())).transpose()?;
        let told = b.get("max_docs").map(|n| n.as_u64().ok_or_else(whole)).transpose()?;
        match (told, asked) {
            (Some(0), _) | (_, Some(0)) => Err(bad("[max_docs] parameter cannot be 0").into()),
            (Some(a), Some(b)) if a != b => {
                Err(bad(format!("[max_docs] set to two different values [{a}] and [{b}]")).into())
            }
            (a, b) => Ok(a.or(b).map_or(usize::MAX, |n| n as usize)),
        }
    }

    /// Whether to go on if somebody else changed a document.
    fn goes_on(&self, b: &Value) -> Result<bool> {
        match b["conflicts"].as_str().or(self.param("conflicts")) {
            Some("proceed") => Ok(true),
            None | Some("abort") => Ok(false),
            Some(o) => {
                Err(bad(format!("conflicts may only be \"proceed\" or \"abort\" but was [{o}]")).into())
            }
        }
    }

    /// The same, or deletes them one by one.
    fn change_by_query(&self, app: &App, index: &str, b: Value, delete: bool) -> Result<Reply> {
        let mut known = vec!["query", "max_docs", "conflicts", "slice"];
        known.extend((!delete).then_some("script"));
        if let Some(k) = b.as_object().and_then(|o| o.keys().find(|k| !known.contains(&k.as_str()))) {
            let name = if delete { "_delete_by_query" } else { "_update_by_query" };
            return Err(EsError::parsing(format!("[{name}] does not support [{k}]")).into());
        }
        let begin = Instant::now();
        let all = json!({"match_all": {}});
        let query = b.get("query").unwrap_or(&all);
        let mut t = Tally { go_on: self.goes_on(&b)?, ..Tally::default() };
        let mut left = self.max_docs(&b)?;
        let Resolved { list, sights, routes, .. } = self.look(app, index)?;
        if let Some(i) = list.iter().find(|i| !delete && i.whole.is_some()) {
            // The fields that they do not see would be gone.
            return Err(ingest::unseen(&i.name).into());
        }
        let seen = json!({ "query": sliced(query, b.get("slice"))? });
        let seen = limited(&seen, sights.as_ref());
        for idx in list {
            let snap = self.fixed(app, vec![idx.clone()], &routes)?;
            let mut change = || -> Result<()> {
                let mut pages = Pages::new(&snap, &seen["query"], left);
                while let Some((_, page)) = pages.next(PAGE)? {
                    if !delete {
                        Self::has_sources(&idx.name, &page)?;
                    }
                    left -= page.len();
                    t.total += page.len();
                    t.batches += 1;
                    let op = |d: Row| {
                        let (id, routing) = (d.id, d.routing);
                        let check = Check { seq: Some(d.seq), external: None };
                        match b.get("script") {
                            _ if delete => Op::Delete { id, check, routing },
                            Some(script) => {
                                let body = json!({ "script": script, BY_QUERY: true });
                                Op::Update { id, body, check, routing, moves: false }
                            }
                            None => {
                                Op::Index { id: Some(id), source: d.source, create: false, check, routing }
                            }
                        }
                    };
                    let ops: Vec<Op> = page.into_iter().map(op).collect();
                    let ids = ops.iter().map(|o| o.id().map(str::to_string)).collect();
                    let pipeline = self.param("pipeline").map(Into::into);
                    let b = Batch { seen: true, ..Batch::new(&idx.name, pipeline, ops) };
                    let (_, l) = ingest::write(&app.engine, &self.who, b, false)?;
                    t.add(&idx.name, ids, l)?;
                    if !t.is_fine() {
                        break;
                    }
                }
                Ok(())
            };
            let r = change();
            snap.close();
            r?;
            self.after_write(app, &idx.name)?;
            if !t.is_fine() || left == 0 {
                break;
            }
        }
        let (counts, what): (&[&str], _) =
            if delete { (&["deleted"], "delete") } else { (&["updated", "deleted"], "update") };
        let r = t.json(begin, counts);
        self.finish(app, &format!("indices:data/write/{what}/byquery"), t.status.max(200), r)
    }

    /// Fails if documents that are to be written again are not there.
    pub(super) fn has_sources(index: &str, l: &[Row]) -> Result<()> {
        match l.iter().find(|d| d.source.is_empty()) {
            Some(d) => Err(bad(format!("[{index}][{}] didn't store _source", d.id)).into()),
            None => Ok(()),
        }
    }

    /// Copies documents to another index: to change the mapping, or to run a pipeline on them.
    pub(super) fn reindex(&self, app: &App) -> Result<Reply> {
        slices(self.param("slices"))?;
        let mut b = self.json()?;
        app.inline(&mut b)?;
        let known = [
            ("", &["source", "dest", "max_docs", "conflicts", "script"][..]),
            ("source", &["index", "query", "size", "slice", "_source"]),
            ("dest", &["index", "op_type", "pipeline", "routing", "version_type"]),
        ];
        for (part, keys) in known {
            let o = if part.is_empty() { &b } else { &b[part] };
            let Some(o) = o.as_object() else {
                return Err(bad(format!("[_reindex] needs [{part}]")).into());
            };
            if let Some(k) = o.keys().find(|k| !keys.contains(&k.as_str())) {
                let name = if part.is_empty() { k.clone() } else { format!("{part}.{k}") };
                return Err(bad(format!("[_reindex] does not support [{name}]")).into());
            }
        }
        let from = match &b["source"]["index"] {
            Value::String(s) => s.clone(),
            Value::Array(a) => a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(","),
            _ => String::new(),
        };
        if from.is_empty() {
            return Err(invalid("use _all if you really want to copy from all existing indexes").into());
        }
        let size = match b["source"].get("size") {
            None => PAGE,
            Some(n) => match n.as_u64() {
                Some(n @ 1..) if n <= LARGEST as u64 => n as usize,
                _ => {
                    let m = format!("[source.size] must be from 1 to [{LARGEST}], not [{n}]");
                    return Err(bad(m).into());
                }
            },
        };
        self.look_up(app, &mut b["source"], || self.around(app, None, &from))?;
        let dest = Dest::read(&b)?;
        let begin = Instant::now();
        let all = json!({"match_all": {}});
        let query = b["source"].get("query").unwrap_or(&all);
        let mut t = Tally { go_on: self.goes_on(&b)?, ..Tally::default() };
        let max = self.max_docs(&b)?;
        let filter = SourceFilter::parse(b["source"].get("_source"));
        let Resolved { list: sources, sights, clusters, routes } = self.look(app, &from)?;
        clusters.map_or(Ok(()), |c| c.complete())?;
        let seen = json!({ "query": sliced(query, b["source"].get("slice"))? });
        let seen = limited(&seen, sights.as_ref());
        if let Some(x) = sources.iter().find(|x| x.name == dest.index) {
            let m = format!("reindex cannot write into an index its reading from [{}]", x.name);
            return Err(invalid(&m).into());
        }
        let any = Op::Index {
            id: Some("".into()),
            source: String::new(),
            create: dest.create,
            check: Check::default(),
            routing: None,
        };
        ingest::authorize(&app.engine, &self.who, dest.index, &any)?;
        let snap = self.fixed(app, sources, &routes)?;
        // Where something was written.
        let mut places: Vec<String> = Vec::new();
        let mut copy = || -> Result<()> {
            let mut pages = Pages::new(&snap, &seen["query"], max);
            while let Some((name, page)) = pages.next(size)? {
                Self::has_sources(name, &page)?;
                t.total += page.len();
                t.batches += 1;
                let mut batches: Vec<Batch> = Vec::new();
                for mut d in page {
                    if filter != SourceFilter::All {
                        d.source = filter.apply(&serde_json::from_str(&d.source)?).to_string();
                    }
                    let (index, op) = match b.get("script") {
                        Some(script) => match dest.change(script, name, d)? {
                            Some(x) => x,
                            None => {
                                t.noops += 1;
                                continue;
                            }
                        },
                        None => {
                            let (create, check) = (dest.create, dest.check(d.version));
                            let routing = dest.routing(d.routing);
                            let op = Op::Index { id: Some(d.id), source: d.source, create, check, routing };
                            (dest.index.to_string(), op)
                        }
                    };
                    match batches.iter_mut().find(|b| b.index == index) {
                        Some(b) => b.ops.push(op),
                        None => batches.push(Batch::new(&index, dest.pipeline.clone(), vec![op])),
                    }
                }
                let ids: Vec<(String, Vec<_>)> = batches
                    .iter()
                    .map(|b| (b.index.clone(), b.ops.iter().map(|o| o.id().map(str::to_string)).collect()))
                    .collect();
                let written = ingest::write_all(&app.engine, &self.who, batches, false)?;
                for ((index, ids), w) in ids.into_iter().zip(written) {
                    let (index, l) = match w {
                        Ok(x) => x,
                        // It is the same for all of them.
                        Err(e) => (index, ids.iter().map(|_| Err(e.clone())).collect()),
                    };
                    t.add(&index, ids, l)?;
                    if !places.contains(&index) {
                        places.push(index);
                    }
                }
                if !t.is_fine() {
                    break;
                }
            }
            Ok(())
        };
        let r = copy();
        snap.close();
        r?;
        if t.created + t.updated + t.deleted > 0 {
            places.iter().try_for_each(|p| self.after_write(app, p))?;
        }
        let r = t.json(begin, &["updated", "created", "deleted"]);
        self.finish(app, "indices:data/write/reindex", t.status.max(200), r)
    }

    /// Answers with the result, or with the number of a task that has it.
    pub(super) fn finish(&self, app: &App, action: &str, status: u16, r: Value) -> Result<Reply> {
        if self.param("wait_for_completion") != Some("false") {
            return with(status, r);
        }
        // It is done already, but the client asked to look for the result later.
        let mut t = app.tasks.lock();
        let id = t.last_key_value().map_or(1, |(k, _)| k + 1);
        if t.len() >= 100 {
            t.pop_first();
        }
        t.insert(id, (self.who.mark(), action.to_string(), r));
        ok(json!({"task": format!("{}:{id}", app.node())}))
    }

    pub(super) fn task(&self, app: &App, id: &str) -> Result<Reply> {
        let n = id.split_once(':').filter(|(n, _)| *n == app.node()).and_then(|(_, n)| n.parse::<u64>().ok());
        let t = app.tasks.lock();
        let mine = n.and_then(|n| t.get(&n)).filter(|t| t.0 == self.who.mark());
        let Some((_, action, r)) = mine else {
            let m = format!("task [{id}] isn't running and hasn't stored its results");
            return Err(EsError::new(404, "resource_not_found_exception", m).into());
        };
        let known = ["total", "updated", "created", "deleted", "version_conflicts", "noops"];
        let status: Map<String, Value> =
            known.iter().map(|k| (k.to_string(), r.get(*k).cloned().unwrap_or(json!(0)))).collect();
        ok(json!({
            "completed": true,
            "task": {
                "node": app.node(), "id": n, "type": "transport", "action": action, "cancellable": false,
                "status": status
            },
            "response": r
        }))
    }
}
