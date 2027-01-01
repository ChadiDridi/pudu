//! What somebody may do: the privileges of Elasticsearch, as far as there is something to do with them.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::enrich::PREFIX;
use crate::error::EsError;
use crate::storage::glob;
use crate::veil::{self, Sees};

/// Privileges as bits.
pub type Set = u32;

/// Privileges on indices.
pub mod index {
    use super::Set;
    pub const READ: Set = 1;
    /// Write a document, in the place of one with the same id.
    pub const INDEX: Set = 1 << 1;
    pub const UPDATE: Set = 1 << 2;
    /// Write a document that is new.
    pub const CREATE: Set = 1 << 3;
    pub const DELETE: Set = 1 << 4;
    pub const CREATE_INDEX: Set = 1 << 5;
    pub const DELETE_INDEX: Set = 1 << 6;
    /// See settings, mappings and aliases.
    pub const VIEW: Set = 1 << 7;
    pub const MONITOR: Set = 1 << 8;
    /// Refresh, flush and merge.
    pub const MAINTAIN: Set = 1 << 9;
    /// Change settings, mappings and aliases.
    pub const MANAGE: Set = 1 << 10;
    /// Create an index by writing to it.
    pub const AUTO: Set = 1 << 11;
    pub const LIFECYCLE: Set = 1 << 12;
    /// Read from another cluster, which takes `READ` as well.
    pub const ABROAD: Set = 1 << 13;
    pub const ALL: Set = (1 << 14) - 1;
    /// What has to do with the fields of documents. For the rest it does not matter which of them somebody may see.
    pub const FIELDS: Set = READ | INDEX | UPDATE | CREATE | DELETE | VIEW | ABROAD;

    pub const NAMES: [(&str, Set); 20] = [
        ("all", ALL),
        ("read", READ),
        ("read_cross_cluster", ABROAD),
        ("write", INDEX | UPDATE | CREATE | DELETE),
        ("index", INDEX | UPDATE | CREATE),
        ("create", INDEX | CREATE),
        ("create_doc", CREATE),
        ("delete", DELETE),
        ("create_index", CREATE_INDEX | AUTO),
        ("delete_index", DELETE_INDEX),
        ("auto_configure", AUTO),
        ("view_index_metadata", VIEW),
        ("monitor", MONITOR),
        ("maintenance", MAINTAIN),
        ("manage", CREATE_INDEX | DELETE_INDEX | VIEW | MONITOR | MAINTAIN | MANAGE | AUTO | LIFECYCLE),
        ("manage_ilm", LIFECYCLE),
        ("manage_data_stream_lifecycle", LIFECYCLE),
        // There is nothing here that they are about.
        ("cross_cluster_replication", 0),
        ("manage_follow_index", 0),
        ("none", 0),
    ];
}

/// Privileges on everything else.
pub mod cluster {
    use super::Set;
    pub const MONITOR: Set = 1;
    pub const TEMPLATES: Set = 1 << 1;
    pub const ILM_READ: Set = 1 << 2;
    pub const ILM: Set = 1 << 3;
    pub const PIPES_READ: Set = 1 << 4;
    pub const PIPES: Set = 1 << 5;
    pub const SLM_READ: Set = 1 << 6;
    pub const SLM: Set = 1 << 7;
    pub const SNAPS_READ: Set = 1 << 8;
    pub const SNAP: Set = 1 << 9;
    /// Settings, stored scripts, repositories, restoring.
    pub const MANAGE: Set = 1 << 10;
    /// Rules see all documents, whoever wrote them.
    pub const WATCH: Set = 1 << 11;
    pub const WATCH_READ: Set = 1 << 12;
    pub const SAVED: Set = 1 << 13;
    pub const SECURITY: Set = 1 << 14;
    pub const SECURITY_READ: Set = 1 << 15;
    pub const KEYS: Set = 1 << 16;
    pub const OWN_KEYS: Set = 1 << 17;
    /// Make, execute and delete enrich policies.
    pub const ENRICH: Set = 1 << 18;
    /// See them, and what they copied.
    pub const ENRICH_READ: Set = 1 << 19;
    /// Sets of synonyms.
    pub const SYNONYMS: Set = 1 << 20;
    pub const ALL: Set = (1 << 21) - 1;

    const READS: Set = ILM_READ | PIPES_READ | SLM_READ | SNAPS_READ | ENRICH_READ;
    pub const NAMES: [(&str, Set); 29] = [
        ("all", ALL),
        ("monitor", MONITOR),
        (
            "manage",
            MONITOR | TEMPLATES | READS | ILM | PIPES | SLM | SNAP | MANAGE | SAVED | ENRICH | SYNONYMS,
        ),
        ("manage_index_templates", TEMPLATES),
        ("manage_ilm", ILM | ILM_READ),
        ("read_ilm", ILM_READ),
        ("manage_slm", SLM | SLM_READ),
        ("read_slm", SLM_READ),
        ("manage_ingest_pipelines", PIPES | PIPES_READ),
        ("manage_pipeline", PIPES | PIPES_READ),
        ("read_pipeline", PIPES_READ),
        ("manage_enrich", ENRICH | ENRICH_READ),
        ("monitor_enrich", ENRICH_READ),
        ("manage_search_synonyms", SYNONYMS),
        ("create_snapshot", SNAP | SNAPS_READ),
        ("monitor_snapshot", SNAPS_READ),
        ("manage_watcher", WATCH | WATCH_READ),
        ("monitor_watcher", WATCH_READ),
        ("manage_security", SECURITY | SECURITY_READ | KEYS | OWN_KEYS),
        ("read_security", SECURITY_READ),
        ("manage_api_key", KEYS | OWN_KEYS),
        ("manage_own_api_key", OWN_KEYS),
        // The name is from here: Elasticsearch leaves dashboards to Kibana.
        ("manage_dashboards", SAVED),
        ("none", 0),
        // Nothing here is about these.
        ("manage_ml", 0),
        ("monitor_ml", 0),
        ("manage_transform", 0),
        ("monitor_transform", 0),
        ("transport_client", 0),
    ];
}

/// The roles that are always there, as they would be written in a request.
pub fn builtin(name: &str) -> Option<Value> {
    let all = |p: &[&str]| json!([{"names": ["*"], "privileges": p}]);
    Some(match name {
        "admin" | "superuser" => json!({"cluster": ["all"], "indices": all(&["all"])}),
        "read" | "viewer" => json!({
            "cluster": [
                "monitor", "read_ilm", "read_pipeline", "read_slm", "monitor_snapshot", "monitor_watcher",
                "monitor_enrich",
            ],
            "indices": all(&["read", "view_index_metadata", "monitor"]),
        }),
        "write" => json!({"cluster": ["monitor", "read_ilm"], "indices": all(&["write", "create_index"])}),
        "monitoring_user" => json!({
            "cluster": ["monitor", "read_ilm", "read_slm", "monitor_snapshot"],
            "indices": all(&["monitor", "view_index_metadata"]),
        }),
        "ingest_admin" => json!({"cluster": ["manage_index_templates", "manage_pipeline"], "indices": []}),
        "enrich_user" => json!({
            "cluster": ["manage_enrich", "manage_ingest_pipelines", "monitor"], "indices": [],
        }),
        _ => return None,
    })
}

pub const BUILTIN: [&str; 8] =
    ["admin", "superuser", "read", "viewer", "write", "monitoring_user", "ingest_admin", "enrich_user"];

/// What a request may see of an index. By default that is everything.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Sight {
    /// What the documents have to match, if not all of them are seen.
    pub docs: Option<Value>,
    /// Which fields are seen, if not all.
    pub fields: Option<Arc<Sees>>,
}

impl Sight {
    pub fn is_all(&self) -> bool {
        self.docs.is_none() && self.fields.is_none()
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Grant {
    names: Vec<String>,
    set: Set,
    sight: Sight,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rights {
    cluster: Set,
    grants: Vec<Grant>,
    /// Those of an API key end where those of its owner end.
    limit: Option<Box<Rights>>,
}

/// Whether a name in a role is about an index. What enrich policies copied is not limited to what somebody may
/// see of the documents that it is from, so that a pattern such as `*` is not meant for it.
fn means(name: &str, index: &str) -> bool {
    glob(name, index) && (!index.starts_with(PREFIX) || name.starts_with(PREFIX))
}

/// A document is seen if one of these sees it, and so is a field. As in Elasticsearch, that is asked for each of the two
/// on its own: who sees some documents by one role, and some fields of all by another one, sees everything.
pub fn any(l: Vec<Sight>) -> Option<Sight> {
    if l.is_empty() {
        return None;
    }
    let (docs, fields): (Vec<_>, Vec<_>) = l.into_iter().map(|s| (s.docs, s.fields)).unzip();
    let docs = docs.into_iter().collect::<Option<Vec<Value>>>().and_then(|mut l| {
        l.dedup();
        match l.len() {
            1 => l.pop(),
            _ => Some(json!({"bool": {"should": l, "minimum_should_match": 1}})),
        }
    });
    Some(Sight { docs, fields: veil::any(fields) })
}

/// A document or a field is seen if both see it.
pub fn both(a: Sight, b: Sight) -> Sight {
    let docs = match (a.docs, b.docs) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(a), Some(b)) => Some(json!({"bool": {"filter": [a, b]}})),
        (a, b) => a.or(b),
    };
    Sight { docs, fields: veil::both(a.fields, b.fields) }
}

fn bad(m: String) -> EsError {
    EsError::bad("illegal_argument_exception", m)
}

/// Privileges from their names.
fn set(l: &Value, known: &[(&str, Set)], what: &str) -> Result<Set, EsError> {
    let mut out = 0;
    for p in texts(l, what)? {
        match known.iter().find(|(n, _)| *n == p) {
            Some((_, s)) => out |= s,
            None => {
                let l: Vec<&str> = known.iter().map(|k| k.0).collect();
                return Err(bad(format!("unknown {what} privilege [{p}], known are [{}]", l.join(","))));
            }
        }
    }
    Ok(out)
}

pub fn texts(v: &Value, what: &str) -> Result<Vec<String>, EsError> {
    let one = |v: &Value| v.as_str().map(str::to_string);
    let l = match v {
        Value::Null => Some(vec![]),
        Value::String(s) => Some(vec![s.clone()]),
        Value::Array(a) => a.iter().map(one).collect(),
        _ => None,
    };
    l.ok_or_else(|| EsError::parsing(format!("[{what}] must be a list of names")))
}

fn nothing(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty) || v.as_object().is_some_and(Map::is_empty)
}

fn without_clusters(g: &Value) -> Value {
    let mut g = g.clone();
    if let Some(o) = g.as_object_mut() {
        o.shift_remove("clusters");
    }
    g
}

/// What some roles say about the indices of another cluster, as roles for that one. Those who may do everything here
/// may do there what this server may.
pub fn abroad(roles: &[Value], cluster: &str) -> Vec<Value> {
    let everything = || json!({"names": ["*"], "privileges": ["all"], "allow_restricted_indices": true});
    let meant =
        |g: &&Value| texts(&g["clusters"], "clusters").is_ok_and(|l| l.iter().any(|c| glob(c, cluster)));
    let one = |r: &Value| match Rights::parse(r) {
        Ok(r) if r.is_all() => vec![everything()],
        Ok(_) => {
            r["remote_indices"].as_array().into_iter().flatten().filter(meant).map(without_clusters).collect()
        }
        Err(_) => vec![],
    };
    roles.iter().map(one).filter(|l: &Vec<Value>| !l.is_empty()).map(|l| json!({"indices": l})).collect()
}

impl Rights {
    /// Reads the definition of a role. What it asks for and is not done here is an error, because it may
    /// be meant to keep something secret.
    pub fn parse(role: &Value) -> Result<Rights, EsError> {
        let o = match role {
            Value::Object(o) => o,
            Value::Null => return Ok(Rights::default()),
            _ => return Err(EsError::parsing("a role must be an object")),
        };
        for (k, v) in o {
            let known = matches!(k.as_str(), "cluster" | "indices" | "index" | "metadata" | "description")
                || k == "remote_indices"
                // Kibana asks for these, and does without.
                || matches!(k.as_str(), "applications" | "transient_metadata" | "enabled" | "_reserved");
            if !known && !nothing(v) {
                return Err(bad(format!("role option [{k}] is not supported")));
            }
        }
        for g in role["remote_indices"].as_array().into_iter().flatten() {
            let clusters = texts(&g["clusters"], "clusters")?;
            if clusters.is_empty() {
                return Err(bad("[remote_indices.clusters] is missing".into()));
            }
            // The rest is like what a role says about the indices here.
            Rights::parse(&json!({"indices": [without_clusters(g)]}))?;
        }
        let mut grants = Vec::new();
        for g in [&role["indices"], &role["index"]].into_iter().filter_map(Value::as_array).flatten() {
            let Some(o) = g.as_object() else {
                return Err(EsError::parsing("[indices] must be a list of objects"));
            };
            for (k, v) in o {
                let known = ["names", "privileges", "query", "field_security", "allow_restricted_indices"];
                if !known.contains(&k.as_str()) && !nothing(v) {
                    return Err(bad(format!(
                        "[indices.{k}] is not supported, and would not protect anything"
                    )));
                }
            }
            let names = texts(&g["names"], "names")?;
            if names.is_empty() {
                return Err(bad("[indices.names] is missing".into()));
            }
            if let Some(n) = names.iter().find(|n| n.starts_with('/') || n.contains('?') || n.is_empty()) {
                return Err(bad(format!("[{n}]: only [*] is supported in names of indices")));
            }
            let docs = match &g["query"] {
                v if nothing(v) || *v == "" => None,
                Value::String(s) => Some(
                    serde_json::from_str(s).map_err(|e| EsError::parsing(format!("[indices.query] {e}")))?,
                ),
                v => Some(v.clone()),
            };
            // Up to version 0.16 such a query was taken, and meant everything.
            let docs = docs.filter(|q: &Value| *q != serde_json::json!({}));
            if docs.as_ref().is_some_and(|q: &Value| !q.is_object() || q.get("template").is_some()) {
                return Err(bad("[indices.query] must be a query, templates are not supported".into()));
            }
            let sight = Sight { docs, fields: Sees::of_role(&g["field_security"])?.map(Arc::new) };
            grants.push(Grant { names, set: set(&g["privileges"], &index::NAMES, "index")?, sight });
        }
        Ok(Rights { cluster: set(&role["cluster"], &cluster::NAMES, "cluster")?, grants, limit: None })
    }

    pub fn add(&mut self, other: Rights) {
        self.cluster |= other.cluster;
        self.grants.extend(other.grants);
    }

    /// Less than this, and less than those.
    pub fn within(mut self, limit: Rights) -> Rights {
        self.limit = Some(Box::new(match self.limit.take() {
            Some(l) => l.within(limit),
            None => limit,
        }));
        self
    }

    pub fn is_all(&self) -> bool {
        let everything = |g: &Grant| {
            g.set & index::ALL == index::ALL && g.sight.is_all() && g.names.iter().any(|n| n == "*")
        };
        self.cluster & cluster::ALL == cluster::ALL
            && self.grants.iter().any(everything)
            && self.limit.as_ref().is_none_or(|l| l.is_all())
    }

    /// Whether one of some privileges on the cluster is there.
    pub fn cluster(&self, need: Set) -> bool {
        self.cluster & need != 0 && self.limit.as_ref().is_none_or(|l| l.cluster(need))
    }

    /// Whether all of them are.
    pub fn has_cluster(&self, need: Set) -> bool {
        self.cluster & need == need && self.limit.as_ref().is_none_or(|l| l.has_cluster(need))
    }

    /// What may be seen of something with this name when doing something that needs one of some
    /// privileges. `None` if that is not allowed.
    pub fn on(&self, name: &str, need: Set) -> Option<Sight> {
        let fits = |g: &&Grant| g.set & need != 0 && g.names.iter().any(|n| means(n, name));
        let mut own = any(self.grants.iter().filter(fits).map(|g| g.sight.clone()).collect())?;
        own.fields = own.fields.filter(|_| need & index::FIELDS != 0);
        match &self.limit {
            Some(l) => Some(both(own, l.on(name, need)?)),
            None => Some(own),
        }
    }

    /// Whether one of some privileges is there for any name at all.
    pub fn somewhere(&self, need: Set) -> bool {
        self.grants.iter().any(|g| g.set & need != 0) && self.limit.as_ref().is_none_or(|l| l.somewhere(need))
    }

    /// Whether everything is allowed for all names that match a pattern.
    pub fn covers(&self, pattern: &str, need: Set) -> bool {
        let fits = |g: &Grant| g.set & need == need && g.names.iter().any(|n| means(n, pattern));
        self.grants.iter().any(fits) && self.limit.as_ref().is_none_or(|l| l.covers(pattern, need))
    }
}

/// Whether names of privileges are all there, for `_has_privileges`.
pub fn has(r: &Rights, b: &Value) -> Result<Value, EsError> {
    let mut all = true;
    let mut of = |ok: bool| {
        all &= ok;
        json!(ok)
    };
    let mut clusters = Map::new();
    for p in texts(&b["cluster"], "cluster")? {
        let need = set(&json!([p]), &cluster::NAMES, "cluster")?;
        clusters.insert(p, of(r.has_cluster(need)));
    }
    let mut indices: BTreeMap<String, Map<String, Value>> = BTreeMap::new();
    for i in b["index"].as_array().into_iter().flatten() {
        for n in texts(&i["names"], "names")? {
            for p in texts(&i["privileges"], "privileges")? {
                let need = set(&json!([p]), &index::NAMES, "index")?;
                indices.entry(n.clone()).or_default().insert(p, of(r.covers(&n, need)));
            }
        }
    }
    // Applications such as Kibana keep their own privileges. Those who may do everything have them.
    let mut apps = Map::new();
    for a in b["application"].as_array().into_iter().flatten() {
        let mut o = Map::new();
        for x in texts(&a["resources"], "resources")? {
            let l = texts(&a["privileges"], "privileges")?;
            o.insert(x, l.into_iter().map(|p| (p, of(r.is_all()))).collect::<Map<_, _>>().into());
        }
        apps.insert(a["application"].as_str().unwrap_or_default().into(), o.into());
    }
    Ok(json!({"has_all_requested": all, "cluster": clusters, "index": indices, "application": apps}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rights(v: Value) -> Rights {
        Rights::parse(&v).unwrap()
    }

    #[test]
    fn grants() {
        let r = rights(json!({"cluster": ["monitor"], "indices": [
            {"names": ["logs-*", "x"], "privileges": ["read"]},
            {"names": "logs-a*", "privileges": ["create_doc", "view_index_metadata"]},
        ]}));
        assert!(r.cluster(cluster::MONITOR) && !r.cluster(cluster::ILM_READ) && !r.is_all());
        let all = || Some(Sight::default());
        assert_eq!(r.on("logs-b", index::READ), all());
        assert_eq!(r.on("logs-b", index::CREATE), None);
        assert_eq!(r.on("logs-a1", index::CREATE), all());
        assert_eq!(r.on("logs-a1", index::INDEX), None);
        assert_eq!(r.on("xy", index::READ), None);
        assert!(
            r.covers("logs-a*", index::READ)
                && !r.covers("logs*", index::READ)
                && !r.covers("*", index::READ)
        );
        for n in BUILTIN {
            assert_eq!(rights(builtin(n).unwrap()).is_all(), matches!(n, "admin" | "superuser"), "{n}");
        }
    }

    #[test]
    fn sights_add_up_and_limits_cut() {
        let q = |n: i64| json!({"term": {"n": n}});
        let of = |l: Vec<Value>| {
            let l: Vec<Value> =
                l.into_iter().map(|q| json!({"names": ["a"], "privileges": ["read"], "query": q})).collect();
            rights(json!({"cluster": ["all"], "indices": l}))
        };
        let on = |r: &Rights| r.on("a", index::READ).map(|s| s.docs);
        assert_eq!(on(&of(vec![q(1)])), Some(Some(q(1))));
        let two = json!({"bool": {"should": [q(1), q(2)], "minimum_should_match": 1}});
        assert_eq!(on(&of(vec![q(1), json!(q(2).to_string())])), Some(Some(two)));
        assert_eq!(on(&of(vec![q(1), Value::Null])), Some(None));
        let key = of(vec![q(1)]).within(of(vec![q(2)]));
        assert_eq!(on(&key), Some(Some(json!({"bool": {"filter": [q(1), q(2)]}}))));
        let all = || rights(builtin("admin").unwrap());
        assert_eq!(all().within(of(vec![Value::Null])).on("b", index::READ), None);
        assert_eq!(of(vec![Value::Null]).within(all()).on("b", index::READ), None);
        assert!(!all().within(rights(builtin("read").unwrap())).cluster(cluster::SECURITY));
        assert!(all().within(all()).is_all());
        // A limit within a limit counts as well.
        let deep = all().within(all()).within(rights(Value::Null));
        assert!(!deep.is_all() && deep.on("a", index::READ).is_none() && !deep.cluster(cluster::MONITOR));
    }

    #[test]
    fn fields() {
        let of = |l: &[Value]| {
            let one =
                |f: &Value| json!({"names": ["a"], "privileges": ["read", "manage"], "field_security": f});
            rights(json!({"cluster": ["all"], "indices": l.iter().map(one).collect::<Vec<_>>()}))
        };
        let sees = |r: &Rights, f: &str| r.on("a", index::READ).unwrap().fields.is_none_or(|s| s.sees(f));
        let r = of(&[json!({"grant": ["x*"], "except": ["xy"]}), json!({"grant": ["z"]})]);
        assert_eq!(["x", "xy", "z", "w"].map(|f| sees(&r, f)), [true, false, true, false]);
        assert!(!r.is_all() && !r.on("a", index::READ).unwrap().is_all());
        // Whoever refreshes an index sees nothing of it.
        assert!(r.on("a", index::MAINTAIN).unwrap().is_all());
        assert!(!r.on("a", index::VIEW | index::MONITOR).unwrap().is_all());
        assert!(of(&[json!({"grant": ["x"]}), Value::Null]).on("a", index::READ).unwrap().is_all());
        let key = r.within(of(&[json!({"grant": ["x", "xy", "w"]})]));
        assert_eq!(["x", "xy", "z", "w"].map(|f| sees(&key, f)), [true, false, false, false]);
    }

    #[test]
    fn nothing_is_ignored() {
        for v in [
            json!({"cluster": ["everything"]}),
            json!({"run_as": ["bob"]}),
            json!({"indices": [{"names": ["a"], "privileges": ["reed"]}]}),
            json!({"indices": [{"privileges": ["read"]}]}),
            json!({"indices": [{"names": ["/a.*/"], "privileges": ["read"]}]}),
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "field_security": {"grant": ["b"], "except": ["c"]}}]}),
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "field_security": {"grant": ["b"], "deny": ["c"]}}]}),
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "query": {"template": {"source": "{}"}}}]}),
            json!({"indices": [{"names": ["a"], "privileges": ["read"], "query": "{"}]}),
            json!([]),
        ] {
            assert!(Rights::parse(&v).is_err(), "{v}");
        }
        rights(
            json!({"run_as": [], "indices": [{"names": ["a"], "privileges": ["all"], "field_security": {"grant": ["*"]}}]}),
        );
    }

    #[test]
    fn has_privileges() {
        let r =
            rights(json!({"cluster": ["monitor"], "indices": [{"names": ["a*"], "privileges": ["read"]}]}));
        let v = has(
            &r,
            &json!({"cluster": ["monitor"], "index": [{"names": ["ab", "b"], "privileges": ["read", "write"]}]}),
        );
        let v = v.unwrap();
        assert_eq!(v["has_all_requested"], false);
        assert_eq!(
            v["index"],
            json!({"ab": {"read": true, "write": false}, "b": {"read": false, "write": false}})
        );
        assert_eq!(has(&r, &json!({"cluster": ["monitor"]})).unwrap()["has_all_requested"], true);
    }
}
