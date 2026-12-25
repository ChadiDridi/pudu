//! Panels made with the editors before Lens.

use serde_json::{json, Map, Value};

use super::lens::ranges;
use super::{call, inner, list, lucene, numbers, over_time, text, Number, Reader, Refused, View};

impl Reader {
    pub fn visualization(&mut self, a: &Value, refs: &[Value]) -> Result<Vec<Value>, Refused> {
        // Saved objects hold text, panels with their own copy hold the content.
        let state = match a.get("visState") {
            Some(s) => inner(s),
            None => a.clone(),
        };
        let own = &state["data"];
        let source = match a.get("kibanaSavedObjectMeta") {
            Some(m) => inner(&m["searchSourceJSON"]),
            None => own["searchSource"].clone(),
        };
        let params = &state["params"];
        let kind = state["type"].as_str().unwrap_or_default();
        match kind {
            "markdown" => {
                let text = params["markdown"].as_str().unwrap_or_default();
                return Ok(vec![json!({"type": "text", "text": text})]);
            }
            "metrics" => {
                let w = self.conditions(&source)?;
                let mut l = self.tsvb(params, refs)?;
                l.iter_mut().for_each(|p| w.clone().write(p));
                return Ok(l);
            }
            "input_control_vis" => {
                return Err("controls are not supported, use the filter above the dashboard".into())
            }
            "region_map" | "tile_map" => return Err("maps are not supported".into()),
            "vega" => return Err("Vega charts are not supported".into()),
            "timelion" => return Err("Timelion charts are not supported".into()),
            _ => {}
        }
        // It may start from a saved search.
        let mut filter = self.conditions(&source)?;
        let id = refs.iter().find(|r| r["name"] == "search_0").and_then(|r| r["id"].as_str());
        let search = id.or(text(&a["savedSearchId"])).or(text(&own["savedSearchId"]));
        let view = match search {
            Some(id) => {
                let key = ("search".to_string(), id.to_string());
                let s = self.objects.get(&key).cloned().ok_or("its saved search is not in the file")?;
                let source = inner(&s["attributes"]["kibanaSavedObjectMeta"]["searchSourceJSON"]);
                filter = filter.and(self.conditions(&source)?);
                self.view_of(&source, super::refs(&s))?
            }
            None => self.view_of(&source, refs)?,
        };
        let aggs = state.get("aggs").unwrap_or(&own["aggs"]);
        let mut l = self.classic(kind, params, aggs, &view)?;
        l.iter_mut().for_each(|p| filter.clone().write(p));
        Ok(l)
    }

    fn classic(
        &mut self,
        kind: &str,
        params: &Value,
        aggs: &Value,
        view: &View,
    ) -> Result<Vec<Value>, Refused> {
        let on = list(aggs).iter().filter(|a| a["enabled"] != false);
        let is_metric = |a: &&Value| a["schema"].as_str().is_none_or(|s| s == "metric" || s == "secondary");
        let (metrics, buckets): (Vec<&Value>, Vec<&Value>) = on.partition(is_metric);
        if metrics.iter().any(|m| m["schema"] == "secondary") {
            return Err("the size of points is not supported".into());
        }
        let (mut values, mut ids) = (Vec::new(), Vec::new());
        for m in metrics.iter().filter(|m| m["hidden"] != true) {
            for n in number(m, aggs, view)? {
                ids.push(m["id"].as_str().unwrap_or_default());
                values.push(n);
            }
        }
        if values.is_empty() {
            return Err("it shows no value".into());
        }
        let time = |b: &&Value| b["type"] == "date_histogram";
        let chart = ["histogram", "line", "area", "horizontal_bar"].contains(&kind);
        // The x axis comes first, the lines of a chart after it.
        let mut by = buckets.clone();
        if chart {
            by.sort_by_key(|b| b["schema"] != "segment");
        }
        if by.iter().any(|b| b["schema"] == "split") && chart {
            self.note("its small charts are one chart");
        }
        let groups = by.iter().map(|b| group(b, &ids, &values)).collect::<Result<Vec<_>, _>>()?;
        let timed = chart && by.first().is_some_and(time);
        if timed && groups.len() > 2 {
            return Err("charts with more than one split are not supported".into());
        }
        let ty = match kind {
            "metric" | "gauge" | "goal" if groups.is_empty() => "metric",
            "metric" | "gauge" | "goal" => "top",
            "table" => "table",
            "heatmap" => {
                self.note("shown as a table instead of a heat map");
                "table"
            }
            "pie" | "tagcloud" => {
                self.note(if kind == "pie" {
                    "shown as bars, which are easier to compare than a pie"
                } else {
                    "shown as bars instead of a tag cloud"
                });
                "top"
            }
            _ if timed => {
                let style = params["seriesParams"][0]["type"].as_str().unwrap_or(kind);
                let mode = params["seriesParams"][0]["mode"].as_str().unwrap_or("stacked");
                over_time(&format!("{style} {mode}"), values.len())
            }
            _ if chart && groups.is_empty() => "metric",
            _ if chart => "top",
            k => return Err(format!("visualizations of the type [{k}] are not supported")),
        };
        let ty = if ty == "top" && values.len() > 1 { "table" } else { ty };
        let mut p = json!({"type": ty, "values": numbers(&values)});
        if !groups.is_empty() {
            p["groups"] = json!(groups);
        }
        if timed && params["valueAxes"][0]["scale"]["mode"] == "percentage" {
            p["percent"] = json!(true);
        }
        if values.len() == 1 && groups.is_empty() {
            p["title"] = json!(values[0].name);
        }
        Ok(vec![view.write(p)])
    }
}

/// What a metric of the old editors shows: several numbers for several percentiles.
fn number(m: &Value, all: &Value, view: &View) -> Result<Vec<Number>, Refused> {
    let (ty, p) = (m["type"].as_str().unwrap_or_default(), &m["params"]);
    let field = p["field"].as_str().unwrap_or_default();
    let named = |s: String| text(&p["customLabel"]).map_or(s, str::to_string);
    let one = |what: &str, metric: Value| {
        let mut n = Number::part(named(format!("{what} {field}")), metric);
        n.format = view.format(field);
        Ok(vec![n])
    };
    match ty {
        "count" => Ok(vec![Number::part(named("Count".into()), json!({"metric": "count"}))]),
        "avg" => one("Average", json!({"metric": "avg", "field": field})),
        "sum" => one("Sum of", json!({"metric": "sum", "field": field})),
        "min" => one("Min", json!({"metric": "min", "field": field})),
        "max" => one("Max", json!({"metric": "max", "field": field})),
        "median" => one("Median", json!({"metric": "p50", "field": field})),
        "value_count" => one("Count of", json!({"metric": "value_count", "field": field})),
        "cardinality" => {
            let n = Number::part(
                named(format!("Unique count of {field}")),
                json!({"metric": "cardinality", "field": field}),
            );
            Ok(vec![n])
        }
        "percentiles" => {
            let default = json!([1, 5, 25, 50, 75, 95, 99]);
            let l = p.get("percents").unwrap_or(&default);
            let l = list(l).iter().filter_map(|v| v.as_f64().or_else(|| v.as_str()?.parse().ok()));
            Ok(l.map(|q| {
                let name = format!("{q}th percentile of {}", named(field.to_string()));
                let mut n = Number::part(name, json!({"metric": format!("p{q}"), "field": field}));
                n.format = view.format(field);
                n
            })
            .collect())
        }
        "top_hits"
            if p["sortOrder"] != "asc"
                && p["size"].as_u64().or_else(|| p["size"].as_str()?.parse().ok()) == Some(1) =>
        {
            let sort = text(&p["sortField"]).unwrap_or(&view.time);
            one("Last", json!({"metric": "last", "field": field, "sort": sort}))
        }
        "derivative" | "cumulative_sum" | "moving_avg" => {
            let source = match p["metricAgg"].as_str() {
                Some("custom") | None => &p["customMetric"],
                Some(id) => {
                    list(all).iter().find(|a| a["id"] == id).ok_or("the metric it starts from is missing")?
                }
            };
            if source["type"] == ty {
                return Err(format!("[{ty}] of itself is not supported"));
            }
            let l = number(source, all, view)?.into_iter().map(|mut n| {
                let mut args = vec![n.math];
                let (f, what) = match ty {
                    "derivative" => ("differences", "Differences of"),
                    "cumulative_sum" => ("cumulative_sum", "Cumulative sum of"),
                    _ => ("moving_average", "Moving average of"),
                };
                if ty == "moving_avg" {
                    args.push(json!(p["window"].as_u64().unwrap_or(5)));
                }
                n.math = call(f, args);
                n.name = named(format!("{what} {}", n.name));
                n
            });
            Ok(l.collect())
        }
        t => Err(format!("the metric [{t}] is not supported")),
    }
}

fn group(b: &Value, ids: &[&str], values: &[Number]) -> Result<Value, Refused> {
    let (ty, p) = (b["type"].as_str().unwrap_or_default(), &b["params"]);
    let field = &p["field"];
    let mut g = Map::new();
    g.insert("name".into(), json!(text(&p["customLabel"]).or(field.as_str()).unwrap_or_default()));
    match ty {
        "date_histogram" => {
            g.insert("time".into(), field.clone());
            if let Some(i) = text(&p["interval"]).filter(|i| *i != "auto") {
                g.insert(
                    "interval".into(),
                    json!(if i == "custom" { p["customInterval"].as_str().unwrap_or(i) } else { i }),
                );
            }
        }
        "terms" => {
            g.insert("field".into(), field.clone());
            let size = p["size"].as_u64().or_else(|| p["size"].as_str()?.parse().ok()).unwrap_or(5);
            g.insert("size".into(), json!(size.clamp(1, 1000)));
            match p["orderBy"].as_str() {
                Some("_key" | "_term") => drop(g.insert("sort".into(), json!("key"))),
                Some("custom") => {
                    return Err("groups sorted by a value that is not shown are not supported".into())
                }
                Some(id) => {
                    if let Some(n) = ids.iter().position(|i| *i == id).filter(|n| values[*n].simple()) {
                        g.insert("value".into(), json!(n));
                    }
                }
                None => {}
            }
            if p["order"] == "asc" {
                g.insert("asc".into(), json!(true));
            }
            if p["missingBucket"] == true {
                g.insert("missing".into(), json!(text(&p["missingBucketLabel"]).unwrap_or("Missing")));
            }
            for k in ["include", "exclude"].into_iter().filter(|k| text(&p[*k]).is_some()) {
                g.insert(k.into(), p[k].clone());
            }
        }
        "histogram" => {
            g.insert("field".into(), field.clone());
            let i =
                p["interval"].as_f64().or_else(|| p["interval"].as_str()?.parse().ok()).filter(|i| *i > 0.0);
            g.insert("histogram".into(), i.map_or(json!("auto"), |i| json!(i)));
        }
        "range" => {
            g.insert("field".into(), field.clone());
            g.insert("ranges".into(), ranges(&p["ranges"]));
        }
        "filters" => {
            let l = list(&p["filters"]).iter().map(|f| {
                let q = lucene(&f["input"])?;
                let shown = text(&f["label"]).or(text(&f["input"]["query"])).unwrap_or("All");
                Ok(json!({"name": shown, "query": q}))
            });
            g.insert("filters".into(), l.collect::<Result<Vec<_>, Refused>>()?.into());
        }
        t => return Err(format!("groups of the type [{t}] are not supported")),
    }
    Ok(g.into())
}
