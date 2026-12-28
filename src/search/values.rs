//! The values of the source under the names of the fields that they went to.

use serde_json::{json, Map, Value};

use crate::dates::{self, Zone};
use crate::error::EsError;
use crate::formats::Format;
use crate::mapping::{FieldType, Mapping, Seen, Span};
use crate::shape::Shape;
use crate::storage::glob;
use crate::weights::Weights;

/// A field to show, or a pattern for several.
pub struct Wanted {
    pub name: String,
    pub format: Option<Format>,
    pub unmapped: bool,
    pub from: Whence,
}

/// Where the values of a field to show are.
#[derive(Clone, Copy, PartialEq)]
pub enum Whence {
    Source,
    /// `docvalue_fields`.
    Column,
    /// `stored_fields`: the source again, but only for the fields that ask for it.
    Stored,
}

/// The name under which `fields_at` puts what is not in the index.
pub const IGNORED_VALUES: &str = "\u{1}ignored";

/// A shape as GeoJSON, or as WKT if that is asked for.
fn drawn(w: &Wanted, s: &Shape) -> Value {
    match w.format.as_ref().is_some_and(|f| f.pattern == "wkt") {
        true => json!(s.wkt()),
        false => s.json(),
    }
}

/// Joins the values that are in an object of the `nested` field `path`. The others, which were copied out of it,
/// stay as they are.
fn in_object(path: &str, l: Vec<(String, Value)>) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut object = Map::new();
    for (p, v) in l {
        match p.strip_prefix(path).and_then(|p| p.strip_prefix('.')) {
            Some(p) => object.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().push(v),
            None => out.push((p, v)),
        }
    }
    if !object.is_empty() {
        out.push((path.to_string(), Value::Object(object)));
    }
    out
}

/// What a document has for some fields. `v` is the document, or an object of it at `path`.
pub fn fields_at(m: &Mapping, v: &Value, path: &str, wanted: &[&Wanted], out: &mut Map<String, Value>) {
    let mut found: Vec<(String, Value)> = Vec::new();
    collect(m, v, path, wanted, &mut found);
    // What is an object of a `nested` field itself is shown in the ones around it.
    for around in m.nested_around(path).iter().rev() {
        found = in_object(around, found);
    }
    for (p, v) in found {
        // What is ignored has a place of its own.
        let (to, p) = match p.strip_prefix(IGNORED_VALUES) {
            Some(p) => {
                let o = out.entry(IGNORED_VALUES).or_insert_with(|| json!({}));
                (o.as_object_mut().unwrap(), p.to_string())
            }
            None => (&mut *out, p),
        };
        to.entry(p).or_insert_with(|| json!([])).as_array_mut().unwrap().push(v);
    }
}

/// The values of the fields that are stored for themselves.
pub fn stored(m: &Mapping, v: &Value, wanted: &[&Wanted], out: &mut Map<String, Value>) {
    let mut all = Map::new();
    fields_at(m, v, "", wanted, &mut all);
    for (name, l) in all.into_iter().filter(|(name, _)| m.is_stored(name)) {
        let to = out.entry(name).or_insert_with(|| json!([]));
        to.as_array_mut().unwrap().extend(l.as_array().cloned().unwrap_or_default());
    }
}

/// The same for the names that a request for one document has.
pub fn stored_by_name(m: &Mapping, v: &Value, names: &[String]) -> Result<Map<String, Value>, EsError> {
    let (names, mut out) = (names.iter().filter(|n| !n.starts_with('_') && !n.contains('*')), Map::new());
    let wanted =
        names.map(|n| Wanted { name: n.clone(), format: None, unmapped: false, from: Whence::Stored });
    let wanted: Vec<Wanted> = wanted.collect();
    if let Some(w) = wanted.iter().find(|w| m.is_object(&w.name)) {
        let m = format!("field [{}] isn't a leaf field", w.name);
        return Err(EsError::bad("illegal_argument_exception", m));
    }
    stored(m, v, &wanted.iter().collect::<Vec<_>>(), &mut out);
    Ok(out)
}

fn collect(m: &Mapping, v: &Value, path: &str, wanted: &[&Wanted], out: &mut Vec<(String, Value)>) {
    let whole = matches!(
        m.fields.get(path),
        Some(
            FieldType::GeoPoint
                | FieldType::GeoShape
                | FieldType::Vector(_)
                | FieldType::Flattened
                | FieldType::Range(_)
                | FieldType::Completion
                | FieldType::Join
                | FieldType::Percolator
                | FieldType::Weights(Weights::Many | Weights::Sparse)
                | FieldType::Disabled
        )
    );
    let date = |w: &Wanted, name: &str, ms| match &w.format {
        Some(Format { date: Ok(f), .. }) => f.write(ms, Zone::UTC),
        _ => m.rules(name).format().write(ms, Zone::UTC),
    };
    match v {
        Value::Object(o) if !whole => {
            if m.is_nested(path) {
                let mut inner = Vec::new();
                for (k, v) in o {
                    collect(m, v, &format!("{path}.{k}"), wanted, &mut inner);
                }
                return out.extend(in_object(path, inner));
            }
            for (k, v) in o {
                let start = if path.is_empty() { 0 } else { path.len() + 1 };
                let p = if start == 0 { k.clone() } else { format!("{path}.{k}") };
                match m.stop(&p, start) {
                    Some(end) => collect(m, &json!({&p[end + 1..]: v}), &p[..end], wanted, out),
                    None if k.trim_end_matches('.').is_empty() => collect(m, v, &p, wanted, out),
                    None => collect(m, v, p.trim_end_matches('.'), wanted, out),
                }
            }
        }
        Value::Array(a)
            if !whole
                || matches!(m.fields.get(path), Some(FieldType::Completion | FieldType::Weights(_)))
                || a.iter().any(|v| v.is_object() || v.is_null()) =>
        {
            a.iter().for_each(|v| collect(m, v, path, wanted, out));
        }
        v => {
            let ty = m.fields.get(path);
            let completes = v.is_object() && ty == Some(&FieldType::Completion);
            let mut names = vec![(path.to_string(), ty)];
            for s in m.copies(path) {
                let ty = m.fields.get(s);
                names.push((s.clone(), ty));
                if matches!(ty, Some(FieldType::Text { keyword: Some(_) })) {
                    names.push((format!("{s}.keyword"), ty));
                }
                names.extend(m.sub_fields(s).map(|s| (s.clone(), m.fields.get(s))));
            }
            if matches!(ty, Some(FieldType::Text { keyword: Some(_) })) {
                names.push((format!("{path}.keyword"), ty));
            }
            names.extend(m.sub_fields(path).map(|s| (s.clone(), m.fields.get(s))));
            names.extend(m.aliases().filter(|(_, to)| *to == path).map(|(a, _)| (a.clone(), ty)));
            for (name, ty) in names {
                // The last one that asks for it says how.
                let known = |w: &Wanted| ty.is_some() || w.unmapped || !w.name.contains('*');
                let w = wanted.iter().rev().find(|w| known(w) && glob(&w.name, &name));
                let Some(w) = w.filter(|_| !v.is_null() || ty.is_some()) else { continue };
                let shown = match ty {
                    Some(FieldType::Constant(_)) => continue,
                    // Only the field itself has the weight and the contexts too.
                    _ if completes && name != path => continue,
                    Some(FieldType::Disabled) if !w.unmapped && m.type_name(&name) != "binary" => continue,
                    Some(FieldType::Range(Span::Date)) if v.is_object() => {
                        let f = m.rules(&name).format();
                        let end = |v: &Value| {
                            m.rules(&name).date(v, false).or_else(|| f.exact_math(v.as_str()?, false))
                        };
                        let ends = v.as_object().into_iter().flatten();
                        ends.map(|(k, v)| {
                            (k.clone(), end(v).map_or(v.clone(), |ms| json!(date(w, &name, ms))))
                        })
                        .collect::<Map<_, _>>()
                        .into()
                    }
                    Some(FieldType::Range(Span::Long | Span::Double)) if v.is_object() && m.modern => {
                        let ends = v.as_object().into_iter().flatten();
                        ends.map(|(k, v)| (k.clone(), m.rules(&name).plain_number(v))).collect()
                    }
                    Some(FieldType::Vector(_)) if v.is_array() => {
                        out.extend(v.as_array().into_iter().flatten().map(|x| (name.clone(), x.clone())));
                        continue;
                    }
                    Some(FieldType::GeoPoint)
                        if v.as_array().is_some_and(|a| !a.first().is_some_and(Value::is_number)) =>
                    {
                        v.as_array().into_iter().flatten().for_each(|v| collect(m, v, path, &[w], out));
                        continue;
                    }
                    Some(FieldType::GeoShape) if v.is_array() => {
                        v.as_array().into_iter().flatten().for_each(|v| collect(m, v, path, &[w], out));
                        continue;
                    }
                    _ => match m.seen(&name, v) {
                        Seen::Nothing if m.modern && w.from == Whence::Source && v == "" => {
                            out.push((format!("{IGNORED_VALUES}{name}"), v.clone()));
                            continue;
                        }
                        Seen::Nothing => continue,
                        Seen::Value(v) => v,
                        Seen::Date(ms) => {
                            let ns = v.as_str().filter(|_| m.rules(&name).nanos && w.format.is_none());
                            let s = date(w, &name, ms);
                            match ns.and_then(dates::below_ms) {
                                Some(more) => json!(s.replacen('Z', &format!("{more}Z"), 1)),
                                None => json!(s),
                            }
                        }
                        Seen::Point((lat, lon)) if w.from == Whence::Stored => {
                            json!(format!("{lat:?}, {lon:?}"))
                        }
                        Seen::Point((lat, lon)) => drawn(w, &Shape::Point([lon, lat, f64::NAN])),
                        Seen::Shape(s) => drawn(w, &s),
                        Seen::Ignored => {
                            if m.modern && w.from == Whence::Source {
                                out.push((format!("{IGNORED_VALUES}{name}"), v.clone()));
                            } else if !m.modern {
                                out.push((name, v.clone()));
                            }
                            continue;
                        }
                    },
                };
                out.push((name, shown));
            }
        }
    }
}
