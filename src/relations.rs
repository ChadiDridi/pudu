//! The field type `join`: documents of one index that are the children of others.
//!
//! Such a field says of which kind a document is, and who its parent is. In the index there is a column with
//! the kind, called like the field, and one for each kind that has children, called `field#kind`. In that is
//! the id of the parent for the children, and for the parents their own. Whoever has the same value there
//! belongs together.

use std::fmt;

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

use crate::error::{token, EsError};
use crate::fields::text;

/// Which kinds of documents there are, and which are the children of which.
#[derive(Clone, Debug, PartialEq)]
pub struct Relations {
    pub field: String,
    list: Vec<(String, Vec<String>)>,
}

/// What a document says about itself.
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    name: String,
    parent: Option<String>,
}

impl fmt::Display for Relations {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let one =
            |(p, c): &(String, Vec<String>)| format!("Relations[parent={p}, children=[{}]]", c.join(", "));
        write!(f, "[{}]", self.list.iter().map(one).collect::<Vec<_>>().join(", "))
    }
}

/// Writes the definition of such a field as Elasticsearch shows it.
pub fn tidy(def: &mut Map<String, Value>) {
    // Elasticsearch takes it, and shows it to nobody.
    def.shift_remove("meta");
    def.entry("eager_global_ordinals").or_insert(json!(true));
    let was = def.shift_remove("relations");
    let mut out = Map::new();
    for (parent, l) in was.as_ref().and_then(Value::as_object).into_iter().flatten() {
        let l = children(l);
        out.insert(parent.clone(), if let [one] = &l[..] { json!(one) } else { json!(l) });
    }
    def.insert("relations".into(), Value::Object(out));
}

fn children(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice).iter().map(text) {
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

impl Relations {
    pub fn read(field: &str, def: &Map<String, Value>) -> Result<Relations> {
        if field.contains('.') {
            bail!("join field [{field}] cannot be added inside an object or in a multi-field");
        }
        let list = match def.get("relations") {
            None => vec![],
            Some(Value::Object(o)) => o.iter().map(|(p, c)| (p.clone(), children(c))).collect(),
            Some(v) => {
                let what = match v {
                    Value::Array(_) => "java.util.ArrayList",
                    Value::Bool(_) => "java.lang.Boolean",
                    Value::Number(n) if n.is_f64() => "java.lang.Double",
                    Value::Number(_) => "java.lang.Integer",
                    _ => "java.lang.String",
                };
                bail!("relations should be a map but was of type: class {what}")
            }
        };
        let r = Relations { field: field.to_string(), list };
        let mut seen = std::collections::HashSet::new();
        if let Some(c) = r.children().find(|c| !seen.insert(*c)) {
            bail!("[{c}] cannot have multiple parents");
        }
        Ok(r)
    }

    fn children(&self) -> impl Iterator<Item = &String> {
        self.list.iter().flat_map(|l| &l.1)
    }

    pub fn is_parent(&self, name: &str) -> bool {
        self.list.iter().any(|l| l.0 == name && !l.1.is_empty())
    }

    /// The kind of the parents of a kind.
    pub fn parent_of(&self, child: &str) -> Option<&str> {
        self.list.iter().find(|l| l.1.iter().any(|c| c == child)).map(|l| l.0.as_str())
    }

    /// The kinds of the children of a kind.
    pub fn children_of(&self, parent: &str) -> &[String] {
        self.list.iter().find(|l| l.0 == parent).map_or(&[], |l| &l.1)
    }

    /// The column with the ids of parents of a kind.
    pub fn column(&self, parent: &str) -> String {
        format!("{}#{parent}", self.field)
    }

    /// Whether a name is that of a column with ids.
    pub fn is_column(&self, name: &str) -> bool {
        let kind = name.strip_prefix(&*self.field).and_then(|r| r.strip_prefix('#'));
        kind.is_some_and(|k| self.is_parent(k))
    }

    /// The columns with ids.
    pub fn columns(&self) -> impl Iterator<Item = String> + '_ {
        self.list.iter().map(|l| self.column(&l.0))
    }

    /// Fails if documents that are there would mean something else with the new ones.
    pub fn change(&self, new: &Relations) -> Result<()> {
        let mut l = Vec::new();
        for (p, _) in self.list.iter().filter(|(p, _)| self.is_parent(p) && !new.is_parent(p)) {
            l.push(format!("Cannot remove parent [{p}]"));
        }
        for c in self.children() {
            match (self.parent_of(c), new.parent_of(c)) {
                (_, None) => l.push(format!("Cannot remove child [{c}]")),
                (a, b) if a != b => l.push(format!("Cannot change parent of [{c}]")),
                _ => {}
            }
        }
        for (p, c) in &new.list {
            if new.is_parent(p) && !self.is_parent(p) && self.parent_of(p).is_some() {
                l.push(format!("Cannot create parent [{p}] from an existing child"));
            }
            let roots = c.iter().filter(|c| self.is_parent(c) && self.parent_of(c).is_none());
            l.extend(roots.map(|c| format!("Cannot create child [{c}] from an existing root")));
        }
        if l.is_empty() {
            return Ok(());
        }
        let m: String = l.iter().map(|m| format!("\n\tConflict in parameter [relations]: {m}")).collect();
        bail!(
            "Mapper for [{}] conflicts with existing mapper:{m}\n\tCannot update parameter [relations] from [{self}] to \
             [{new}]",
            self.field
        )
    }

    /// Reads what a document has in the field. Lists can be anywhere and mean nothing, as in Elasticsearch.
    pub fn link(&self, v: &Value, out: &mut Vec<Link>) -> Result<(), String> {
        let f = &self.field;
        let (mut name, mut parent) = (None, None);
        match v {
            Value::Array(l) => return l.iter().try_for_each(|v| self.link(v, out)),
            Value::String(s) => name = Some(s.clone()),
            Value::Object(o) => {
                for (k, v) in o {
                    for v in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice) {
                        let no = |k: &str| Err(format!("unknown field name [{k}] in join field [{f}]"));
                        match (k.as_str(), v) {
                            (_, Value::Object(o)) => return no(o.keys().next().map_or("", String::as_str)),
                            ("name", Value::String(s)) => name = Some(s.clone()),
                            ("parent", Value::String(_) | Value::Number(_)) => parent = Some(text(v)),
                            (k, Value::String(_) | Value::Number(_)) => return no(k),
                            _ => {}
                        }
                    }
                }
            }
            v => return Err(format!("[{f}] expected START_OBJECT or VALUE_STRING but was: {}", token(v))),
        }
        let name = name.ok_or_else(|| format!("null join name in field [{f}]"))?;
        if self.parent_of(&name).is_none() {
            if !self.is_parent(&name) {
                return Err(format!("unknown join name [{name}] for field [{f}]"));
            }
            parent = None;
        } else if parent.is_none() {
            return Err(format!("[parent] is missing for join field [{f}]"));
        }
        out.push(Link { name, parent });
        Ok(())
    }

    /// The columns of a document and what is in them.
    pub fn values(
        &self,
        links: &[Link],
        id: &str,
        routing: Option<&str>,
    ) -> Result<Vec<(String, String)>, EsError> {
        let mut out: Vec<(String, String)> = Vec::new();
        for l in links {
            let mut add = |column: String, v: &str| {
                if out.iter().any(|o| o.0 == column) {
                    let m = format!(
                        "DocValuesField \"{column}\" appears more than once in this document (only one value is allowed \
                         per field)"
                    );
                    return Err(EsError::bad("illegal_argument_exception", m));
                }
                out.push((column, v.to_string()));
                Ok(())
            };
            if let (Some(kind), Some(parent)) = (self.parent_of(&l.name), &l.parent) {
                // Without it nobody knows in which part of the index the parent is.
                if routing.is_none() {
                    let m = format!("failed to parse: [routing] is missing for join field [{}]", self.field);
                    return Err(EsError::bad("document_parsing_exception", m));
                }
                add(self.column(kind), parent)?;
            }
            if self.is_parent(&l.name) {
                add(self.column(&l.name), id)?;
            }
            add(self.field.clone(), &l.name)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(v: Value) -> Result<Relations> {
        Relations::read("j", json!({"relations": v}).as_object().unwrap())
    }

    #[test]
    fn what_a_definition_says() {
        let r = of(json!({"question": ["answer", "comment"], "answer": "vote"})).unwrap();
        assert_eq!((r.parent_of("vote"), r.parent_of("question")), (Some("answer"), None));
        assert!(r.is_parent("answer") && !r.is_parent("vote"));
        assert!(r.is_column("j#answer") && !r.is_column("j#vote") && !r.is_column("j") && !r.is_column("j#"));
        assert_eq!(
            of(json!({"x": "y", "z": ["y"]})).unwrap_err().to_string(),
            "[y] cannot have multiple parents"
        );
        assert!(of(json!("x")).is_err() && of(json!(["x"])).is_err());
        assert!(Relations::read("o.j", &Map::new()).is_err());
        let mut d = json!({"type": "join", "relations": {"x": ["y", "y"], "a": ["b", "c"], "n": 5}});
        tidy(d.as_object_mut().unwrap());
        assert_eq!(
            d,
            json!({"type": "join", "eager_global_ordinals": true, "relations": {"x": "y", "a": ["b", "c"], "n": "5"}})
        );
    }

    #[test]
    fn what_may_change() {
        let r = of(json!({"q": "r", "x": ["y", "z"]})).unwrap();
        let to = |v| r.change(&of(v).unwrap()).map_err(|e| e.to_string());
        assert!(to(json!({"x": ["z", "y", "w"], "q": "r", "n": "m"})).is_ok());
        let m = to(json!({"x": ["z"]})).unwrap_err();
        assert!(m.contains("[relations]: Cannot remove parent [q]\n\tConflict in parameter [relations]: Cannot remove child [r]"), "{m}");
        assert!(m.ends_with(
            "from [[Relations[parent=q, children=[r]], Relations[parent=x, children=[y, z]]]] to [[Relations[parent=x, children=[z]]]]"
        ));
        let m = to(json!({"q": "r", "x": ["y", "z"], "z": "w"})).unwrap_err();
        assert!(m.contains("Cannot create parent [z] from an existing child"));
        let m = to(json!({"q": "r", "x": ["y", "z"], "n": "x"})).unwrap_err();
        assert!(m.contains("Cannot create child [x] from an existing root"));
        assert!(to(json!({"q": ["r", "z"], "x": "y"})).unwrap_err().contains("Cannot change parent of [z]"));
    }

    #[test]
    fn what_documents_say() {
        let r = of(json!({"question": ["answer", "comment"], "answer": "vote"})).unwrap();
        let link = |v: Value| {
            let mut l = vec![];
            r.link(&v, &mut l).map(|()| l)
        };
        let no = |v| link(v).unwrap_err();
        assert_eq!(no(json!(5)), "[j] expected START_OBJECT or VALUE_STRING but was: VALUE_NUMBER");
        assert_eq!(no(json!(null)), "[j] expected START_OBJECT or VALUE_STRING but was: VALUE_NULL");
        assert_eq!(no(json!({"parent": "1"})), "null join name in field [j]");
        assert_eq!(no(json!("nope")), "unknown join name [nope] for field [j]");
        assert_eq!(no(json!("answer")), "[parent] is missing for join field [j]");
        assert_eq!(no(json!({"name": "answer", "parent": true})), "[parent] is missing for join field [j]");
        assert_eq!(no(json!({"name": "question", "x": 1})), "unknown field name [x] in join field [j]");
        assert_eq!(
            no(json!({"name": "answer", "parent": {"a": 1}})),
            "unknown field name [a] in join field [j]"
        );
        let all = |v, routing| r.values(&link(v).unwrap(), "7", routing);
        let pairs =
            |l: &[(&str, &str)]| l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>();
        let own = pairs(&[("j#question", "7"), ("j", "question")]);
        assert_eq!(all(json!("question"), None).unwrap(), own);
        assert_eq!(all(json!(["question"]), None).unwrap(), own);
        assert_eq!(all(json!([]), None).unwrap(), vec![]);
        // A parent means nothing for those that have none.
        assert_eq!(all(json!({"name": "question", "parent": "1"}), None).unwrap(), own);
        let answer = json!({"name": "answer", "parent": 1});
        let e = all(answer.clone(), None).unwrap_err();
        assert_eq!(e.reason, "failed to parse: [routing] is missing for join field [j]");
        let l = pairs(&[("j#question", "1"), ("j#answer", "7"), ("j", "answer")]);
        assert_eq!(all(answer.clone(), Some("1")).unwrap(), l);
        let l = pairs(&[("j#answer", ""), ("j", "vote")]);
        assert_eq!(all(json!({"name": "vote", "parent": ""}), Some("1")).unwrap(), l);
        assert!(all(json!(["question", answer]), Some("1")).is_err());
    }
}
