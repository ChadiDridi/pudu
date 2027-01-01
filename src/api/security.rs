//! What a request needs to be allowed, and `/_security`.

use std::borrow::Cow;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{not_found, ok, App, Call, Reply};
use crate::auth;
use crate::cluster::wire::Request;
use crate::dates::{now_ms, parse_duration};
use crate::error::EsError;
use crate::security::rights::{self, builtin, cluster, index, texts, Rights, Set, Sight, BUILTIN};
use crate::security::{forbidden, secret, sha, KEYS, ROLES, USERS};
use crate::storage::{date_name, glob, Resolved, Scope};

/// What a request needs. For what is not known here, that is everything.
#[derive(Debug, PartialEq)]
enum Need {
    /// Only to say who it is from. Where it is about something that somebody else left here, that is
    /// checked there.
    Nobody,
    /// One of these on the cluster.
    Cluster(Set),
    /// One of each of these sets on the indices that an expression in the request stands for. The
    /// expression has to be resolved with `Call::look`, which leaves out what is not allowed. What
    /// may be seen is what the last one lets see.
    Indices(&'static [Set]),
    /// The same on names that need not exist, see `Call::gate`.
    Names(Set),
    /// One of these on some index, whatever its name.
    Somewhere(Set),
    /// It depends on the body, see `ingest` and `Call::gate`.
    Body,
    Everything,
}

fn need(m: &str, p: &[&str]) -> Need {
    use cluster as c;
    use index::*;
    use Need::*;
    let m = if m == "HEAD" { "GET" } else { m };
    let asks = matches!(m, "GET" | "POST");
    let puts = matches!(m, "PUT" | "POST");
    // Most can be asked with and without the name of an index.
    let named = p.first().is_some_and(|x| !x.starts_with('_') || *x == "_all");
    let rest = if named { &p[1..] } else { p };
    match rest {
        ["_search" | "_msearch" | "_count" | "_mget" | "_async_search" | "_rank_eval"] if asks => {
            return Indices(&[READ])
        }
        ["_mtermvectors"] if asks => return Indices(&[READ]),
        ["_validate", "query"] | ["_search" | "_msearch", "template"] if asks => return Indices(&[READ]),
        ["_field_caps"] if asks => return Indices(&[READ | VIEW]),
        ["_search_shards"] if asks => return Indices(&[VIEW]),
        ["_bulk"] if puts => return Body,
        ["_refresh" | "_flush"] if asks => return Indices(&[MAINTAIN]),
        ["_forcemerge"] if m == "POST" => return Indices(&[MAINTAIN]),
        ["_stats", ..] | ["_segments"] | ["_recovery"] if m == "GET" => return Indices(&[MONITOR]),
        ["_mapping" | "_mappings"] | ["_mapping" | "_mappings", "field", _] if m == "GET" => {
            return Indices(&[VIEW])
        }
        ["_settings", ..] if m == "GET" => return Indices(&[VIEW | MONITOR]),
        ["_settings"] if m == "PUT" => return Indices(&[MANAGE]),
        ["_alias" | "_aliases"] | ["_alias" | "_aliases", _] if m == "GET" => return Indices(&[VIEW]),
        ["_reload_search_analyzers"] if asks && named => return Indices(&[MANAGE]),
        ["_analyze"] if asks && named => return Indices(&[VIEW | MANAGE]),
        ["_analyze"] if asks => return Nobody,
        _ => {}
    }
    if named {
        return match (m, rest) {
            ("GET", []) => Indices(&[VIEW]),
            ("PUT", []) => Names(CREATE_INDEX),
            ("DELETE", []) => Names(DELETE_INDEX),
            ("POST", ["_pit"]) => Indices(&[READ]),
            ("GET", ["_doc" | "_source", _]) => Indices(&[READ]),
            ("GET" | "POST", ["_explain", _] | ["_terms_enum"]) => Indices(&[READ]),
            ("GET" | "POST", ["_termvectors"] | ["_termvectors", _]) => Indices(&[READ]),
            ("PUT" | "POST", ["_doc" | "_create", _]) | ("POST", ["_doc"] | ["_update", _]) => Body,
            ("DELETE", ["_doc", _]) => Body,
            ("POST", ["_delete_by_query"]) => Indices(&[DELETE, READ]),
            ("POST", ["_update_by_query"]) => Indices(&[INDEX | UPDATE, READ]),
            ("PUT" | "POST", ["_mapping" | "_mappings"]) | ("PUT", ["_block", _]) => Indices(&[MANAGE]),
            ("POST", ["_close" | "_open"] | ["_cache", "clear"]) => Indices(&[MANAGE]),
            ("PUT" | "POST" | "DELETE", ["_alias" | "_aliases", _]) => Indices(&[MANAGE]),
            ("GET", ["_ilm", "explain"]) => Indices(&[VIEW | LIFECYCLE]),
            ("POST", ["_ilm", "remove" | "retry"]) => Indices(&[LIFECYCLE]),
            ("POST", ["_rollover"] | ["_rollover", _]) => Names(MANAGE),
            ("GET", ["_rollup", "data"] | ["_ccr", "info"]) => Nobody,
            _ => Everything,
        };
    }
    match (m, p) {
        // The names are in the query.
        ("POST", ["_query"] | ["_query", "async"]) | ("GET" | "POST", ["_sql"]) => Indices(&[READ]),
        (_, ["_query", "async", ..] | ["_sql", "async" | "close" | "translate", ..]) => Nobody,
        ("GET", [] | ["_license"] | ["_xpack", ..] | ["_cat"] | ["_tasks", ..]) => Nobody,
        ("GET", ["_rollup", ..] | ["_remote", "info"] | ["_ml", ..]) => Nobody,
        (_, ["_synonyms", ..]) => Cluster(c::SYNONYMS),
        ("GET", ["_enrich", ..]) => Cluster(c::ENRICH_READ),
        (_, ["_enrich", ..]) => Cluster(c::ENRICH),
        ("POST", ["_monitoring", "bulk"]) => Nobody,
        (_, ["_search", "scroll", ..] | ["_pit"] | ["_async_search", ..]) => Nobody,
        ("POST", ["_reindex"]) => Indices(&[READ]),
        ("POST", ["_aliases"]) => Body,

        ("GET", ["_cat", "indices" | "shards" | "segments" | "recovery", ..]) => Indices(&[MONITOR]),
        ("GET", ["_cat", "count", ..]) => Indices(&[READ]),
        ("GET", ["_cat", "aliases", ..]) => Indices(&[VIEW]),
        ("GET", ["_cat", "snapshots" | "repositories", ..]) => Cluster(c::SNAPS_READ),
        ("GET", ["_cat", "templates" | "component_templates", ..]) => Cluster(c::TEMPLATES | c::MONITOR),
        ("GET", ["_cat", ..]) => Cluster(c::MONITOR),
        ("GET", ["_cluster", "health", _]) => Indices(&[MONITOR | VIEW]),
        ("GET", ["_cluster", ..] | ["_nodes", ..]) => Cluster(c::MONITOR),
        ("PUT", ["_cluster", "settings"]) => Cluster(c::MANAGE),
        ("GET", ["_resolve", "index" | "cluster", ..]) => Indices(&[READ | VIEW]),

        ("GET", ["_data_stream"] | ["_data_stream", _]) => Names(VIEW | MONITOR | CREATE | INDEX),
        ("GET", ["_data_stream", _, "_lifecycle"]) => Names(VIEW | LIFECYCLE),
        ("PUT", ["_data_stream", _]) => Names(CREATE_INDEX),
        ("DELETE", ["_data_stream", _]) => Names(DELETE_INDEX),
        ("PUT" | "DELETE", ["_data_stream", _, "_lifecycle"]) => Names(LIFECYCLE),

        ("GET", ["_index_template" | "_component_template" | "_template", ..]) => {
            Cluster(c::TEMPLATES | c::MONITOR)
        }
        (_, ["_index_template" | "_component_template" | "_template", ..]) => Cluster(c::TEMPLATES),
        // Templates are for those who search.
        (_, ["_render", "template", ..]) if asks => Somewhere(READ),
        (_, ["_scripts", "painless", "_execute"]) => Cluster(c::MANAGE),
        ("GET", ["_script_context" | "_script_language"]) => Nobody,
        ("GET", ["_scripts", ..]) => Cluster(c::MANAGE | c::MONITOR),
        (_, ["_scripts", ..]) => Cluster(c::MANAGE),
        ("GET", ["_ingest", ..]) => Cluster(c::PIPES_READ),
        ("POST", ["_ingest", .., "_simulate"]) => Cluster(c::PIPES_READ),
        (_, ["_ingest", ..]) => Cluster(c::PIPES),
        ("GET", ["_ilm", ..]) => Cluster(c::ILM_READ),
        (_, ["_ilm", ..]) => Cluster(c::ILM),
        ("GET", ["_slm", ..]) => Cluster(c::SLM_READ),
        (_, ["_slm", ..]) => Cluster(c::SLM),

        ("GET", ["_snapshot", ..]) => Cluster(c::SNAPS_READ),
        // Restoring could give an index a name under which more is allowed.
        (_, ["_snapshot", _, _, "_restore"]) => Everything,
        ("PUT" | "POST", ["_snapshot", _, s]) if !s.starts_with('_') => Cluster(c::SNAP),
        (_, ["_snapshot", ..]) => Cluster(c::MANAGE),
        ("GET", ["_pudu", "snapshots"]) => Cluster(c::SNAPS_READ),

        // What a key may see is up to its roles, see `shards::abroad`.
        ("POST", ["_pudu", "remote"] | ["_pudu", "remote", _]) => Nobody,
        ("GET", ["_pudu", "status" | "cluster" | "node"]) => Cluster(c::MONITOR),
        ("POST", ["_pudu", "lifecycle"]) => Cluster(c::ILM),
        ("GET", ["_pudu", "saved", ..]) => Nobody,
        (_, ["_pudu", "saved" | "import", ..]) => Cluster(c::SAVED),
        (_, ["_pudu", "alert", _, "_state"]) => Everything,
        ("GET", ["_pudu", "alert", ..]) => Cluster(c::WATCH_READ),
        (_, ["_pudu", "alert", ..]) => Cluster(c::WATCH),

        ("GET", ["_security", "_authenticate"]) => Nobody,
        (_, ["_security", "user", "_has_privileges" | "_password"]) => Nobody,
        ("GET", ["_security", "user", "_privileges"]) => Nobody,
        ("GET", ["_security", "api_key"]) => Cluster(c::KEYS | c::OWN_KEYS | c::SECURITY_READ),
        (_, ["_security", "api_key"]) => Cluster(c::KEYS | c::OWN_KEYS),
        ("GET", ["_security", ..]) => Cluster(c::SECURITY_READ),
        (_, ["_security", ..]) => Cluster(c::SECURITY),
        _ => Everything,
    }
}

/// What becomes of a request after its names were looked at.
pub(super) enum Gate {
    Go,
    /// There is nothing that it could be about.
    Nothing,
    /// It is only about these.
    Only(String),
}

impl Call<'_> {
    fn words(&self) -> Vec<&str> {
        self.path.iter().map(String::as_str).collect()
    }

    /// Refuses what somebody may do nowhere. The rest is up to those who look things up.
    pub(super) fn authorize(&self, m: &str, p: &[&str]) -> Result<()> {
        if self.who.is_all() {
            return Ok(());
        }
        let fine = match need(m, p) {
            Need::Nobody | Need::Indices(_) | Need::Names(_) | Need::Body => true,
            Need::Cluster(n) => self.who.cluster(n),
            Need::Somewhere(n) => self.who.rights().somewhere(n),
            Need::Everything => false,
        };
        if fine {
            return Ok(());
        }
        crate::security::denied(&p.join("/"));
        let m = format!("this user is not allowed to {} /{}", self.method, p.join("/"));
        Err(EsError::new(403, "security_exception", m).into())
    }

    /// Whether this request may use something with this name, and what it may see of it.
    pub(super) fn may(&self, name: &str) -> Option<Sight> {
        if self.who.is_all() {
            return Some(Sight::default());
        }
        let Need::Indices(l) = need(self.method.as_str(), &self.words()) else { return None };
        // What needs several privileges is only about what may be seen with each of them.
        let l: Option<Vec<Sight>> = l.iter().map(|n| self.who.on(name, *n)).collect();
        l?.into_iter().reduce(rights::both)
    }

    /// The indices that an expression in the request stands for, as far as they are allowed.
    pub(super) fn look(&self, app: &App, expr: &str) -> Result<Resolved> {
        self.look_as(app, expr, self.scope())
    }

    pub(super) fn look_as(&self, app: &App, expr: &str, scope: Scope) -> Result<Resolved> {
        self.wildcards()?;
        let mut r = if super::remote::is_abroad(expr) {
            let r = self.look_abroad(app, expr, false)?;
            if r.list.is_empty() && self.param("allow_no_indices") == Some("false") {
                return Err(EsError::index_not_found(expr).into());
            }
            r
        } else {
            self.look_here(app, expr, scope)?
        };
        r.routes = r.routes.asked(self.param("routing"));
        Ok(r)
    }

    /// The same for the indices of this cluster.
    pub(super) fn look_here(&self, app: &App, expr: &str, scope: Scope) -> Result<Resolved> {
        let may = |n: &str| self.may(n);
        // Without a name, what is not about documents is about the hidden ones too.
        if expr.is_empty() {
            return app.engine.look("", Scope { hidden: true, ..scope }, &may);
        }
        let r = app.engine.look(expr, scope, &may)?;
        if r.list.is_empty() && self.param("allow_no_indices") == Some("false") {
            return Err(EsError::index_not_found(expr).into());
        }
        Ok(r)
    }

    /// Whether what a request says about a name may be shown.
    pub(super) fn shows(&self, name: &str) -> bool {
        self.may(name).is_some()
    }

    /// Checks names in requests that change something, and need not exist. Patterns are narrowed to
    /// what is allowed.
    pub(super) fn gate(&self, app: &App, m: &str, p: &[&str]) -> Result<Gate> {
        if self.who.is_all() {
            return Ok(Gate::Go);
        }
        let e = &app.engine;
        let on = |n: &str, need: Set| self.who.on(n, need).is_some();
        let must = |n: &str, need: Set| -> Result<()> {
            let n = &*date_name(n)?;
            // What is behind a data stream belongs to it.
            if on(n, need) || e.stream_of(n).is_some_and(|s| on(&s, need)) {
                return Ok(());
            }
            Err(forbidden(n).into())
        };
        let need = match need(m, p) {
            Need::Names(n) => n,
            Need::Body if p == ["_aliases"] => {
                for c in super::alias_changes(e, &self.json()?)? {
                    let gone = c.kind == "remove_index";
                    for i in &c.indices {
                        must(i, if gone { index::DELETE_INDEX } else { index::MANAGE })?;
                    }
                    for (i, a) in &c.pairs {
                        must(a, index::MANAGE)?;
                        if c.kind == "add" {
                            self.no_way_around(a, i)?;
                        }
                    }
                }
                return Ok(Gate::Go);
            }
            // The index is looked up like any other.
            Need::Indices(&[index::MANAGE]) if matches!(p, [_, "_alias" | "_aliases", _]) => {
                let l = self.look(app, p[0])?.list;
                if m == "DELETE" {
                    // Several names are not one, and those that a pattern stands for matter.
                    p[2].split(',')
                        .filter(|a| !a.contains('*') && *a != "_all")
                        .try_for_each(|a| must(a, index::MANAGE))?;
                    let l = super::alias_changes(e, &super::alias_removal(&l, p[2]))?;
                    l.iter().flat_map(|c| &c.pairs).try_for_each(|(_, a)| must(a, index::MANAGE))?;
                    return Ok(Gate::Go);
                }
                must(p[2], index::MANAGE)?;
                l.iter().try_for_each(|i| self.no_way_around(p[2], &i.name))?;
                return Ok(Gate::Go);
            }
            _ => return Ok(Gate::Go),
        };
        match (m, p) {
            ("PUT", [i]) => {
                must(i, need)?;
                for a in self.json()?["aliases"].as_object().into_iter().flatten().map(|a| a.0) {
                    must(a, index::MANAGE)?;
                    self.no_way_around(a, i)?;
                }
                Ok(Gate::Go)
            }
            ("DELETE", [l]) => l.split(',').try_for_each(|i| must(i, need)).map(|_| Gate::Go),
            ("POST", [t, "_rollover", new @ ..]) => {
                must(t, need)?;
                new.iter().try_for_each(|n| must(n, need))?;
                let aliases = self.json()?["aliases"].clone();
                let aliases = aliases.as_object().into_iter().flatten().map(|a| a.0);
                for a in aliases {
                    must(a, index::MANAGE)?;
                    // The new index is one more behind the target.
                    self.no_way_around(a, new.first().unwrap_or(t))?;
                }
                Ok(Gate::Go)
            }
            ("PUT", ["_data_stream", n]) => must(n, need).map(|_| Gate::Go),
            (_, ["_data_stream", rest @ ..]) => {
                let mut out: Vec<String> = Vec::new();
                for n in rest.first().unwrap_or(&"*").split(',') {
                    if !n.contains('*') && n != "_all" {
                        must(n, need)?;
                        out.push(n.into());
                        continue;
                    }
                    let l = e.state_list("data_stream").into_keys();
                    out.extend(l.filter(|s| (n == "_all" || glob(n, s)) && on(s, need)));
                }
                Ok(if out.is_empty() { Gate::Nothing } else { Gate::Only(out.join(",")) })
            }
            _ => Err(forbidden(&p.join("/")).into()),
        }
    }

    /// An alias must not let its maker see more of an index than they do without it.
    pub(super) fn no_way_around(&self, alias: &str, index: &str) -> Result<()> {
        let (alias, index) = (&*date_name(alias)?, &*date_name(index)?);
        let sees = |n: &str| self.who.on(n, index::READ);
        let fine = match (sees(alias), sees(index)) {
            (None, _) => true,
            (Some(a), None) => a.docs.is_some(),
            (Some(a), Some(i)) => {
                (a.docs.is_some() || i.docs.is_none()) && (i.fields.is_none() || a.fields == i.fields)
            }
        };
        if self.who.is_all() || fine {
            return Ok(());
        }
        let m = format!("[{alias}] would show more of [{index}] than this user may see");
        Err(EsError::new(403, "security_exception", m).into())
    }

    /// The same request about the indices that this user may do it with, for those that carry it out
    /// without asking again.
    pub(super) fn narrowed(&self, app: &App, p: &[&str], r: &mut Request) -> Result<()> {
        let Need::Indices(_) = need(self.method.as_str(), p) else { return Ok(()) };
        let deletes = p.last() == Some(&"_delete_by_query");
        if self.who.is_all() && !deletes {
            return Ok(());
        }
        let named = p.first().is_some_and(|x| !x.starts_with('_') || *x == "_all");
        let l = self.look(app, if named { p[0] } else { "*" })?;
        let names: Vec<&str> = l.list.iter().map(|i| i.name.as_str()).collect();
        // Nothing at all, which is not an error.
        let names = if names.is_empty() { "*,-*".to_string() } else { names.join(",") };
        if named {
            r.path[0] = names;
        } else {
            r.path.insert(0, names);
        }
        if deletes {
            let mut b = self.search_body(app)?;
            if b.get("query").is_some_and(|q| !q.is_null()) {
                b = limited(&b, l.sights.as_ref()).into_owned();
            }
            r.body = b.to_string().into_bytes();
            ["q", "df", "default_operator"].iter().for_each(|k| drop(r.params.remove(*k)));
        }
        Ok(())
    }

    /// `/_security`. `None` if it is something else.
    pub(super) fn security(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        let ["_security", p @ ..] = p else { return None };
        Some(match (m, p) {
            ("GET", ["_authenticate"]) => ok(self.who_am_i()),
            ("GET" | "POST", ["user", "_has_privileges"]) => self.has_privileges(),
            ("GET", ["user", "_privileges"]) => ok(self.privileges()),
            ("GET", ["privilege", "_builtin"]) => ok(json!({
                "cluster": cluster::NAMES.map(|n| n.0), "index": index::NAMES.map(|n| n.0), "remote_cluster": []
            })),
            ("GET", ["user"]) => self.users(app, "*"),
            ("GET", ["user", names]) => self.users(app, names),
            ("PUT" | "POST", ["user", "_password"]) => {
                let l = &self.who.login;
                if self.who.key.is_some() || l.realm != "native" {
                    return Some(Err(bad(format!(
                        "the password of [{}] is not kept here, so it cannot be changed here",
                        l.name
                    ))));
                }
                self.change_password(app, &l.name)
            }
            ("PUT" | "POST", ["user", name, "_password"]) => self.change_password(app, name),
            ("PUT" | "POST", ["user", name, on @ ("_enable" | "_disable")]) => {
                self.change_user(app, name, |u| u["enabled"] = json!(*on == "_enable"))
            }
            ("PUT" | "POST", ["user", name]) => self.put_user(app, name),
            ("DELETE", ["user", name]) => self.remove(app, USERS, name),
            ("GET", ["role"]) => self.roles(app, "*"),
            ("GET", ["role", names]) => self.roles(app, names),
            ("PUT" | "POST", ["role", name]) => self.put_role(app, name),
            ("DELETE", ["role", name]) => self.remove(app, ROLES, name),
            ("PUT" | "POST", ["api_key"]) => self.make_key(app),
            ("GET", ["api_key"]) => self.keys(app),
            ("DELETE", ["api_key"]) => self.end_keys(app),
            ("POST" | "PUT", ["realm", _, "_clear_cache"]) => {
                app.users.forget();
                ok(
                    json!({"_nodes": {"total": 1, "successful": 1, "failed": 0}, "cluster_name": "pudu", "nodes": {}}),
                )
            }
            _ => Err(not_found().into()),
        })
    }

    fn who_am_i(&self) -> Value {
        let w = &self.who;
        let realm = json!({"name": w.login.realm, "type": w.login.realm});
        let mut v = json!({
            "username": w.login.name, "roles": w.login.roles, "full_name": null, "email": null, "metadata": {},
            "enabled": true, "authentication_realm": realm, "lookup_realm": realm,
            "authentication_type": if w.key.is_some() { "api_key" } else { "realm" }
        });
        if let Some((id, name)) = &w.key {
            v["api_key"] = json!({"id": id, "name": name});
        }
        v
    }

    fn has_privileges(&self) -> Result<Reply> {
        let mut v = rights::has(self.who.rights(), &self.json()?)?;
        v["username"] = json!(self.who.login.name);
        ok(v)
    }

    fn privileges(&self) -> Value {
        let all = |k: &str| -> Vec<Value> {
            self.who.defs().iter().filter_map(|d| d[k].as_array()).flatten().cloned().collect()
        };
        json!({"cluster": all("cluster"), "global": [], "indices": all("indices"), "applications": [], "run_as": []})
    }

    fn users(&self, app: &App, names: &str) -> Result<Reply> {
        let wanted = |n: &str| names.split(',').any(|p| glob(p, n));
        let mut out = Map::new();
        for (n, u) in app.engine.state_list(USERS).into_iter().filter(|(n, _)| wanted(n)) {
            out.insert(n.clone(), shown_user(&n, &u));
        }
        for u in app.engine.cfg.auth.users.iter().filter(|u| wanted(&u.name)) {
            let v = json!({"roles": u.all_roles(), "metadata": {"_reserved": true, "source": "pudu.toml"}});
            out.insert(u.name.clone(), shown_user(&u.name, &v));
        }
        super::with(if out.is_empty() && !names.contains('*') { 404 } else { 200 }, out.into())
    }

    /// A new password from the body, as it is kept.
    fn new_password(&self, b: &Value) -> Result<Option<String>> {
        match (b["password"].as_str(), b["password_hash"].as_str()) {
            (Some(p), None) if p.chars().count() < 6 => {
                Err(bad("passwords must be at least 6 characters long"))
            }
            (Some(p), None) => Ok(Some(auth::hash(p)?)),
            (None, Some(h)) if auth::is_hash(h) => Ok(Some(h.into())),
            (None, Some(_)) => Err(bad("[password_hash] must be from `pudu hash-password`")),
            (None, None) => Ok(None),
            _ => Err(bad("only one of [password] and [password_hash] can be given")),
        }
    }

    fn put_user(&self, app: &App, name: &str) -> Result<Reply> {
        let b = self.json()?;
        only(
            &b,
            &["password", "password_hash", "roles", "full_name", "email", "metadata", "enabled", "username"],
        )?;
        check_name(name)?;
        if !app.users.is_on() {
            return Err(bad(
                "this server lets everybody in, so a user would change nothing. Add one to auth.users in \
                 pudu.toml first",
            ));
        }
        if app.engine.cfg.auth.users.iter().any(|u| u.name == name) {
            return Err(bad(format!("[{name}] is in pudu.toml, and can only be changed there")));
        }
        let old = app.engine.state_get(USERS, name);
        let hash = match (self.new_password(&b)?, &old) {
            (Some(h), _) => json!(h),
            (None, Some(o)) => o["password_hash"].clone(),
            (None, None) => {
                return Err(bad("password must be specified unless you are updating an existing user"))
            }
        };
        let roles = texts(&b["roles"], "roles")?;
        let v = json!({
            "password_hash": hash, "roles": roles, "full_name": b["full_name"], "email": b["email"],
            "metadata": b.get("metadata").filter(|m| m.is_object()).cloned().unwrap_or_else(|| json!({})),
            "enabled": b["enabled"] != false,
        });
        app.keep(USERS, name, &v)?;
        ok(json!({"created": old.is_none()}))
    }

    fn change_user(&self, app: &App, name: &str, f: impl Fn(&mut Value)) -> Result<Reply> {
        let Some(mut u) = app.engine.state_get(USERS, name) else {
            if app.engine.cfg.auth.users.iter().any(|u| u.name == name) {
                return Err(bad(format!("[{name}] is in pudu.toml, and can only be changed there")));
            }
            return Err(EsError::new(
                404,
                "resource_not_found_exception",
                format!("user [{name}] not found"),
            )
            .into());
        };
        f(&mut u);
        app.keep(USERS, name, &u)?;
        ok(json!({}))
    }

    fn change_password(&self, app: &App, name: &str) -> Result<Reply> {
        let b = self.json()?;
        only(&b, &["password", "password_hash"])?;
        let Some(hash) = self.new_password(&b)? else { return Err(bad("[password] is missing")) };
        self.change_user(app, name, |u| u["password_hash"] = json!(hash))
    }

    fn remove(&self, app: &App, section: &str, name: &str) -> Result<Reply> {
        if section == ROLES && builtin(name).is_some() {
            return Err(bad(format!("role [{name}] is reserved and cannot be deleted")));
        }
        let there = app.engine.state_get(section, name).is_some();
        if there {
            app.keep(section, name, &Value::Null)?;
        }
        if there && section == USERS {
            // Or they would be good again for the next one of that name.
            let theirs =
                |k: &Value| k["username"] == name && k["realm"] == "native" && k["invalidated"] != true;
            for (id, mut k) in app.engine.state_list(KEYS).into_iter().filter(|(_, k)| theirs(k)) {
                k["invalidated"] = json!(true);
                k["invalidation"] = json!(now_ms());
                app.keep(KEYS, &id, &k)?;
            }
        }
        super::with(if there { 200 } else { 404 }, json!({ "found": there }))
    }

    fn roles(&self, app: &App, names: &str) -> Result<Reply> {
        let wanted = |n: &str| names.split(',').any(|p| glob(p, n));
        let mut out = Map::new();
        for n in BUILTIN.iter().filter(|n| wanted(n)) {
            let mut v = builtin(n).unwrap_or_default();
            v["metadata"] = json!({"_reserved": true});
            out.insert(n.to_string(), v);
        }
        out.extend(app.engine.state_list(ROLES).into_iter().filter(|(n, _)| wanted(n)));
        super::with(if out.is_empty() && !names.contains('*') { 404 } else { 200 }, out.into())
    }

    fn put_role(&self, app: &App, name: &str) -> Result<Reply> {
        let mut b = self.json()?;
        check_name(name)?;
        if builtin(name).is_some() {
            return Err(bad(format!("role [{name}] is reserved and cannot be modified")));
        }
        if !b.is_object() {
            return Err(EsError::parsing("request body is required").into());
        }
        check_role(app, &b)?;
        if let Some(l) = b.as_object_mut().and_then(|o| o.shift_remove("index")) {
            b["indices"] = l;
        }
        let new = app.engine.state_get(ROLES, name).is_none();
        app.keep(ROLES, name, &b)?;
        ok(json!({"role": {"created": new}}))
    }

    fn make_key(&self, app: &App) -> Result<Reply> {
        let b = self.json()?;
        only(&b, &["name", "expiration", "role_descriptors", "metadata"])?;
        if !app.users.is_on() {
            return Err(bad("this server lets everybody in, so an API key would change nothing"));
        }
        if self.who.key.is_some() {
            return Err(bad("an API key cannot make another one"));
        }
        let Some(name) = b["name"].as_str().filter(|n| !n.trim().is_empty() && n.len() <= 256) else {
            return Err(bad("api key name is required, and must be at most 256 characters long"));
        };
        let now = now_ms();
        let end = match &b["expiration"] {
            Value::Null => None,
            v => match v.as_str().and_then(parse_duration).filter(|ms| *ms > 0) {
                Some(ms) => Some(now + ms),
                None => return Err(bad("[expiration] must be a duration such as 30d")),
            },
        };
        for d in b["role_descriptors"].as_object().into_iter().flatten() {
            check_role(app, d.1)?;
        }
        let secret: [u8; 24] = secret()?;
        let secret = b64url(&secret);
        // The time only makes them come in order.
        let id = format!("{:x}{}", now, b64url(&crate::security::secret::<9>()?));
        let mut v = json!({
            "name": name, "creation": now, "expiration": end, "hash": b64(sha(&secret)),
            "username": self.who.login.name, "realm": self.who.login.realm, "invalidated": false,
            "role_descriptors": b.get("role_descriptors").filter(|d| d.is_object()).cloned().unwrap_or(json!({})),
            "limited_by": self.who.defs(), "metadata": b["metadata"],
        });
        if v["metadata"].is_null() {
            v["metadata"] = json!({});
        }
        app.keep(KEYS, &id, &v)?;
        // Those that ended long ago are of no use, not even to look at.
        let old = |k: &Value| {
            let at = [&k["expiration"], &k["invalidation"]].into_iter().filter_map(Value::as_i64).min();
            at.is_some_and(|t| t < now - 30 * 86_400_000)
        };
        for (i, _) in app.engine.state_list(KEYS).into_iter().filter(|(_, k)| old(k)).take(100) {
            app.keep(KEYS, &i, &Value::Null)?;
        }
        let mut r =
            json!({"id": id, "name": name, "api_key": secret, "encoded": b64(format!("{id}:{secret}"))});
        if let Some(t) = end {
            r["expiration"] = json!(t);
        }
        ok(r)
    }

    /// Whether a key was made by who is asking.
    fn is_mine(&self, id: &str, k: &Value) -> bool {
        match &self.who.key {
            // A key only knows itself.
            Some((own, _)) => own == id,
            None => {
                k["username"] == self.who.login.name.as_str() && k["realm"] == self.who.login.realm.as_str()
            }
        }
    }

    fn keys(&self, app: &App) -> Result<Reply> {
        let all = self.who.cluster(cluster::KEYS | cluster::SECURITY_READ);
        let own = self.flag("owner") || !all;
        let fits = |k: &str, v: &str| self.param(k).is_none_or(|p| glob(p, v));
        let text = |v: &Value| v.as_str().unwrap_or("").to_string();
        let ended =
            |k: &Value| k["invalidated"] == true || k["expiration"].as_i64().is_some_and(|t| t <= now_ms());
        let l = app.engine.state_list(KEYS).into_iter().filter(|(id, k)| {
            (!own || self.is_mine(id, k))
                && self.param("id").is_none_or(|p| p == id)
                && fits("name", &text(&k["name"]))
                && fits("username", &text(&k["username"]))
                && fits("realm_name", &text(&k["realm"]))
                && !(self.flag("active_only") && ended(k))
        });
        let l: Vec<Value> = l
            .map(|(id, mut k)| {
                if let Some(o) = k.as_object_mut() {
                    o.shift_remove("hash");
                    o.shift_remove("limited_by");
                }
                k["id"] = json!(id);
                k
            })
            .collect();
        if l.is_empty() && self.param("id").is_some() {
            return super::with(404, json!({"api_keys": []}));
        }
        ok(json!({ "api_keys": l }))
    }

    fn end_keys(&self, app: &App) -> Result<Reply> {
        let b = self.json()?;
        only(&b, &["ids", "id", "name", "owner", "username", "realm_name"])?;
        let mut ids = texts(&b["ids"], "ids")?;
        ids.extend(texts(&b["id"], "id")?);
        let [name, user, realm] = ["name", "username", "realm_name"].map(|k| b[k].as_str());
        if ids.is_empty() && name.is_none() && user.is_none() && realm.is_none() && b["owner"] != true {
            return Err(bad("one of [ids, name, username, realm_name, owner] is needed"));
        }
        let all = self.who.cluster(cluster::KEYS);
        let own = b["owner"] == true || !all;
        let is = |want: Option<&str>, v: &Value| want.is_none_or(|w| v.as_str().is_some_and(|v| glob(w, v)));
        let (mut done, mut before) = (vec![], vec![]);
        for (id, mut k) in app.engine.state_list(KEYS) {
            let hit = (ids.is_empty() || ids.contains(&id))
                && is(name, &k["name"])
                && is(user, &k["username"])
                && is(realm, &k["realm"])
                && (!own || self.is_mine(&id, &k));
            if !hit {
                continue;
            }
            if k["invalidated"] == true {
                before.push(id);
                continue;
            }
            k["invalidated"] = json!(true);
            k["invalidation"] = json!(now_ms());
            app.keep(KEYS, &id, &k)?;
            done.push(id);
        }
        ok(json!({"invalidated_api_keys": done, "previously_invalidated_api_keys": before, "error_count": 0}))
    }
}

/// A search body that finds only what may be seen.
pub(super) fn limited<'a>(b: &'a Value, sights: Option<&Value>) -> Cow<'a, Value> {
    let Some(s) = sights else { return Cow::Borrowed(b) };
    let mut b = b.clone();
    if b.is_null() {
        b = json!({});
    }
    if let Some(o) = b.as_object_mut() {
        let none = crate::query::has_none(o.get("query"));
        let mut q = crate::query::limited(crate::search::query_in(o), s);
        if none {
            crate::query::without_query(&mut q);
        }
        o.insert("query".into(), q);
    }
    Cow::Owned(b)
}

fn bad(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

fn b64(b: impl AsRef<[u8]>) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn b64url(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

fn only(b: &Value, keys: &[&str]) -> Result<()> {
    let Some(o) = b.as_object() else { return Err(EsError::parsing("request body is required").into()) };
    match o.keys().find(|k| !keys.contains(&k.as_str())) {
        Some(k) => Err(EsError::parsing(format!("unknown field [{k}]")).into()),
        None => Ok(()),
    }
}

/// For users and roles.
fn check_name(n: &str) -> Result<()> {
    let good = !n.is_empty()
        && n.chars().count() <= 507
        && !n.starts_with('_')
        && n.trim() == n
        && !n.contains([':', ',', '*'])
        && !n.chars().any(char::is_control);
    if good {
        return Ok(());
    }
    Err(bad(format!("[{n}] is not a valid name for a user or a role")))
}

/// Finds mistakes in a role before it is kept, including in its queries.
fn check_role(app: &App, d: &Value) -> Result<()> {
    Rights::parse(d)?;
    let of = |k: &str| d[k].as_array().into_iter().flatten();
    let known = app.engine.cluster().is_none_or(|c| c.may_hide());
    for g in of("indices").chain(of("index")).chain(of("remote_indices")) {
        if !known && crate::veil::Sees::of_role(&g["field_security"])?.is_some() {
            let m = "[field_security] needs all nodes of the cluster to have version 0.20 of Pudu";
            return Err(bad(m));
        }
    }
    for g in of("indices").chain(of("index")) {
        let q = match &g["query"] {
            Value::Null => continue,
            Value::String(s) if s.is_empty() => continue,
            Value::String(s) => serde_json::from_str(s)?,
            q => q.clone(),
        };
        crate::storage::check_query(&q)?;
    }
    Ok(())
}

fn shown_user(name: &str, u: &Value) -> Value {
    json!({
        "username": name, "roles": u["roles"], "full_name": u["full_name"], "email": u["email"],
        "metadata": u["metadata"], "enabled": u["enabled"] != false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use index::*;

    #[test]
    fn unknown_requests_need_everything() {
        for (m, p) in [
            ("GET", "_pudu/cluster/uuid/x"),
            ("PUT", "_pudu/cluster/uuid/x"),
            ("PUT", "_pudu/snapshots/_state/user/x"),
            ("POST", "_pudu/snapshots/_part"),
            ("GET", "_pudu/snapshots/_job/x"),
            ("POST", "_pudu/cluster/groups/1/restart"),
            ("PUT", "_pudu/alert/x/_state"),
            ("POST", "_snapshot/r/s/_restore"),
            ("GET", "_new_thing"),
            ("POST", "a/_new_thing"),
            // Not an index, whatever comes after it.
            ("GET", "_x/_search"),
            ("PATCH", "a/_doc/1"),
            ("DELETE", "a/_search"),
        ] {
            let p: Vec<&str> = p.split('/').collect();
            assert_eq!(need(m, &p), Need::Everything, "{m} {p:?}");
        }
    }

    #[test]
    fn needs() {
        let n = |m: &str, p: &str| need(m, &p.split('/').filter(|s| !s.is_empty()).collect::<Vec<_>>());
        assert_eq!(n("GET", ""), Need::Nobody);
        assert_eq!(n("HEAD", "a"), Need::Indices(&[VIEW]));
        assert_eq!(n("POST", "_search"), Need::Indices(&[READ]));
        assert_eq!(n("POST", "_all/_search"), Need::Indices(&[READ]));
        assert_eq!(n("POST", "a/_delete_by_query"), Need::Indices(&[DELETE, READ]));
        assert_eq!(n("PUT", "a"), Need::Names(CREATE_INDEX));
        assert_eq!(n("GET", "_analyze"), Need::Nobody);
        assert_eq!(n("POST", "a/_analyze"), Need::Indices(&[VIEW | MANAGE]));
        assert_eq!(n("POST", "a/_reload_search_analyzers"), Need::Indices(&[MANAGE]));
        assert_eq!(n("POST", "_reload_search_analyzers"), Need::Everything);
        assert_eq!(n("GET", "_synonyms/a/b"), Need::Cluster(cluster::SYNONYMS));
        assert_eq!(n("PUT", "_snapshot/r/s"), Need::Cluster(cluster::SNAP));
        assert_eq!(n("PUT", "_snapshot/r"), Need::Cluster(cluster::MANAGE));
        assert_eq!(n("DELETE", "_snapshot/r/s"), Need::Cluster(cluster::MANAGE));
        assert_eq!(n("PUT", "_security/user/x"), Need::Cluster(cluster::SECURITY));
        assert_eq!(n("GET", "_security/user/x"), Need::Cluster(cluster::SECURITY_READ));
    }
}
