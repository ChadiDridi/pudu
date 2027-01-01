//! Searches that are made of a template and some values: `_search/template` and `_render/template`. The templates can
//! be stored, together with the scripts.

use super::*;
use crate::error::token;
use crate::fields::{is_true, text};
use crate::mustache::{Escape, Template};

/// What a request says about a template.
pub(super) struct Filled {
    from: Option<From>,
    params: Map<String, Value>,
    explain: bool,
    profile: bool,
}

enum From {
    Text(String),
    Stored(String),
}

/// Fails if a search wants a kept view, and at the same time names indices.
pub(super) fn no_name(b: &Value, index: &str) -> Result<()> {
    if b["pit"]["id"].is_null() || index == "*" {
        return Ok(());
    }
    let m = "[indices] cannot be used with point in time. Do not specify any index with point in time.";
    Err(EsError::bad("action_request_validation_exception", format!("Validation Failed: 1: {m};")).into())
}

fn odd(m: String) -> anyhow::Error {
    EsError::bad("x_content_parse_exception", m).into()
}

impl Filled {
    pub fn read(b: &Value) -> Result<Filled> {
        const NAME: &str = "[search_template]";
        let Some(o) = b.as_object() else {
            return Err(odd(format!("{NAME} Expected START_OBJECT but was: {}", token(b))));
        };
        let mut f = Filled { from: None, params: Map::new(), explain: false, profile: false };
        for (k, v) in o {
            let wrong = || odd(format!("{NAME} {k} doesn't support values of type: {}", token(v)));
            match (k.as_str(), v) {
                ("id", Value::String(s)) => f.from = Some(From::Stored(s.clone())),
                ("source" | "inline", Value::String(s)) => f.from = Some(From::Text(s.clone())),
                ("source" | "inline", Value::Object(_)) => f.from = Some(From::Text(v.to_string())),
                ("params", Value::Object(p)) => f.params = p.clone(),
                ("explain" | "profile", Value::Bool(_) | Value::String(_)) => {
                    let on = is_true(v).ok_or_else(|| {
                        let why = "as only [true] or [false] are allowed";
                        odd(format!(
                            "{NAME} failed to parse field [{k}]: Failed to parse value [{}] {why}.",
                            text(v)
                        ))
                    })?;
                    *(if k == "explain" { &mut f.explain } else { &mut f.profile }) = on;
                }
                ("id" | "source" | "inline" | "params" | "explain" | "profile", _) => return Err(wrong()),
                _ => return Err(odd(format!("{NAME} unknown field [{k}]"))),
            }
        }
        Ok(f)
    }

    pub fn is_nothing(&self) -> bool {
        self.from.is_none()
    }

    /// The template, if there is nothing wrong with it.
    pub fn template(&self, app: &App) -> Result<Template> {
        let missing = |m: &str| {
            Err(EsError::bad("action_request_validation_exception", format!("Validation Failed: {m}")).into())
        };
        let compile =
            |s: &str, escape| Template::with(s, escape).map_err(|e| EsError::bad("script_exception", e));
        Ok(match &self.from {
            None => return missing("1: template is missing;2: template's script type is missing;"),
            Some(From::Text(s) | From::Stored(s)) if s.is_empty() => {
                return missing("1: template is missing;")
            }
            Some(From::Text(s)) => compile(s, Escape::Json)?,
            Some(From::Stored(id)) => {
                let Some(s) = app.engine.state_get("script", id) else {
                    let m = format!("unable to find script [{id}] in cluster state");
                    return Err(EsError::new(404, "resource_not_found_exception", m).into());
                };
                let s = &s["script"];
                if s["lang"] != "mustache" {
                    let m = format!("compile error: the stored script [{id}] is not a template");
                    return Err(EsError::bad("script_exception", m).into());
                }
                let media = s["options"]["content_type"].as_str().unwrap_or("application/json");
                let Some(escape) = Escape::of(media.split(';').next().unwrap_or(media).trim()) else {
                    let m = format!("No encoder found for media type [{media}]");
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                };
                compile(s["source"].as_str().unwrap_or(""), escape)?
            }
        })
    }

    /// The search that comes out, as the template writes it.
    pub fn render(&self, app: &App) -> Result<Value> {
        let s = self.template(app)?.render(&self.params).map_err(|e| {
            EsError::bad("general_script_exception", format!("Error running the template: {e}"))
        })?;
        // What comes after the first value does not matter.
        match serde_json::Deserializer::from_str(&s).into_iter::<Value>().next() {
            Some(Ok(v @ Value::Object(_))) => Ok(v),
            Some(Ok(v)) => {
                Err(EsError::parsing(format!("Expected [START_OBJECT] but found [{}]", token(&v))).into())
            }
            Some(Err(e)) => Err(odd(format!("the template does not make valid JSON: {e}"))),
            None => Err(EsError::parsing("Expected [START_OBJECT] but found [null]").into()),
        }
    }

    /// The same, ready to be asked.
    pub fn search(&self, app: &App) -> Result<Value> {
        let mut b = self.render(app)?;
        b["explain"] = json!(self.explain);
        b["profile"] = json!(self.profile);
        Ok(b)
    }
}

impl Call<'_> {
    /// The body of a request that cannot do without one.
    pub(super) fn needed(&self) -> Result<Value> {
        match self.json()? {
            Value::Null if self.body.iter().all(u8::is_ascii_whitespace) => {
                Err(EsError::bad("parse_exception", "request body or source parameter is required").into())
            }
            b => Ok(b),
        }
    }

    pub(super) fn search_template(&self, app: &App, index: &str) -> Result<Reply> {
        let mut b = Filled::read(&self.needed()?)?.search(app)?;
        if let Some(t) = self.param("track_total_hits") {
            b["track_total_hits"] = serde_json::from_str(t).unwrap_or(json!(true));
        }
        no_name(&b, index)?;
        self.prepare(app, &mut b, index)?;
        if let Some(r) = self.keeper(app, &b) {
            return r;
        }
        if self.param("scroll").is_some() {
            return self.scroll_start(app, index, &b);
        }
        raw(200, self.run_search(app, index, &b)?.0)
    }

    pub(super) fn render_template(&self, app: &App, id: Option<&str>) -> Result<Reply> {
        let mut f = Filled::read(&self.needed()?)?;
        if let Some(id) = id {
            f.from = Some(From::Stored(id.into()));
        }
        let b = f.render(app)?;
        crate::search::Request::parse(&*crate::search::retrieve::unfold(&b)?)?;
        ok(json!({ "template_output": b }))
    }

    /// Puts scripts and values that are kept elsewhere into a search.
    pub(super) fn prepare(&self, app: &App, b: &mut Value, index: &str) -> Result<()> {
        app.inline_all(b)?;
        let pit = b["pit"]["id"].as_str().map(str::to_string);
        self.look_up(app, b, || self.around(app, pit.as_deref(), index))
    }
}
