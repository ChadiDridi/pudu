//! Turns dashboards exported from Kibana (Stack Management → Saved Objects → Export) into
//! Pudu's own. A panel that cannot be shown is left out, and what is different is reported:
//! nothing changes its meaning silently.

mod formula;
mod kql;
mod lens;
mod tsvb;
mod visualize;

use std::collections::HashMap;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::error::EsError;

/// Why something cannot be converted.
type Refused = String;

#[derive(Debug, Default)]
pub struct Import {
    /// Id and content.
    pub dashboards: Vec<(String, Value)>,
    pub notes: Vec<Note>,
}

#[derive(Debug)]
pub struct Note {
    pub dashboard: String,
    pub panel: String,
    pub text: String,
    /// The panel is missing, not only different.
    pub skipped: bool,
}

/// Kibana's query language in Lucene syntax.
pub fn kql_to_lucene(q: &str) -> Result<String, String> {
    kql::to_lucene(q)
}

/// What a data view says about the indices of a panel.
#[derive(Clone, Debug, Default)]
struct View {
    index: String,
    time: String,
    runtime: Map<String, Value>,
    formats: HashMap<String, Format>,
}

struct Reader {
    objects: HashMap<(String, String), Value>,
    /// Differences found in the panel being read.
    notes: Vec<String>,
}

/// How values are written.
#[derive(Clone, Debug, Default, PartialEq)]
struct Format {
    /// `bytes` or `percent`, empty for plain numbers.
    kind: String,
    prefix: String,
    suffix: String,
}

impl Format {
    /// From the name and the settings of a format, or a pattern like `$0,0.[00]`.
    fn read(id: &str, params: &Value) -> Format {
        let own = |k: &str| params[k].as_str().unwrap_or_default().to_string();
        let pattern = if id.contains('0') { id } else { params["pattern"].as_str().unwrap_or_default() };
        let kind = match id {
            "bytes" | "percent" => id,
            _ if pattern.contains('%') => "percent",
            _ if pattern.contains('b') => "bytes",
            _ => "",
        };
        let symbol = |c: &char| !c.is_ascii() || *c == '$';
        let prefix = pattern.chars().take_while(symbol).collect::<String>() + &own("prefix");
        Format { kind: kind.into(), prefix, suffix: own("suffix") }
    }
}

/// The conditions of a panel: a query in Lucene syntax, and filters in the query DSL.
#[derive(Clone, Debug, Default)]
struct Where {
    query: String,
    filter: Vec<Value>,
}

impl Where {
    fn and(mut self, other: Where) -> Where {
        self.query = both(&self.query, &other.query);
        self.filter.extend(other.filter);
        self
    }

    fn write(self, panel: &mut Value) {
        if !self.query.is_empty() {
            panel["query"] = json!(self.query);
        }
        if !self.filter.is_empty() {
            panel["filter"] = json!(self.filter);
        }
    }
}

fn both(a: &str, b: &str) -> String {
    match (a.is_empty(), b.is_empty()) {
        (true, _) => b.to_string(),
        (_, true) => a.to_string(),
        _ => format!("({a}) AND ({b})"),
    }
}

pub fn import(text: &str) -> Result<Import> {
    let mut r = Reader { objects: HashMap::new(), notes: Vec::new() };
    let mut order = Vec::new();
    let bad = |n: usize, why: &str| EsError::bad("parsing_exception", format!("line {}: {why}", n + 1));
    // The dashboards that come with Beats 7 are one JSON document each.
    let whole = serde_json::from_str::<Value>(text).ok().filter(|v| v["objects"].is_array());
    let mut objects = whole.map_or_else(Vec::new, |v| list(&v["objects"]).to_vec());
    if objects.is_empty() {
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.trim().is_empty()) {
            objects.push(serde_json::from_str(line).map_err(|e| bad(n, &e.to_string()))?);
        }
    }
    for (n, v) in objects.into_iter().enumerate().filter(|(_, v)| v.get("exportedCount").is_none()) {
        let (Some(ty), Some(id)) = (v["type"].as_str(), v["id"].as_str()) else {
            return Err(bad(n, "not a saved object of Kibana").into());
        };
        let key = (ty.to_string(), id.to_string());
        order.push(key.clone());
        r.objects.insert(key, v);
    }
    let mut out = Import::default();
    for key in order.iter().filter(|k| k.0 == "dashboard") {
        let d = r.objects[key].clone();
        let v = r.dashboard(&d, &mut out.notes);
        out.dashboards.push((format!("kibana-{}", key.1), v));
    }
    if out.dashboards.is_empty() {
        // Single panels are of use as well.
        let kinds = ["lens", "visualization", "search"];
        let title = "Imported from Kibana";
        let mut panels = Vec::new();
        for (ty, id) in order.iter().filter(|k| kinds.contains(&k.0.as_str())) {
            let o = r.objects[&(ty.clone(), id.clone())].clone();
            let found = r.panel(ty, &o["attributes"], refs(&o), &Value::Null);
            r.collect(title, &name(&o["attributes"]), 3.0, found, &mut panels, &mut out.notes);
        }
        if !panels.is_empty() {
            out.dashboards.push(("kibana-panels".into(), json!({"title": title, "panels": panels})));
        }
    }
    if out.dashboards.is_empty() && out.notes.is_empty() {
        let m = "there is no dashboard in this file: export one with its related objects in Kibana, under Saved Objects";
        return Err(EsError::bad("illegal_argument_exception", m).into());
    }
    Ok(out)
}

fn refs(o: &Value) -> &[Value] {
    o["references"].as_array().map_or(&[], Vec::as_slice)
}

fn name(attributes: &Value) -> String {
    attributes["title"].as_str().unwrap_or_default().to_string()
}

fn list(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}

/// Attributes often hold JSON as text.
fn inner(v: &Value) -> Value {
    match v {
        Value::String(s) => serde_json::from_str(s).unwrap_or_default(),
        v => v.clone(),
    }
}

fn text(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

impl Reader {
    fn note(&mut self, m: impl Into<String>) {
        let m = m.into();
        if !self.notes.contains(&m) {
            self.notes.push(m);
        }
    }

    fn dashboard(&mut self, d: &Value, notes: &mut Vec<Note>) -> Value {
        let a = &d["attributes"];
        let title = name(a);
        let mut out = json!({"title": title});
        let source = inner(&a["kibanaSavedObjectMeta"]["searchSourceJSON"]);
        match self.conditions(&source) {
            Ok(w) => {
                w.write(&mut out);
                if is_lucene(&source) {
                    out["operator"] = json!("OR");
                }
            }
            Err(e) => notes.push(Note {
                dashboard: title.clone(),
                panel: String::new(),
                text: format!("the filter of the dashboard was left out: {e}"),
                skipped: false,
            }),
        }
        if let (Some(from), true) = (text(&a["timeFrom"]), a["timeRestore"] == true) {
            out["range"] = json!({"from": from, "to": text(&a["timeTo"]).unwrap_or("now")});
        }
        if let Some(d) = text(&a["description"]) {
            out["description"] = json!(d);
        }
        let mut list = inner(&a["panelsJSON"]).as_array().cloned().unwrap_or_default();
        // Kibana 5 had 12 columns, later versions have 48.
        let place = |p: &Value, k: &str| {
            let old = match k {
                "x" => "col",
                "y" => "row",
                _ => "size_x",
            };
            p["gridData"][k].as_i64().or(p[old].as_i64().map(|n| n * 4)).unwrap_or(0)
        };
        list.sort_by_key(|p| (place(p, "y"), place(p, "x")));
        let mut panels = Vec::new();
        for (at, p) in list.iter().enumerate() {
            let own = &p["embeddableConfig"];
            let mut ty = p["type"].as_str().unwrap_or_default().to_string();
            let by_value = [&own["attributes"], &own["savedVis"]].into_iter().find(|v| v.is_object());
            // The object may be in the panel, or be a reference to one of the file.
            let mut missing = false;
            let (attributes, references) = if let Some(v) = by_value {
                let mut l = refs(v).to_vec();
                let pre = format!("{}:", p["panelIndex"].as_str().unwrap_or_default());
                l.extend(refs(d).iter().filter_map(|r| {
                    let n = r["name"].as_str()?.strip_prefix(&pre)?;
                    Some(json!({"name": n, "id": r["id"], "type": r["type"]}))
                }));
                (v.clone(), l)
            } else {
                let found = refs(d).iter().find(|r| {
                    let n = r["name"].as_str().unwrap_or_default();
                    p["panelRefName"].as_str().is_some_and(|x| n == x || n.ends_with(&format!(":{x}")))
                });
                let at = found.unwrap_or(p);
                let key = |f: &str| at[f].as_str().unwrap_or_default().to_string();
                if found.is_some() || ty.is_empty() {
                    ty = key("type");
                }
                match self.objects.get(&(key("type"), key("id"))) {
                    Some(o) => (o["attributes"].clone(), refs(o).to_vec()),
                    None => {
                        missing = found.is_some();
                        (Value::Null, vec![])
                    }
                }
            };
            let shown = [&p["title"], &own["title"], &attributes["title"]].into_iter().find_map(text);
            // An empty title is there to be hidden.
            let shown = shown.unwrap_or_default().to_string();
            let width = (place(p, "w") as f64 / 4.0).round() / 2.0;
            let found = match missing {
                true => {
                    Err("the object is not in the file, export the dashboard with its related objects".into())
                }
                false => self.panel(&ty, &attributes, &references, own),
            };
            let named = if shown.is_empty() { format!("Panel {} ({ty})", at + 1) } else { shown.clone() };
            let first = panels.len();
            self.collect(&title, &named, width, found, &mut panels, notes);
            if !shown.is_empty() {
                let several = panels.len() - first > 1;
                for p in &mut panels[first..] {
                    p["title"] = match p["title"].as_str() {
                        Some(t) if several && !t.is_empty() => json!(format!("{shown}: {t}")),
                        _ => json!(shown),
                    };
                }
            }
        }
        if a.get("controlGroupInput").is_some_and(|c| !list_of_controls(c).is_empty()) {
            notes.push(Note {
                dashboard: title,
                panel: String::new(),
                text: "the controls were left out: use the filter above the dashboard".into(),
                skipped: false,
            });
        }
        out["panels"] = json!(panels);
        out
    }

    /// Adds converted panels, and says what happened to them.
    fn collect(
        &mut self,
        dashboard: &str,
        panel: &str,
        width: f64,
        found: Result<Vec<Value>, Refused>,
        out: &mut Vec<Value>,
        notes: &mut Vec<Note>,
    ) {
        let mut say = |text: String, skipped| {
            notes.push(Note { dashboard: dashboard.into(), panel: panel.into(), text, skipped })
        };
        let differences = std::mem::take(&mut self.notes);
        match found {
            Err(e) => say(e, true),
            Ok(l) => {
                differences.into_iter().for_each(|n| say(n, false));
                let width = width.clamp(1.0, 6.0);
                out.extend(l.into_iter().map(|mut p| {
                    p["width"] = json!(width);
                    if text(&p["title"]).is_none() {
                        p["title"] = json!(described(&p).unwrap_or(panel.to_string()));
                    }
                    p
                }));
            }
        }
    }

    fn panel(&mut self, ty: &str, a: &Value, refs: &[Value], own: &Value) -> Result<Vec<Value>, Refused> {
        self.notes.clear();
        let mut l = match ty {
            "lens" => self.lens(a, refs)?,
            "visualization" => self.visualization(a, refs)?,
            "search" => self.saved_search(a, refs)?,
            "map" => return Err("maps are not supported".into()),
            "" => return Err("the panel has no type".into()),
            t => return Err(format!("panels of the type [{t}] are not supported")),
        };
        l.iter_mut().for_each(used_fields);
        if is_lucene(a) {
            l.iter_mut().for_each(|p| p["operator"] = json!("OR"));
        }
        let range = &own["timeRange"];
        if let Some(from) = text(&range["from"]) {
            l.iter_mut().for_each(|p| p["range"] = json!({"from": from, "to": range["to"]}));
        }
        Ok(l)
    }

    /// The table of documents of a saved search.
    fn saved_search(&mut self, a: &Value, refs: &[Value]) -> Result<Vec<Value>, Refused> {
        let source = inner(&a["kibanaSavedObjectMeta"]["searchSourceJSON"]);
        let view = self.view_of(&source, refs)?;
        let columns: Vec<&str> = list(&a["columns"]).iter().filter_map(Value::as_str).collect();
        let columns: Vec<&str> = columns.into_iter().filter(|c| *c != "_source" && *c != view.time).collect();
        let mut p = json!({"type": "docs", "title": name(a), "columns": columns});
        let sort = list(&a["sort"]);
        // One pair, or a list of pairs.
        let pairs =
            if sort.first().is_some_and(Value::is_string) { vec![a["sort"].clone()] } else { sort.to_vec() };
        let pairs = pairs.iter().filter(|s| s[0].as_str() != Some(&view.time) || s[1] != "desc");
        let sort: Vec<Value> = pairs.filter_map(|s| Some(json!({s[0].as_str()?: s[1]}))).collect();
        if !sort.is_empty() {
            p["sort"] = json!(sort);
        }
        self.conditions(&source)?.write(&mut p);
        Ok(vec![view.write(p)])
    }

    /// The data view a search source names, directly or by reference.
    fn view_of(&self, source: &Value, refs: &[Value]) -> Result<View, Refused> {
        let by_name = source["indexRefName"].as_str().and_then(|n| refs.iter().find(|r| r["name"] == n));
        let id = by_name.and_then(|r| r["id"].as_str()).or_else(|| source["index"].as_str());
        if source["index"].is_object() {
            return Ok(View::read(&source["index"]));
        }
        let id = id.ok_or("it does not say which data view it uses")?;
        self.view(id)
    }

    fn view(&self, id: &str) -> Result<View, Refused> {
        match self.objects.get(&("index-pattern".to_string(), id.to_string())) {
            Some(o) => Ok(View::read(&o["attributes"])),
            // Data views that Beats made are named like their indices.
            None if id.contains(['*', ',']) => {
                Ok(View { index: id.into(), time: "@timestamp".into(), ..View::default() })
            }
            None => Err(format!("the data view [{id}] is not in the file, export the related objects too")),
        }
    }

    /// The query and the filters of a search source or a Lens state.
    fn conditions(&self, source: &Value) -> Result<Where, Refused> {
        let query = lucene(&source["query"])?;
        let all = [&source["filter"], &source["filters"]].into_iter().find(|f| f.is_array());
        let mut filter = Vec::new();
        for f in all.map_or(&[][..], |f| list(f)) {
            filter.extend(pill(f)?);
        }
        Ok(Where { query, filter })
    }
}

/// Keeps only the runtime fields that a panel uses, without what is only for people.
fn used_fields(p: &mut Value) {
    let Some(Value::Object(all)) = p.as_object_mut().and_then(|p| p.remove("runtime")) else {
        return;
    };
    let used = p.to_string();
    let mut kept = Map::new();
    for (n, mut f) in all.into_iter().filter(|(n, _)| used.contains(n.as_str())) {
        if let Some(f) = f.as_object_mut() {
            f.retain(|k, _| ["type", "script", "fields", "format"].contains(&k.as_str()));
            if f.get("format").is_some_and(|x| !x.is_string()) {
                f.remove("format");
            }
        }
        kept.insert(n, f);
    }
    if !kept.is_empty() {
        p["runtime"] = json!(kept);
    }
}

/// What a panel without a title shows.
fn described(p: &Value) -> Option<String> {
    let value = text(&p["values"][0]["name"])?;
    Some(match list(&p["groups"]).last().and_then(|g| text(&g["name"])) {
        Some(by) => format!("{value} by {by}"),
        None => value.to_string(),
    })
}

fn list_of_controls(c: &Value) -> Vec<Value> {
    let panels = inner(&c["panelsJSON"]);
    panels.as_object().map(|o| o.values().cloned().collect()).unwrap_or_default()
}

impl View {
    fn read(a: &Value) -> View {
        let formats = inner(&a["fieldFormatMap"]);
        let formats = formats.as_object().into_iter().flatten();
        View {
            index: a["title"].as_str().unwrap_or("*").to_string(),
            time: a["timeFieldName"].as_str().unwrap_or_default().to_string(),
            runtime: inner(&a["runtimeFieldMap"]).as_object().cloned().unwrap_or_default(),
            formats: formats
                .filter_map(|(k, f)| Some((k.clone(), Format::read(f["id"].as_str()?, &f["params"]))))
                .collect(),
        }
    }

    /// Adds the indices, and what is needed to search them.
    fn write(&self, mut p: Value) -> Value {
        p["index"] = json!(self.index);
        if self.time != "@timestamp" {
            p["time"] = json!(self.time);
        }
        if !self.runtime.is_empty() {
            p["runtime"] = json!(self.runtime);
        }
        p
    }

    fn format(&self, field: &str) -> Format {
        self.formats.get(field).cloned().unwrap_or_default()
    }
}

/// Whether a query was written in Lucene syntax, where Kibana reads `a b` as "a or b". Queries
/// that are translated from its own language say what they mean.
fn is_lucene(v: &Value) -> bool {
    match v {
        Value::Object(o) => o.get("language").is_some_and(|l| l == "lucene") || o.values().any(is_lucene),
        Value::Array(l) => l.iter().any(is_lucene),
        // The content of a saved object is JSON inside of JSON.
        Value::String(s) if s.starts_with(['{', '[']) => is_lucene(&inner(v)),
        _ => false,
    }
}

/// `{query, language}` in Lucene syntax.
fn lucene(q: &Value) -> Result<String, Refused> {
    match q {
        Value::Null => Ok(String::new()),
        // Before Kibana 6.
        Value::String(s) => Ok(s.trim().to_string()),
        q => match (&q["query"], q["language"].as_str()) {
            (Value::String(s), Some("lucene")) if s.trim() == "*" => Ok(String::new()),
            (Value::String(s), Some("lucene")) => Ok(s.trim().to_string()),
            (Value::String(s), _) => kql::to_lucene(s),
            (Value::Null, _) if q.get("esql").is_some() => Err("ES|QL is not supported".into()),
            (Value::Null, _) => Ok(String::new()),
            (v, _) if v["query_string"]["query"].is_string() => {
                Ok(v["query_string"]["query"].as_str().unwrap_or_default().to_string())
            }
            _ => Err("its query is in a form that is not supported".into()),
        },
    }
}

/// A filter from the bar below the query, as query DSL.
fn pill(f: &Value) -> Result<Option<Value>, Refused> {
    let meta = &f["meta"];
    if meta["disabled"] == true {
        return Ok(None);
    }
    let mut q = if meta["type"] == "combined" {
        let parts = list(&meta["params"]).iter().filter_map(|p| pill(p).transpose());
        let parts = parts.collect::<Result<Vec<_>, _>>()?;
        match meta["relation"].as_str() {
            Some("OR") => json!({"bool": {"should": parts, "minimum_should_match": 1}}),
            _ => json!({"bool": {"filter": parts}}),
        }
    } else if f["query"].is_object() {
        f["query"].clone()
    } else {
        let kinds =
            ["exists", "range", "match_phrase", "match", "bool", "term", "terms", "query_string", "script"];
        let k = kinds.iter().find(|k| f[**k].is_object()).ok_or("one of its filters is not supported")?;
        json!({*k: f[*k]})
    };
    // What Kibana does as well: this form is older than `match_phrase`.
    let phrase = q["match"].as_object().and_then(|m| {
        let (k, v) = m.iter().next()?;
        (v["type"] == "phrase").then(|| json!({"match_phrase": {k: v["query"]}}))
    });
    q = phrase.unwrap_or(q);
    if meta["negate"] == true {
        q = json!({"bool": {"must_not": [q]}});
    }
    Ok(Some(q))
}

/// One number of a panel: aggregations with names, and a formula over them.
#[derive(Clone, Debug, Default)]
struct Number {
    name: String,
    parts: Map<String, Value>,
    math: Value,
    format: Format,
    /// How the values of all groups become one: `sum`, `mean`, `min`, `max` or `overall_sum`.
    combine: Option<String>,
}

impl Number {
    fn part(name: impl Into<String>, metric: Value) -> Number {
        let mut n = Number { name: name.into(), ..Default::default() };
        n.math = n.add(metric);
        n
    }

    /// Another aggregation. Returns its name, which is a formula too.
    fn add(&mut self, metric: Value) -> Value {
        let same = self.parts.iter().find(|(_, v)| **v == metric).map(|(k, _)| k.clone());
        let k = same.unwrap_or_else(|| {
            let k = format!("p{}", self.parts.len());
            self.parts.insert(k.clone(), metric);
            k
        });
        json!(k)
    }

    /// Whether buckets can be sorted by it.
    fn simple(&self) -> bool {
        self.math.is_string()
            && self.parts.values().all(|p| p.get("shift").is_none() && p["metric"] != "last")
    }

    fn json(&self) -> Value {
        let mut v = json!({"name": self.name, "parts": self.parts, "math": self.math});
        let f = &self.format;
        for (k, x) in [("format", &f.kind), ("prefix", &f.prefix), ("suffix", &f.suffix)] {
            if !x.is_empty() {
                v[k] = json!(x);
            }
        }
        if let Some(c) = &self.combine {
            v["combine"] = json!(c);
        }
        v
    }
}

fn numbers(l: &[Number]) -> Value {
    l.iter().map(Number::json).collect()
}

/// A call in a formula, as the browser reads it.
fn call(f: &str, args: Vec<Value>) -> Value {
    json!({"fn": f, "args": args})
}

/// The kind of chart for values over time. Values that do not add up are never stacked.
fn over_time(style: &str, values: usize) -> &'static str {
    let bars = style.contains("bar") || style.contains("histogram");
    let stacked = style.contains("stacked");
    if bars && (values == 1 || stacked) {
        "bar"
    } else {
        "line"
    }
}

#[cfg(test)]
mod tests;
