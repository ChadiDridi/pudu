//! Scripts and templates that are stored under a name, and trying a script out.

use super::*;
use crate::error::token;
use crate::mustache::{Escape, Template};
use crate::script::{self, event};

const STORED: &str = "script";
const LANGS: [&str; 3] = ["painless", "expression", "mustache"];
/// What the options of a template say if it was given as JSON and not as text.
pub(super) const JSON_TYPE: &str = "application/json;charset=utf-8";

/// Where scripts can be used, by the names that Elasticsearch has for that.
const PLACES: [&str; 41] = [
    "aggregation_selector",
    "aggs",
    "aggs_combine",
    "aggs_init",
    "aggs_map",
    "aggs_reduce",
    "analysis",
    "boolean_field",
    "bucket_aggregation",
    "bytesref_sort",
    "composite_field",
    "date_field",
    "double_field",
    "double_values",
    "field",
    "filter",
    "geo_point_field",
    "geometry_field",
    "ingest",
    "ingest_template",
    "interval",
    "ip_field",
    "keyword_field",
    "long_field",
    "moving-function",
    "number_sort",
    "painless_test",
    "processor_conditional",
    "reindex",
    "score",
    "script_heuristic",
    "similarity",
    "similarity_weight",
    "string_sort",
    "template",
    "terms_set",
    "update",
    "update_by_query",
    "watcher_condition",
    "watcher_transform",
    "xpack_template",
];

fn wrong(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

/// A script as it is stored, made of the body of a request.
fn read(b: &Value) -> Result<Value> {
    let Some(o) = b.as_object() else {
        return Err(EsError::parsing(format!("unexpected token [{}], expected [{{]", token(b))).into());
    };
    let s = match o.iter().next() {
        None => return Err(EsError::parsing("unexpected token [END_OBJECT], expected [script]").into()),
        Some((k, _)) if k != "script" => {
            return Err(EsError::parsing(format!("unexpected field [{k}], expected [script]")).into())
        }
        Some((_, Value::Object(s))) => s,
        Some((_, v)) => {
            let m = format!("unexpected token [{}], expected [{{, <source>]", token(v));
            return Err(EsError::parsing(m).into());
        }
    };
    let Some(lang) = s.get("lang").and_then(Value::as_str) else {
        return Err(wrong("must specify lang for stored script"));
    };
    let mut options = Map::new();
    match s.get("options") {
        None | Some(Value::Null) => {}
        Some(Value::Object(o)) => {
            if let Some((k, v)) = o.iter().find(|(k, _)| *k != "content_type") {
                let v = crate::fields::text(v);
                return Err(wrong(format!("illegal compiler options [{{{k}={v}}}] specified")));
            }
            options = o.clone();
        }
        Some(v) => return Err(wrong(format!("options must be an object, not {}", token(v)))),
    }
    let source = match s.get("source") {
        Some(Value::String(s)) => s.clone(),
        Some(v @ Value::Object(_)) => {
            options.insert("content_type".into(), json!(JSON_TYPE));
            v.to_string()
        }
        _ => return Err(wrong("must specify source for stored script")),
    };
    if source.is_empty() && lang != "mustache" {
        return Err(wrong("source cannot be empty"));
    }
    if !LANGS.contains(&lang) {
        return Err(wrong(format!("unable to put stored script with unsupported lang [{lang}]")));
    }
    let mut out = json!({"lang": lang, "source": source});
    if !options.is_empty() {
        out["options"] = options.into();
    }
    Ok(json!({ "script": out }))
}

/// Fails if a script cannot be used in some place.
fn fits(id: &str, s: &Value, place: &str) -> Result<()> {
    let fail = |m: String| wrong(format!("failed to parse/compile stored script [{id}]: {m}"));
    if !PLACES.contains(&place) {
        return Err(fail(format!("Unknown context [{place}]")));
    }
    let (lang, source) = (s["lang"].as_str().unwrap_or(""), s["source"].as_str().unwrap_or(""));
    let template = matches!(place, "template" | "ingest_template" | "xpack_template");
    match lang {
        "mustache" if template => Template::with(source, Escape::None).map(|_| ()).map_err(fail),
        "mustache" => Err(fail(format!("a template cannot be used as [{place}]"))),
        _ => match place {
            "update" | "update_by_query" | "reindex" | "ingest" | "processor_conditional" => {
                let parse = |s: &str| script::painless::parse(s, event::INGEST, &[]);
                script::compile("update", source, parse).map(|_| ()).map_err(fail)
            }
            _ => crate::docs::Program::new(&json!({ "source": source }))
                .map(|_| ())
                .map_err(|e| fail(EsError::of(&e).reason)),
        },
    }
}

impl Call<'_> {
    pub(super) fn stored_script(&self, app: &App, m: &str, id: &str, place: Option<&str>) -> Result<Reply> {
        let e = &app.engine;
        let missing = |more: &str| {
            let m = format!("stored script [{id}] does not exist{more}");
            Err(EsError::new(404, "resource_not_found_exception", m).into())
        };
        match m {
            "PUT" | "POST" => {
                let b = self.needed()?;
                // Older nodes take more, and all have to do the same.
                let s = if crate::entry::level() < 8 {
                    if b["script"]["source"].as_str().is_none() {
                        return Err(wrong("must specify <script> with <source>"));
                    }
                    b
                } else {
                    let s = read(&b)?;
                    if id.contains('#') {
                        let m = "id cannot contain '#' for stored script";
                        return Err(wrong(format!("Validation Failed: 1: {m};")));
                    }
                    if let Some(p) = place.or(self.param("context")) {
                        fits(id, &s["script"], p)?;
                    }
                    s
                };
                e.state_put(STORED, id, Some(s))?;
                ingest::forget(e);
                acknowledged()
            }
            "DELETE" => {
                if !e.state_put(STORED, id, None)? {
                    return missing(" and cannot be deleted");
                }
                ingest::forget(e);
                acknowledged()
            }
            _ => match e.state_get(STORED, id) {
                Some(s) => ok(json!({"_id": id, "found": true, "script": s["script"]})),
                None => with(404, json!({"_id": id, "found": false})),
            },
        }
    }

    /// `GET _script_context` and `GET _script_language`.
    pub(super) fn script_places(&self) -> Result<Reply> {
        ok(json!({ "contexts": PLACES.map(|p| json!({"name": p, "methods": []})).to_vec() }))
    }

    pub(super) fn script_languages(&self) -> Result<Reply> {
        let template = |p: &&str| p.ends_with("template");
        let of = |l: &str, p: Vec<&str>| json!({"language": l, "contexts": p});
        let templates = PLACES.into_iter().filter(|p| template(p) && *p != "xpack_template").collect();
        ok(json!({
            "types_allowed": ["inline", "stored"],
            "language_contexts": [
                of("mustache", templates),
                of("painless", PLACES.into_iter().filter(|p| !template(p)).collect()),
            ],
        }))
    }

    /// Runs a script that is about nothing but its parameters, and tells what comes out.
    pub(super) fn try_script(&self) -> Result<Reply> {
        const NAME: &str = "[painless_execute_request]";
        let odd = |m: String| anyhow::Error::from(EsError::bad("x_content_parse_exception", m));
        let b = self.needed()?;
        let Some(o) = b.as_object() else {
            return Err(odd(format!("{NAME} Expected START_OBJECT but was: {}", token(&b))));
        };
        if let Some(k) = o.keys().find(|k| !matches!(k.as_str(), "script" | "context" | "context_setup")) {
            return Err(odd(format!("{NAME} unknown field [{k}]")));
        }
        let s = match o.get("script") {
            None => return Err(wrong("Required [script]")),
            Some(s @ Value::Object(_)) => s,
            Some(v) => {
                return Err(odd(format!("{NAME} script doesn't support values of type: {}", token(v))));
            }
        };
        if s.get("id").is_some() {
            let m = "Validation Failed: 1: only inline scripts are supported;";
            return Err(EsError::bad("action_request_validation_exception", m).into());
        }
        match o.get("context").map(|c| c.as_str().unwrap_or("")) {
            None | Some("painless_test") => {}
            Some(c) if PLACES.contains(&c) => {
                return Err(wrong(format!("scripts can only be tried in [painless_test], not in [{c}]")));
            }
            Some(c) => return Err(wrong(format!("unsupported script context name [{c}]"))),
        }
        let p = crate::docs::Program::about("params", s)?;
        let v = p
            .eval(vec![], vec![])
            .map_err(|e| EsError::bad("script_exception", format!("runtime error: {e}")))?;
        ok(json!({ "result": v.text() }))
    }
}
