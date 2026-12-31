//! Fields that somebody may not see: which ones, and documents without them.

use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::error::EsError;
use crate::mapping::parents;
use crate::storage::glob;

/// The fields that somebody may see.
#[derive(Clone, Debug, PartialEq)]
pub enum Sees {
    /// Those with such a name, but not the exceptions and what is below them.
    Named { grant: Vec<String>, except: Vec<String> },
    /// What one of these sees, as roles add up.
    Any(Vec<Sees>),
    /// What all of these see, as an API key cannot do more than its owner.
    All(Vec<Sees>),
}

/// What every document has. Nobody can call a field like this, and it says nothing about what is in the fields.
const KNOWN: [&str; 14] = [
    "_id",
    "_index",
    "_source",
    "_routing",
    "_ignored",
    "_seq_no",
    "_primary_term",
    "_version",
    "_type",
    "_doc_count",
    "_field_names",
    "_nested_path",
    "_size",
    "_tier",
];

/// Whether a pattern can mean something below a path.
fn reaches_below(pattern: &str, path: &str) -> bool {
    let mut l = path.bytes().chain([b'.']);
    for c in pattern.bytes() {
        match l.next() {
            _ if c == b'*' => return true,
            Some(x) if x == c => {}
            Some(_) => return false,
            None => return true,
        }
    }
    // It ends where the names below begin.
    false
}

impl Sees {
    /// Reads `field_security` of a role. `None` if it leaves nothing out.
    pub fn of_role(v: &Value) -> Result<Option<Sees>, EsError> {
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let o = match v {
            Value::Null => return Ok(None),
            Value::Object(o) => o,
            _ => return Err(EsError::parsing("[field_security] must be an object")),
        };
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "grant" | "except")) {
            return Err(bad(format!("[field_security] does not support [{k}]")));
        }
        let names = |k: &str| crate::security::rights::texts(&v[k], &format!("field_security.{k}"));
        let (grant, except) = (names("grant")?, names("except")?);
        for n in grant.iter().chain(&except) {
            if n.is_empty() || n.starts_with('/') || n.contains(['?', '\\']) {
                return Err(bad(format!("[{n}]: only [*] is supported in names of fields")));
            }
        }
        // Without `grant` it is about all fields. An empty one allows none.
        let grant = if v["grant"].is_null() { vec!["*".to_string()] } else { grant };
        // Whoever writes that means something else than what would happen.
        if let Some(e) = except.iter().find(|e| !grant.iter().any(|g| glob(g, e))) {
            return Err(bad(format!(
                "Exceptions for field permissions must be a subset of the granted fields but [{e}] is not a \
                 subset of [{}]",
                grant.join(", ")
            )));
        }
        let all = except.is_empty() && grant.iter().any(|g| g == "*");
        Ok((!all).then_some(Sees::Named { grant, except }))
    }

    /// Reads what `to_json` wrote.
    pub fn from_json(v: &Value) -> Option<Sees> {
        let names = |k: &str| -> Option<Vec<String>> {
            v[k].as_array()?.iter().map(|n| n.as_str().map(str::to_string)).collect()
        };
        let each = |l: &Value| l.as_array()?.iter().map(Sees::from_json).collect::<Option<Vec<_>>>();
        match v.as_object()?.keys().next()?.as_str() {
            "any" => each(&v["any"]).map(Sees::Any),
            "all" => each(&v["all"]).map(Sees::All),
            _ => Some(Sees::Named { grant: names("grant")?, except: names("except")? }),
        }
    }

    pub fn to_json(&self) -> Value {
        let each = |l: &[Sees]| l.iter().map(Sees::to_json).collect::<Value>();
        match self {
            Sees::Named { grant, except } => json!({"grant": grant, "except": except}),
            Sees::Any(l) => json!({"any": each(l)}),
            Sees::All(l) => json!({"all": each(l)}),
        }
    }

    /// Whether a field is among the exceptions, or below one.
    pub fn denies(&self, path: &str) -> bool {
        match self {
            Sees::Named { except, .. } => {
                except.iter().any(|e| glob(e, path) || parents(path).any(|p| glob(e, p)))
            }
            Sees::Any(l) => l.iter().all(|s| s.denies(path)),
            Sees::All(l) => l.iter().any(|s| s.denies(path)),
        }
    }

    pub fn sees(&self, path: &str) -> bool {
        match self {
            _ if KNOWN.contains(&path) => true,
            Sees::Named { grant, .. } => grant.iter().any(|g| glob(g, path)) && !self.denies(path),
            Sees::Any(l) => l.iter().any(|s| s.sees(path)),
            Sees::All(l) => l.iter().all(|s| s.sees(path)),
        }
    }

    /// Whether everything in a field is seen, whatever names there are in it.
    pub fn sees_whole(&self, path: &str) -> bool {
        match self {
            Sees::Named { except, .. } => self.sees(path) && !except.iter().any(|e| reaches_below(e, path)),
            Sees::Any(l) => l.iter().any(|s| s.sees_whole(path)),
            Sees::All(l) => l.iter().all(|s| s.sees_whole(path)),
        }
    }

    /// Whether something in an object may be seen, if it is there.
    fn sees_below(&self, path: &str) -> bool {
        match self {
            Sees::Named { grant, .. } => grant.iter().any(|g| reaches_below(g, path)) && !self.denies(path),
            Sees::Any(l) => l.iter().any(|s| s.sees_below(path)),
            Sees::All(l) => l.iter().all(|s| s.sees_below(path)),
        }
    }
}

impl Sees {
    /// The same without what is not seen. `is_field` says whether a path is a field and not just an object: whoever sees
    /// one sees what is in it, even if no role names that. An object stays if something in there could be seen, so that
    /// the others in a list keep their places.
    fn part(&self, v: Value, path: &str, is_field: &dyn Fn(&str) -> bool, within: bool) -> Option<Value> {
        let within = within && !self.denies(path) || self.sees(path) && is_field(path);
        match v {
            Value::Object(o) => (within || self.sees(path) || self.sees_below(path))
                .then(|| Value::Object(self.members(o, path, is_field, within))),
            Value::Array(l) if !l.is_empty() => {
                let l: Vec<_> = l.into_iter().filter_map(|v| self.part(v, path, is_field, within)).collect();
                (!l.is_empty()).then_some(Value::Array(l))
            }
            v => (within || self.sees(path)).then_some(v),
        }
    }

    fn members(
        &self,
        o: Map<String, Value>,
        path: &str,
        is_field: &dyn Fn(&str) -> bool,
        within: bool,
    ) -> Map<String, Value> {
        let one = |(k, v): (String, Value)| {
            let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
            Some((k, self.part(v, &p, is_field, within)?))
        };
        o.into_iter().filter_map(one).collect()
    }

    /// The source of a document without what is not seen. Nothing is shown of what cannot be read.
    pub fn source(&self, text: &str, is_field: &dyn Fn(&str) -> bool) -> String {
        match serde_json::from_str(text) {
            // It is not kept.
            _ if text.is_empty() => String::new(),
            Ok(Value::Object(o)) => Value::Object(self.members(o, "", is_field, false)).to_string(),
            _ => "{}".into(),
        }
    }
}

/// Somebody sees a field if one of these does.
pub fn any(l: Vec<Option<Arc<Sees>>>) -> Option<Arc<Sees>> {
    let mut l = l.into_iter().collect::<Option<Vec<_>>>()?;
    l.dedup();
    match l.len() {
        1 => l.pop(),
        _ => Some(Arc::new(Sees::Any(l.iter().map(|s| (**s).clone()).collect()))),
    }
}

/// Somebody sees a field if both do.
pub fn both(a: Option<Arc<Sees>>, b: Option<Arc<Sees>>) -> Option<Arc<Sees>> {
    match (a, b) {
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(a), Some(b)) => Some(Arc::new(Sees::All(vec![(*a).clone(), (*b).clone()]))),
        (a, b) => a.or(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(v: Value) -> Sees {
        Sees::of_role(&v).unwrap().unwrap()
    }

    #[test]
    fn names() {
        let s = role(json!({"grant": ["a", "b.*", "c*"], "except": ["b.x", "c.d.*"]}));
        for (n, yes) in [
            ("a", true),
            ("a.b", false),
            ("ab", false),
            ("b", false),
            ("b.a", true),
            ("b.a.c", true),
            ("b.x", false),
            ("b.x.y", false),
            ("b.xy", true),
            ("c", true),
            ("c.d", true),
            ("c.d.e", false),
            ("d", false),
            ("_id", true),
            ("_ignored", true),
            ("_x", false),
        ] {
            assert_eq!(s.sees(n), yes, "{n}");
        }
        // Only what may have a hidden name in it is not seen as a whole.
        for (n, whole) in
            [("a", true), ("b.a", true), ("b.x", false), ("c", false), ("c.d", false), ("ce", true)]
        {
            assert_eq!(s.sees_whole(n), whole, "{n}");
        }
        assert!(!role(json!({"except": ["*.x"]})).sees_whole("a"));
        assert!(!role(json!({"grant": []})).sees("a"));
    }

    #[test]
    fn what_a_role_may_say() {
        for v in [Value::Null, json!({}), json!({"grant": ["*"]}), json!({"grant": "*", "except": []})] {
            assert_eq!(Sees::of_role(&v).unwrap(), None, "{v}");
        }
        for v in [
            json!([]),
            json!({"grants": ["a"]}),
            json!({"grant": ["a"], "except": ["b"]}),
            json!({"grant": ["a.*"], "except": ["a"]}),
            json!({"grant": ["/a.*/"]}),
            json!({"grant": ["a?"]}),
            json!({"grant": [""]}),
            json!({"grant": [1]}),
            json!({"grant": {"a": 1}}),
        ] {
            assert!(Sees::of_role(&v).is_err(), "{v}");
        }
    }

    #[test]
    fn together() {
        let one = |v| Some(Arc::new(role(v)));
        let (a, b) = (one(json!({"grant": ["a", "b"]})), one(json!({"grant": ["b", "c"]})));
        let or = any(vec![a.clone(), b.clone()]).unwrap();
        let and = both(a.clone(), b.clone()).unwrap();
        for (n, o, x) in [("a", true, false), ("b", true, true), ("c", true, false), ("d", false, false)] {
            assert_eq!((or.sees(n), and.sees(n)), (o, x), "{n}");
        }
        assert_eq!(any(vec![a.clone(), None]), None);
        assert_eq!(any(vec![a.clone(), a.clone()]), a);
        assert_eq!(both(a.clone(), None), a);
        assert_eq!(both(None, None), None);
        for s in [&or, &and, a.as_ref().unwrap()] {
            assert_eq!(Sees::from_json(&s.to_json()).as_ref(), Some(&**s));
        }
        assert_eq!(Sees::from_json(&json!({"grant": [1], "except": []})), None);
        assert_eq!(Sees::from_json(&json!({"any": [{}]})), None);
    }

    #[test]
    fn documents() {
        let is_field = |p: &str| matches!(p, "loc" | "s.loc" | "labels" | "a" | "t" | "u");
        let s = role(json!({"grant": ["*"], "except": ["x", "o.x", "labels.x", "l.x", "s.*", "a.x"]}));
        let of =
            |s: &Sees, v: Value| serde_json::from_str::<Value>(&s.source(&v.to_string(), &is_field)).unwrap();
        assert_eq!(
            of(
                &s,
                json!({
                    "a": [1, {"x": 1, "b": 1}], "x": 2, "o": {"x": 3, "y": 4}, "o.x": 5, "o.x.z": 6,
                    "labels": {"x": 7, "y": 8, "z": {"x": 9}}, "l": [{"x": 9}, {"x": 10, "y": 11}, 12, null],
                    "s": {"a": 13, "loc": {"lat": 1, "lon": 2}}, "loc": {"lat": 3, "lon": 4}, "e": {}, "f": []
                })
            ),
            json!({
                "a": [1, {"b": 1}], "o": {"y": 4}, "labels": {"y": 8, "z": {"x": 9}}, "l": [{}, {"y": 11}, 12, null],
                "s": {}, "loc": {"lat": 3, "lon": 4}, "e": {}, "f": []
            })
        );
        // What is in a field belongs to it, what is in an object does not.
        let s = role(json!({"grant": ["loc", "o", "t", "u.v"], "except": ["loc"]}));
        assert_eq!(
            of(&s, json!({"loc": {"lat": 1}, "o": {"x": 1}, "t": {"a": {"b": 1}}, "u": {"v": 1, "w": 2}})),
            json!({"o": {}, "t": {"a": {"b": 1}}, "u": {"v": 1}})
        );
        // Names of objects are only there if something in them could be.
        let s = role(json!({"grant": ["o.x", "p*.x"]}));
        assert_eq!(
            of(
                &s,
                json!({"o": {"y": 1}, "p": [{"y": 1}, {"x": {"z": 1}}, 5], "q": {"x": 1}, "ox": {"x": 1}})
            ),
            json!({"o": {}, "p": [{}, {"x": {}}]})
        );
        assert_eq!(s.source("", &is_field), "");
        assert_eq!(s.source("{\"x\":", &is_field), "{}");
        assert_eq!(s.source("[1]", &is_field), "{}");
    }
}
