//! Panels made with the time series visual builder, which most dashboards of Metricbeat use.

use serde_json::{json, Value};

use super::{both, call, formula, list, lucene, numbers, text, Format, Number, Reader, Refused, View};

impl Reader {
    pub fn tsvb(&mut self, p: &Value, refs: &[Value]) -> Result<Vec<Value>, Refused> {
        let kind = p["type"].as_str().unwrap_or("timeseries");
        if kind == "markdown" {
            return Ok(vec![json!({"type": "text", "text": p["markdown"]})]);
        }
        let of =
            refs.iter().find(|r| p["index_pattern_ref_name"] == r["name"]).and_then(|r| r["id"].as_str());
        let named = [&p["index_pattern"], &p["default_index_pattern"]].into_iter().find_map(text);
        let mut view = match of.or(p["index_pattern"]["id"].as_str()) {
            Some(id) => self.view(id)?,
            None => View {
                index: named.ok_or("it does not say which indices it uses")?.into(),
                time: "@timestamp".into(),
                ..View::default()
            },
        };
        if let Some(t) = [&p["time_field"], &p["default_timefield"]].into_iter().find_map(text) {
            view.time = t.to_string();
        }
        let all = lucene(&p["filter"])?;
        let series: Vec<&Value> = list(&p["series"]).iter().filter(|s| s["hidden"] != true).collect();
        let (timed, ty) = match kind {
            "timeseries" => {
                let bars = series.iter().all(|s| s["chart_type"] == "bar");
                (true, if bars && series.len() == 1 { "bar" } else { "line" })
            }
            "metric" | "gauge" => (false, "metric"),
            "top_n" => (false, "top"),
            "table" => (false, "table"),
            k => return Err(format!("charts of the type [{k}] are not supported")),
        };
        if p["annotations"].as_array().is_some_and(|a| !a.is_empty()) {
            self.note("without its annotations");
        }
        // Everything but charts shows the newest value, not one for the whole time range.
        let last = !timed && p["time_range_mode"] != "entire_time_range";
        if last && kind == "table" {
            self.note("it shows values of the whole time range instead of the newest ones");
        }
        let last = last && kind != "table";
        let time = json!({"time": view.time, "name": view.time});
        let mut base: Vec<Value> = Vec::new();
        if timed {
            base.push(time);
        }
        if let (false, Some(f)) = (timed, text(&p["pivot_id"])) {
            let size =
                p["pivot_rows"].as_u64().or_else(|| p["pivot_rows"].as_str()?.parse().ok()).unwrap_or(10);
            base.push(json!({"field": f, "name": text(&p["pivot_label"]).unwrap_or(f), "size": size.clamp(1, 1000)}));
        }
        let mut out = Vec::new();
        let mut plain = Vec::new();
        for s in &series {
            let mut n = number(s)?;
            let filter = if s["split_mode"] == "filter" || s["filter"].is_object() {
                lucene(&s["filter"])?
            } else {
                String::new()
            };
            let group = match s["split_mode"].as_str() {
                Some("terms") => {
                    let f = text(&s["terms_field"]).or(match list(&s["terms_field"]) {
                        [one] => text(one),
                        _ => None,
                    });
                    let f = f.ok_or("groups of several fields are not supported")?;
                    let size = s["terms_size"]
                        .as_u64()
                        .or_else(|| s["terms_size"].as_str()?.parse().ok())
                        .unwrap_or(10);
                    let mut g = json!({"field": f, "name": f, "size": size.clamp(1, 1000)});
                    match text(&s["terms_order_by"]) {
                        Some("_key" | "_term") => g["sort"] = json!("key"),
                        Some("_count") | None => {}
                        Some(_) if n.simple() => g["value"] = json!(0),
                        Some(_) => {}
                    }
                    if s["terms_direction"] == "asc" {
                        g["asc"] = json!(true);
                    }
                    Some(g)
                }
                Some("filters") => {
                    let l = list(&s["split_filters"]).iter().map(|f| {
                        let q = lucene(&f["filter"])?;
                        Ok(json!({"name": text(&f["label"]).unwrap_or(&q), "query": q}))
                    });
                    Some(json!({"name": "", "filters": l.collect::<Result<Vec<_>, Refused>>()?}))
                }
                _ => None,
            };
            match group {
                None => {
                    for part in n.parts.values_mut().filter(|_| !filter.is_empty()) {
                        let q = both(&filter, part["query"].as_str().unwrap_or_default());
                        part["query"] = json!(q);
                    }
                    plain.push(n);
                }
                Some(g) => {
                    // Several numbers of the same groups, added up, are lines of one chart.
                    let same = |q: &&mut Value| {
                        n.combine.is_some()
                            && q["values"][0].get("combine").is_some()
                            && q["groups"].as_array().and_then(|l| l.last()) == Some(&g)
                            && q["query"].as_str().unwrap_or_default() == both(&all, &filter)
                    };
                    if let Some(q) = out.last_mut().filter(same) {
                        if let Some(l) = q["values"].as_array_mut() {
                            l.push(n.json());
                            q.as_object_mut().map(|q| q.remove("title"));
                        }
                        continue;
                    }
                    let groups: Vec<Value> = base.iter().cloned().chain([g]).collect();
                    let ty = if ty == "metric" && n.combine.is_none() { "top" } else { ty };
                    let mut q =
                        json!({"type": ty, "values": numbers(std::slice::from_ref(&n)), "groups": groups});
                    if series.len() > 1 {
                        q["title"] = json!(n.name);
                    }
                    let filter = both(&all, &filter);
                    if !filter.is_empty() {
                        q["query"] = json!(filter);
                    }
                    out.push(view.write(q));
                }
            }
        }
        if !plain.is_empty() {
            // Names on the left, one bar for each value.
            let ty = if ty == "top" && base.is_empty() { "metric" } else { ty };
            let mut q = json!({"type": ty, "values": numbers(&plain)});
            if !base.is_empty() {
                q["groups"] = json!(base);
            }
            if !all.is_empty() {
                q["query"] = json!(all);
            }
            out.insert(0, view.write(q));
        }
        if out.is_empty() {
            return Err("it shows no value".into());
        }
        if last {
            out.iter_mut().for_each(|p| p["last"] = json!(true));
        }
        Ok(out)
    }
}

/// The number of a series: its last metric, which may start from earlier ones.
fn number(s: &Value) -> Result<Number, Refused> {
    let metrics = list(&s["metrics"]);
    let mut n = Number::default();
    let metrics = match metrics.split_last() {
        Some((m, rest)) if m["type"] == "series_agg" => {
            let f = m["function"].as_str().unwrap_or_default();
            if !["sum", "mean", "min", "max", "overall_sum"].contains(&f) {
                return Err(format!("adding up series by [{f}] is not supported"));
            }
            n.combine = Some(f.to_string());
            rest
        }
        _ => metrics,
    };
    let last = metrics.last().ok_or("one of its series has no metric")?;
    n.math = metric(last, metrics, &mut n, 0)?;
    n.name = text(&s["label"]).map_or_else(
        || match (last["type"].as_str(), text(&last["field"])) {
            (Some("count") | None, _) | (_, None) => "Count".to_string(),
            (Some(t), Some(f)) => format!("{t} of {f}"),
        },
        str::to_string,
    );
    n.format = Format::read(s["formatter"].as_str().unwrap_or_default(), &Value::Null);
    if let Some((before, after)) = s["value_template"].as_str().and_then(|t| t.split_once("{{value}}")) {
        n.format.prefix = before.to_string();
        n.format.suffix = after.to_string();
    }
    Ok(n)
}

fn metric(m: &Value, all: &[Value], n: &mut Number, depth: usize) -> Result<Value, Refused> {
    if depth > 20 {
        return Err("its metrics are nested too deeply".into());
    }
    let ty = m["type"].as_str().unwrap_or_default();
    let field = m["field"].as_str().unwrap_or_default();
    // Pipeline metrics name another metric in the place of a field.
    let source = |n: &mut Number| {
        let s = all.iter().find(|x| x["id"] == field).ok_or("the metric it starts from is missing")?;
        metric(s, all, n, depth + 1)
    };
    let per = |v: Value| match text(&m["unit"]) {
        Some(u) => call("per", vec![v, json!(u.trim_start_matches('1'))]),
        None => v,
    };
    Ok(match ty {
        "count" => n.add(json!({"metric": "count"})),
        "avg" | "sum" | "min" | "max" | "cardinality" | "value_count" => {
            n.add(json!({"metric": ty, "field": field}))
        }
        "std_deviation" => n.add(json!({"metric": ty, "field": field})),
        "percentile" => {
            let q = &m["percentiles"][0]["value"];
            let q = q.as_f64().or_else(|| q.as_str()?.parse().ok()).unwrap_or(50.0);
            if list(&m["percentiles"]).len() > 1 {
                return Err("several percentiles in one series are not supported".into());
            }
            n.add(json!({"metric": format!("p{q}"), "field": field}))
        }
        "filter_ratio" => {
            let base = match text(&m["metric_agg"]) {
                Some("count") | None => json!({"metric": "count"}),
                Some(a @ ("avg" | "sum" | "min" | "max" | "cardinality" | "value_count")) => {
                    json!({"metric": a, "field": field})
                }
                Some(a) => return Err(format!("ratios of [{a}] are not supported")),
            };
            let mut one = |k: &str| {
                let mut part = base.clone();
                let q = lucene(&m[k])?;
                if !q.is_empty() && q != "*" {
                    part["query"] = json!(q);
                }
                Ok::<_, Refused>(n.add(part))
            };
            let (a, b) = (one("numerator")?, one("denominator")?);
            call("divide", vec![a, b])
        }
        "calculation" => {
            let mut known = Vec::new();
            for v in list(&m["variables"]) {
                let (Some(name), id) = (text(&v["name"]), &v["field"]) else { continue };
                let s = all.iter().find(|x| x["id"] == *id).ok_or("the metric it starts from is missing")?;
                known.push((name, metric(s, all, n, depth + 1)?));
            }
            let var = |name: &str| known.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone());
            formula::parse(m["script"].as_str().unwrap_or_default(), &var)?
        }
        "derivative" => per(call("differences", vec![source(n)?])),
        "positive_rate" => per(call("counter_rate", vec![n.add(json!({"metric": "max", "field": field}))])),
        "positive_only" => call("pick_max", vec![source(n)?, json!(0)]),
        "cumulative_sum" => call("cumulative_sum", vec![source(n)?]),
        "moving_average" => {
            let w = m["window"].as_u64().or_else(|| m["window"].as_str()?.parse().ok()).unwrap_or(5);
            call("moving_average", vec![source(n)?, json!(w)])
        }
        "static" => {
            let v = m["value"].as_f64().or_else(|| m["value"].as_str()?.parse().ok());
            json!(v.ok_or("its fixed value is not a number")?)
        }
        t => return Err(format!("the metric [{t}] is not supported")),
    })
}
