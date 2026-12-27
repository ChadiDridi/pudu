//! Fields whose words have a weight in each document: `rank_feature`, `rank_features` and `sparse_vector`.

use indexmap::IndexMap;
use serde_json::{Map, Value};

use crate::analysis::pack::{immense, LONGEST};
use crate::asked::java_text;
use crate::error::token;
use crate::fields::{java_double, text};
use crate::score::feature::{packed, ONLY};

/// Which of these types it is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Weights {
    /// A single number.
    One,
    /// The names of some features and their weights.
    Many,
    /// The same, where the greatest one counts of those with the same name.
    Sparse,
}

/// The features of a field in a document, with their weights as they are kept.
pub type Features = IndexMap<String, u32>;

impl Weights {
    pub fn es_name(self) -> &'static str {
        match self {
            Weights::One => "rank_feature",
            Weights::Many => "rank_features",
            Weights::Sparse => "sparse_vector",
        }
    }

    /// Adds what a document has in a field. If this fails, the document is refused.
    pub fn read(self, path: &str, v: &Value, positive: bool, out: &mut Features) -> Result<(), String> {
        if self == Weights::One {
            let one = kept(number(v)?, positive, path, "_feature")?;
            return match out.insert(ONLY.into(), one) {
                None => Ok(()),
                Some(_) => Err(format!(
                    "[rank_feature] fields do not support indexing multiple values for the same field [{path}] in the \
                     same document"
                )),
            };
        }
        match v {
            Value::Array(l) => l.iter().try_for_each(|v| self.read(path, v, positive, out)),
            Value::Object(o) => o.iter().try_for_each(|(k, v)| self.add(path, (k, v), positive, out)),
            v => Err(format!(
                "[{}] fields must be json objects, expected a START_OBJECT but got: {}",
                self.es_name(),
                token(v)
            )),
        }
    }

    fn add(
        self,
        path: &str,
        (name, v): (&str, &Value),
        positive: bool,
        out: &mut Features,
    ) -> Result<(), String> {
        let ty = self.es_name();
        if self == Weights::Many && name.contains('.') {
            return Err(format!("[{ty}] fields do not support dots in feature names but found [{name}]"));
        }
        let weight = match v {
            Value::Null => return Ok(()),
            Value::Number(_) | Value::String(_) => kept(number(v)?, positive, name, path)?,
            v => {
                return Err(format!(
                    "[{ty}] fields take hashes that map a feature to a strictly positive float, but got unexpected \
                     token {}",
                    if v.is_boolean() { "VALUE_BOOLEAN" } else { token(v) }
                ))
            }
        };
        if name.len() > LONGEST {
            return Err(immense(path, name));
        }
        match out.get_mut(name) {
            None => {
                out.insert(name.to_string(), weight);
            }
            Some(_) if self == Weights::Many => {
                return Err(format!(
                    "[{ty}] fields do not support indexing multiple values for the same rank feature [{path}.{name}] \
                     in the same document"
                ))
            }
            Some(w) => *w = weight.max(*w),
        }
        Ok(())
    }
}

/// A number, also in a text.
fn number(v: &Value) -> Result<f32, String> {
    let s = match v {
        Value::Number(_) => text(v),
        Value::String(s) if s.is_empty() => return Err("empty String".into()),
        Value::String(s) => s.clone(),
        v => {
            return Err(format!(
                "Current token ({}) not numeric, can not use numeric value accessors",
                match v {
                    Value::Bool(true) => "VALUE_TRUE",
                    Value::Bool(false) => "VALUE_FALSE",
                    v => token(v),
                }
            ))
        }
    };
    java_double(&s).map(|f| f as f32).ok_or_else(|| format!("For input string: \"{s}\""))
}

const LEAST: &str = "which is less than the minimum positive normal float: 1.17549435E-38";

/// How a number is written that has the digits of single precision.
fn shown(f: f32) -> String {
    java_text(f.to_string().parse().unwrap_or(f64::from(f)))
}

/// What is kept of a weight. Less of it counts more if it is not `positive`.
fn kept(w: f32, positive: bool, name: &str, field: &str) -> Result<u32, String> {
    let w = if positive { w } else { 1.0 / w };
    if !w.is_finite() {
        return Err(format!(
            "featureValue must be finite, got: {} for feature {name} on field {field}",
            shown(w)
        ));
    }
    if w < f32::MIN_POSITIVE {
        return Err(format!(
            "featureValue must be a positive normal float, got: {} for feature {name} on field {field} {LEAST}",
            shown(w)
        ));
    }
    Ok(packed(w))
}

/// What stands for `null` in a field, or why it cannot.
pub fn null_value(v: &Value) -> Result<f32, String> {
    let w = number(v)?;
    if w.is_finite() && w >= f32::MIN_POSITIVE {
        return Ok(w);
    }
    Err(format!(
        "[null_value] must be a positive normal float for field of type [rank_feature], got {} {LEAST}",
        shown(w)
    ))
}

/// The number that a document has in a field with a single one, to be shown.
pub fn seen(v: &Value) -> Option<f64> {
    number(v).ok().filter(|w| w.is_finite()).map(|w| crate::fields::short(w.into()))
}

/// The words of a query and how much each counts.
pub fn asked(o: &Map<String, Value>) -> Result<Vec<(String, f32)>, String> {
    o.iter()
        .map(|(k, v)| match v {
            Value::Number(n) => Ok((k.clone(), n.as_f64().unwrap_or(f64::MAX) as f32)),
            v => Err(format!("weight must be a number, was [{}]", crate::mustache::java(v))),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::score::feature::unpacked;
    use serde_json::json;

    fn read(w: Weights, v: Value, positive: bool) -> Result<Vec<(String, f32)>, String> {
        let mut out = Features::new();
        w.read("s", &v, positive, &mut out)?;
        Ok(out.into_iter().map(|(k, w)| (k, unpacked(w))).collect())
    }

    #[test]
    fn weights_of_documents() {
        let l = |l: &[(&str, f32)]| Ok(l.iter().map(|(k, w)| (k.to_string(), *w)).collect::<Vec<_>>());
        assert_eq!(read(Weights::One, json!("12.5"), true), l(&[(".", 12.5)]));
        assert_eq!(read(Weights::One, json!(4), false), l(&[(".", 0.25)]));
        assert_eq!(
            read(Weights::Many, json!([{"a": 1, "b": null}, [{"c": 2}]]), true),
            l(&[("a", 1.0), ("c", 2.0)])
        );
        assert_eq!(
            read(Weights::Sparse, json!([{"a.b": 1, "": 3}, {"a.b": 2}]), true),
            l(&[("a.b", 2.0), ("", 3.0)])
        );
        for (w, v) in [
            (Weights::One, json!(0)),
            (Weights::One, json!(-1)),
            (Weights::One, json!(1e40)),
            (Weights::One, json!(1e-40)),
            (Weights::One, json!(true)),
            (Weights::One, json!("x")),
            (Weights::Many, json!(null)),
            (Weights::Many, json!(5)),
            (Weights::Many, json!({"a.b": 1})),
            (Weights::Many, json!([{"a": 1}, {"a": 2}])),
            (Weights::Many, json!({"a": {"b": 1}})),
            (Weights::Sparse, json!({"a": [1]})),
            (Weights::Sparse, json!("x")),
        ] {
            assert!(read(w, v.clone(), true).is_err(), "{w:?} {v}");
        }
        assert_eq!(
            read(Weights::One, json!(1e-40), true).unwrap_err(),
            "featureValue must be a positive normal float, got: 1.0E-40 for feature s on field _feature which is less \
             than the minimum positive normal float: 1.17549435E-38"
        );
    }
}
