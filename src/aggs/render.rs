//! Turning merged results into the answer.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde_json::{json, Map, Value};

use super::pipes::{parents, siblings};
use super::run::{compare, merge, Bucket, Corners, Key, Partial, Stats};
use super::{auto_limit, plain, Agg, Cut, Grid, Kind, Metric, Pick, Rounding, AUTO, MAX_BUCKETS};
use crate::dates;
use crate::error::EsError;
use crate::geo;
use crate::script::V;
use crate::search::{Hit, Renderer, Request, Snapshot};
use crate::shards::read::Visit;

/// What planning found out that rendering needs.
#[derive(Default)]
pub struct Info {
    pub now: i64,
    /// Fields that hold dates.
    pub dates: HashSet<String>,
    /// How many documents the search matched.
    pub total: u64,
}

/// Where to ask about what other nodes found.
pub struct More<'a, 'b> {
    pub visit: &'a mut Visit<'b>,
    /// The body of the whole request.
    pub body: &'a str,
    /// All `top_hits` in it.
    pub tops: Vec<Arc<Request>>,
}

struct State<'a, 'b> {
    info: &'a Info,
    snap: &'a Snapshot,
    more: Option<More<'a, 'b>>,
    /// Hits that others will show, all at once, and which of the `top_hits` they are for.
    later: Vec<(usize, Hit)>,
    /// Buckets that may still be made.
    budget: usize,
    /// By the address of the request they are for.
    tops: HashMap<usize, Renderer<'a>>,
}

/// The place of a hit that is shown later has an object with its number under this name.
const LATER: &str = "\0later";

/// Renders the merged results.
pub fn finish<'a>(
    aggs: &[Agg],
    mut parts: Vec<Partial>,
    info: &'a Info,
    snap: &'a Snapshot,
    more: Option<More<'a, '_>>,
) -> Result<Map<String, Value>> {
    if parts.is_empty() {
        parts = aggs.iter().map(|a| Partial::empty(&a.kind)).collect();
    }
    let mut state = State { info, snap, more, later: vec![], budget: MAX_BUCKETS, tops: HashMap::new() };
    let (real, pipes): (Vec<&Agg>, Vec<&Agg>) = aggs.iter().partition(|a| !a.name.is_empty());
    let mut out = state.all(real.into_iter(), parts, info.total)?;
    for p in pipes {
        siblings(&p.pipes, &mut out);
    }
    if !state.later.is_empty() {
        let mut shown = state.ask()?;
        out.values_mut().for_each(|v| fill(v, &mut shown));
    }
    Ok(out)
}

/// Puts hits where they belong. Those that could not be had are left out.
fn fill(v: &mut Value, shown: &mut [Option<Value>]) {
    let number = |v: &Value| v.get(LATER).and_then(Value::as_u64).map(|n| n as usize);
    match v {
        Value::Array(a) => {
            for v in a.iter_mut() {
                match number(v) {
                    Some(n) => *v = shown[n].take().unwrap_or(Value::Null),
                    None => fill(v, shown),
                }
            }
        }
        Value::Object(o) => {
            if let Some(Value::Array(l)) = o.get_mut("hits") {
                if l.iter().any(|v| number(v).is_some()) {
                    l.iter_mut().for_each(|v| {
                        if let Some(n) = number(v) {
                            *v = shown[n].take().unwrap_or(Value::Null);
                        }
                    });
                    l.retain(|v| !v.is_null());
                    return;
                }
            }
            o.values_mut().for_each(|v| fill(v, shown));
        }
        _ => {}
    }
}

fn finite(v: f64) -> Value {
    if v.is_finite() {
        json!(v)
    } else {
        Value::Null
    }
}

impl Stats {
    fn get(&self, what: &str) -> f64 {
        let n = self.count as f64;
        if self.count == 0 && !matches!(what, "count" | "value_count" | "sum") {
            return f64::NAN;
        }
        let var = (self.squares / n - (self.sum / n).powi(2)).max(0.0);
        let sampled = if self.count > 1 { var * n / (n - 1.0) } else { f64::NAN };
        match what {
            "count" | "value_count" => n,
            "sum" => self.sum,
            "avg" => self.sum / n,
            "min" => self.min,
            "max" => self.max,
            "sum_of_squares" => self.squares,
            "variance" | "variance_population" => var,
            "variance_sampling" => sampled,
            "std_deviation" | "std_deviation_population" => var.sqrt(),
            "std_deviation_sampling" => sampled.sqrt(),
            _ => f64::NAN,
        }
    }
}

impl Stats {
    pub fn json(&self, extended: bool) -> Value {
        let v = |w: &str| finite(self.get(w));
        let mut o =
            json!({"count": self.count, "min": v("min"), "max": v("max"), "avg": v("avg"), "sum": v("sum")});
        if !extended {
            return o;
        }
        for k in [
            "sum_of_squares",
            "variance",
            "variance_population",
            "variance_sampling",
            "std_deviation",
            "std_deviation_population",
            "std_deviation_sampling",
        ] {
            o[k] = v(k);
        }
        for (suffix, k) in [
            ("", "std_deviation"),
            ("_population", "std_deviation_population"),
            ("_sampling", "std_deviation_sampling"),
        ] {
            let bound = |sign: f64| finite(self.get("avg") + sign * 2.0 * self.get(k));
            o["std_deviation_bounds"][format!("upper{suffix}")] = bound(1.0);
            o["std_deviation_bounds"][format!("lower{suffix}")] = bound(-1.0);
        }
        o
    }
}

/// The number an `order` refers to: `metric`, `metric.part`, or one inside of single buckets.
fn sort_value(aggs: &[Agg], parts: &[Partial], path: &str) -> f64 {
    if let Some((outer, rest)) = path.split_once('>') {
        let at = aggs.iter().position(|a| a.name == outer);
        let Some((a, Partial::Buckets(b, _))) = at.map(|i| (&aggs[i], &parts[i])) else {
            return f64::NAN;
        };
        return b.get(&Key::I(0)).map_or(f64::NAN, |b| match rest {
            "_count" => b.count as f64,
            _ => sort_value(&a.subs, &b.subs, rest),
        });
    }
    let (name, part) = path.split_once(['.', '[']).unwrap_or((path, ""));
    let part = part.trim_end_matches(']');
    let Some(i) = aggs.iter().position(|a| a.name == name) else {
        return f64::NAN;
    };
    match (&parts[i], &aggs[i].kind) {
        (Partial::Stats(s), Kind::Metric { op, .. }) => match op {
            Metric::Avg => s.get("avg"),
            Metric::Sum => s.get("sum"),
            Metric::Min => s.get("min"),
            Metric::Max => s.get("max"),
            Metric::Count => s.get("count"),
            Metric::Stats | Metric::Extended => s.get(part),
        },
        (Partial::Distinct(d), _) => d.estimate() as f64,
        (Partial::Quantiles(q), Kind::Ranks { .. }) => {
            part.parse().map_or(f64::NAN, |v| q.rank(v).unwrap_or(f64::NAN))
        }
        (Partial::Quantiles(q), Kind::Deviation { .. }) => q.deviation().unwrap_or(f64::NAN),
        (Partial::Quantiles(q), _) => q.at(&[part.parse().unwrap_or(50.0)])[0].unwrap_or(f64::NAN),
        (Partial::Weighted(a, w), _) => a / w,
        (Partial::Hits(h), Kind::TopMetrics { request, fields }) => {
            let top = h.iter().reduce(|a, b| if request.compare(b, a).is_lt() { b } else { a });
            let at = fields.iter().position(|f| f == part);
            let v = top.zip(at).and_then(|(h, i)| h.extra.get(i)?.as_f64());
            v.unwrap_or(f64::NAN)
        }
        (Partial::Buckets(b, _), _) => b.values().map(|b| b.count as f64).sum(),
        _ => f64::NAN,
    }
}

fn int(k: &Key) -> i64 {
    if let Key::I(i) = k {
        *i
    } else {
        0
    }
}

/// `key` and, where it says more, `key_as_string`.
fn head(k: &Key, date: bool, format: Option<&str>) -> Value {
    match k {
        Key::I(ms) if date => {
            json!({"key": ms, "key_as_string": dates::format_as(*ms, format.unwrap_or("strict_date_optional_time"))})
        }
        Key::Bool(b) => json!({"key": u8::from(*b), "key_as_string": b.to_string()}),
        k => json!({"key": value(k)}),
    }
}

fn value(k: &Key) -> Value {
    match k {
        Key::Null => Value::Null,
        Key::I(n) => json!(n),
        Key::Bool(b) => json!(b),
        Key::F(f) => json!(f64::from_bits(*f)),
        Key::S(s) => json!(s),
        Key::Many(l) => l.iter().map(value).collect(),
    }
}

/// Buckets as a list, or by their key.
fn shape(buckets: Vec<Value>, keyed: bool) -> Value {
    if !keyed {
        return json!({ "buckets": buckets });
    }
    let named = buckets.into_iter().map(|mut b| {
        let own = b.as_object_mut().unwrap();
        let name = match own.get("key_as_string") {
            Some(s) => plain(s),
            // Ranges only have the name of the bucket.
            None if own["key"].is_string() => plain(&own.shift_remove("key").unwrap()),
            None => plain(&own["key"]),
        };
        (name, b)
    });
    json!({ "buckets": named.collect::<Map<_, _>>() })
}

fn rank(v: &[(Key, Bucket)], subs: &[Agg], order: &[(String, bool)], scores: &[f64]) -> Vec<usize> {
    let keys: Vec<Vec<f64>> = v
        .iter()
        .enumerate()
        .map(|(i, (_, b))| {
            let of = |(o, _): &(String, bool)| match o.as_str() {
                "_count" if !scores.is_empty() => scores[i],
                "_count" => b.count as f64,
                "_key" => 0.0,
                path => sort_value(subs, &b.subs, path),
            };
            order.iter().map(of).collect()
        })
        .collect();
    let mut idx: Vec<usize> = (0..v.len()).collect();
    idx.sort_by(|&x, &y| {
        for (n, (o, asc)) in order.iter().enumerate() {
            let c = if o == "_key" { v[x].0.order(&v[y].0) } else { keys[x][n].total_cmp(&keys[y][n]) };
            // Buckets without a value go last either way.
            let c = match (keys[x][n].is_nan(), keys[y][n].is_nan()) {
                (false, false) if !asc => c.reverse(),
                (a, b) if a != b => a.cmp(&b),
                _ => c,
            };
            if c.is_ne() {
                return c;
            }
        }
        v[x].0.order(&v[y].0)
    });
    idx
}

impl State<'_, '_> {
    /// `count` is how many documents there are around these aggregations.
    fn all<'b>(
        &mut self,
        aggs: impl Iterator<Item = &'b Agg>,
        parts: Vec<Partial>,
        count: u64,
    ) -> Result<Map<String, Value>> {
        let mut out = Map::new();
        for (a, p) in aggs.zip(parts) {
            let mut v = self.render(a, p, count)?;
            if let Some(m) = &a.meta {
                v["meta"] = m.clone();
            }
            out.insert(a.name.clone(), v);
        }
        Ok(out)
    }

    fn bucket(&mut self, a: &Agg, head: Value, b: Bucket) -> Result<Value> {
        if self.budget == 0 {
            let m =
                format!("Trying to create too many buckets. Must be less than or equal to: [{MAX_BUCKETS}]");
            return Err(EsError::bad("too_many_buckets_exception", m).into());
        }
        self.budget -= 1;
        let mut o = head;
        o["doc_count"] = json!(b.count);
        let subs =
            if b.subs.is_empty() { a.subs.iter().map(|s| Partial::empty(&s.kind)).collect() } else { b.subs };
        let mut r = self.all(a.subs.iter(), subs, b.count)?;
        siblings(&a.pipes, &mut r);
        o.as_object_mut().unwrap().extend(r);
        Ok(o)
    }

    fn metric(&mut self, a: &Agg, p: Partial) -> Result<Value> {
        let format = a.input.format.as_deref();
        Ok(match (p, &a.kind) {
            (Partial::Stats(s), Kind::Metric { op, field }) => {
                let v = |w: &str| finite(s.get(w));
                let mut o = match op {
                    Metric::Avg => json!({"value": v("avg")}),
                    Metric::Sum => json!({"value": v("sum")}),
                    Metric::Min => json!({"value": v("min")}),
                    Metric::Max => json!({"value": v("max")}),
                    Metric::Count => json!({"value": s.count}),
                    Metric::Stats | Metric::Extended => s.json(*op == Metric::Extended),
                };
                if self.info.dates.contains(field) && *op != Metric::Count {
                    for k in ["value", "min", "max", "avg", "sum"] {
                        if let Some(ms) = o.get(k).and_then(Value::as_f64) {
                            o[format!("{k}_as_string")] =
                                dates::format_as(ms as i64, format.unwrap_or("strict_date_optional_time"));
                        }
                    }
                }
                o
            }
            (Partial::Distinct(d), _) => json!({"value": d.estimate()}),
            (Partial::Quantiles(q), kind) => {
                let (at, vals, keyed) = match kind {
                    Kind::Percentiles { percents, keyed, .. } => (percents, q.at(percents), keyed),
                    Kind::Ranks { values, keyed, .. } => {
                        (values, values.iter().map(|v| q.rank(*v)).collect(), keyed)
                    }
                    _ => return Ok(json!({"value": q.deviation()})),
                };
                let it = at.iter().zip(vals);
                if *keyed {
                    json!({"values": it.map(|(p, v)| (format!("{p:?}"), json!(v))).collect::<Map<_, _>>()})
                } else {
                    json!({"values": it.map(|(p, v)| json!({"key": p, "value": v})).collect::<Vec<_>>()})
                }
            }
            (Partial::Weighted(sum, w), _) => json!({"value": finite(sum / w)}),
            (Partial::Corners(c), Kind::Bounds { wrap, .. }) => corners(&c, *wrap),
            (Partial::Center(n, lat, lon), _) => match n {
                0 => json!({"count": 0}),
                n => {
                    json!({"location": {"lat": lat / n as f64, "lon": lon / n as f64}, "count": n})
                }
            },
            (Partial::Hits(mut hits), Kind::TopHits(req) | Kind::TopMetrics { request: req, .. }) => {
                req.sort_hits(&mut hits);
                if let Kind::TopMetrics { fields, .. } = &a.kind {
                    let top = hits.iter().take(req.size).map(|h| {
                        let shown = |f: &String, v: &Value| match v.as_i64() {
                            Some(ms) if self.info.dates.contains(f) => json!(dates::format_ms(ms)),
                            _ => v.clone(),
                        };
                        let m: Map<String, Value> =
                            fields.iter().zip(&h.extra).map(|(f, v)| (f.clone(), shown(f, v))).collect();
                        json!({"sort": req.shown_dates(h, &self.info.dates), "metrics": m})
                    });
                    return Ok(json!({"top": top.collect::<Vec<_>>()}));
                }
                let key = Arc::as_ptr(req) as usize;
                if !self.tops.contains_key(&key) {
                    self.tops.insert(key, Renderer::new(self.snap, req.clone(), self.info.now)?);
                }
                let max = hits.iter().filter_map(|h| h.score).reduce(f32::max);
                let page = hits.into_iter().skip(req.from).take(req.size);
                let (far, here): (Vec<_>, Vec<_>) =
                    page.enumerate().partition(|(_, h)| self.snap.is_far(h.index));
                let mut shown: BTreeMap<usize, Value> = BTreeMap::new();
                let places: Vec<usize> = here.iter().map(|x| x.0).collect();
                let texts = self.tops[&key].render(here.into_iter().map(|x| x.1))?;
                shown.extend(places.into_iter().zip(texts));
                let same = |m: &More| m.tops.iter().position(|t| Arc::ptr_eq(t, req));
                let top = self.more.as_ref().and_then(same).unwrap_or(0);
                for (place, h) in far {
                    shown.insert(place, json!({ LATER: self.later.len() }));
                    self.later.push((top, h));
                }
                let shown: Vec<Value> = shown.into_values().collect();
                // How many there are is filled in by the bucket around.
                json!({"hits": {"total": {"value": 0, "relation": "eq"}, "max_score": max, "hits": shown}})
            }
            (Partial::States(s), Kind::Scripted(scripts)) => {
                let states = V::list(s.iter().map(V::from).collect());
                let r = scripts.reduce.eval(vec![], vec![("states", states)]);
                json!({"value": r.map_err(|e| EsError::bad("script_exception", format!("runtime error: {e}")))?.json()})
            }
            _ => unreachable!("a partial result of another aggregation"),
        })
    }

    fn render(&mut self, a: &Agg, p: Partial, count: u64) -> Result<Value> {
        let (mut map, error) = match p {
            Partial::Buckets(b, e) => (b, e),
            Partial::Auto(b, unit) => return self.auto(a, b, unit),
            p => {
                let mut v = self.metric(a, p)?;
                if matches!(a.kind, Kind::TopHits(_)) {
                    v["hits"]["total"]["value"] = json!(count);
                }
                return Ok(v);
            }
        };
        let info = self.info;
        let format = a.input.format.as_deref();
        let is_date = |f: &str| info.dates.contains(f);
        Ok(match &a.kind {
            Kind::Terms { field, size, order, min_doc_count, pick, .. } => {
                let max = if let Pick::Rare(n) = pick { *n } else { u64::MAX };
                let fits = |c: u64| c >= *min_doc_count && c <= max;
                let mut v: Vec<(Key, Bucket)> = map.into_iter().filter(|(_, b)| fits(b.count)).collect();
                let (mut scores, mut back, mut all) = (vec![], vec![], 0);
                if *pick == Pick::Significant {
                    all = crate::search::documents(self.snap)?;
                    all += self.more.as_ref().map_or(0, |m| m.visit.documents());
                    let keys: Vec<Key> = v.iter().map(|(k, _)| k.clone()).collect();
                    let known = v.iter().zip(self.background(field, &keys)?);
                    let counts: Vec<(u64, u64)> =
                        known.map(|((_, b), n)| (n.max(b.count), b.count)).collect();
                    let score = |(bg, fg): &(u64, u64)| {
                        let (own, other) = (*fg as f64 / count as f64, *bg as f64 / all as f64);
                        (own - other) * (own / other)
                    };
                    scores = counts.iter().map(score).collect();
                    back = counts.iter().map(|c| c.0).collect();
                }
                let mut idx = rank(&v, &a.subs, order, &scores);
                idx.retain(|i| scores.get(*i).is_none_or(|s| *s > 0.0));
                let other: u64 = idx.iter().skip(*size).map(|&i| v[i].1.count).sum();
                let mut buckets = Vec::new();
                for &i in idx.iter().take(*size) {
                    let (k, b) = std::mem::replace(&mut v[i], (Key::I(0), Bucket::default()));
                    let mut o = self.bucket(a, head(&k, is_date(field), format), b)?;
                    if let Some(s) = scores.get(i) {
                        o["score"] = json!(s);
                        o["bg_count"] = json!(back[i]);
                    }
                    buckets.push(o);
                }
                parents(&a.pipes, &mut buckets)?;
                match pick {
                    Pick::Common => {
                        json!({"doc_count_error_upper_bound": error, "sum_other_doc_count": other, "buckets": buckets})
                    }
                    Pick::Rare(_) => json!({ "buckets": buckets }),
                    Pick::Significant => json!({"doc_count": count, "bg_count": all, "buckets": buckets}),
                }
            }
            Kind::Tuples { parts, size, composite, order, min_doc_count, .. } => {
                let mut v: Vec<(Key, Bucket)> =
                    map.into_iter().filter(|(_, b)| b.count >= *min_doc_count).collect();
                let list = |k: &Key| if let Key::Many(l) = k { l.clone() } else { vec![] };
                let idx = if *composite {
                    let mut idx: Vec<usize> = (0..v.len()).collect();
                    idx.sort_by(|x, y| compare(parts, &list(&v[*x].0), &list(&v[*y].0)));
                    idx
                } else {
                    rank(&v, &a.subs, order, &[])
                };
                let other: u64 = idx.iter().skip(*size).map(|&i| v[i].1.count).sum();
                let mut buckets = Vec::new();
                for &i in idx.iter().take(*size) {
                    let (k, b) = std::mem::replace(&mut v[i], (Key::I(0), Bucket::default()));
                    let keys = list(&k);
                    let shown = keys.iter().zip(parts).map(|(k, p)| {
                        let date = is_date(&p.field) || matches!(p.cut, Cut::Date(_));
                        match (k, p.input.format.as_deref()) {
                            (Key::I(ms), Some(f)) if date => dates::format_as(*ms, f),
                            // In a list of several there is no room for two forms of a date.
                            (Key::I(ms), None) if date && !composite => json!(dates::format_ms(*ms)),
                            _ => value(k),
                        }
                    });
                    let shown: Vec<Value> = shown.collect();
                    let head = if *composite {
                        let named = parts.iter().map(|p| p.name.clone()).zip(shown);
                        json!({"key": named.collect::<Map<_, _>>()})
                    } else {
                        let text: Vec<String> = shown.iter().map(plain).collect();
                        json!({"key": shown, "key_as_string": text.join("|")})
                    };
                    buckets.push(self.bucket(a, head, b)?);
                }
                let last = buckets.last().map(|b| b["key"].clone());
                parents(&a.pipes, &mut buckets)?;
                if *composite {
                    let mut o = json!({});
                    if let Some(k) = last {
                        o["after_key"] = k;
                    }
                    o["buckets"] = Value::Array(buckets);
                    o
                } else {
                    json!({"doc_count_error_upper_bound": error, "sum_other_doc_count": other, "buckets": buckets})
                }
            }
            Kind::DateHistogram { rounding, min_doc_count, bounds, hard, keyed, .. } => {
                let start = |v: &Value| {
                    dates::parse_math_in(&plain(v), info.now, false, rounding.zone)
                        .map(|v| rounding.bucket(v).0)
                };
                if let Some((lo, hi)) = hard {
                    let (lo, hi) = (start(lo).unwrap_or(i64::MIN), start(hi).unwrap_or(i64::MAX));
                    map.retain(|k, _| (lo..=hi).contains(&int(k)));
                }
                let mut keys: Vec<i64> =
                    map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
                if *min_doc_count == 0 {
                    let mut lo = keys.iter().min().copied();
                    let mut hi = keys.iter().max().copied();
                    if let Some((a, b)) = bounds {
                        lo = [lo, start(a)].into_iter().flatten().min();
                        hi = [hi, start(b)].into_iter().flatten().max();
                    }
                    keys.clear();
                    if let (Some(mut t), Some(hi)) = (lo, hi) {
                        while t <= hi && keys.len() <= MAX_BUCKETS {
                            keys.push(t);
                            t = rounding.bucket(t).1;
                        }
                    }
                }
                keys.sort_unstable();
                let format = format.filter(|f| !f.contains("date_optional_time"));
                let chrono = format.filter(|f| *f != "epoch_millis").map(dates::joda_to_chrono);
                let mut buckets = Vec::new();
                for k in keys {
                    let s = match (format, &chrono) {
                        (None, _) => rounding.zone.format_ms(k),
                        (_, Some(f)) => dates::to_utc(rounding.zone.to_local(k)).format(f).to_string(),
                        _ => k.to_string(),
                    };
                    let b = map.remove(&Key::I(k)).unwrap_or_default();
                    buckets.push(self.bucket(a, json!({"key_as_string": s, "key": k}), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Histogram { interval, offset, min_doc_count, bounds, hard, keyed, .. } => {
                let step = |v: f64| ((v - offset) / interval).floor() as i64;
                if let Some((lo, hi)) = hard {
                    map.retain(|k, _| (step(*lo)..=step(*hi)).contains(&int(k)));
                }
                let mut keys: Vec<i64> =
                    map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
                if *min_doc_count == 0 {
                    let b = bounds.map(|(a, b)| [step(a), step(b)]);
                    let lo = keys.iter().copied().chain(b.map(|b| b[0])).min();
                    let hi = keys.iter().copied().chain(b.map(|b| b[1])).max();
                    if let (Some(lo), Some(hi)) = (lo, hi) {
                        keys = (lo..=hi).take(MAX_BUCKETS + 1).collect();
                    }
                }
                keys.sort_unstable();
                let mut buckets = Vec::new();
                for k in keys {
                    let b = map.remove(&Key::I(k)).unwrap_or_default();
                    buckets.push(self.bucket(a, json!({"key": k as f64 * interval + offset}), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Range { field, ranges, date, keyed, .. } => {
                let date = *date || self.info.dates.contains(field);
                let show = |v: f64| dates::format_as(v as i64, format.unwrap_or("strict_date_optional_time"));
                let name = |v: &Option<f64>| match v {
                    None => "*".to_string(),
                    Some(v) if date => plain(&show(*v)),
                    Some(v) => format!("{v:?}"),
                };
                let mut buckets = Vec::new();
                for (i, (key, lo, hi)) in ranges.iter().enumerate() {
                    let key = key.clone().unwrap_or_else(|| format!("{}-{}", name(lo), name(hi)));
                    let mut head = json!({"key": key});
                    for (n, v) in [("from", lo), ("to", hi)] {
                        if let Some(v) = v {
                            head[n] = json!(v);
                            if date {
                                head[format!("{n}_as_string")] = show(*v);
                            }
                        }
                    }
                    let b = map.remove(&Key::I(i as i64)).unwrap_or_default();
                    buckets.push(self.bucket(a, head, b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::IpRange { ranges, shown, keyed, .. } => {
                let mut buckets = Vec::new();
                for (i, ((key, ..), (lo, hi))) in ranges.iter().zip(shown).enumerate() {
                    let mut head = json!({"key": key});
                    for (n, v) in [("from", lo), ("to", hi)] {
                        if let Some(v) = v {
                            head[n] = json!(v);
                        }
                    }
                    let b = map.remove(&Key::I(i as i64)).unwrap_or_default();
                    buckets.push(self.bucket(a, head, b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Cells { grid, precision, size, .. } => {
                let mut v: Vec<(u64, Bucket)> = map.into_iter().map(|(k, b)| (int(&k) as u64, b)).collect();
                v.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(b.0.cmp(&a.0)));
                let mut buckets = Vec::new();
                for (c, b) in v.into_iter().take(*size) {
                    let name = match grid {
                        Grid::Hash => geo::hash_text(c, *precision),
                        Grid::Tile => format!("{precision}/{}/{}", c >> 32, c as u32),
                    };
                    buckets.push(self.bucket(a, json!({ "key": name }), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                json!({ "buckets": buckets })
            }
            Kind::Filters { queries, other } => {
                let (mut named, mut list) = (Map::new(), vec![]);
                let anonymous = queries.first().is_some_and(|(n, _)| n.is_none());
                let names = queries.iter().map(|(n, _)| n).chain(other.is_some().then_some(other));
                for (i, name) in names.enumerate() {
                    let b = self.bucket(a, json!({}), map.remove(&Key::I(i as i64)).unwrap_or_default())?;
                    match name {
                        Some(n) if !anonymous => {
                            named.insert(n.clone(), b);
                        }
                        _ => list.push(b),
                    }
                }
                // Those that go from one bucket to the next make no sense here, but a script does.
                let mut all: Vec<Value> = if anonymous { list } else { named.values().cloned().collect() };
                let names: Vec<String> = named.keys().cloned().collect();
                if !a.pipes.is_empty() {
                    all.iter_mut().zip(&names).for_each(|(b, n)| b["key"] = json!(n));
                    parents(&a.pipes, &mut all)?;
                }
                if anonymous {
                    json!({ "buckets": all })
                } else if a.pipes.is_empty() {
                    json!({ "buckets": named })
                } else {
                    shape(all, true)
                }
            }
            Kind::Matrix { queries, separator } => {
                let n = queries.len() as i64;
                let mut v: Vec<(String, Bucket)> = Vec::new();
                for (k, b) in map {
                    let (x, y) = ((int(&k) / n) as usize, (int(&k) % n) as usize);
                    v.push(match x == y {
                        true => (queries[x].0.clone(), b),
                        false => (format!("{}{separator}{}", queries[x].0, queries[y].0), b),
                    });
                }
                v.sort_by(|a, b| a.0.cmp(&b.0));
                let mut buckets = Vec::new();
                for (k, b) in v {
                    buckets.push(self.bucket(a, json!({ "key": k }), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                json!({ "buckets": buckets })
            }
            _ => return self.bucket(a, json!({}), map.remove(&Key::I(0)).unwrap_or_default()),
        })
    }

    /// The buckets of an `auto_date_histogram`, put together until they are few enough.
    fn auto(&mut self, a: &Agg, map: FxHashMap<Key, Bucket>, mut unit: usize) -> Result<Value> {
        let Kind::AutoDate { target, zone, .. } = &a.kind else { unreachable!() };
        let rounding = |unit: usize| Rounding { step: AUTO[unit].0, offset: 0, zone: *zone };
        let mut v: Vec<(i64, Bucket)> = map.into_iter().map(|(k, b)| (int(&k), b)).collect();
        v.sort_by_key(|x| x.0);
        let together = |v: Vec<(i64, Bucket)>, key: &dyn Fn(usize, i64) -> i64| {
            let mut out: Vec<(i64, Bucket)> = Vec::new();
            for (i, (k, b)) in v.into_iter().enumerate() {
                let k = key(i, k);
                match out.last_mut() {
                    Some((last, to)) if *last == k => {
                        to.count += b.count;
                        merge(&mut to.subs, b.subs);
                    }
                    _ => out.push((k, b)),
                }
            }
            out
        };
        let filled = loop {
            v = together(v, &|_, k| rounding(unit).bucket(k).0);
            // With those in between that are empty.
            let mut all: Vec<i64> = Vec::new();
            let limit = auto_limit(unit, *target);
            let mut t = v.first().map_or(i64::MAX, |x| x.0);
            while v.last().is_some_and(|x| t <= x.0) && all.len() <= limit {
                all.push(t);
                t = rounding(unit).bucket(t).1;
            }
            if all.len() <= limit || unit + 1 == AUTO.len() {
                break all;
            }
            unit += 1;
        };
        let mut old = v.into_iter().peekable();
        v = filled
            .into_iter()
            .map(|t| match old.next_if(|x| x.0 == t) {
                Some(x) => x,
                None => (t, Bucket::default()),
            })
            .collect();
        let mut size = 1;
        if v.len() > *target {
            size = *AUTO[unit].1.iter().find(|n| v.len().div_ceil(**n as usize) <= *target).unwrap_or(&1);
            let starts: Vec<i64> = v.iter().step_by(size as usize).map(|x| x.0).collect();
            v = together(v, &|i, _| starts[i / size as usize]);
        }
        let format = a.input.format.as_deref();
        let mut buckets = Vec::new();
        for (k, b) in v {
            let s = match format {
                None => zone.format_ms(k).into(),
                Some(f) => dates::format_as(zone.to_local(k), f),
            };
            buckets.push(self.bucket(a, json!({"key_as_string": s, "key": k}), b)?);
        }
        parents(&a.pipes, &mut buckets)?;
        Ok(json!({"buckets": buckets, "interval": format!("{size}{}", AUTO[unit].2)}))
    }

    /// In how many documents of the whole index each term is.
    fn background(&mut self, field: &str, keys: &[Key]) -> Result<Vec<u64>> {
        let mut out = crate::search::frequencies(self.snap, field, keys);
        if let Some(m) = &mut self.more {
            let far = m.visit.terms(field, keys)?;
            out.iter_mut().zip(far).for_each(|(a, b)| *a += b);
        }
        Ok(out)
    }

    /// Lets others show their hits.
    fn ask(&mut self) -> Result<Vec<Option<Value>>> {
        let later = std::mem::take(&mut self.later);
        let mut out: Vec<Option<Value>> = vec![None; later.len()];
        let mut by: BTreeMap<usize, (Vec<usize>, Vec<Hit>)> = BTreeMap::new();
        for (n, (top, h)) in later.into_iter().enumerate() {
            let l = by.entry(top).or_default();
            l.0.push(n);
            l.1.push(h);
        }
        let Some(m) = &mut self.more else { return Ok(out) };
        for (top, (places, hits)) in by {
            let texts = m.visit.show((m.body, self.info.now), Some(top), hits)?;
            for (n, t) in places.into_iter().zip(texts) {
                out[n] = t.map(|t| serde_json::from_str(&t)).transpose()?;
            }
        }
        Ok(out)
    }
}

/// The smallest box around all points.
fn corners(c: &Corners, wrap: bool) -> Value {
    if c.top < c.bottom {
        return json!({});
    }
    let (west, east) = (c.west.0 <= c.west.1, c.east.0 <= c.east.1);
    let (left, right) = match (west, east) {
        (true, false) => c.west,
        (false, _) => c.east,
        // Either from the west to the east, or the other way around over the date line.
        _ if wrap && (c.east.1 - c.west.0) > (c.west.1 + 360.0 - c.east.0) => (c.east.0, c.west.1),
        _ => (c.west.0, c.east.1),
    };
    json!({"bounds": {"top_left": {"lat": c.top, "lon": left}, "bottom_right": {"lat": c.bottom, "lon": right}}})
}
