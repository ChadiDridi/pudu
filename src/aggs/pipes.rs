//! Pipeline aggregations: numbers made from the buckets of others.

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::run::Stats;
use super::{known, perr, plain};
use crate::dates;
use crate::docs::Program;
use crate::error::EsError;
use crate::script::V;

#[derive(Clone)]
pub struct Pipe {
    pub name: String,
    kind: Kind,
    /// Where the numbers are, with the name a script has for each.
    paths: Vec<(String, Vec<String>)>,
    /// Count a missing value as 0, instead of leaving it out.
    zeros: bool,
    meta: Option<Value>,
}

#[derive(Clone)]
enum Kind {
    Derivative(Option<i64>),
    CumulativeSum,
    SerialDiff(usize),
    Moving {
        window: usize,
        shift: i64,
        script: Program,
    },
    Normalize(String),
    Script(Program),
    Selector(Program),
    /// By which paths, and which of the buckets to keep.
    Sort {
        by: Vec<(Vec<String>, bool)>,
        from: usize,
        size: usize,
    },
    /// One result from all buckets of a neighbour.
    Sibling(String, Vec<f64>),
}

fn split(p: &str) -> Vec<String> {
    p.split('>').map(|s| s.trim().to_string()).collect()
}

impl Pipe {
    /// `None` if the type is not one of these.
    pub fn parse(name: &str, ty: &str, b: &Value, meta: Option<Value>) -> Result<Option<Pipe>> {
        let n = |k: &str| b.get(k).and_then(Value::as_u64);
        let script = || Program::new(b.get("script").unwrap_or(&Value::Null));
        let (kind, extra): (Kind, &[&str]) = match ty {
            "derivative" => {
                (Kind::Derivative(b.get("unit").and_then(|u| dates::parse_duration(&plain(u)))), &["unit"])
            }
            "cumulative_sum" => (Kind::CumulativeSum, &[]),
            "serial_diff" => (Kind::SerialDiff(n("lag").unwrap_or(1).max(1) as usize), &["lag"]),
            "moving_fn" => {
                let kind = Kind::Moving {
                    window: match n("window") {
                        Some(w) if w > 0 => w as usize,
                        _ => {
                            return perr(format!("[window] must be a positive, non-zero integer in [{name}]"))
                        }
                    },
                    shift: b.get("shift").and_then(Value::as_i64).unwrap_or(0),
                    script: script()?,
                };
                (kind, &["window", "shift", "script"])
            }
            "normalize" => {
                let m = b.get("method").map(plain).unwrap_or_default();
                if !["rescale_0_1", "rescale_0_100", "percent_of_sum", "mean", "z-score", "softmax"]
                    .contains(&m.as_str())
                {
                    return perr(format!("invalid method [{m}] in [{name}]"));
                }
                (Kind::Normalize(m), &["method"])
            }
            "bucket_script" => (Kind::Script(script()?), &["script"]),
            "bucket_selector" => (Kind::Selector(script()?), &["script"]),
            "bucket_sort" => {
                let mut by = Vec::new();
                let list = match b.get("sort") {
                    Some(Value::Array(a)) => a.clone(),
                    Some(v) => vec![v.clone()],
                    None => vec![],
                };
                for s in &list {
                    match s {
                        Value::String(s) => by.push((split(s), false)),
                        Value::Object(o) => {
                            for (k, v) in o {
                                let order = v.get("order").unwrap_or(v);
                                by.push((split(k), plain(order).eq_ignore_ascii_case("desc")));
                            }
                        }
                        _ => return perr("malformed sort of [bucket_sort]"),
                    }
                }
                let kind = Kind::Sort {
                    by,
                    from: n("from").unwrap_or(0) as usize,
                    size: n("size").map_or(usize::MAX, |s| s as usize),
                };
                (kind, &["sort", "from", "size"])
            }
            "avg_bucket"
            | "max_bucket"
            | "min_bucket"
            | "sum_bucket"
            | "stats_bucket"
            | "extended_stats_bucket"
            | "percentiles_bucket" => {
                let p = b.get("percents").and_then(Value::as_array);
                let p = p.map_or(vec![1.0, 5.0, 25.0, 50.0, 75.0, 95.0, 99.0], |a| {
                    a.iter().filter_map(Value::as_f64).collect()
                });
                (Kind::Sibling(ty.into(), p), &["percents", "sigma", "keyed"])
            }
            _ => return Ok(None),
        };
        known(name, ty, b, &[&["buckets_path", "gap_policy"][..], extra].concat())?;
        let zeros = match b.get("gap_policy").and_then(Value::as_str) {
            None | Some("skip" | "keep_values") => matches!(kind, Kind::CumulativeSum),
            Some("insert_zeros") => true,
            Some(p) => return perr(format!("No GapPolicy with name [{p}]")),
        };
        let paths = match b.get("buckets_path") {
            Some(Value::String(s)) => vec![("_value".to_string(), split(s))],
            Some(Value::Object(o)) => o.iter().map(|(k, v)| (k.clone(), split(&plain(v)))).collect(),
            _ if matches!(kind, Kind::Sort { .. }) => vec![],
            _ => return perr(format!("[{name}] requires [buckets_path]")),
        };
        Ok(Some(Pipe { name: name.into(), kind, paths, zeros, meta }))
    }

    /// Whether it looks at a neighbour from outside, instead of at the buckets it is defined in.
    pub fn is_sibling(&self) -> bool {
        matches!(self.kind, Kind::Sibling(..))
    }

    /// Fails if what it is about does not exist. `ordered` says whether the buckets it is in come
    /// one after the other.
    pub fn check(&self, known: impl Fn(&str) -> bool, ordered: bool) -> Result<()> {
        let needs_order = matches!(
            self.kind,
            Kind::Derivative(_) | Kind::CumulativeSum | Kind::SerialDiff(_) | Kind::Moving { .. }
        );
        if needs_order && !ordered {
            let m = format!(
                "aggregation [{}] must have a histogram, date_histogram or auto_date_histogram as parent",
                self.name
            );
            return Err(EsError::bad("action_request_validation_exception", m).into());
        }
        for (_, path) in &self.paths {
            let first = path.first().map_or("", String::as_str);
            let name = first.split(['.', '[']).next().unwrap_or("");
            if !known(first) && !known(name) && !["_count", "_key", "_bucket_count"].contains(&first) {
                let m = format!("No aggregation found for path [{}]", path.join(">"));
                return Err(EsError::bad("action_request_validation_exception", m).into());
            }
        }
        Ok(())
    }

    fn needs(&self, other: &str) -> bool {
        let sorts = match &self.kind {
            Kind::Sort { by, .. } => &by[..],
            _ => &[],
        };
        let mut all = self.paths.iter().map(|p| &p.1).chain(sorts.iter().map(|s| &s.0));
        all.any(|p| p.first().is_some_and(|f| f == other || f.split_once('.').is_some_and(|f| f.0 == other)))
    }

    fn value(&self, b: &Value, path: &[String]) -> Option<f64> {
        let v = follow(b, path).filter(|v| v.is_finite());
        let counts = path.len() == 1 && (path[0] == "_count" || path[0] == "_key");
        // The sum of nothing is not a value.
        let v = v.filter(|_| counts || b["doc_count"] != 0);
        v.or(self.zeros.then_some(0.0))
    }
}

/// Those that use the result of others come after them.
fn in_order(pipes: &[Pipe], sibling: bool) -> Vec<&Pipe> {
    let mut left: Vec<&Pipe> = pipes.iter().filter(|p| p.is_sibling() == sibling).collect();
    let mut out = Vec::new();
    while !left.is_empty() {
        let free = left.iter().position(|p| !left.iter().any(|o| o.name != p.name && p.needs(&o.name)));
        out.push(left.remove(free.unwrap_or(0)));
    }
    out
}

fn number(v: f64) -> Value {
    if v.is_finite() {
        json!(v)
    } else {
        Value::Null
    }
}

fn failed(name: &str, e: String) -> anyhow::Error {
    EsError::bad("aggregation_execution_exception", format!("[{name}]: {e}")).into()
}

/// Runs those that add something to each bucket of the aggregation they are in.
pub fn parents(pipes: &[Pipe], buckets: &mut Vec<Value>) -> Result<()> {
    for p in in_order(pipes, false) {
        let path = p.paths.first().map(|p| &p.1[..]).unwrap_or_default();
        let vals: Vec<Option<f64>> = buckets.iter().map(|b| p.value(b, path)).collect();
        let put = |b: &mut Value, v: Value| {
            let mut o = json!({ "value": v });
            if let Some(m) = &p.meta {
                o["meta"] = m.clone();
            }
            b[&p.name] = o;
        };
        match &p.kind {
            Kind::Derivative(unit) => {
                for i in 1..buckets.len() {
                    let d = vals[i].zip(vals[i - 1]).map(|(v, p)| v - p);
                    let span =
                        buckets[i]["key"].as_f64().zip(buckets[i - 1]["key"].as_f64()).map(|(a, b)| a - b);
                    let Some(d) = d else { continue };
                    put(&mut buckets[i], number(d));
                    if let (Some(u), Some(s)) = (unit, span) {
                        buckets[i][&p.name]["normalized_value"] = number(d / (s / *u as f64));
                    }
                }
            }
            Kind::CumulativeSum => {
                let mut sum = 0.0;
                for (b, v) in buckets.iter_mut().zip(vals) {
                    sum += v.unwrap_or(0.0);
                    put(b, number(sum));
                }
            }
            Kind::SerialDiff(lag) => {
                for i in *lag..buckets.len() {
                    if let (Some(v), Some(o)) = (vals[i], vals[i - lag]) {
                        put(&mut buckets[i], number(v - o));
                    }
                }
            }
            Kind::Moving { window, shift, script } => {
                for (i, b) in buckets.iter_mut().enumerate() {
                    let at = |n: i64| n.clamp(0, vals.len() as i64) as usize;
                    let end = i as i64 + shift;
                    let (lo, hi) = (at(end - *window as i64), at(end));
                    let own = vals[lo..hi].iter().flatten().map(|v| V::Float(*v)).collect();
                    let r = script
                        .eval(vec![], vec![("values", V::list(own))])
                        .map_err(|e| failed(&p.name, e))?;
                    put(b, r.num().map_or(Value::Null, number));
                }
            }
            Kind::Normalize(m) => {
                let v: Vec<f64> = vals.iter().flatten().copied().collect();
                let (n, sum) = (v.len() as f64, v.iter().sum::<f64>());
                let (min, max) =
                    (v.iter().copied().fold(f64::MAX, f64::min), v.iter().copied().fold(f64::MIN, f64::max));
                let mean = sum / n;
                let dev = (v.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n).sqrt();
                let exp: f64 = v.iter().map(|x| x.exp()).sum();
                for (b, x) in buckets.iter_mut().zip(vals) {
                    let Some(x) = x else { continue };
                    let r = match m.as_str() {
                        "rescale_0_1" => (x - min) / (max - min),
                        "rescale_0_100" => 100.0 * (x - min) / (max - min),
                        "percent_of_sum" => x / sum,
                        "mean" => (x - mean) / (max - min),
                        "z-score" => (x - mean) / dev,
                        _ => x.exp() / exp,
                    };
                    put(b, number(r));
                }
            }
            Kind::Script(script) | Kind::Selector(script) => {
                let mut keep = Vec::new();
                for b in buckets.iter_mut() {
                    let vals: Vec<(String, Option<f64>)> =
                        p.paths.iter().map(|(n, path)| (n.clone(), p.value(b, path))).collect();
                    let selects = matches!(p.kind, Kind::Selector(_));
                    // A script gets no numbers that are not there, and then there is no result.
                    if !selects && vals.iter().any(|(_, v)| v.is_none()) {
                        keep.push(true);
                        continue;
                    }
                    let params = vals.into_iter().map(|(n, v)| (n, v.map_or(V::Null, V::Float))).collect();
                    let r = script.eval(params, vec![]);
                    if selects {
                        // Comparing nothing with a number is an error, but means no here.
                        keep.push(matches!(r, Ok(V::Bool(true))));
                        continue;
                    }
                    keep.push(true);
                    if let Some(v) = r.map_err(|e| failed(&p.name, e))?.num() {
                        put(b, number(v));
                    }
                }
                let mut k = keep.into_iter();
                buckets.retain(|_| k.next().unwrap_or(true));
            }
            Kind::Sort { by, from, size } => {
                let mut l: Vec<(Vec<Option<f64>>, Value)> = std::mem::take(buckets)
                    .into_iter()
                    .map(|b| (by.iter().map(|(path, _)| p.value(&b, path)).collect(), b))
                    .collect();
                if !p.zeros {
                    l.retain(|(k, _)| k.is_empty() || k.iter().any(Option::is_some));
                }
                l.sort_by(|a, b| {
                    for ((x, y), (_, desc)) in a.0.iter().zip(&b.0).zip(by) {
                        let c = match (x, y) {
                            (Some(x), Some(y)) if *desc => y.total_cmp(x),
                            (Some(x), Some(y)) => x.total_cmp(y),
                            (x, y) => y.is_some().cmp(&x.is_some()),
                        };
                        if c.is_ne() {
                            return c;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
                *buckets = l.into_iter().map(|(_, b)| b).skip(*from).take(*size).collect();
            }
            Kind::Sibling(..) => {}
        }
    }
    Ok(())
}

/// Reads a rendered value: `_count`, `metric`, `metric.part`, or through single buckets.
pub fn follow(b: &Value, path: &[String]) -> Option<f64> {
    let (last, parents) = path.split_last()?;
    let mut v = b;
    for p in parents {
        v = match p.split_once("['") {
            Some((name, key)) => {
                let key = key.trim_end_matches("']");
                let l = &v.get(name)?["buckets"];
                match l {
                    Value::Array(a) => a.iter().find(|b| plain(&b["key"]) == key)?,
                    o => o.get(key)?,
                }
            }
            None => v.get(p)?,
        };
    }
    let num = |v: &Value| v.as_f64();
    match last.as_str() {
        "_count" => return v.get("doc_count").and_then(num),
        "_key" => return v.get("key").and_then(num),
        _ => {}
    }
    if let Some(m) = v.get(last) {
        if let Some(n) = m.get("buckets") {
            return n.as_array().map(|a| a.len() as f64);
        }
        return m.get("value").or_else(|| m.get("doc_count")).and_then(num);
    }
    let (name, part) = last.split_once(['.', '['])?;
    let part = part.trim_end_matches(']');
    if let Some(name) = name.strip_suffix("._bucket_count") {
        return v.get(name)?["buckets"].as_array().map(|a| a.len() as f64);
    }
    let m = v.get(name)?;
    if part == "_bucket_count" {
        return m["buckets"].as_array().map(|a| a.len() as f64);
    }
    if let Some(top) = m.get("top") {
        return top.get(0)?["metrics"].get(part).and_then(num);
    }
    let vals = m.get("values");
    let of = |k: &str| m.get(k).or_else(|| vals?.get(k)).and_then(num);
    of(part).or_else(|| of(&format!("{part}.0")))
}

/// Runs those that make one result out of the buckets of a neighbour.
pub fn siblings(pipes: &[Pipe], level: &mut Map<String, Value>) {
    for p in in_order(pipes, true) {
        let Kind::Sibling(kind, percents) = &p.kind else { continue };
        let Some((first, rest)) = p.paths.first().and_then(|p| p.1.split_first()) else { continue };
        let named: Vec<Value>;
        let buckets = match level.get(first).map(|a| &a["buckets"]) {
            Some(Value::Array(a)) => a,
            Some(Value::Object(o)) => {
                named = o
                    .iter()
                    .map(|(k, b)| {
                        let mut b = b.clone();
                        b["key"] = json!(k);
                        b
                    })
                    .collect();
                &named
            }
            _ => &vec![],
        };
        let vals: Vec<(f64, &Value)> = buckets.iter().filter_map(|b| Some((p.value(b, rest)?, b))).collect();
        let mut nums: Vec<f64> = vals.iter().map(|v| v.0).collect();
        let (n, sum) = (nums.len() as f64, nums.iter().sum::<f64>());
        let min = nums.iter().copied().reduce(f64::min);
        let max = nums.iter().copied().reduce(f64::max);
        let best = |v: Option<f64>| {
            let keys: Vec<String> = vals
                .iter()
                .filter(|(x, _)| Some(*x) == v)
                .map(|(_, b)| plain(b.get("key_as_string").unwrap_or(&b["key"])))
                .collect();
            json!({"value": v, "keys": keys})
        };
        let mut r = match kind.as_str() {
            "sum_bucket" => json!({"value": sum}),
            "avg_bucket" => json!({"value": number(sum / n)}),
            "max_bucket" => best(max),
            "min_bucket" => best(min),
            "percentiles_bucket" => {
                nums.sort_by(f64::total_cmp);
                let at = |p: f64| {
                    // Half way between two it is the later one.
                    let i = (p / 100.0 * (n - 1.0) + 0.5).floor();
                    nums.get(i.max(0.0) as usize).copied()
                };
                let v: Map<String, Value> =
                    percents.iter().map(|p| (format!("{p:?}"), json!(at(*p)))).collect();
                json!({ "values": v })
            }
            k => {
                let squares = nums.iter().map(|x| x * x).sum();
                let (min, max) = (min.unwrap_or(f64::INFINITY), max.unwrap_or(f64::NEG_INFINITY));
                let s = Stats { count: nums.len() as u64, sum, squares, min, max };
                s.json(k == "extended_stats_bucket")
            }
        };
        if let Some(m) = &p.meta {
            r["meta"] = m.clone();
        }
        level.insert(p.name.clone(), r);
    }
}
