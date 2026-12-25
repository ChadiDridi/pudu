//! Panels made with Lens.

use serde_json::{json, Map, Value};

use super::{call, inner, list, lucene, numbers, over_time, text, Format, Number, Reader, Refused, View};

/// Functions of formulas that the browser computes from the values of a bucket.
const PLAIN: [&str; 26] = [
    "add", "subtract", "multiply", "divide", "abs", "cbrt", "ceil", "clamp", "cube", "defaults", "exp",
    "fix", "floor", "log", "mod", "pick_max", "pick_min", "pow", "round", "sqrt", "square", "gt", "gte",
    "lt", "lte", "eq",
];

/// Functions that look at the other buckets as well.
const ACROSS: [&str; 8] = [
    "cumulative_sum",
    "differences",
    "counter_rate",
    "moving_average",
    "overall_sum",
    "overall_average",
    "overall_min",
    "overall_max",
];

struct Layer<'a> {
    columns: &'a Value,
    order: Vec<&'a str>,
    view: View,
}

impl Reader {
    pub fn lens(&mut self, a: &Value, refs: &[Value]) -> Result<Vec<Value>, Refused> {
        let state = &a["state"];
        let vis = &state["visualization"];
        let kind = a["visualizationType"].as_str().unwrap_or_default();
        let sources = &state["datasourceStates"];
        let layers = [&sources["formBased"], &sources["indexpattern"]]
            .into_iter()
            .find_map(|s| s["layers"].as_object());
        let Some(layers) = layers.filter(|l| !l.is_empty()) else {
            return Err("only Lens panels made from a data view are supported, not ES|QL".into());
        };
        let filter = self.conditions(state)?;
        let open = |r: &Reader, id: &Value| -> Result<Layer, Refused> {
            let id = id.as_str().or_else(|| layers.keys().next().map(String::as_str)).unwrap_or_default();
            let l = layers.get(id).ok_or("one of its layers is missing")?;
            let want = [
                format!("indexpattern-datasource-layer-{id}"),
                "indexpattern-datasource-current-indexpattern".into(),
            ];
            let all = refs.iter().chain(list(&state["internalReferences"]));
            let all: Vec<&Value> = all.collect();
            let found = want
                .iter()
                .find_map(|w| all.iter().find(|r| r["name"] == w.as_str()))
                .and_then(|r| r["id"].as_str());
            let view =
                found.or(l["indexPatternId"].as_str()).ok_or("it does not say which data view it uses")?;
            let view = match state["adHocDataViews"].get(view) {
                Some(v) => {
                    let mut v = v.clone();
                    // An object here, and text in saved data views.
                    if v["fieldFormats"].is_object() {
                        v["fieldFormatMap"] = v["fieldFormats"].clone();
                    }
                    View::read(&v)
                }
                None => r.view(view)?,
            };
            let order = list(&l["columnOrder"]).iter().filter_map(Value::as_str).collect();
            Ok(Layer { columns: &l["columns"], order, view })
        };
        let mut out = Vec::new();
        match kind {
            "lnsMetric" | "lnsLegacyMetric" | "lnsGauge" => {
                let l = open(self, &vis["layerId"])?;
                let ids = [&vis["metricAccessor"], &vis["accessor"], &vis["secondaryMetricAccessor"]];
                let ids: Vec<&str> = ids.into_iter().filter_map(text).collect();
                let by = text(&vis["breakdownByAccessor"]);
                let shown = if by.is_some() { &ids[..ids.len().min(1)] } else { &ids };
                let ty = if by.is_some() { "top" } else { "metric" };
                out.push(l.panel(ty, by.as_slice(), shown)?);
                if text(&vis["maxAccessor"]).is_some() || text(&vis["goalAccessor"]).is_some() {
                    self.note("the value is shown without its goal or maximum");
                }
            }
            "lnsPie" => {
                for v in list(&vis["layers"]) {
                    let l = open(self, &v["layerId"])?;
                    let names = |k: &str| list(&v[k]).iter().filter_map(Value::as_str).collect::<Vec<_>>();
                    let mut by = names("primaryGroups");
                    by.extend(names("groups"));
                    by.extend(names("secondaryGroups"));
                    let mut metrics = names("metrics");
                    metrics.extend(text(&v["metric"]));
                    let ty = if metrics.len() > 1 { "table" } else { "top" };
                    out.push(l.panel(ty, &by, &metrics)?);
                }
                self.note("shown as bars, which are easier to compare than a pie");
            }
            "lnsTagcloud" => {
                let l = open(self, &vis["layerId"])?;
                let ids = (text(&vis["tagAccessor"]), text(&vis["valueAccessor"]));
                out.push(l.panel("top", ids.0.as_slice(), ids.1.as_slice())?);
                self.note("shown as bars instead of a tag cloud");
            }
            "lnsHeatmap" => {
                let l = open(self, &vis["layerId"])?;
                let by: Vec<&str> =
                    [&vis["yAccessor"], &vis["xAccessor"]].into_iter().filter_map(text).collect();
                out.push(l.panel("table", &by, text(&vis["valueAccessor"]).as_slice())?);
                self.note("shown as a table instead of a heat map");
            }
            "lnsDatatable" => {
                let l = open(self, &vis["layerId"])?;
                let columns = list(&vis["columns"]).iter().filter(|c| c["hidden"] != true);
                let columns: Vec<&str> = columns.filter_map(|c| c["columnId"].as_str()).collect();
                let bucket = |c: &&str| l.columns[*c]["isBucketed"] == true;
                // The order of the groups decides what the numbers mean, not that of the columns.
                let by: Vec<&str> = l.order.iter().copied().filter(bucket).collect();
                let shown: Vec<&str> =
                    columns.into_iter().filter(|c| l.columns.get(c).is_some() && !bucket(c)).collect();
                out.push(l.panel("table", &by, &shown)?);
                if list(&vis["columns"]).iter().any(|c| c["isTransposed"] == true) {
                    self.note("one of its groups is a column of rows instead of several columns");
                }
            }
            "lnsXY" => {
                for v in list(&vis["layers"]) {
                    match v["layerType"].as_str() {
                        Some("referenceLine") => self.note("without its reference lines"),
                        Some("annotations") => self.note("without its annotations"),
                        _ => {
                            let l = open(self, &v["layerId"])?;
                            self.xy(&l, v, &mut out)?;
                        }
                    }
                }
            }
            k => return Err(format!("Lens charts of the type [{k}] are not supported")),
        }
        if out.is_empty() {
            return Err("the panel is empty".into());
        }
        for p in &mut out {
            p.as_object_mut().map(|p| p.remove("scale"));
            filter.clone().write(p);
        }
        Ok(out)
    }

    fn xy(&mut self, l: &Layer, v: &Value, out: &mut Vec<Value>) -> Result<(), Refused> {
        let style = v["seriesType"].as_str().unwrap_or("line");
        let (x, split) = (text(&v["xAccessor"]), text(&v["splitAccessor"]));
        let timed = x.is_some_and(|x| l.columns[x]["operationType"] == "date_histogram");
        let right = |id: &&str| {
            list(&v["yConfig"]).iter().any(|y| y["forAccessor"] == **id && y["axisMode"] == "right")
        };
        let ids: Vec<&str> = list(&v["accessors"]).iter().filter_map(Value::as_str).collect();
        // Two scales in one chart suggest relations that are not there: one chart for each.
        let (second, first): (Vec<&str>, Vec<&str>) = ids.iter().partition(|i| right(i));
        if !first.is_empty() && !second.is_empty() {
            self.note("its two scales are two panels");
        }
        for (scale, ids) in [first, second].into_iter().enumerate().filter(|(_, l)| !l.is_empty()) {
            let by: Vec<&str> = x.into_iter().chain(split).collect();
            let ty = match (timed, by.len()) {
                (true, _) => over_time(style, ids.len()),
                (_, 0) => "metric",
                _ if ids.len() > 1 => "table",
                _ => "top",
            };
            let mut p = l.panel(ty, &by, &ids)?;
            if style.contains("percentage") {
                if timed {
                    p["percent"] = json!(true);
                } else {
                    self.note("it shows the values instead of percentages");
                }
            }
            p["scale"] = json!(scale);
            // Layers that only add another line belong in the same chart.
            let same = |q: &Value| {
                timed && ["index", "groups", "time", "percent", "scale"].iter().all(|k| q.get(k) == p.get(k))
            };
            let add = numbers_of(&p).to_vec();
            match out.last_mut().filter(|q| split.is_none() && same(q)) {
                Some(q) => {
                    if p["type"] == "line" || !style.contains("stacked") {
                        q["type"] = json!("line");
                    }
                    if let Some(l) = q["values"].as_array_mut() {
                        l.extend(add);
                    }
                }
                None => out.push(p),
            }
        }
        Ok(())
    }
}

fn numbers_of(p: &Value) -> &[Value] {
    list(&p["values"])
}

impl Layer<'_> {
    fn panel(&self, ty: &str, by: &[&str], ids: &[&str]) -> Result<Value, Refused> {
        let values = ids.iter().map(|id| self.number(id)).collect::<Result<Vec<_>, _>>()?;
        if values.is_empty() {
            return Err("it shows no value".into());
        }
        let groups = by.iter().map(|id| self.group(id, ids, &values)).collect::<Result<Vec<_>, _>>()?;
        let mut p = json!({"type": ty, "values": numbers(&values)});
        if !groups.is_empty() {
            p["groups"] = json!(groups);
        }
        if values.len() == 1 && groups.is_empty() {
            p["title"] = json!(values[0].name);
        }
        Ok(self.view.write(p))
    }

    fn number(&self, id: &str) -> Result<Number, Refused> {
        let c = &self.columns[id];
        let mut n =
            Number { name: c["label"].as_str().unwrap_or_default().to_string(), ..Default::default() };
        n.math = self.math(id, &mut n, 0)?;
        let own = &c["params"]["format"];
        let field = c["sourceField"].as_str().unwrap_or_default();
        // Counting a field says nothing about its values.
        let counts = ["count", "unique_count"].iter().any(|t| c["operationType"] == *t);
        n.format = match own["id"].as_str() {
            Some(id) => Format::read(id, &own["params"]),
            None if counts => Format::default(),
            None => self.view.format(field),
        };
        Ok(n)
    }

    /// The formula of a column over the aggregations of `n`.
    fn math(&self, id: &str, n: &mut Number, depth: usize) -> Result<Value, Refused> {
        let c = self.columns.get(id).ok_or("one of its columns is missing")?;
        if depth > 20 {
            return Err("its formula is nested too deeply".into());
        }
        let op = c["operationType"].as_str().unwrap_or_default();
        let source = || {
            let id = c["references"][0].as_str().map(str::to_string);
            id.ok_or("its formula has an error in Kibana, too".to_string())
        };
        let field = c["sourceField"].as_str().filter(|f| *f != "___records___");
        let metric = match op {
            "formula" => return self.math(&source()?, n, depth + 1),
            "math" => return self.tree(&c["params"]["tinymathAst"], n, depth + 1),
            "static_value" => {
                let v = &c["params"]["value"];
                let v = v.as_f64().or_else(|| v.as_str()?.parse().ok());
                return Ok(json!(v.ok_or("its fixed value is not a number")?));
            }
            op if ACROSS.contains(&op) => {
                let mut args = vec![self.math(&source()?, n, depth + 1)?];
                if op == "moving_average" {
                    args.push(json!(c["params"]["window"].as_u64().unwrap_or(5)));
                }
                return self.scaled(c, call(op, args));
            }
            "normalize_by_unit" => {
                let unit = c["params"]["unit"].clone();
                return Ok(call("per", vec![self.math(&source()?, n, depth + 1)?, unit]));
            }
            // The length of the time range, that of a bucket, and the current time.
            "time_range" | "interval" | "now" => return Ok(call(op, vec![])),
            "count" if field.is_none() => json!({"metric": "count"}),
            "count" => json!({"metric": "value_count"}),
            "unique_count" => json!({"metric": "cardinality"}),
            "average" => json!({"metric": "avg"}),
            "sum" | "min" | "max" => json!({"metric": op}),
            "median" => json!({"metric": "p50"}),
            "percentile" => {
                json!({"metric": format!("p{}", c["params"]["percentile"].as_f64().unwrap_or(95.0))})
            }
            "percentile_rank" => {
                json!({"metric": "rank", "value": c["params"]["value"].as_f64().unwrap_or(0.0)})
            }
            "standard_deviation" => json!({"metric": "std_deviation"}),
            "last_value" => {
                json!({"metric": "last", "sort": c["params"]["sortField"].as_str().unwrap_or(&self.view.time)})
            }
            _ => return Err(format!("the function [{op}] is not supported")),
        };
        let mut metric = metric;
        if let Some(f) = field {
            metric["field"] = json!(f);
        }
        let q = lucene(&c["filter"])?;
        if !q.is_empty() {
            metric["query"] = json!(q);
        }
        if let Some(s) = text(&c["timeShift"]) {
            let known =
                s.strip_suffix(['s', 'm', 'h', 'd', 'w', 'M', 'y']).is_some_and(|n| n.parse::<u32>().is_ok());
            if !known {
                return Err(format!("the time shift [{s}] is not supported"));
            }
            metric["shift"] = json!(s);
        }
        if let Some(s) = text(&c["reducedTimeRange"]) {
            if self.view.time.is_empty() {
                return Err("its data view has no time field".into());
            }
            metric["recent"] = json!(s);
        }
        let v = n.add(metric);
        self.scaled(c, v)
    }

    /// Values per second and the like.
    fn scaled(&self, c: &Value, v: Value) -> Result<Value, Refused> {
        Ok(match text(&c["timeScale"]) {
            Some(unit) => call("per", vec![v, json!(unit)]),
            None => v,
        })
    }

    /// A formula, as Kibana's parser left it.
    fn tree(&self, v: &Value, n: &mut Number, depth: usize) -> Result<Value, Refused> {
        if depth > 20 {
            return Err("its formula is nested too deeply".into());
        }
        match v {
            Value::Number(_) => Ok(v.clone()),
            Value::String(id) => self.math(id, n, depth + 1),
            v if v["type"] == "variable" => self.math(v["value"].as_str().unwrap_or_default(), n, depth + 1),
            v => {
                let f = v["name"].as_str().unwrap_or_default();
                if !PLAIN.contains(&f) && f != "ifelse" {
                    return Err(format!("the function [{f}] is not supported in formulas"));
                }
                let args = list(&v["args"]).iter().map(|a| self.tree(a, n, depth + 1));
                Ok(call(f, args.collect::<Result<_, _>>()?))
            }
        }
    }

    fn group(&self, id: &str, shown: &[&str], values: &[Number]) -> Result<Value, Refused> {
        let c = self.columns.get(id).ok_or("one of its groups is missing")?;
        let (field, p) = (&c["sourceField"], &c["params"]);
        let mut g = Map::new();
        g.insert("name".into(), c["label"].clone());
        match c["operationType"].as_str().unwrap_or_default() {
            "date_histogram" => {
                g.insert("time".into(), field.clone());
                if let Some(i) = text(&p["interval"]).filter(|i| *i != "auto") {
                    g.insert("interval".into(), json!(i));
                }
            }
            "terms" => {
                if !list(&p["secondaryFields"]).is_empty() {
                    return Err("groups of several fields are not supported".into());
                }
                g.insert("field".into(), field.clone());
                g.insert("size".into(), json!(p["size"].as_u64().unwrap_or(10).min(1000)));
                let asc = p["orderDirection"] == "asc";
                let by = &p["orderBy"];
                match by["type"].as_str() {
                    Some("alphabetical") => g.insert("sort".into(), json!("key")),
                    Some("column") => {
                        let at = shown.iter().position(|s| by["columnId"] == *s);
                        at.filter(|n| values[*n].simple()).and_then(|n| g.insert("value".into(), json!(n)))
                    }
                    Some("rare" | "significant") => {
                        return Err("groups of rare values are not supported".into())
                    }
                    _ => None,
                };
                if asc {
                    g.insert("asc".into(), json!(true));
                }
                if p["missingBucket"] == true {
                    g.insert("missing".into(), json!("(missing)"));
                }
                for k in ["include", "exclude"] {
                    match (list(&p[k]), p[format!("{k}IsRegex")] == true) {
                        ([], _) => {}
                        (l, false) => drop(g.insert(k.into(), json!(l))),
                        (l, true) => drop(g.insert(k.into(), l[0].clone())),
                    }
                }
            }
            "range" if p["type"] == "range" => {
                g.insert("field".into(), field.clone());
                g.insert("ranges".into(), ranges(&p["ranges"]));
            }
            "range" => {
                g.insert("field".into(), field.clone());
                let i = p["maxBars"].as_f64().map_or(json!("auto"), |_| json!("auto"));
                g.insert("histogram".into(), i);
            }
            "filters" => {
                let l = list(&p["filters"]).iter().map(|f| {
                    let q = lucene(&f["input"])?;
                    let shown = text(&f["label"]).or(text(&f["input"]["query"])).unwrap_or("All");
                    Ok(json!({"name": shown, "query": q}))
                });
                g.insert("filters".into(), l.collect::<Result<Vec<_>, Refused>>()?.into());
            }
            op => return Err(format!("groups of the type [{op}] are not supported")),
        }
        Ok(g.into())
    }
}

/// `[{from, to, label}]` with names for people.
pub fn ranges(v: &Value) -> Value {
    let one = |r: &Value| {
        let end = |k: &str| r[k].as_f64().or_else(|| r[k].as_str()?.parse().ok());
        let (from, to) = (end("from"), end("to"));
        let shown = |v: Option<f64>, open: &str| v.map_or(open.to_string(), |v| v.to_string());
        let name = match text(&r["label"]) {
            Some(l) => l.to_string(),
            None => format!("{} – {}", shown(from, "−∞"), shown(to, "∞")),
        };
        let mut o = json!({"name": name});
        for (k, v) in [("from", from), ("to", to)] {
            if let Some(v) = v {
                o[k] = json!(v);
            }
        }
        o
    };
    list(&inner(v)).iter().map(one).collect()
}
