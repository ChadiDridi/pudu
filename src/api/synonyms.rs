//! `_synonyms`: sets of synonyms that can change, and `_reload_search_analyzers`.

use std::collections::BTreeMap;

use anyhow::Result;
use serde_json::{json, Value};

use super::{acknowledged, ok, with, App, Call, Reply};
use crate::analysis::lists::Asked;
use crate::entry;
use crate::error::{token, EsError};
use crate::storage::new_id;
use crate::storage::words::{self, Renewed, SETS};

/// How many rules a set can have. Elasticsearch takes 10,000.
const MOST: usize = 100_000;
/// How long they can be together, in bytes.
const LONGEST: usize = 16 << 20;
/// How long a name or an id can be.
const NAME: usize = 512;

fn bad(m: impl Into<String>) -> anyhow::Error {
    EsError::bad("illegal_argument_exception", m).into()
}

fn invalid(l: &[String]) -> anyhow::Error {
    let l: String = l.iter().enumerate().map(|(i, m)| format!("{}: {m};", i + 1)).collect();
    EsError::bad("action_request_validation_exception", format!("Validation Failed: {l}")).into()
}

fn no_set(name: &str) -> anyhow::Error {
    EsError::new(404, "resource_not_found_exception", format!("synonyms set [{name}] not found")).into()
}

/// The parts of a rule between something that is not written after a `\`.
fn split<'a>(s: &'a str, by: &str) -> Vec<&'a str> {
    let (mut out, mut start, mut at) = (Vec::new(), 0, 0);
    while let Some(c) = s[at..].chars().next() {
        if s[at..].starts_with(by) {
            out.push(&s[start..at]);
            at += by.len();
            start = at;
            continue;
        }
        at += c.len_utf8();
        if c == '\\' {
            at += s[at..].chars().next().map_or(0, char::len_utf8);
        }
    }
    out.push(&s[start..]);
    out
}

/// What is wrong with a rule, as far as that can be said without the analyzers that it is for.
fn mistakes(rule: &str) -> Option<String> {
    if rule.is_empty() {
        return Some("[synonyms] field can't be empty".into());
    }
    let mut sides = split(rule, "=>");
    while sides.len() > 1 && sides.last().is_some_and(|s| s.is_empty()) {
        sides.pop();
    }
    if sides.len() > 2 {
        return Some(format!("More than one explicit mapping specified in the same synonyms rule: [{rule}]"));
    }
    let blank = |s: &str| !s.is_empty() && s.chars().all(char::is_whitespace);
    let wrong = sides.iter().any(|s| split(s, ",").into_iter().any(blank));
    wrong.then(|| format!("Incorrect syntax for [synonyms]: [{rule}]"))
}

fn unfit(what: &str, k: &str, v: &Value) -> anyhow::Error {
    bad(format!("Failed to parse: [{what}] {k} doesn't support values of type: {}", token(v)))
}

/// The id and the text of a rule in a request.
fn rule(v: &Value, what: &str, named: bool) -> Result<(Option<String>, String)> {
    let Some(o) = v.as_object() else {
        return Err(bad(format!("Failed to parse: [{what}] Expected START_OBJECT but was: {}", token(v))));
    };
    let (mut id, mut text) = (None, None);
    for (k, v) in o {
        let to = match k.as_str() {
            "id" if named => &mut id,
            "synonyms" => &mut text,
            _ => return Err(bad(format!("Failed to parse: [{what}] unknown field [{k}]"))),
        };
        *to = Some(v.as_str().ok_or_else(|| unfit(what, k, v))?.to_string());
    }
    Ok((id, text.ok_or_else(|| bad("Failed to parse: Required [synonyms]"))?))
}

fn rules(b: &Value) -> Result<BTreeMap<String, String>> {
    let Some(o) = b.as_object() else {
        return Err(bad("Failed to parse: a set of synonyms is an object with a list [synonyms_set]"));
    };
    if let Some(k) = o.keys().find(|k| *k != "synonyms_set") {
        return Err(bad(format!("Failed to parse: [synonyms_set] unknown field [{k}]")));
    }
    let l = match o.get("synonyms_set") {
        Some(Value::Array(l)) => &l[..],
        Some(v @ Value::Object(_)) => std::slice::from_ref(v),
        Some(v) => return Err(unfit("synonyms_set", "synonyms_set", v)),
        None => return Err(bad("Failed to parse: Required [synonyms_set]")),
    };
    if l.len() > MOST {
        return Err(bad(format!("The number of synonyms rules in a synonym set cannot exceed {MOST}")));
    }
    let (mut out, mut wrong, mut without) = (BTreeMap::new(), vec![], vec![]);
    for v in l {
        let (id, text) = rule(v, "synonym_rule", true)?;
        wrong.extend(mistakes(&text));
        match id {
            Some(id) => {
                check_name(&id)?;
                out.insert(id, text);
            }
            None => without.push(text),
        }
    }
    if !wrong.is_empty() {
        wrong.truncate(100);
        return Err(invalid(&wrong));
    }
    for text in without {
        out.insert(new_id(), text);
    }
    fits(&out)?;
    Ok(out)
}

fn fits(l: &BTreeMap<String, String>) -> Result<()> {
    if l.len() > MOST {
        return Err(bad(format!("The number of synonyms rules in a synonym set cannot exceed {MOST}")));
    }
    if l.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() > LONGEST {
        return Err(bad(format!("The rules of a synonym set cannot be longer than {LONGEST} bytes")));
    }
    Ok(())
}

fn check_name(n: &str) -> Result<()> {
    if n.len() > NAME {
        return Err(bad(format!("the name of a synonym set or rule is longer than {NAME} bytes")));
    }
    Ok(())
}

impl Call<'_> {
    pub(super) fn synonyms(&self, app: &App, m: &str, p: &[&str]) -> Option<Result<Reply>> {
        Some(match (m, p) {
            ("PUT", ["_pudu", "cluster", "words"]) if entry::index() > 0 => self.keep_files(app),
            ("GET", ["_synonyms"]) => self.synonym_sets(app),
            ("GET", ["_synonyms", s]) => self.synonym_set(app, s),
            ("PUT", ["_synonyms", s]) => self.put_synonym_set(app, s),
            ("DELETE", ["_synonyms", s]) => self.drop_synonym_set(app, s),
            ("GET", ["_synonyms", s, r]) => self.synonym_rule(app, s, r),
            ("PUT" | "DELETE", ["_synonyms", s, r]) => self.change_synonym_rule(app, s, r, m == "PUT"),
            (_, ["_synonyms"] | ["_synonyms", _] | ["_synonyms", _, _])
            | (_, ["_reload_search_analyzers"]) => {
                let uri = format!("/{}", p.join("/"));
                let m = format!("Incorrect HTTP method for uri [{uri}] and method [{m}]");
                Err(EsError::new(405, "illegal_argument_exception", m).into())
            }
            ("GET" | "POST", [i, "_reload_search_analyzers"]) => self.reload(app, i),
            _ => return None,
        })
    }

    fn keep_files(&self, app: &App) -> Result<Reply> {
        app.engine.keep_files(self.json()?.as_object().unwrap_or(&Default::default()))?;
        acknowledged()
    }

    /// The part of a list that is asked for.
    fn asked_page(&self) -> Result<(usize, usize)> {
        const MOST: i64 = 10_000;
        let number = |k: &str, usual: i64| match self.param(k) {
            None => Ok(usual),
            Some(v) => v
                .parse::<i32>()
                .map(i64::from)
                .map_err(|_| bad(format!("Failed to parse int parameter [{k}] with value [{v}]"))),
        };
        let (from, size) = (number("from", 0)?, number("size", 10)?);
        let mut l = vec![];
        for (k, n) in [("from", from), ("size", size)] {
            if n < 0 {
                l.push(format!("[{k}] must be a positive integer"));
            }
        }
        if size > MOST {
            l.push(format!("[size] must be less than or equal to {MOST}"));
        }
        if from + size > MOST {
            l.push(format!(
                "Too many results to retrieve. [from] + [size] must be less than or equal to {MOST}"
            ));
        }
        if l.is_empty() {
            Ok((from as usize, size as usize))
        } else {
            Err(invalid(&l))
        }
    }

    fn synonym_sets(&self, app: &App) -> Result<Reply> {
        let (from, size) = self.asked_page()?;
        let all = app.engine.state_list(SETS);
        let l = all.iter().skip(from).take(size);
        let l = l.map(|(n, r)| json!({"synonyms_set": n, "count": r.as_object().map_or(0, |r| r.len())}));
        ok(json!({"count": all.len(), "results": l.collect::<Vec<_>>()}))
    }

    fn synonym_set(&self, app: &App, name: &str) -> Result<Reply> {
        let (from, size) = self.asked_page()?;
        let set = app.engine.state_get(SETS, name).ok_or_else(|| no_set(name))?;
        let l = set.as_object().into_iter().flatten();
        let l: Vec<Value> =
            l.clone().skip(from).take(size).map(|(k, v)| json!({"id": k, "synonyms": v})).collect();
        ok(json!({"count": set.as_object().map_or(0, |r| r.len()), "synonyms_set": l}))
    }

    fn synonym_rule(&self, app: &App, name: &str, id: &str) -> Result<Reply> {
        let set = app.engine.state_get(SETS, name).ok_or_else(|| no_set(name))?;
        match set.get(id) {
            Some(r) => ok(json!({"id": id, "synonyms": r})),
            None => {
                let m = format!("synonym rule [{id}] not found");
                Err(EsError::new(404, "resource_not_found_exception", m).into())
            }
        }
    }

    fn put_synonym_set(&self, app: &App, name: &str) -> Result<Reply> {
        check_name(name)?;
        let l = rules(&self.json()?)?;
        let (old, r) = app.engine.put_synonyms(name, Some(l))?;
        self.changed(app, if old { "updated" } else { "created" }, &r)
    }

    fn drop_synonym_set(&self, app: &App, name: &str) -> Result<Reply> {
        let e = &app.engine;
        words::is_known()?;
        if e.state_get(SETS, name).is_none() {
            return Err(no_set(name));
        }
        let l = e.needing(name);
        if !l.is_empty() {
            let l = l.join(", ");
            return Err(bad(format!(
                "synonyms set [{name}] cannot be deleted as it is used in the following indices: {l}"
            )));
        }
        e.put_synonyms(name, None)?;
        acknowledged()
    }

    fn change_synonym_rule(&self, app: &App, name: &str, id: &str, puts: bool) -> Result<Reply> {
        let e = &app.engine;
        check_name(id)?;
        let new = match puts {
            true => {
                let text = rule(&self.json()?, "synonyms", false)?.1;
                if let Some(m) = mistakes(&text) {
                    return Err(invalid(&[m]));
                }
                Some(text)
            }
            false => None,
        };
        // Two of these at the same time must not lose one.
        let _one = app.synonyms.lock();
        let set = e.state_get(SETS, name).ok_or_else(|| no_set(name))?;
        let mut set: BTreeMap<String, String> = serde_json::from_value(set)?;
        let result = match new {
            Some(text) => match set.insert(id.into(), text) {
                Some(_) => "updated",
                None => "created",
            },
            None if set.remove(id).is_some() => "deleted",
            None => {
                let m = format!("synonym rule [{id}] not found on synonyms set [{name}]");
                return Err(EsError::new(404, "resource_not_found_exception", m).into());
            }
        };
        fits(&set)?;
        let (_, r) = e.put_synonyms(name, Some(set))?;
        self.changed(app, result, &r)
    }

    fn changed(&self, app: &App, result: &str, r: &Renewed) -> Result<Reply> {
        let status = if result == "created" { 201 } else { 200 };
        with(status, json!({"result": result, "reload_analyzers_details": self.renewed(app, r)}))
    }

    fn renewed(&self, app: &App, r: &Renewed) -> Value {
        let nodes = match &app.engine.cfg.cluster {
            Some(c) => c.nodes.keys().cloned().collect(),
            None => vec![app.node()],
        };
        let one = |(i, l): &(String, Vec<String>)| json!({"index": i, "reloaded_analyzers": l, "reloaded_node_ids": nodes});
        json!({
            "_shards": {"total": r.parts, "successful": r.parts - r.failed, "failed": r.failed},
            "reload_details": r.done.iter().map(one).collect::<Vec<_>>(),
        })
    }

    fn reload(&self, app: &App, expr: &str) -> Result<Reply> {
        let l = self.indices(app, expr)?;
        let r = app.engine.reload(&l, self.param("resource").filter(|r| !r.is_empty()))?;
        ok(self.renewed(app, &r))
    }

    /// Reads the files with words that a request needs, before it goes to all nodes. A file that the request itself
    /// names has to be there. What its templates name may have been read before.
    pub(super) fn read_files(&self, app: &App, m: &str, p: &[&str]) -> Result<()> {
        let e = &app.engine;
        if entry::index() > 0 {
            return Ok(());
        }
        match (m, p) {
            ("PUT", [i]) if !i.starts_with('_') => {
                e.read_files([&self.json()?], true)?;
                e.read_files_for(i)
            }
            ("PUT" | "POST", ["_index_template", _]) => {
                let b = self.json()?;
                e.read_files([&b["template"]], true)?;
                e.read_files(&e.composed(&b), false)
            }
            ("PUT" | "POST", ["_component_template", _]) => e.read_files([&self.json()?["template"]], true),
            ("PUT" | "POST", ["_template", _]) => e.read_files([&self.json()?], true),
            ("PUT", ["_data_stream", n]) => e.read_files_for(n),
            ("POST", [t, "_rollover", new @ ..]) => {
                e.read_files([&self.json()?], true)?;
                if e.stream(t).is_some() {
                    return e.read_files_for(t);
                }
                let Ok(Some(old)) = e.existing_target(t) else { return Ok(()) };
                let next = new.first().map(|n| n.to_string()).or_else(|| e.next_name(&old.name).ok());
                next.map_or(Ok(()), |n| e.read_files_for(&n))
            }
            ("POST", [i, "_open"]) => e.read_again(&self.indices(app, i)?),
            ("PUT", ["_settings"] | [_, "_settings"]) => {
                let b = self.json()?;
                let l = self.indices(app, if p.len() > 1 { p[0] } else { "*" })?;
                let l: Vec<_> = l.into_iter().filter(|i| i.is_closed() || self.flag("reopen")).collect();
                e.read_files_with(&l, b.get("settings").unwrap_or(&b))
            }
            ("GET" | "POST", [i, "_reload_search_analyzers"]) if self.param("resource").is_none() => {
                e.read_fresh(&self.indices(app, i)?)
            }
            _ => Ok(()),
        }
    }

    /// Lists for the analyzers in an `_analyze` request.
    pub(super) fn file_now(&self, app: &App, a: &Asked) -> Result<Option<String>> {
        words::read(&app.engine.cfg, a).map(Some)
    }

    pub(super) fn rules_now(&self, app: &App, set: &str) -> Result<Option<Vec<String>>> {
        app.engine.synonyms(set).map(Some).ok_or_else(|| no_set(set))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_with_mistakes() {
        for good in
            ["a", "a,b", "a => b", "a,,b", "=>b", "a=>", "a,", "# a", "a\nb", r"a\=>b\,c => d", "\\", "a=>=>"]
        {
            assert_eq!(mistakes(good), None, "{good}");
        }
        for (rule, why) in [
            ("", "[synonyms] field can't be empty"),
            (
                "a => b => c",
                "More than one explicit mapping specified in the same synonyms rule: [a => b => c]",
            ),
            (" => b", "Incorrect syntax for [synonyms]: [ => b]"),
            ("a => ", "Incorrect syntax for [synonyms]: [a => ]"),
            ("a, ,b", "Incorrect syntax for [synonyms]: [a, ,b]"),
            (" ", "Incorrect syntax for [synonyms]: [ ]"),
        ] {
            assert_eq!(mistakes(rule).as_deref(), Some(why));
        }
    }

    #[test]
    fn sets_in_requests() {
        let l = rules(&json!({"synonyms_set": [
            {"id": "b", "synonyms": "x,y"}, {"id": "a", "synonyms": "1"}, {"id": "b", "synonyms": "z"}, {"synonyms": "q"},
        ]}));
        let l = l.unwrap();
        assert_eq!((l.len(), &*l["b"], &*l["a"]), (3, "z", "1"));
        assert_eq!(rules(&json!({"synonyms_set": {"id": "", "synonyms": "x"}})).unwrap()[""], "x");
        for (b, why) in [
            (json!({}), "Required [synonyms_set]"),
            (json!([]), "is an object"),
            (json!({"synonyms_set": null}), "synonyms_set doesn't support values of type: VALUE_NULL"),
            (json!({"synonyms_set": {}}), "Required [synonyms]"),
            (json!({"synonyms_set": ["a"]}), "Expected START_OBJECT but was: VALUE_STRING"),
            (json!({"synonyms_set": [], "z": 1}), "[synonyms_set] unknown field [z]"),
            (
                json!({"synonyms_set": [{"id": 1, "synonyms": "a"}]}),
                "id doesn't support values of type: VALUE_NUMBER",
            ),
            (json!({"synonyms_set": [{"synonyms": "a", "y": 1}]}), "[synonym_rule] unknown field [y]"),
            (json!({"synonyms_set": [{"synonyms": ""}, {"synonyms": " "}]}), "can't be empty;2: Incorrect"),
            (json!({"synonyms_set": [{"id": "x".repeat(513), "synonyms": "a"}]}), "longer than 512 bytes"),
        ] {
            let e = rules(&b).unwrap_err().to_string();
            assert!(e.contains(why), "{b}: {e}");
        }
    }
}
