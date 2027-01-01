//! Indices that are closed or blocked: which requests that matters for, and the requests to change it.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{ok, App, Call, Reply};
use crate::cluster::wire::Work;
use crate::error::EsError;
use crate::storage::blocks::{self, CHANGE, OPEN, READ, SEE};
use crate::storage::{check_list, check_name, check_start, date_name, dated, Engine, Idx, Scope};

/// What a request does with the indices that it names, see `storage::blocks`. And whether patterns stand for closed
/// ones too.
fn kind(m: &str, p: &[&str]) -> (u8, bool) {
    let named = p.first().is_some_and(|x| !x.starts_with('_') || *x == "_all");
    let gets = matches!(m, "GET" | "HEAD");
    match if named { &p[1..] } else { p } {
        ["_refresh" | "_flush"] => (OPEN, false),
        ["_forcemerge" | "_reload_search_analyzers"] | ["_cache", "clear"] => (CHANGE | OPEN, false),
        ["_stats", ..] | ["_segments"] | ["_cat", "segments", ..] => (SEE | OPEN, false),
        // Those of closed ones are not told, see `Call::field_mappings`.
        ["_mapping" | "_mappings", "field", _] => (0, false),
        ["_mapping" | "_mappings" | "_settings", ..] | ["_ilm", "explain"] | ["_search_shards"] if gets => {
            (SEE, false)
        }
        ["_search_shards"] => (SEE, false),
        [] if gets => (SEE, false),
        ["_alias" | "_aliases", ..] if gets => (SEE, true),
        ["_recovery"] | ["_cat", "indices" | "shards" | "recovery" | "aliases", ..] => (SEE, true),
        ["_cluster" | "_pudu", ..] => (0, true),
        ["_resolve", ..] => (0, false),
        // One that keeps others from changing anything can always be set.
        ["_block", b] if blocks::block(b) == Ok(true) => (0, true),
        ["_mapping" | "_mappings" | "_settings" | "_alias" | "_aliases" | "_ilm" | "_block", ..]
        | ["_close" | "_open"] => (CHANGE, true),
        _ => (READ | OPEN, false),
    }
}

/// Only indices can be deleted by their names, and only if nobody has blocked that.
pub(super) fn check_deletion(e: &Engine, n: &str) -> Result<()> {
    let bad = |what: &str, instead: &str| {
        let m = format!("The provided expression [{n}] matches {what}, {instead} instead.");
        Err(EsError::bad("illegal_argument_exception", m).into())
    };
    if e.stream(n).is_some() {
        return bad("a data stream", "use the delete data stream API");
    }
    if e.aliases().contains_key(n) {
        return bad("an alias", "specify the corresponding concrete indices");
    }
    Ok(e.index(n).map_or(Ok(()), |i| i.check(CHANGE))?)
}

impl Call<'_> {
    /// The path if indices like `<logs-{now/d}>` are made or deleted: with their names of today. This is asked before
    /// something gets into the log, as older nodes would look for an index that is called so. Nodes that are new know
    /// what to make of a new one, and remember the name.
    pub(super) fn dated(&self, app: &App) -> Result<Option<Vec<String>>> {
        let (n, makes) = match (self.method.as_str(), &self.path[..]) {
            ("DELETE", [_]) => (0, false),
            ("PUT", [_]) => (0, true),
            ("POST", [_, api, _]) if api == "_rollover" => (2, true),
            _ => return Ok(None),
        };
        if !self.path[n].contains('<') || crate::entry::index() > 0 {
            return Ok(None);
        }
        let names: Result<Vec<String>> =
            self.path[n].split(',').map(|n| Ok(date_name(n)?.into_owned())).collect();
        let names = names?;
        // What begins like this is not a name, but something else that can be asked for.
        match makes {
            true => names.iter().try_for_each(|n| check_name(n))?,
            false => names.iter().try_for_each(|n| check_start(n))?,
        }
        if makes && app.engine.cluster().is_none_or(|c| c.level() >= dated::SINCE) {
            return Ok(None);
        }
        let mut path = self.path.clone();
        path[n] = names.join(",");
        Ok(Some(path))
    }

    /// How this request means the indices that it names.
    pub(super) fn scope(&self) -> Scope {
        let p: Vec<&str> = self.path.iter().map(String::as_str).collect();
        let (mut does, closed) = kind(self.method.as_str(), &p);
        if p.last() == Some(&"_settings") && does == CHANGE {
            let b = self.json().unwrap_or_default();
            if blocks::lifts(b.get("settings").unwrap_or(&b)) {
                does = 0;
            }
        }
        let named = p.len() > 1 && p[1].starts_with("_alias");
        let own = named && does == CHANGE && blocks::are_known();
        let lenient = self.flag("ignore_unavailable");
        let scope = Scope { lenient, hidden: false, open: true, closed, own, does };
        let Some(w) = self.param("expand_wildcards").filter(|w| !w.is_empty()) else { return scope };
        let has = |k: &str| w.split(',').map(str::trim).any(|x| x == k || x == "all");
        Scope { hidden: has("hidden"), open: has("open"), closed: has("closed"), ..scope }
    }

    /// Whether patterns stand for nothing at all, and this is about nothing but patterns.
    pub(super) fn is_nothing(&self, expr: &str) -> bool {
        let s = self.scope();
        !s.open && !s.closed && expr.split(',').all(|n| n.contains('*') || n == "_all")
    }

    /// Checks the names in requests that do not take every kind of them. The node that was asked does that, because
    /// others may only hear of the indices that they stand for.
    pub(super) fn check_names(&self, app: &App, m: &str, p: &[&str]) -> Result<()> {
        let streams = match (m, p) {
            ("DELETE", ["_data_stream", l]) => {
                let missing = l.split(',').find(|n| !n.contains('*') && app.engine.stream(n).is_none());
                return missing.map_or(Ok(()), |n| Err(EsError::index_not_found(n).into()));
            }
            // All of them are deleted, or none.
            ("DELETE", [l]) if !l.starts_with('_') && !l.contains('*') => {
                let lenient = self.flag("ignore_unavailable");
                check_list(l, self.scope())?;
                for n in l.split(',') {
                    check_deletion(&app.engine, n)?;
                    if app.engine.index(n).is_none() && !lenient {
                        return Err(EsError::index_not_found(n).into());
                    }
                }
                return Ok(());
            }
            ("POST", [_, "_open"]) => true,
            ("POST", [_, "_close"]) => false,
            ("PUT", [_, "_block", b]) => blocks::block(b).map(|_| false)?,
            ("PUT" | "POST", [i, "_settings" | "_mapping" | "_mappings" | "_delete_by_query"])
            | ("PUT" | "POST" | "DELETE", [i, "_alias" | "_aliases", _]) => {
                return Ok(check_list(i, self.scope())?);
            }
            _ => return Ok(()),
        };
        check_list(p[0], self.scope())?;
        if p[0].contains('*') || p[0] == "_all" {
            let m = "Wildcard expressions or all indices are not allowed";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        match p[0].split(',').find(|n| !streams && app.engine.stream(n).is_some()) {
            Some(n) if !self.flag("ignore_unavailable") => Err(EsError::index_not_found(n).into()),
            _ => Ok(()),
        }
    }

    /// `/index/_close`, `/index/_open` and `/index/_block/write`.
    pub(super) fn states(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        let named = p.first().is_some_and(|x| !x.starts_with('_') || *x == "_all");
        Some(match (m, if named { &p[1..] } else { p }) {
            ("POST", ["_close" | "_open"]) if !named => {
                let m = "Validation Failed: 1: index is missing;";
                Err(EsError::bad("action_request_validation_exception", m).into())
            }
            ("POST", ["_close"]) => self.close(app, p[0]),
            ("POST", ["_open"]) => self.open(app, p[0]),
            ("PUT", ["_block", b]) if named => self.block(app, p[0], b),
            _ => return None,
        })
    }

    fn close(&self, app: &App, expr: &str) -> Result<Reply> {
        let mut done = Map::new();
        for i in self.indices(app, expr)? {
            if i.shut(true)? {
                done.insert(i.name.clone(), json!({"closed": true}));
            }
        }
        ok(json!({"acknowledged": true, "shards_acknowledged": !done.is_empty(), "indices": done}))
    }

    fn open(&self, app: &App, expr: &str) -> Result<Reply> {
        for i in self.indices(app, expr)? {
            app.engine.open_again(&i)?;
        }
        ok(json!({"acknowledged": true, "shards_acknowledged": true}))
    }

    fn block(&self, app: &App, expr: &str, name: &str) -> Result<Reply> {
        blocks::block(name)?;
        let l = self.indices(app, expr)?;
        let e = &app.engine;
        let writes = |i: &&Arc<Idx>| {
            e.stream_of(&i.name).and_then(|s| e.stream(&s)).is_some_and(|l| l.last() == Some(&i.name))
        };
        let writes: Vec<&str> = l.iter().filter(writes).map(|i| i.name.as_str()).collect();
        if !writes.is_empty() && blocks::are_known() {
            let m = "cannot add a block to the following data stream write indices";
            let m = format!("{m} [{}]", writes.join(","));
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let on = json!({format!("blocks.{name}"): true});
        let mut done: Vec<Value> = Vec::new();
        for i in l.iter().filter(|i| !i.has_block(name)) {
            i.put_settings(&on)?;
            done.push(json!({"name": i.name, "blocked": true}));
        }
        ok(json!({"acknowledged": true, "shards_acknowledged": !done.is_empty(), "indices": done}))
    }

    /// Tells all parts of some indices that they are closed or blocked now, so that nothing that is on its way gets in
    /// after this is answered.
    pub(super) fn tell_parts(&self, app: &App, expr: &str) -> Result<()> {
        let l = self.look_as(app, expr, Scope { does: 0, ..self.scope() })?.list;
        self.on_parts(app, &l, || Work::Know).map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_of_requests() {
        let k = |m: &str, p: &str| kind(m, &p.split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>());
        for (m, p, does, closed) in [
            ("GET", "/i/_search", READ | OPEN, false),
            ("POST", "/_sql", READ | OPEN, false),
            ("POST", "/i/_delete_by_query", READ | OPEN, false),
            ("GET", "/_cat/count/i", READ | OPEN, false),
            ("GET", "/_all/_refresh", OPEN, false),
            ("POST", "/i/_forcemerge", CHANGE | OPEN, false),
            ("GET", "/_stats", SEE | OPEN, false),
            ("GET", "/i/_stats/docs", SEE | OPEN, false),
            ("GET", "/i/_segments", SEE | OPEN, false),
            ("GET", "/_recovery", SEE, true),
            ("GET", "/_mapping/field/f", 0, false),
            ("GET", "/i/_mapping", SEE, false),
            ("HEAD", "/i", SEE, false),
            ("PUT", "/i/_mapping", CHANGE, true),
            ("GET", "/_alias/a", SEE, true),
            ("DELETE", "/i/_alias/a", CHANGE, true),
            ("GET", "/_cat/indices", SEE, true),
            ("GET", "/_cluster/health/i", 0, true),
            ("GET", "/_cluster/state/blocks/i", 0, true),
            ("PUT", "/i/_block/write", CHANGE, true),
            ("PUT", "/i/_block/metadata", 0, true),
            ("POST", "/i/_close", CHANGE, true),
        ] {
            assert_eq!(k(m, p), (does, closed), "{m} {p}");
        }
    }
}
