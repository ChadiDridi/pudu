//! Names of indices in other clusters, such as `r1:logs-*`, and what other clusters ask this one.

use super::*;
use crate::halt;
use crate::remote::{Clusters, Remote};
use crate::search::partial::Broken;
use crate::shards::abroad::{self, Ask, Find, Guest, Letter, Open, Said, Wish};
use crate::shards::parallel;

/// What an expression says about this cluster and about others.
#[derive(Default)]
struct Split {
    here: Option<String>,
    there: Vec<(Arc<Remote>, String)>,
}

/// The cluster and the index that a name stands for. Dates can have a `:` too.
fn parts(name: &str) -> Option<(&str, &str)> {
    if name.starts_with('<') {
        return None;
    }
    name.split_once(':')
}

/// Whether some of these names are about other clusters.
pub(super) fn is_abroad(expr: &str) -> bool {
    expr.contains(':') && expr.split(',').any(|p| parts(p.trim().trim_start_matches('-')).is_some())
}

/// The name of an index without that of its cluster, and whether it has one.
fn bare(name: &str) -> (&str, bool) {
    parts(name).map_or((name, false), |(_, n)| (n, true))
}

impl Split {
    fn new(all: &[Arc<Remote>], expr: &str) -> Result<Split, EsError> {
        let mut here: Vec<&str> = vec![];
        let mut out: Vec<(Arc<Remote>, Vec<&str>)> = vec![];
        for p in expr.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let (minus, name) = p.strip_prefix('-').map_or((false, p), |n| (true, n));
            let Some((cluster, index)) = parts(name) else {
                here.push(p);
                continue;
            };
            if cluster.is_empty() {
                let m = format!("index name [{name}] is invalid because the remote part is empty");
                return Err(EsError::bad("illegal_argument_exception", m));
            }
            let meant: Vec<&Arc<Remote>> = all.iter().filter(|r| glob(cluster, &r.name)).collect();
            if meant.is_empty() && !cluster.contains('*') {
                let m = format!("no such remote cluster: [{cluster}]");
                return Err(EsError::new(404, "no_such_remote_cluster_exception", m));
            }
            if minus {
                if index != "*" {
                    let m = format!(
                        "To exclude a cluster you must specify the '*' wildcard for the index expression, but found: [{index}]"
                    );
                    return Err(EsError::bad("illegal_argument_exception", m));
                }
                out.retain(|(r, _)| !meant.iter().any(|m| m.name == r.name));
                continue;
            }
            if index.is_empty() {
                let m = format!("no such index [{name}]");
                return Err(EsError::new(404, "index_not_found_exception", m));
            }
            for r in meant {
                match out.iter_mut().find(|o| o.0.name == r.name) {
                    Some(o) => o.1.push(index),
                    None => out.push((r.clone(), vec![index])),
                }
            }
        }
        let there = out.into_iter().map(|(r, l)| (r, l.join(","))).collect();
        Ok(Split { here: (!here.is_empty()).then(|| here.join(",")), there })
    }
}

/// Whether a search may go on without a cluster that says this. What is wrong with the request is not among it.
fn is_missing(e: &EsError) -> bool {
    e.status >= 500 || matches!(e.status, 403 | 404 | 429) || e.kind == "index_closed_exception"
}

fn no_roles(r: &Remote) -> EsError {
    let m = format!("none of the roles of this user has [remote_indices] for the cluster [{}]", r.name);
    EsError::new(403, "security_exception", m)
}

impl Call<'_> {
    /// Whether this request can be about indices of other clusters.
    fn reaches(&self) -> bool {
        let known = |p: &String| {
            matches!(
                p.as_str(),
                "_search"
                    | "_msearch"
                    | "_rank_eval"
                    | "_async_search"
                    | "_count"
                    | "_pit"
                    | "_field_caps"
                    | "_terms_enum"
                    | "_reindex"
                    | "_resolve"
                    | "_sql"
                    | "_query"
            )
        };
        self.path.iter().take(2).any(known)
    }

    fn finds(&self, r: &Remote, expr: String, lenient: bool, fields: bool) -> Result<Find, EsError> {
        let roles = self.who.abroad(&r.name);
        if roles.as_ref().is_some_and(|r| r.is_nothing()) {
            crate::security::denied(&format!("{}:{expr}", r.name));
            return Err(no_roles(r));
        }
        Ok(Find { name: r.name.clone(), expr, lenient, hidden: self.scope().hidden, fields, roles })
    }

    /// Like `look`, if some of the names are those of other clusters.
    pub(super) fn look_abroad(&self, app: &App, expr: &str, lenient: bool) -> Result<Resolved> {
        self.look_for(app, expr, lenient, self.path.iter().any(|p| p == "_field_caps"))
    }

    /// Those of the indices of an expression whose documents may be read, for requests that also tell of others.
    pub(super) fn look_to_read(&self, app: &App, expr: &str) -> Result<Resolved> {
        if is_abroad(expr) {
            return self.look_for(app, expr, true, false);
        }
        app.engine.look(expr, Scope::docs(true, true), &|n| self.who.on(n, rights::index::READ))
    }

    /// `fields` if only the names and types of the fields matter.
    fn look_for(&self, app: &App, expr: &str, lenient: bool, fields: bool) -> Result<Resolved> {
        if !self.reaches() {
            let names: Vec<&str> = expr.split(',').map(str::trim).filter(|p| is_abroad(p)).collect();
            return Err(EsError::abroad(&names.join(", ")).into());
        }
        let s = Split::new(&app.engine.remotes, expr)?;
        let mut clusters = Clusters::default();
        let mut out = Resolved::new(vec![], None);
        if let Some(e) = &s.here {
            out = match lenient {
                true => app.engine.look(e, Scope::docs(true, true), &|n| self.may(n))?,
                false => self.look_here(app, e, self.scope())?,
            };
            clusters.add(None, e.clone(), None);
        }
        let found = parallel(s.there, |(r, expr)| {
            let look = || {
                let lenient = lenient || self.flag("ignore_unavailable");
                Open::new(r.clone(), self.finds(&r, expr.clone(), lenient, fields)?).look(&app.engine)
            };
            let l = look();
            (r, expr, l)
        });
        for (r, expr, l) in found {
            match l {
                Ok(l) => {
                    for (i, also) in l {
                        if let Some(s) = out.sights.as_mut().and_then(Value::as_object_mut) {
                            // The other cluster looks after that.
                            s.insert(i.name.clone(), Value::Null);
                        }
                        clusters.names(&i.name, also);
                        out.list.push(i);
                    }
                    clusters.add(Some(r), expr, None);
                }
                Err(e) if r.may_miss() && is_missing(&e) => clusters.add(Some(r), expr, Some(e)),
                Err(e) => return Err(e.into()),
            }
        }
        // By their own names first, so that it does not matter much where they are.
        out.list.sort_by(|a, b| bare(&a.name).cmp(&bare(&b.name)).then_with(|| a.name.cmp(&b.name)));
        out.clusters = Some(clusters);
        Ok(out)
    }

    /// `/_pudu/remote`: another cluster asks something.
    pub(super) fn guest(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        self.guest_answer(app, id)
            .map_err(|e| Broken::told(&e, app.engine.cluster().is_none_or(|c| c.may_leave_out())).into())
    }

    fn guest_answer(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let most = app.engine.cfg.storage.max_body_mb << 20;
        let Letter { name, ask } = abroad::read(&self.body, most)?;
        // Nobody can stop what others ask for.
        let name = format!("{} {name}", self.who.mark());
        let own = |n: &str, need| self.who.on(n, need);
        let e = &app.engine;
        let said = match (ask, id) {
            (Ask::Hello, None) => Said::Nothing,
            (Ask::Halt, None) => {
                app.running.stop(&name);
                Said::Nothing
            }
            (Ask::Find(f), None) => Said::There(app.running.during(name, &halt::own(), || f.there(e, &own))?),
            (Ask::Names(f), None) => Said::Names(self.names_for(app, &f).to_string()),
            (Ask::About(f, l), None) => Said::About(f.about(e, &own, &l)?),
            (Ask::Begin { find, parts, keep, wish }, None) => {
                let mut g = Guest::new(e, &find, &own, parts)?;
                let ttl = Duration::from_millis(keep);
                let long = matches!(wish, Wish::Nothing) && keep > 0;
                if long {
                    g.keep(ttl)?;
                }
                let (found, missing) =
                    app.running.during(name, &halt::own(), || g.first(&wish, keep > 0 && !long))?;
                let kept = (keep > 0).then(|| -> Result<String> {
                    let id = app.own_id();
                    let mut l = app.guests.lock();
                    if l.len() >= MAX_GUESTS {
                        let m = "too many searches of other clusters are open";
                        return Err(EsError::new(429, "too_many_pits_exception", m).into());
                    }
                    let c = Cursor { expires: Instant::now() + ttl, ttl, state: g, owner: self.who.mark() };
                    l.insert(id.clone(), c);
                    Ok(id)
                });
                Said::Found(
                    kept.transpose()?,
                    found,
                    missing.map(|(n, e)| (n, e.status, e.kind.into(), e.reason)),
                )
            }
            (Ask::Go { keep, wish }, Some(id)) => {
                let ttl = Duration::from_millis(keep);
                let (snap, sees) = {
                    let mut l = app.guests.lock();
                    let Some(c) = l.get_mut(id).filter(|c| c.owner == self.who.mark()) else {
                        return Err(gone(id).into());
                    };
                    c.expires = c.expires.max(Instant::now() + ttl);
                    let parts = c.state.parts();
                    if keep == 0 {
                        l.remove(id);
                    }
                    parts
                };
                if keep > 0 {
                    snap.last(ttl);
                }
                let (found, missing) =
                    app.running.during(name, &halt::own(), || Guest::again(&snap, &sees, &wish))?;
                if keep == 0 {
                    snap.close();
                }
                Said::Found(None, found, missing.map(|(n, e)| (n, e.status, e.kind.into(), e.reason)))
            }
            _ => return Err(EsError::bad("illegal_argument_exception", "this is no question").into()),
        };
        Ok(Reply {
            status: 200,
            ctype: "application/octet-stream",
            body: abroad::write(&said)?,
            csp: false,
            more: vec![],
        })
    }

    /// What `_resolve/index` says here, for another cluster.
    fn names_for(&self, app: &App, f: &Find) -> Value {
        let own = |n: &str, need| self.who.on(n, need);
        let may = f.may(&own);
        self.resolved_for(app, &f.expr, Scope::docs(f.lenient, f.hidden), &|n| may(n).is_some())
    }

    /// `_resolve/index` with names of other clusters.
    pub(super) fn resolve_abroad(&self, app: &App, expr: &str) -> Result<Reply> {
        let s = Split::new(&app.engine.remotes, expr)?;
        let mut out = match &s.here {
            Some(e) => self.resolved(app, e),
            None => json!({"indices": [], "aliases": [], "data_streams": []}),
        };
        let found = parallel(s.there, |(r, expr)| {
            let l = self.finds(&r, expr, true, true).and_then(|f| abroad::names(&r, f));
            (r, l)
        });
        for (r, l) in found {
            let l = match l {
                Ok(l) => l,
                Err(e) if r.may_miss() && is_missing(&e) => continue,
                Err(e) => return Err(e.into()),
            };
            for k in ["indices", "aliases", "data_streams"] {
                for mut v in l[k].as_array().cloned().unwrap_or_default() {
                    if let Value::String(s) = &mut v["name"] {
                        *s = format!("{}:{s}", r.name);
                    }
                    if let Some(o) = v.as_object_mut() {
                        o.retain(|_, v| !v.is_null());
                    }
                    out[k].as_array_mut().into_iter().for_each(|l| l.push(v.clone()));
                }
            }
        }
        ok(out)
    }

    /// `_resolve/cluster`: which clusters have something for an expression.
    pub(super) fn resolve_cluster(&self, app: &App, expr: Option<&str>) -> Result<Reply> {
        let version = json!({
            "number": ES_VERSION, "build_flavor": "default", "minimum_wire_compatibility_version": "7.17.0",
            "minimum_index_compatibility_version": "7.0.0"
        });
        let s = match expr {
            Some(e) => Split::new(&app.engine.remotes, e)?,
            None => Split::default(),
        };
        let mut out = Map::new();
        if s.here.is_some() || expr.is_none() {
            let mut o = json!({
                "connected": true, "skip_unavailable": false, "matching_indices": false, "version": version
            });
            if let Some(e) = &s.here {
                match app.engine.look(e, self.scope(), &|n| self.may(n)) {
                    Ok(l) => o["matching_indices"] = json!(!l.list.is_empty()),
                    Err(e) => {
                        let e = EsError::of(&e).reason;
                        o = json!({"connected": true, "skip_unavailable": false, "error": e});
                    }
                }
            }
            out.insert(crate::remote::HERE.into(), o);
        }
        let there: Vec<_> = match expr {
            Some(_) => s.there.into_iter().map(|(r, e)| (r, Some(e))).collect(),
            None => app.engine.remotes.iter().map(|r| (r.clone(), None)).collect(),
        };
        let found = parallel(there, |(r, expr)| {
            let there = r.is_there().is_ok();
            let mut o = json!({"connected": there, "skip_unavailable": r.may_miss()});
            if let (true, Some(expr)) = (there, expr) {
                let lenient = self.flag("ignore_unavailable");
                match self.finds(&r, expr, lenient, true).and_then(|f| abroad::has_any(&r, f)) {
                    Ok(any) => {
                        o["matching_indices"] = json!(any);
                        o["version"] = version.clone();
                    }
                    Err(e) => o["error"] = json!(e.reason),
                }
            }
            (r.name.clone(), o)
        });
        out.extend(found);
        ok(Value::Object(out))
    }
}

/// How many searches of other clusters may be open.
const MAX_GUESTS: usize = 2000;

pub(super) fn info(app: &App) -> Value {
    let l = parallel(app.engine.remotes.clone(), |r| (r.name.clone(), r.json()));
    Value::Object(l.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn split(expr: &str) -> Result<(String, Vec<String>), String> {
        let c = "[remote.r1]\nurl = \"http://a\"\n[remote.r2]\nurl = [\"http://b\", \"http://c\"]\n";
        let c: Config = toml::from_str(c).unwrap();
        let s = Split::new(&Remote::all(&c), expr).map_err(|e| e.reason)?;
        let there = s.there.into_iter().map(|(r, e)| format!("{}:{e}", r.name)).collect();
        Ok((s.here.unwrap_or_default(), there))
    }

    #[test]
    fn names_of_clusters() {
        let is = |e: &str, here: &str, there: &[&str]| {
            assert_eq!(split(e), Ok((here.into(), there.iter().map(|s| s.to_string()).collect())), "{e}");
        };
        is("a,b*", "a,b*", &[]);
        is("a,r1:b,-c,r1:-d", "a,-c", &["r1:b,-d"]);
        is("*:b", "", &["r1:b", "r2:b"]);
        is("r*:b,-r1:*", "", &["r2:b"]);
        is("no*:b", "", &[]);
        is("<a-{now{yyyy|+01:00}}>,r2:<b-{now/d}>", "<a-{now{yyyy|+01:00}}>", &["r2:<b-{now/d}>"]);
        for (e, why) in [
            ("no:b", "no such remote cluster: [no]"),
            (":b", "index name [:b] is invalid because the remote part is empty"),
            ("r1:", "no such index [r1:]"),
            ("*:a,-r1:a", "To exclude a cluster you must specify the '*' wildcard for the index expression, but found: [a]"),
        ] {
            assert_eq!(split(e).unwrap_err(), why, "{e}");
        }
        assert!(is_abroad("a,-r1:*") && is_abroad("r1:<b>") && !is_abroad("<a-{now{yyyy|+01:00}}>,b"));
    }
}
