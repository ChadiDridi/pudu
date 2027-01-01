//! Several searches in one request: `_msearch` and `_msearch/template`.

use std::borrow::Cow;

use super::template::{no_name, Filled};
use super::*;
use crate::error::token;
use crate::fields::{is_true, text};

/// One of the searches. What is wrong with it alone is told in its place.
struct One<'a> {
    /// The request as if it was about this search only.
    call: Call<'a>,
    index: String,
    what: Result<What>,
}

enum What {
    Search(Value),
    Filled(Filled),
}

fn wrong(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

fn parsed(s: &str) -> Result<Value> {
    serde_json::from_str(s).map_err(|e| EsError::bad("x_content_parse_exception", e.to_string()).into())
}

impl Call<'_> {
    /// Reads the line before a search, which says where to search and how.
    fn header(&self, line: &str, default: &str) -> Result<(Call<'static>, String)> {
        let head = if line.trim().is_empty() { Value::Null } else { parsed(line)? };
        if head.is_array() {
            return Err(
                EsError::bad("x_content_parse_exception", "Unexpected token after end of object").into()
            );
        }
        let (mut params, mut index) = (self.params.clone(), default.to_string());
        for (k, v) in head.as_object().into_iter().flatten() {
            let list = || match v {
                Value::Array(a) => a.iter().map(text).collect::<Vec<_>>().join(","),
                v => text(v),
            };
            let name = match k.as_str() {
                "index" | "indices" => {
                    if !v.is_null() {
                        index = Some(list()).filter(|l| !l.is_empty()).unwrap_or("*".into());
                    }
                    continue;
                }
                "search_type" | "searchType" => "search_type",
                "request_cache" | "requestCache" => "request_cache",
                "expand_wildcards" | "expandWildcards" => "expand_wildcards",
                "ignore_unavailable" | "ignoreUnavailable" => "ignore_unavailable",
                "allow_no_indices" | "allowNoIndices" => "allow_no_indices",
                "ignore_throttled" | "ignoreThrottled" => "ignore_throttled",
                "ccs_minimize_roundtrips" | "ccsMinimizeRoundtrips" => "ccs_minimize_roundtrips",
                "preference" | "routing" | "allow_partial_search_results" => k,
                _ => return Err(wrong(format!("key [{k}] is not supported in the metadata section"))),
            };
            if v.is_null() {
                continue;
            }
            let v = match name {
                "search_type" | "expand_wildcards" | "preference" | "routing" => list(),
                _ => is_true(v)
                    .ok_or_else(|| wrong(format!("Could not convert [{name}] to boolean")))?
                    .to_string(),
            };
            params.insert(name.into(), v);
        }
        let call = Call {
            method: self.method.clone(),
            path: self.path.clone(),
            params,
            body: Cow::Borrowed(&[]),
            who: self.who.clone(),
        };
        call.wildcards()?;
        Ok((call, index))
    }

    /// Reads all searches, so that a request with a mistake in it does nothing.
    fn ones(&self, app: &App, default: &str, template: bool) -> Result<Vec<One<'static>>> {
        let all = self.text()?;
        if all.trim().is_empty() && !all.contains('\n') {
            return Err(
                EsError::bad("parse_exception", "request body or source parameter is required").into()
            );
        }
        // An empty line before a search is allowed, so they cannot simply be left out.
        let lines: Vec<&str> = all.strip_suffix('\n').unwrap_or(all).split('\n').collect();
        let mut out = Vec::new();
        for c in lines.chunks(2) {
            let (call, index) = self.header(c[0], default)?;
            let Some(body) = c.get(1) else { continue };
            let what = if template {
                let f = Filled::read(&parsed(body)?)?;
                if f.is_nothing() {
                    return Err(wrong("Malformed search template"));
                }
                Ok(What::Filled(f))
            } else {
                let mut b = if body.trim().is_empty() { Value::Null } else { parsed(body)? };
                if !b.is_object() {
                    let t = if b.is_null() { "null" } else { token(&b) };
                    return Err(EsError::parsing(format!("Expected [START_OBJECT] but found [{t}]")).into());
                }
                if let Cow::Owned(other) = unfold(&b)? {
                    b = other;
                }
                call.valid(&b)?;
                no_name(&b, &index)?;
                let checked = app.inline_all(&mut b).and_then(|_| match Request::parse(&b) {
                    // Scripts are read later.
                    Err(e) if EsError::of(&e).kind != "script_exception" => Ok(Err(e)),
                    r => r.map(|_| Ok(())),
                });
                match checked {
                    Ok(Err(e)) => return Err(e),
                    Ok(Ok(())) => Ok(What::Search(b)),
                    Err(e) => Err(e),
                }
            };
            out.push(One { call, index, what });
        }
        if out.is_empty() {
            let m = "Validation Failed: 1: no requests added;";
            return Err(EsError::bad("action_request_validation_exception", m).into());
        }
        Ok(out)
    }

    pub(super) fn msearch(&self, app: &App, default: &str, template: bool) -> Result<Reply> {
        let t = Instant::now();
        if self.param("max_concurrent_searches").is_some_and(|n| n.parse::<i32>().map_or(true, |n| n < 1)) {
            return Err(wrong("maxConcurrentSearchRequests must be positive"));
        }
        let mut out = Vec::new();
        // All answers wait for the last one.
        let mut taken = Vec::new();
        for One { call, index, what } in self.ones(app, default, template)? {
            let run = || -> Result<String> {
                let mut b = match what? {
                    What::Search(b) => b,
                    What::Filled(f) => f.search(app)?,
                };
                call.prepare(app, &mut b, &index)?;
                if let Some(r) = call.keeper(app, &b) {
                    return Ok(String::from_utf8(r?.body)?);
                }
                let (s, t) = call.run_search(app, &index, &b)?;
                taken.push(t);
                Ok(s)
            };
            out.push(match run() {
                Ok(mut s) => {
                    s.pop();
                    s.push_str(",\"status\":200}");
                    s
                }
                Err(e) => String::from_utf8(failure(&e).body)?,
            });
        }
        raw(200, format!("{{\"took\":{},\"responses\":[{}]}}", t.elapsed().as_millis(), out.join(",")))
    }
}
