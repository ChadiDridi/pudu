//! What versions before 0.14 took for a pipeline. While some nodes of a cluster still have one of them, the
//! others have to accept and refuse the same.

use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::event::{display, Template};
use crate::filters::{self, Env, Opts};
use crate::grok::Grok;
use crate::script::{event as scripted, painless};

type Checked = Result<(), String>;

/// The options of a processor besides those that all have, with a `!` for those that must be there.
fn options(kind: &str) -> Option<&'static [&'static str]> {
    Some(match kind {
        "set" => &["value", "copy_from", "override", "ignore_empty_value", "media_type"],
        "append" => &["!value"],
        "remove" => &["keep"],
        "convert" => &["!type"],
        "gsub" => &["!pattern", "!replacement"],
        "split" | "join" => &["!separator"],
        "json" => &["add_to_root"],
        "date" => &["formats", "timezone", "locale"],
        "grok" => &["pattern_definitions", "patterns"],
        "dissect" => &["!pattern", "append_separator"],
        "kv" => &[
            "prefix",
            "!field_split",
            "!value_split",
            "include_keys",
            "exclude_keys",
            "trim_key",
            "trim_value",
        ],
        "script" => &["source", "inline", "id", "lang", "params"],
        "geoip" | "ip_location" => {
            &["first_only", "download_database_on_pipeline_creation", "database_file", "properties"]
        }
        "user_agent" => &["extract_device_type", "properties"],
        "foreach" => &["!processor"],
        "pipeline" => &["!name", "ignore_missing_pipeline"],
        "fail" => &["!message"],
        "sort" => &["order"],
        "csv" => &["target_fields", "separator", "empty_value"],
        "dot_expander" => &["path", "override"],
        "enrich" => &["!policy_name", "override", "max_matches"],
        "rename" | "lowercase" | "uppercase" | "trim" | "drop" | "urldecode" | "bytes" => &[],
        _ => return None,
    })
}

const NO_FIELD: [&str; 6] = ["remove", "drop", "script", "pipeline", "fail", "enrich"];

fn script(v: &Value, env: &Env) -> Checked {
    let stored = |id: &str| env.engine.upgrade()?.state_get("script", id);
    let g = scripted::given(v, stored)?;
    painless::parse(&g.source, scripted::INGEST, &[]).map(|_| ())
}

fn list(l: &[Value], env: &Env) -> Checked {
    l.iter().try_for_each(|p| {
        let one = p.as_object().filter(|o| o.len() == 1).and_then(|o| o.iter().next());
        let (kind, body) = one.ok_or("each processor must be an object with one key")?;
        let body = body.as_object().ok_or_else(|| format!("[{kind}] must be an object"))?;
        processor(kind, body, env).map_err(|e| format!("processor [{kind}]: {e}"))
    })
}

pub fn check(def: &Value, env: &Env) -> Checked {
    let l = def.get("processors").and_then(Value::as_array);
    let l = l.ok_or("[processors] required property is missing")?;
    list(l, env)?;
    // Handlers of the pipeline were only looked at if a processor had none of its own.
    let has_own = |p: &Value| {
        let body = p.as_object().and_then(|o| o.values().next());
        let get = |k: &str| body.and_then(|b| b.get(k));
        let ignores = get("ignore_failure").is_some_and(|v| *v == true || v == "true");
        ignores || get("on_failure").is_some_and(Value::is_array)
    };
    match def.get("on_failure").and_then(Value::as_array) {
        Some(h) if !l.iter().all(has_own) => list(h, env),
        _ => Ok(()),
    }
}

fn processor(kind: &str, body: &Map<String, Value>, env: &Env) -> Checked {
    let words = |e: anyhow::Error| format!("{e:#}");
    if let Some(v) = body.get("if") {
        script(v, env)?;
    }
    let mut o = Opts::new(body.clone());
    for k in ["ignore_failure", "ignore_missing"] {
        o.bool(k, false).map_err(words)?;
    }
    if let Some(l) = body.get("on_failure").and_then(Value::as_array) {
        list(l, env)?;
    }
    let known = options(kind).ok_or_else(|| format!("No processor type exists with name [{kind}]"))?;
    let need = |k: &str| match body.contains_key(k) {
        true => Ok(()),
        false => Err(format!("[{k}] required property is missing")),
    };
    known.iter().filter_map(|k| k.strip_prefix('!')).try_for_each(need)?;
    if !NO_FIELD.contains(&kind) {
        need("field")?;
    }
    for k in ["override", "ignore_empty_value", "add_to_root", "ignore_missing_pipeline"] {
        if known.contains(&k) && !(kind == "dot_expander") {
            o.bool(k, false).map_err(words)?;
        }
    }
    let text = |k: &str| body.get(k).map(display);
    let texts = |k: &str| Opts::new(body.clone()).strs(k);
    match kind {
        "set" => match (body.get("value"), body.get("copy_from")) {
            (Some(Value::String(s)), None) => Template::mustache(s).map(|_| ()).map_err(words)?,
            (Some(_), None) | (None, Some(_)) => {}
            _ => return Err("[value] required property is missing".into()),
        },
        "remove" if texts("field").is_empty() == texts("keep").is_empty() => {
            return Err("[field] or [keep] is required".into());
        }
        "rename" => need("target_field")?,
        "convert" => filters::check_type(&text("type").unwrap_or_default()).map_err(words)?,
        "gsub" => {
            regex::Regex::new(&text("pattern").unwrap_or_default()).map_err(|e| e.to_string())?;
        }
        "kv" => {
            regex::Regex::new(&text("field_split").unwrap_or_default()).map_err(|e| e.to_string())?;
        }
        "dissect" => filters::check_dissect(&text("pattern").unwrap_or_default()).map_err(words)?,
        "date" => {
            let l = texts("formats").into_iter().map(|f| f.trim_matches('\'').to_string());
            filters::check_dates(l, text("timezone")).map_err(words)?;
        }
        "grok" => {
            let l = Opts::new(body.clone()).pairs("pattern_definitions").map_err(words)?;
            let own: HashMap<String, String> = l.into_iter().map(|(k, v)| (k, display(&v))).collect();
            for p in texts("patterns") {
                Grok::old(&p, &own).map_err(words)?;
            }
        }
        "script" => script(&Value::Object(body.clone()), env)?,
        "foreach" => list(std::slice::from_ref(&body["processor"]), env)?,
        "sort" => {
            if let Some(s) = text("order").filter(|s| s != "asc" && s != "desc") {
                return Err(format!("[order] unknown value [{s}]"));
            }
        }
        "enrich" => {
            super::make::Maker { env, strict: true }
                .processor(kind, Value::Object(body.clone()), 0)
                .map(|_| ())
                .map_err(|f| f.why)?;
        }
        _ => {}
    }
    const ALL: [&str; 8] = [
        "if",
        "tag",
        "description",
        "ignore_failure",
        "on_failure",
        "ignore_missing",
        "field",
        "target_field",
    ];
    let is_known = |k: &str| ALL.contains(&k) || known.iter().any(|o| o.trim_start_matches('!') == k);
    match body.keys().find(|k| !is_known(k)) {
        Some(k) => Err(format!("option '{k}' is unknown or not supported")),
        None => Ok(()),
    }
}
