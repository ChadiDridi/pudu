use super::*;

/// An export as Kibana writes it.
fn export(panels: Value, others: &[Value]) -> Import {
    let view = json!({"type": "index-pattern", "id": "v", "attributes": {
        "title": "web-*", "timeFieldName": "ts",
        "runtimeFieldMap": "{\"hour\":{\"type\":\"long\",\"script\":{\"source\":\"emit(1)\"},\"count\":3},\"other\":{\"type\":\"long\"}}",
        "fieldFormatMap": "{\"size\":{\"id\":\"bytes\"}}"}});
    let dashboard = json!({"type": "dashboard", "id": "d", "attributes": {
        "title": "Web", "panelsJSON": panels.to_string(), "timeRestore": true, "timeFrom": "now-7d", "timeTo": "now",
        "kibanaSavedObjectMeta": {"searchSourceJSON": json!({
            "query": {"query": "env: prod", "language": "kuery"},
            "filter": [
                {"meta": {"negate": true}, "query": {"match_phrase": {"kind": "test"}}},
                {"meta": {"disabled": true}, "query": {"match_phrase": {"kind": "x"}}},
            ]}).to_string()}},
        "references": [{"name": "1:panel_1", "type": "visualization", "id": "vis"}]});
    let mut lines = vec![view];
    lines.extend(others.iter().cloned());
    lines.extend([dashboard, json!({"exportedCount": 2, "missingRefCount": 0})]);
    let lines: Vec<String> = lines.iter().map(Value::to_string).collect();
    import(&lines.join("\n")).unwrap()
}

fn lens(kind: &str, vis: Value, columns: Value, order: &[&str]) -> Value {
    json!({"type": "lens", "gridData": {"x": 0, "y": 0, "w": 24, "h": 10}, "title": "T", "embeddableConfig": {"attributes": {
        "visualizationType": kind,
        "references": [{"type": "index-pattern", "id": "v", "name": "indexpattern-datasource-layer-l"}],
        "state": {"visualization": vis, "query": {"query": "", "language": "kuery"}, "filters": [],
            "datasourceStates": {"formBased": {"layers": {"l": {"columns": columns, "columnOrder": order}}}}}}}})
}

fn panels(i: &Import) -> &[Value] {
    list(&i.dashboards[0].1["panels"])
}

#[test]
fn a_dashboard_keeps_its_range_and_filters() {
    let i = export(json!([]), &[]);
    let (id, d) = &i.dashboards[0];
    assert_eq!(id, "kibana-d");
    assert_eq!(d["range"], json!({"from": "now-7d", "to": "now"}));
    assert_eq!(d["query"], "env:prod");
    assert_eq!(d["filter"], json!([{"bool": {"must_not": [{"match_phrase": {"kind": "test"}}]}}]));
    assert!(import("{\"exportedCount\":0}").is_err());
    assert!(import("no json").is_err());
}

#[test]
fn lens_formulas_and_sorting() {
    let columns = json!({
        "h": {"operationType": "terms", "sourceField": "host", "isBucketed": true, "label": "Host",
              "params": {"size": 5, "orderBy": {"type": "column", "columnId": "s"}, "orderDirection": "desc"}},
        "s": {"operationType": "sum", "sourceField": "size", "label": "Sum", "timeShift": null},
        "f": {"operationType": "formula", "label": "Share", "references": ["fX2"], "params": {"format": {"id": "percent"}}},
        "fX0": {"operationType": "count", "sourceField": "___records___", "filter": {"query": "code >= 500", "language": "kuery"}},
        "fX1": {"operationType": "count", "sourceField": "___records___", "timeShift": "1w"},
        "fX2": {"operationType": "math", "references": ["fX0", "fX1"], "params": {"tinymathAst":
            {"type": "function", "name": "divide", "args": ["fX0", "fX1"]}}},
    });
    let vis = json!({"layerId": "l", "columns": [{"columnId": "h"}, {"columnId": "f"}, {"columnId": "s"}]});
    let i = export(json!([lens("lnsDatatable", vis, columns, &["h", "s", "f"])]), &[]);
    let p = &panels(&i)[0];
    assert_eq!(
        (&p["type"], &p["index"], &p["time"], &p["width"]),
        (&json!("table"), &json!("web-*"), &json!("ts"), &json!(3.0))
    );
    assert_eq!(p["groups"], json!([{"name": "Host", "field": "host", "size": 5, "value": 1}]));
    let share = &p["values"][0];
    assert_eq!(share["math"], json!({"fn": "divide", "args": ["p0", "p1"]}));
    assert_eq!(share["parts"]["p0"], json!({"metric": "count", "query": "code:[500 TO *]"}));
    assert_eq!(share["parts"]["p1"], json!({"metric": "count", "shift": "1w"}));
    assert_eq!(share["format"], "percent");
    assert_eq!(p["values"][1]["format"], "bytes");
    assert!(p.get("runtime").is_none() && p.get("operator").is_none());
}

#[test]
fn two_scales_are_two_charts() {
    let columns = json!({
        "t": {"operationType": "date_histogram", "sourceField": "ts", "params": {"interval": "1h"}},
        "a": {"operationType": "count", "sourceField": "___records___", "label": "A"},
        "b": {"operationType": "average", "sourceField": "hour", "label": "B"},
    });
    let vis = json!({"layers": [
        {"layerId": "l", "seriesType": "bar_stacked", "xAccessor": "t", "accessors": ["a", "b"],
         "yConfig": [{"forAccessor": "b", "axisMode": "right"}]},
        {"layerId": "l", "layerType": "annotations"}]});
    let i = export(json!([lens("lnsXY", vis, columns, &["t", "a", "b"])]), &[]);
    let l = panels(&i);
    assert_eq!(l.len(), 2);
    assert_eq!(l[0]["groups"], json!([{"name": null, "time": "ts", "interval": "1h"}]));
    // Runtime fields go where they are used.
    assert!(l[0].get("runtime").is_none());
    assert_eq!(l[1]["runtime"], json!({"hour": {"type": "long", "script": {"source": "emit(1)"}}}));
    let notes: Vec<&str> = i.notes.iter().map(|n| n.text.as_str()).collect();
    assert_eq!(notes, ["its two scales are two panels", "without its annotations"]);
}

#[test]
fn older_visualizations() {
    let state = json!({"title": "Old", "type": "histogram", "params": {"seriesParams": [{"type": "histogram", "mode": "stacked"}]}, "aggs": [
        {"id": "1", "enabled": true, "type": "avg", "schema": "metric", "params": {"field": "size"}},
        {"id": "3", "enabled": true, "type": "terms", "schema": "group", "params": {"field": "host", "size": 4, "order": "asc", "orderBy": "1"}},
        {"id": "2", "enabled": true, "type": "date_histogram", "schema": "segment", "params": {"field": "ts", "interval": "auto"}},
        {"id": "4", "enabled": false, "type": "count", "schema": "metric"}]});
    let source = json!({"index": "v", "query": {"query": "a b", "language": "lucene"}, "filter": []});
    let vis = json!({"type": "visualization", "id": "vis", "attributes": {"title": "Old", "visState": state.to_string(),
        "kibanaSavedObjectMeta": {"searchSourceJSON": source.to_string()}}});
    let at = json!([{"panelIndex": "1", "panelRefName": "panel_1", "gridData": {"w": 48}, "embeddableConfig": {}}]);
    let i = export(at.clone(), &[vis]);
    let p = &panels(&i)[0];
    assert_eq!(
        (&p["type"], &p["query"], &p["operator"], &p["title"]),
        (&json!("bar"), &json!("a b"), &json!("OR"), &json!("Old"))
    );
    assert_eq!(
        p["groups"],
        json!([{"name": "ts", "time": "ts"}, {"name": "host", "field": "host", "size": 4, "value": 0, "asc": true}])
    );
    // What it refers to must be in the file.
    let i = export(at, &[]);
    assert!(panels(&i).is_empty() && i.notes[0].skipped);
}

#[test]
fn time_series_builder() {
    let series = |metrics: Value| json!({"label": "net", "split_mode": "terms", "terms_field": "host", "terms_size": "3", "metrics": metrics});
    let vis = |metrics: Value| {
        json!([{"type": "visualization", "gridData": {"w": 12}, "embeddableConfig": {"savedVis": {"type": "metrics", "title": "Net", "params":
            {"type": "timeseries", "index_pattern": "metrics-*", "time_field": "", "filter": {"query": "up: true", "language": "kuery"},
             "series": [series(metrics)]}}}}])
    };
    let rate = json!([
        {"id": "a", "type": "max", "field": "bytes"},
        {"id": "b", "type": "derivative", "field": "a", "unit": "1s"},
        {"id": "c", "type": "positive_only", "field": "b"}]);
    let i = export(vis(rate), &[]);
    let p = &panels(&i)[0];
    assert_eq!(
        (&p["type"], &p["index"], &p["query"], &p["width"]),
        (&json!("line"), &json!("metrics-*"), &json!("up:true"), &json!(1.5))
    );
    let math = json!({"fn": "pick_max", "args": [{"fn": "per", "args": [{"fn": "differences", "args": ["p0"]}, "s"]}, 0]});
    assert_eq!(p["values"][0]["math"], math);
    assert_eq!(p["groups"][1], json!({"field": "host", "name": "host", "size": 3}));
    let sum = json!([{"id": "a", "type": "max", "field": "bytes"}, {"id": "b", "type": "series_agg", "function": "sum"}]);
    let i = export(vis(sum), &[]);
    assert_eq!(
        panels(&i)[0]["values"],
        json!([{"name": "net", "parts": {"p0": {"metric": "max", "field": "bytes"}}, "math": "p0", "combine": "sum"}])
    );
    let i = export(vis(json!([{"id": "a", "type": "std_deviation_bounds"}])), &[]);
    assert_eq!(
        (i.notes[0].text.as_str(), i.notes[0].skipped),
        ("the metric [std_deviation_bounds] is not supported", true)
    );
}
