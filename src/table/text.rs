//! Takes texts apart: DISSECT and GROK.

use std::sync::OnceLock;

use super::val::{Ty, Val};
use crate::grok::Grok;

/// `%{a} %{b->} %{+a}`
pub struct Dissect {
    before: String,
    /// The number of the name, if it is wanted; its place if there are several of them; what comes
    /// after it, and whether that can be there several times.
    parts: Vec<(Option<usize>, usize, String, bool)>,
    names: Vec<String>,
    between: String,
}

impl Dissect {
    pub fn new(p: &str, between: &str) -> Result<Dissect, String> {
        let mut it = p.split("%{");
        let mut d = Dissect {
            before: it.next().unwrap_or("").into(),
            parts: vec![],
            names: vec![],
            between: between.into(),
        };
        for s in it {
            let (key, after) = s.split_once('}').ok_or("a key does not end")?;
            let (key, pad) = key.strip_suffix("->").map_or((key, false), |k| (k, true));
            if key.starts_with(['*', '&']) {
                return Err("reference keys are not supported".into());
            }
            let append = key.starts_with('+');
            let key = key.trim_start_matches('+');
            let (key, order) = key.split_once('/').unwrap_or((key, ""));
            let order =
                if order.is_empty() { usize::MAX } else { order.parse().map_err(|_| "a bad order")? };
            let n = if key.is_empty() || key.starts_with('?') {
                None
            } else {
                match d.names.iter().position(|n| n == key) {
                    Some(_) if !append => return Err(format!("the key [{key}] is there twice")),
                    Some(n) => Some(n),
                    None => {
                        d.names.push(key.into());
                        Some(d.names.len() - 1)
                    }
                }
            };
            d.parts.push((n, order, after.into(), pad));
        }
        if d.names.is_empty() {
            return Err("it has no keys".into());
        }
        Ok(d)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.names.iter().map(String::as_str)
    }

    /// The values of the names in their order, or nothing if the text looks different.
    pub fn run(&self, s: &str) -> Option<Vec<Val>> {
        let mut s = s.strip_prefix(self.before.as_str())?;
        let mut found: Vec<Vec<(usize, &str)>> = vec![vec![]; self.names.len()];
        let last = self.parts.len() - 1;
        for (i, (n, order, after, pad)) in self.parts.iter().enumerate() {
            let v = if after.is_empty() && i == last {
                std::mem::take(&mut s)
            } else {
                let at = s.find(after.as_str())?;
                let v = &s[..at];
                s = &s[at + after.len()..];
                while *pad && !after.is_empty() && s.starts_with(after.as_str()) {
                    s = &s[after.len()..];
                }
                v
            };
            if let Some(n) = n {
                found[*n].push((*order, v));
            }
        }
        let join = |mut l: Vec<(usize, &str)>| {
            l.sort_by_key(|x| x.0);
            Val::str(l.iter().map(|x| x.1).collect::<Vec<_>>().join(&self.between))
        };
        Some(found.into_iter().map(join).collect())
    }
}

/// The names that a pattern finds, and their types.
pub fn grok_names(p: &str) -> Result<Vec<(String, Ty)>, String> {
    static NAME: OnceLock<regex::Regex> = OnceLock::new();
    let re =
        NAME.get_or_init(|| regex::Regex::new(r"%\{\w+:([^:}]+)(?::(\w+))?\}|\(\?<([A-Za-z_]\w*)>").unwrap());
    grok(p)?;
    let mut out: Vec<(String, Ty)> = Vec::new();
    for c in re.captures_iter(p) {
        let name = c.get(1).or_else(|| c.get(3)).map_or("", |m| m.as_str()).to_string();
        let ty = match c.get(2).map(|m| m.as_str()) {
            None | Some("string") => Ty::Keyword,
            Some("int") => Ty::Int,
            Some("long") => Ty::Long,
            Some("float" | "double") => Ty::Double,
            Some("boolean") => Ty::Bool,
            Some(t) => return Err(format!("unknown type {t}")),
        };
        if !out.iter().any(|o| o.0 == name) {
            out.push((name, ty));
        }
    }
    if out.is_empty() {
        return Err("it finds nothing with a name".into());
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

pub fn grok(p: &str) -> Result<Grok, String> {
    Grok::new(p, &Default::default(), true).map_err(|e| format!("{e:#}"))
}

/// What a pattern found, for the names that are wanted.
pub fn run_grok(g: &Grok, s: &str, names: &[(&str, Ty)]) -> Option<Vec<Val>> {
    let l = g.run(s, false)?;
    let one = |v: &serde_json::Value, ty: Ty| match ty {
        Ty::Int | Ty::Long => v.as_i64().or_else(|| v.as_str()?.parse().ok()).map_or(Val::Null, Val::Int),
        Ty::Double => v.as_f64().or_else(|| v.as_str()?.parse().ok()).map_or(Val::Null, Val::Num),
        Ty::Bool => v.as_bool().or_else(|| v.as_str()?.parse().ok()).map_or(Val::Null, Val::Bool),
        _ => v.as_str().map_or_else(|| Val::str(v.to_string()), Val::str),
    };
    Some(
        names
            .iter()
            .map(|(n, ty)| Val::many(l.iter().filter(|x| x.0 == *n).map(|x| one(&x.1, *ty)).collect()))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dissects() {
        let all = |p: &str, s: &str| {
            let d = Dissect::new(p, "-").unwrap();
            let v = d.run(s)?;
            Some(
                d.names()
                    .map(String::from)
                    .zip(v.iter().map(|v| v.as_str().unwrap().to_string()))
                    .collect::<Vec<_>>(),
            )
        };
        let pairs =
            |l: &[(&str, &str)]| Some(l.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect());
        assert_eq!(all("[%{a}] %{b->} %{?c} %{+a/1}", "[x] y   z w"), pairs(&[("a", "w-x"), ("b", "y")]));
        assert_eq!(all("%{a}:%{b}", "no colon"), None);
        assert!(Dissect::new("none", "").is_err());
    }
}
