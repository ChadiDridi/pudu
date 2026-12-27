//! `_analyze`: shows what becomes of a text.

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::{ok, App, Call, Reply};
use crate::analysis::{Analysis, Analyzer, Token};
use crate::error::EsError;
use crate::storage::setting;

/// The filters that look at whether a word may be changed, from which on it is shown.
const MARKS: [&str; 6] =
    ["keyword_marker", "keyword_repeat", "porter_stem", "stemmer", "stemmer_override", "snowball"];

const KEYS: [&str; 9] = [
    "analyzer",
    "attributes",
    "char_filter",
    "explain",
    "field",
    "filter",
    "normalizer",
    "text",
    "tokenizer",
];

fn wrong(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

fn no_value(k: &str, v: &Value) -> anyhow::Error {
    let kind = match v {
        Value::Null => "VALUE_NULL",
        Value::Bool(_) => "VALUE_BOOLEAN",
        Value::Number(_) => "VALUE_NUMBER",
        Value::String(_) => "VALUE_STRING",
        Value::Array(_) => "START_ARRAY",
        Value::Object(_) => "START_OBJECT",
    };
    EsError::bad(
        "x_content_parse_exception",
        format!("[analyze_request] {k} doesn't support values of type: {kind}"),
    )
    .into()
}

impl Call<'_> {
    pub(super) fn analyze(&self, app: &App, index: Option<&str>) -> Result<Reply> {
        if self.body.is_empty() {
            let m = "request body or source parameter is required";
            return Err(EsError::bad("parse_exception", m).into());
        }
        let b = self.json()?;
        let Some(o) = b.as_object() else {
            let m = "[analyze_request] Expected START_OBJECT";
            return Err(EsError::bad("x_content_parse_exception", m).into());
        };
        if let Some(k) = o.keys().find(|k| !KEYS.contains(&k.as_str())) {
            let m = format!("[analyze_request] unknown field [{k}]");
            return Err(EsError::bad("x_content_parse_exception", m).into());
        }
        let name = |k: &str| match o.get(k) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.as_str())),
            Some(v) => Err(no_value(k, v)),
        };
        for k in ["filter", "char_filter"] {
            if let Some(v) = o.get(k).filter(|v| !v.is_array() && !v.is_object()) {
                return Err(no_value(k, v));
            }
        }
        if let Some(v) = o.get("tokenizer").filter(|v| !v.is_string() && !v.is_object()) {
            return Err(no_value("tokenizer", v));
        }
        let explain = match o.get("explain") {
            None => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::String(s)) if s == "true" || s == "false" => s == "true",
            Some(Value::String(_)) => {
                let m = "[analyze_request] failed to parse field [explain]";
                return Err(EsError::bad("x_content_parse_exception", m).into());
            }
            Some(v) => return Err(no_value("explain", v)),
        };
        let texts: Vec<String> = match o.get("text") {
            None => vec![],
            Some(Value::String(s)) => vec![s.clone()],
            Some(Value::Array(l)) => l
                .iter()
                .map(|v| match v {
                    Value::String(s) => Ok(s.clone()),
                    Value::Number(_) | Value::Bool(_) => Ok(v.to_string()),
                    _ => {
                        let m = "[analyze_request] failed to parse field [text]";
                        Err(EsError::bad("x_content_parse_exception", m).into())
                    }
                })
                .collect::<Result<_>>()?,
            Some(v) => return Err(no_value("text", v)),
        };
        let (analyzer, normalizer, field) = (name("analyzer")?, name("normalizer")?, name("field")?);
        let parts = ["filter", "char_filter"].iter().any(|k| o.get(*k).is_some_and(|v| *v != json!([])));
        let mut missing = Vec::new();
        if texts.is_empty() {
            missing.push("text is missing");
        }
        if normalizer.is_some() && index.is_none() {
            missing.push("index is required if normalizer is specified");
        }
        if normalizer.is_some() && (analyzer.is_some() || o.contains_key("tokenizer")) {
            missing.push("tokenizer/analyze should be null if normalizer is specified");
        }
        if analyzer.is_some() && (parts || o.contains_key("tokenizer")) {
            missing.push("cannot define extra components on a named analyzer");
        }
        if !missing.is_empty() {
            let l: String = missing.iter().enumerate().map(|(i, m)| format!(" {}: {m};", i + 1)).collect();
            return Err(EsError::bad(
                "action_request_validation_exception",
                format!("Validation Failed:{l}"),
            )
            .into());
        }
        let idx = index.map(|i| Ok::<_, anyhow::Error>(self.single(app, i)?.0)).transpose()?;
        let mapping = idx.as_ref().map(|i| i.mapping.read());
        let (none, analysis) = (Analysis::none(), mapping.as_ref().map(|m| &m.analysis));
        let analysis = analysis.unwrap_or(&none);
        let of = if idx.is_some() { "" } else { "global " };
        let (shown, mut a): (&str, Analyzer) = if let Some(n) = normalizer {
            let f = analysis
                .normalizer(n)
                .ok_or_else(|| wrong(format!("failed to find normalizer under [{n}]")))?;
            (n, f.analyzer())
        } else if o.contains_key("tokenizer") || parts {
            let a = analysis.custom(o, idx.is_none()).map_err(|e| wrong(format!("{e:#}")))?;
            ("", a)
        } else if let Some(n) = analyzer {
            let a =
                analysis.analyzer(n).ok_or_else(|| wrong(format!("failed to find {of}analyzer [{n}]")))?;
            (n, (*a).clone())
        } else if let Some(f) = field {
            let Some(m) = &mapping else {
                return Err(wrong("analysis based on a specific field requires an index"));
            };
            let a = m.analyzer_of(f).map_err(wrong)?;
            (f, (*a).clone())
        } else {
            (if idx.is_some() { "default" } else { "standard" }, (**analysis.usual()).clone())
        };
        if idx.is_none() && !shown.is_empty() {
            a.gap = 0;
        }
        let most = idx
            .as_ref()
            .and_then(|i| {
                let s = i.settings.read();
                let v = setting(&s, "analyze.max_token_count")?;
                v.as_u64().or_else(|| v.as_str()?.parse().ok()).map(|n| n as usize)
            })
            .unwrap_or(10_000);
        let many = || {
            EsError::bad(
                "status_exception",
                format!(
                    "The number of tokens produced by calling _analyze has exceeded the allowed maximum of [{most}]. \
                     This limit can be set by changing the [index.analyze.max_token_count] index level setting."
                ),
            )
        };
        if !explain {
            let l = a.all(&texts, most).ok_or_else(many)?;
            return ok(json!({"tokens": l.iter().map(token).collect::<Vec<_>>()}));
        }
        let only: Option<Vec<&str>> = o
            .get("attributes")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_str).collect());
        let list = |l: &[Token], marks: bool| -> Vec<Value> {
            l.iter().map(|t| more(t, marks, only.as_deref())).collect()
        };
        if !a.custom || !shown.is_empty() {
            let l = a.all(&texts, most).ok_or_else(many)?;
            let marks = a.marks(&MARKS);
            let v = json!({"name": shown, "tokens": list(&l, marks)});
            return ok(json!({"detail": {"custom_analyzer": false, "analyzer": v}}));
        }
        let s = a.steps(&texts, most).ok_or_else(many)?;
        let chars = s.chars.iter().map(|(n, l)| json!({"name": n, "filtered_text": l}));
        let mut marks = false;
        let mut steps = s.tokens.iter().map(|(n, l)| {
            marks |= MARKS.iter().any(|m| n.trim_start_matches("__anonymous__") == *m);
            json!({"name": n, "tokens": list(l, marks)})
        });
        let first = steps.next();
        ok(json!({"detail": {
            "custom_analyzer": true,
            "charfilters": chars.collect::<Vec<_>>(),
            "tokenizer": first,
            "tokenfilters": steps.collect::<Vec<_>>(),
        }}))
    }
}

fn token(t: &Token) -> Value {
    let mut v = json!({
        "token": t.text,
        "start_offset": t.start,
        "end_offset": t.end,
        "type": t.shown(),
        "position": t.inc,
    });
    if t.len > 1 {
        v["positionLength"] = json!(t.len);
    }
    v
}

fn more(t: &Token, marks: bool, only: Option<&[&str]>) -> Value {
    let mut v = token(&Token { len: 1, ..t.clone() });
    let bytes: Vec<String> = t.text.bytes().map(|b| format!("{b:x}")).collect();
    let mut all = Map::new();
    all.insert("bytes".into(), json!(format!("[{}]", bytes.join(" "))));
    if marks {
        all.insert("keyword".into(), json!(t.keyword));
    }
    all.insert("positionLength".into(), json!(t.len));
    all.insert("termFrequency".into(), json!(1));
    let wanted = |k: &str| only.is_none_or(|l| l.iter().any(|o| o.eq_ignore_ascii_case(k)));
    for (k, x) in all.into_iter().filter(|(k, _)| wanted(k)) {
        v[k] = x;
    }
    v
}
