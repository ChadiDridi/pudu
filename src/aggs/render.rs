//! Turning merged results into the answer.

use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;
use std::sync::Arc;

use anyhow::Result;
use rustc_hash::FxHashMap;
use serde_json::{json, Map, Value};

use super::pipes::{parents, siblings};
use super::run::{compare, merge, Bucket, Corners, Partial, Stats};
use super::sums::{gather, t_test, Cluster, Together};
use super::{
    auto_limit, category, metric, plain, Agg, Cut, Grid, Input, Kind, Metric, Part, Pick, Rise, Rounding,
    Step, AUTO, MAX_BUCKETS,
};
use crate::asked::{java_text, Key, Look};
use crate::dates::Zone;
use crate::error::EsError;
use crate::fields;
use crate::formats::{DateFormat, Decimal, Format};
use crate::geo;
use crate::halt;
use crate::room::Taken;
use crate::script::V;
use crate::search::{Hit, Renderer, Request, Snapshot};
use crate::shards::read::Visit;

/// What planning found out that rendering needs.
#[derive(Default)]
pub struct Info {
    pub now: i64,
    /// How the values are written that some input of the request gives, by its address. With whether
    /// the index knew the field.
    looks: HashMap<usize, (bool, Look)>,
    /// The same for fields that `top_metrics` names.
    names: HashMap<String, (bool, Look)>,
    /// Aggregations with values that only the field could read, by their address.
    kinds: HashMap<usize, (bool, Kind)>,
    /// How many documents the search matched.
    pub total: u64,
    /// What may be seen, if not all of it.
    pub only: Option<Value>,
}

fn address<T>(of: &T) -> usize {
    std::ptr::from_ref(of) as usize
}

/// Of several indices, the first one that has the field says how its values look. But dates are
/// written as such if they are only numbers in another one.
fn note<K: Hash + Eq>(all: &mut HashMap<K, (bool, Look)>, k: K, known: bool, look: Look) {
    let better = |old: &(bool, Look)| {
        known && (!old.0 || matches!((&old.1, &look), (Look::Plain, Look::Bool | Look::Date(_))))
    };
    if all.get(&k).is_none_or(better) {
        all.insert(k, (known, look));
    }
}

impl Info {
    pub fn new(now: i64, only: Option<Value>) -> Info {
        Info { now, only, ..Info::default() }
    }

    pub(super) fn look(&mut self, input: &Input, known: bool, look: Look) {
        note(&mut self.looks, address(input), known, look);
    }

    pub(super) fn name(&mut self, field: &str, known: bool, look: Look) {
        note(&mut self.names, field.to_string(), known, look);
    }

    pub(super) fn settle(&mut self, a: &Agg, known: bool, kind: Kind) {
        if self.kinds.get(&address(a)).is_none_or(|old| known && !old.0) {
            self.kinds.insert(address(a), (known, kind));
        }
    }

    fn kind<'k>(&'k self, a: &'k Agg) -> &'k Kind {
        self.kinds.get(&address(a)).map_or(&a.kind, |k| &k.1)
    }

    /// How the values of a field that `top_metrics` names are written.
    pub fn named(&self, field: &str) -> &Look {
        self.names.get(field).map_or(&Look::Plain, |l| &l.1)
    }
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
    /// The whole request.
    main: &'a Request,
    more: Option<More<'a, 'b>>,
    /// Hits that others will show, all at once, and which of the `top_hits` they are for.
    later: Vec<(usize, Hit)>,
    /// What the hits need.
    taken: &'a mut Taken,
    /// Buckets that may still be made.
    budget: usize,
    /// By the address of the request they are for.
    tops: HashMap<usize, Renderer<'a>>,
    /// The bucket of time around: its length in milliseconds, and how it was made.
    span: Option<(f64, Step)>,
}

/// The place of a hit that is shown later has an object with its number under this name.
const LATER: &str = "\0later";

/// Renders the merged results.
pub fn finish<'a>(
    aggs: &[Agg],
    mut parts: Vec<Partial>,
    info: &'a Info,
    (snap, main): (&'a Snapshot, &'a Request),
    more: Option<More<'a, '_>>,
    taken: &'a mut Taken,
) -> Result<Map<String, Value>> {
    if parts.is_empty() {
        parts = aggs.iter().map(|a| Partial::empty(&a.kind)).collect();
    }
    let mut state = State {
        info,
        snap,
        main,
        more,
        later: vec![],
        taken,
        budget: MAX_BUCKETS,
        tops: HashMap::new(),
        span: None,
    };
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
    /// With `sigma`, by how many deviations the bounds are away from the average, there is more of it.
    pub fn json(&self, sigma: Option<f64>) -> Value {
        // One value alone has no spread, which is not the same as having no value.
        let v = |w: &str| if self.count == 0 { finite(self.get(w)) } else { odd(self.get(w)) };
        let mut o =
            json!({"count": self.count, "min": v("min"), "max": v("max"), "avg": v("avg"), "sum": v("sum")});
        let Some(sigma) = sigma else { return o };
        for k in SPREAD {
            o[k] = v(k);
        }
        for (suffix, k) in [
            ("", "std_deviation"),
            ("_population", "std_deviation_population"),
            ("_sampling", "std_deviation_sampling"),
        ] {
            let bound = |sign: f64| match self.get("avg") + sign * sigma * self.get(k) {
                v if self.count == 0 => finite(v),
                v => odd(v),
            };
            o["std_deviation_bounds"][format!("upper{suffix}")] = bound(1.0);
            o["std_deviation_bounds"][format!("lower{suffix}")] = bound(-1.0);
        }
        o
    }
}

/// What is around the aggregations in a bucket: its documents, and how long it is if it is one of time.
#[derive(Clone, Copy)]
struct Around {
    docs: u64,
    span: Option<(f64, Step)>,
}

/// The number an `order` refers to: `metric`, `metric.part`, or one inside of single buckets.
fn sort_value(aggs: &[Agg], parts: &[Partial], path: &str, around: Around) -> f64 {
    let inside = |docs: u64| Around { docs, ..around };
    if let Some((outer, rest)) = path.split_once('>') {
        let at = aggs.iter().position(|a| a.name == outer.trim());
        let (a, b) = match at.map(|i| (&aggs[i], &parts[i])) {
            Some((a, Partial::Buckets(b, _))) => (a, b),
            Some((a, Partial::Sample(s))) => {
                let (n, subs) = s.clone().whole();
                return if rest == "_count" { n as f64 } else { sort_value(&a.subs, &subs, rest, inside(n)) };
            }
            _ => return f64::NAN,
        };
        let none = Bucket::default();
        let b = b.get(&Key::I(0)).unwrap_or(&none);
        return match rest {
            "_count" => b.count as f64,
            _ => sort_value(&a.subs, &filled(&a.subs, &b.subs), rest, inside(b.count)),
        };
    }
    let Some((i, part)) = metric(aggs, path) else { return f64::NAN };
    match (&parts[i], &aggs[i].kind) {
        (Partial::Stats(s), Kind::Metric { op, .. }) => match op {
            Metric::Avg => s.get("avg"),
            Metric::Sum => s.get("sum"),
            Metric::Min => s.get("min"),
            Metric::Max => s.get("max"),
            Metric::Count => s.get("count"),
            Metric::Extended(sigma) if part == "std_upper" => s.get("avg") + sigma * s.get("std_deviation"),
            Metric::Extended(sigma) if part == "std_lower" => s.get("avg") - sigma * s.get("std_deviation"),
            Metric::Stats | Metric::Extended(_) => s.get(part),
        },
        (Partial::Distinct(d), _) => d.estimate() as f64,
        (Partial::Quantiles(q), Kind::Ranks { .. }) => {
            part.parse().map_or(f64::NAN, |v| q.rank(v).unwrap_or(f64::NAN))
        }
        (Partial::Quantiles(q), Kind::Deviation { .. }) => q.deviation().unwrap_or(f64::NAN),
        (Partial::Quantiles(q), Kind::Boxes { .. }) => {
            let at = BOXES.iter().position(|b| *b == part);
            at.zip(q.boxes()).map_or(f64::NAN, |(i, l)| l[i])
        }
        (Partial::Stats(s), k @ Kind::Rate { .. }) => rate(k, s, around),
        (Partial::Groups(x, y), Kind::Test { how, .. }) => t_test(*how, x, y).unwrap_or(f64::NAN),
        (Partial::Sample(s), _) => s.list.len() as f64,
        (Partial::Quantiles(q), _) => q.at(&[part.parse().unwrap_or(50.0)])[0].unwrap_or(f64::NAN),
        (Partial::Weighted(a, w), _) => a / w,
        (Partial::Hits(h, _), Kind::TopMetrics { request, fields }) => {
            let top = h.iter().reduce(|a, b| if request.compare(b, a).is_lt() { b } else { a });
            let at = fields.iter().position(|f| f == part);
            let v = top.zip(at).and_then(|(h, i)| h.extra.get(i)?.as_f64());
            v.unwrap_or(f64::NAN)
        }
        (Partial::Buckets(b, _), _) => b.values().map(|b| b.count as f64).sum(),
        _ => f64::NAN,
    }
}

/// The results in a bucket, also if it is one without documents.
fn filled<'a>(aggs: &[Agg], parts: &'a [Partial]) -> std::borrow::Cow<'a, [Partial]> {
    match parts.is_empty() {
        true => aggs.iter().map(|s| Partial::empty(&s.kind)).collect::<Vec<_>>().into(),
        false => parts.into(),
    }
}

fn rate(kind: &Kind, s: &Stats, around: Around) -> f64 {
    let Kind::Rate { values, count, unit, .. } = kind else { return f64::NAN };
    let sum = match (values, count) {
        (false, _) => around.docs as f64,
        (_, true) => s.count as f64,
        _ => s.sum,
    };
    let months = |s: Step| match s {
        Step::Calendar('M') => Some(1.0),
        Step::Calendar('q') => Some(3.0),
        Step::Calendar('y') => Some(12.0),
        _ => None,
    };
    match (unit, around.span) {
        (Some(Step::Fixed(ms)), Some((length, _))) => sum * *ms as f64 / length,
        (Some(u), Some((_, step))) => match (months(*u), months(step)) {
            (Some(u), Some(s)) => sum * u / s,
            _ => f64::NAN,
        },
        _ => sum,
    }
}

/// How the numbers of a field are written, besides as numbers.
#[derive(Clone, Copy)]
enum Written<'a> {
    No,
    Bool,
    Date(&'a DateFormat),
    Number(&'a Decimal),
}

impl Written<'_> {
    fn of(&self, v: f64) -> Option<Value> {
        match self {
            _ if !v.is_finite() => None,
            Written::No => None,
            Written::Bool => Some(json!(v != 0.0)),
            Written::Date(f) => Some(json!(f.write(v as i64, Zone::UTC))),
            Written::Number(f) => Some(json!(f.write(v))),
        }
    }

    /// Adds how some of the numbers in an object are written.
    fn add(&self, o: &mut Value, keys: &[&str]) {
        for k in keys {
            let text = match (o.get(*k), self) {
                (Some(Value::String(v)), Written::Number(f)) => v.parse().ok().map(|v| json!(f.write(v))),
                (v, _) => v.and_then(Value::as_f64).and_then(|v| self.of(v)).map(|v| json!(plain(&v))),
            };
            if let Some(t) = text {
                o[format!("{k}_as_string")] = t;
            }
        }
    }
}

/// The parts of `extended_stats` that say how far values are spread.
const SPREAD: [&str; 7] = [
    "sum_of_squares",
    "variance",
    "variance_population",
    "variance_sampling",
    "std_deviation",
    "std_deviation_population",
    "std_deviation_sampling",
];

/// Writes the numbers of `stats` as text as well.
pub fn write_stats(o: &mut Value, of: impl Fn(f64) -> Option<Value>) {
    if o["count"] == 0 {
        return;
    }
    if of(0.0).is_none() {
        return;
    }
    // What is not a number is in quotes already.
    let text = |v: &Value| v.as_f64().map_or_else(|| Some(v.clone()).filter(Value::is_string), &of);
    for k in ["min", "max", "avg", "sum"].iter().chain(&SPREAD) {
        if let Some(t) = o.get(*k).and_then(text) {
            o[format!("{k}_as_string")] = t;
        }
    }
    if let Some(Value::Object(b)) = o.get("std_deviation_bounds").cloned() {
        let texts = b.into_iter().map(|(k, v)| {
            let t = v.as_f64().and_then(&of).unwrap_or(v);
            (k, t)
        });
        o["std_deviation_bounds_as_string"] = Value::Object(texts.collect());
    }
}

/// What a box plot is made of.
pub(super) const BOXES: [&str; 7] = ["min", "max", "q1", "q2", "q3", "lower", "upper"];

/// Numbers that are none, the way Elasticsearch writes them.
fn odd(v: f64) -> Value {
    match v {
        v if v.is_nan() => json!("NaN"),
        v if v == f64::INFINITY => json!("Infinity"),
        v if v == f64::NEG_INFINITY => json!("-Infinity"),
        v => json!(v),
    }
}

fn together(t: &Together, parts: &[Part]) -> Value {
    if t.docs == 0 {
        return json!({"doc_count": 0});
    }
    let field = |(i, m): (&usize, &super::sums::Moments)| {
        let (mut own, mut linear) = (Map::new(), Map::new());
        for (j, other) in &t.each {
            let cov = match t.pairs.get(&(*i.min(j), *i.max(j))) {
                Some(b) => b.covariance(),
                None if i == j => m.variance(),
                None => continue,
            };
            let name = &parts[*j].name;
            own.insert(name.clone(), odd(cov));
            let part = if i == j { 1.0 } else { cov / (m.variance() * other.variance()).sqrt() };
            linear.insert(name.clone(), odd(part));
        }
        json!({
            "name": parts[*i].name, "count": m.count, "mean": m.mean, "variance": odd(m.variance()),
            "skewness": odd(m.skewness()), "kurtosis": odd(m.kurtosis()), "covariance": own, "correlation": linear,
        })
    };
    json!({"doc_count": t.docs, "fields": t.each.iter().map(field).collect::<Vec<_>>()})
}

/// How much a term stands out, from the documents with it and all, here and in the background.
fn rise(r: &Rise, (fg, here, bg, all): (u64, u64, u64, u64)) -> Result<f64> {
    let (f, n, b, m) = (fg as f64, here as f64, bg.max(1) as f64, all.max(1) as f64);
    let table = |superset: bool| {
        // With the term and without, in the documents here and in the others.
        let (with, without) = (f, n - f);
        let (other, rest) = if superset { (b - f, m - b - without) } else { (b, m - b) };
        (with, without, other.max(0.0), rest.max(0.0))
    };
    let rarer = |(a, b, c, d): (f64, f64, f64, f64)| a / (a + b) < c / (c + d);
    Ok(match r {
        Rise::Jlh => (f / n - b / m) * ((f / n) / (b / m)),
        Rise::Percentage => f / b,
        Rise::Gnd(superset) => {
            let (b, m) = if *superset { (b, m) } else { (b + f, m + n) };
            let (x, y) = (b.ln(), n.ln());
            (-(x.max(y) - f.ln()) / (m.ln() - x.min(y))).exp()
        }
        Rise::ChiSquare(negatives, superset) => {
            let t = table(*superset);
            let (a, b, c, d) = t;
            if !negatives && rarer(t) {
                return Ok(0.0);
            }
            (a + b + c + d) * (a * d - b * c).powi(2) / ((a + b) * (c + d) * (a + c) * (b + d))
        }
        Rise::Mutual(negatives, superset) => {
            let t = table(*superset);
            let (a, b, c, d) = t;
            if !negatives && rarer(t) {
                return Ok(0.0);
            }
            let all = a + b + c + d;
            let part = |x: f64, row: f64, column: f64| match x {
                0.0 => 0.0,
                x => x / all * (all * x / (row * column)).log2(),
            };
            part(a, a + b, a + c) + part(b, a + b, b + d) + part(c, c + d, a + c) + part(d, c + d, b + d)
        }
        Rise::Script(p) => {
            let of = |k: &str, v: u64| (k.to_string(), V::Int(v as i64));
            let params = vec![
                of("_subset_freq", fg),
                of("_subset_size", here),
                of("_superset_freq", bg),
                of("_superset_size", all),
            ];
            let v = p.eval(params, vec![]);
            let v = v.map_err(|e| EsError::bad("script_exception", format!("runtime error: {e}")))?;
            v.num().unwrap_or(0.0)
        }
    })
}

fn int(k: &Key) -> i64 {
    if let Key::I(i) = k {
        *i
    } else {
        0
    }
}

/// `key` and, where it says more, `key_as_string`.
fn head(k: &Key, written: Written<'_>) -> Value {
    match (k, written) {
        (Key::Bool(b), _) => json!({"key": u8::from(*b), "key_as_string": b.to_string()}),
        (k, w) => match k.number().and_then(|n| w.of(n)) {
            Some(text) => json!({"key": k.json(), "key_as_string": plain(&text)}),
            None => json!({"key": k.json()}),
        },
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

/// The places of buckets in the order wanted. `span` says how long the one with some key is.
fn rank(
    v: &[(Key, Bucket)],
    subs: &[Agg],
    order: &[(String, bool)],
    scores: &[f64],
    span: impl Fn(&Key) -> Option<(f64, Step)>,
) -> Vec<usize> {
    let keys: Vec<Vec<f64>> = v
        .iter()
        .enumerate()
        .map(|(i, (k, b))| {
            let around = Around { docs: b.count, span: span(k) };
            let of = |(o, _): &(String, bool)| match o.as_str() {
                "_count" if !scores.is_empty() => scores[i],
                "_count" => b.count as f64,
                "_key" => 0.0,
                path => sort_value(subs, &filled(subs, &b.subs), path, around),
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

/// Puts the buckets of a histogram, which come by key, in the order wanted.
fn sorted(
    v: Vec<(Key, Bucket)>,
    subs: &[Agg],
    order: &[(String, bool)],
    span: impl Fn(&Key) -> Option<(f64, Step)>,
) -> Vec<(Key, Bucket)> {
    match order {
        [(k, up), ..] if k == "_key" => {
            let mut v = v;
            if !up {
                v.reverse();
            }
            v
        }
        _ => {
            let places = rank(&v, subs, order, &[], span);
            let mut v: Vec<Option<_>> = v.into_iter().map(Some).collect();
            places.into_iter().filter_map(|i| v[i].take()).collect()
        }
    }
}

impl<'a> State<'a, '_> {
    /// How the numbers of a field are written.
    fn written<'f>(&self, input: &'f Input) -> Written<'f>
    where
        'a: 'f,
    {
        match (&input.format, self.info.looks.get(&address(input)).map(|l| &l.1)) {
            (Some(Format { date: Ok(f), .. }), Some(Look::Date(_))) => Written::Date(f),
            (_, Some(Look::Date(f))) => Written::Date(f),
            (_, Some(Look::Bool)) => Written::Bool,
            (Some(Format { number: Ok(f), .. }), _) => Written::Number(f),
            _ => Written::No,
        }
    }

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
        halt::check()?;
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
        let written = self.written(&a.input);
        let single = |v: Option<f64>| {
            let v = v.filter(|v| v.is_finite());
            let mut o = json!({ "value": v });
            written.add(&mut o, &["value"]);
            o
        };
        Ok(match (p, &a.kind) {
            (Partial::Stats(s), Kind::Metric { op, .. }) => {
                let v = |w: &str| finite(s.get(w));
                let mut o = match op {
                    Metric::Avg => json!({"value": v("avg")}),
                    Metric::Sum => json!({"value": v("sum")}),
                    Metric::Min => json!({"value": v("min")}),
                    Metric::Max => json!({"value": v("max")}),
                    Metric::Count => json!({"value": s.count}),
                    Metric::Stats => s.json(None),
                    Metric::Extended(sigma) => s.json(Some(*sigma)),
                };
                match op {
                    Metric::Count => {}
                    Metric::Stats | Metric::Extended(_) => write_stats(&mut o, |v| written.of(v)),
                    _ => written.add(&mut o, &["value"]),
                }
                o
            }
            (Partial::Distinct(d), _) => json!({"value": d.estimate()}),
            (Partial::Quantiles(q), Kind::Boxes { .. }) => {
                let none = [
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    f64::NAN,
                    f64::NEG_INFINITY,
                ];
                let l = q.boxes().unwrap_or(none);
                let o = BOXES.iter().zip(l).map(|(k, v)| (k.to_string(), odd(v)));
                let mut o = Value::Object(o.collect());
                written.add(&mut o, &BOXES);
                o
            }
            (Partial::Quantiles(q), kind) => {
                let (at, vals, keyed) = match kind {
                    Kind::Percentiles { percents, keyed, .. } => (percents, q.at(percents), keyed),
                    Kind::Ranks { values, keyed, .. } => {
                        (values, values.iter().map(|v| q.rank(*v)).collect(), keyed)
                    }
                    _ => return Ok(single(q.deviation())),
                };
                percentiles(at, &vals, *keyed, |v| written.of(v))
            }
            (Partial::Weighted(sum, w), _) => single(Some(sum / w)),
            (Partial::Texts(t), Kind::Text { spread, .. }) => {
                let some = |v: Value| if t.count == 0 { Value::Null } else { v };
                let mut o = json!({
                    "count": t.count, "min_length": some(json!(if t.max == 0 { 0 } else { t.min })), "max_length": some(json!(t.max)),
                    "avg_length": some(json!(t.total as f64 / t.count as f64)), "entropy": t.entropy(),
                });
                if *spread && t.count == 0 {
                    o["distribution"] = Value::Null;
                } else if *spread {
                    let l = t.spread().into_iter().map(|(c, p)| (c.to_string(), json!(p)));
                    o["distribution"] = Value::Object(l.collect());
                }
                o
            }
            (Partial::Together(t), Kind::Together { parts, .. }) => together(&t, parts),
            (Partial::Groups(x, y), Kind::Test { how, .. }) => single(t_test(*how, &x, &y)),
            (Partial::Line(l), Kind::Line { with_sort, size, .. }) => {
                let at = |p: &(f64, i64)| {
                    let (lat, lon) = geo::unpack(p.1);
                    json!([lon, lat].map(|v| (v * 1e6).round() / 1e6))
                };
                let points: Vec<Value> = l.points.iter().map(at).collect();
                // One position does not make a line.
                let shape = match points.len() {
                    1 => json!({"type": "Point", "coordinates": points[0]}),
                    _ => json!({"type": "LineString", "coordinates": points}),
                };
                let mut o = json!({
                    "type": "Feature", "geometry": shape, "properties": {"complete": l.all <= *size as u64},
                });
                if *with_sort {
                    let whole = l.points.iter().all(|p| p.0.fract() == 0.0 && p.0.abs() < 9e15);
                    let shown = |p: &(f64, i64)| if whole { json!(p.0 as i64) } else { json!(p.0) };
                    o["properties"]["sort_values"] = l.points.iter().map(shown).collect();
                }
                o
            }
            (Partial::Corners(c), Kind::Bounds { wrap, .. }) => corners(&c, *wrap),
            (Partial::Center(n, lat, lon), _) => match n {
                0 => json!({"count": 0}),
                n => {
                    json!({"location": {"lat": lat / n as f64, "lon": lon / n as f64}, "count": n})
                }
            },
            (Partial::Middle(n, m), _) => match n {
                0 => json!({"count": 0}),
                n => json!({"location": {"lat": m.lat, "lon": m.lon}, "count": n}),
            },
            (Partial::Hits(mut hits, max), Kind::TopHits(req) | Kind::TopMetrics { request: req, .. }) => {
                req.sort_hits(&mut hits);
                if let Kind::TopMetrics { fields, .. } = &a.kind {
                    let top = hits.iter().take(req.size).map(|h| {
                        let shown = |f: &String, v: &Value| match (v.as_i64(), self.info.named(f)) {
                            (Some(ms), Look::Date(f)) => json!(f.write(ms, Zone::UTC)),
                            _ => v.clone(),
                        };
                        let m: Map<String, Value> =
                            fields.iter().zip(&h.extra).map(|(f, v)| (f.clone(), shown(f, v))).collect();
                        json!({"sort": req.shown_by(h, |f| self.info.named(f)), "metrics": m})
                    });
                    return Ok(json!({"top": top.collect::<Vec<_>>()}));
                }
                let key = Arc::as_ptr(req) as usize;
                if !self.tops.contains_key(&key) {
                    self.tops.insert(key, Renderer::new(self.snap, req.clone(), self.main)?);
                }
                let page = hits.into_iter().skip(req.from).take(req.size);
                let (far, here): (Vec<_>, Vec<_>) =
                    page.enumerate().partition(|(_, h)| self.snap.is_far(h.index));
                let mut shown: BTreeMap<usize, Value> = BTreeMap::new();
                let places: Vec<usize> = here.iter().map(|x| x.0).collect();
                let texts = self.tops[&key].render(here.into_iter().map(|x| x.1).collect(), self.taken)?;
                shown.extend(places.into_iter().zip(texts));
                let same = |m: &More| m.tops.iter().position(|t| Arc::ptr_eq(t, req));
                let top = self.more.as_ref().and_then(same).unwrap_or(0);
                for (place, h) in far {
                    shown.insert(place, json!({ LATER: self.later.len() }));
                    self.later.push((top, h));
                }
                let shown: Vec<Value> = shown.into_values().collect();
                // How many there are is filled in by the bucket around.
                json!({"hits": {"total": {"value": 0, "relation": "eq"}, "max_score": max.map(fields::score), "hits": shown}})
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
            Partial::Clusters(l) => return self.clusters(a, l),
            Partial::Categories(l) => return self.categories(a, l),
            Partial::Sample(s) => {
                let (count, subs) = s.whole();
                return self.bucket(a, json!({}), Bucket { count, subs });
            }
            Partial::Stats(s) if matches!(a.kind, Kind::Rate { .. }) => {
                let v = rate(&a.kind, &s, Around { docs: count, span: self.span });
                let mut o = json!({"value": finite(v)});
                self.written(&a.input).add(&mut o, &["value"]);
                return Ok(o);
            }
            p => {
                let mut v = self.metric(a, p)?;
                if matches!(a.kind, Kind::TopHits(_)) {
                    v["hits"]["total"]["value"] = json!(count);
                }
                return Ok(v);
            }
        };
        let info = self.info;
        let written = self.written(&a.input);
        let around = self.span;
        Ok(match info.kind(a) {
            Kind::Terms { field, size, order, min_doc_count, pick, versus, errors, .. } => {
                let max = if let Pick::Rare(n) = pick { *n } else { u64::MAX };
                let fits = |c: u64| c >= *min_doc_count && c <= max;
                let mut v: Vec<(Key, Bucket)> = map.into_iter().filter(|(_, b)| fits(b.count)).collect();
                let (mut scores, mut back, mut all) = (vec![], vec![], 0);
                if let Some(versus) = versus {
                    let keys: Vec<Key> = v.iter().map(|(k, _)| k.clone()).collect();
                    (all, back) = self.background(field, &keys, versus.others.as_ref())?;
                    for ((_, b), n) in v.iter().zip(&back) {
                        scores.push(rise(&versus.rise, (b.count, count, *n, all))?);
                    }
                }
                let mut idx = rank(&v, &a.subs, order, &scores, |_| around);
                idx.retain(|i| scores.get(*i).is_none_or(|s| *s > 0.0));
                let other: u64 = idx.iter().skip(*size).map(|&i| v[i].1.count).sum();
                let mut buckets = Vec::new();
                for &i in idx.iter().take(*size) {
                    let (k, b) = std::mem::replace(&mut v[i], (Key::I(0), Bucket::default()));
                    let mut o = self.bucket(a, head(&k, written), b)?;
                    if *errors {
                        o["doc_count_error_upper_bound"] = json!(error);
                    }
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
            Kind::Tuples { parts, size, composite, order, min_doc_count, errors, .. } => {
                let mut v: Vec<(Key, Bucket)> =
                    map.into_iter().filter(|(_, b)| b.count >= *min_doc_count).collect();
                let list = |k: &Key| if let Key::Many(l) = k { l.clone() } else { vec![] };
                let idx = if *composite {
                    let mut idx: Vec<usize> = (0..v.len()).collect();
                    idx.sort_by(|x, y| compare(parts, &list(&v[*x].0), &list(&v[*y].0)));
                    idx
                } else {
                    rank(&v, &a.subs, order, &[], |_| around)
                };
                let other: u64 = idx.iter().skip(*size).map(|&i| v[i].1.count).sum();
                let mut buckets = Vec::new();
                // Buckets of time, if there is one source of them.
                let mut times = parts.iter().enumerate().filter_map(|(n, p)| match p.cut {
                    Cut::Date(r) => Some((n, r)),
                    _ => None,
                });
                let time = times.next().filter(|_| *composite && times.next().is_none());
                for &i in idx.iter().take(*size) {
                    let (k, b) = std::mem::replace(&mut v[i], (Key::I(0), Bucket::default()));
                    let keys = list(&k);
                    if let Some((Key::I(t), r)) = time.map(|(n, r)| (&keys[n], r)) {
                        self.span = Some(span(&r, *t));
                    }
                    let shown = keys.iter().zip(parts).map(|(k, p)| {
                        let zone = if let Cut::Date(r) = p.cut { r.zone } else { Zone::UTC };
                        // In a list of several there is no room for two forms of a value.
                        match (k, self.written(&p.input), &p.input.format) {
                            (Key::I(ms), _, Some(Format { date: Ok(f), .. }))
                                if matches!(p.cut, Cut::Date(_)) =>
                            {
                                json!(f.write(*ms, zone))
                            }
                            // Pages go on from numbers, unless it was asked for something else.
                            (_, Written::Date(_), None) if *composite => k.json(),
                            (_, w @ (Written::Date(_) | Written::Number(_)), _) => {
                                k.number().and_then(|n| w.of(n)).unwrap_or_else(|| k.json())
                            }
                            _ => k.json(),
                        }
                    });
                    let shown: Vec<Value> = shown.collect();
                    let head = if *composite {
                        let named = parts.iter().map(|p| p.name.clone()).zip(shown);
                        json!({"key": named.collect::<Map<_, _>>()})
                    } else {
                        let text = keys.iter().zip(&shown).map(|(k, v)| match (k, v) {
                            (Key::F(f), Value::Number(_)) => java_text(f64::from_bits(*f)),
                            (_, v) => plain(v),
                        });
                        let text: Vec<String> = text.collect();
                        json!({"key": shown, "key_as_string": text.join("|")})
                    };
                    let mut o = self.bucket(a, head, b)?;
                    if *errors {
                        o["doc_count_error_upper_bound"] = json!(error);
                    }
                    buckets.push(o);
                }
                self.span = around;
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
            Kind::DateHistogram { rounding, min_doc_count, bounds, hard, keyed, order, .. } => {
                let start = |v: Option<i64>| v.map(|v| rounding.bucket(v).0);
                // The bucket with the end in it is no longer there, unlike the one with the beginning.
                let (first, end) = (start(hard.0).unwrap_or(i64::MIN), start(hard.1));
                map.retain(|k, _| int(k) >= first && end.is_none_or(|e| int(k) < e));
                let mut keys: Vec<i64> =
                    map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
                if *min_doc_count == 0 {
                    let lo = keys.iter().copied().chain(start(bounds.0)).min();
                    let hi = keys.iter().copied().chain(start(bounds.1)).max();
                    keys.clear();
                    if let (Some(mut t), Some(hi)) = (lo, hi) {
                        while t <= hi && keys.len() <= MAX_BUCKETS {
                            keys.push(t);
                            t = rounding.bucket(t).1;
                        }
                    }
                }
                keys.sort_unstable();
                let of_time = |k: &Key| Some(span(rounding, int(k)));
                let v = keys.into_iter().map(|k| (Key::I(k), map.remove(&Key::I(k)).unwrap_or_default()));
                let mut buckets = Vec::new();
                for (k, b) in sorted(v.collect(), &a.subs, order, of_time) {
                    self.span = of_time(&k);
                    let k = int(&k);
                    let head = match written {
                        Written::Date(f) => json!({"key_as_string": f.write(k, rounding.zone), "key": k}),
                        w => head(&Key::I(k), w),
                    };
                    buckets.push(self.bucket(a, head, b)?);
                }
                self.span = around;
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Prefix { v6, bits, append, keyed, min_doc_count, .. } => {
                let mut v: Vec<(u128, Bucket)> = map
                    .into_iter()
                    .filter(|(_, b)| b.count >= *min_doc_count)
                    .map(|(k, b)| (u128::from_str_radix(&k.text(), 16).unwrap_or(0), b))
                    .collect();
                v.sort_by_key(|x| x.0);
                let mut buckets = Vec::new();
                for (net, b) in v {
                    let mut key = crate::query::ip_text(net);
                    if *append {
                        key = format!("{key}/{bits}");
                    }
                    let mut head = json!({"key": key, "is_ipv6": v6, "prefix_length": bits});
                    if !v6 {
                        let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
                        head["netmask"] = json!(std::net::Ipv4Addr::from_bits(mask).to_string());
                    }
                    buckets.push(self.bucket(a, head, b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Histogram { interval, offset, min_doc_count, bounds, hard, keyed, order, .. } => {
                let step = |v: f64| ((v - offset) / interval).floor() as i64;
                let key = |k: i64| k as f64 * interval + offset;
                map.retain(|k, _| {
                    let v = key(int(k));
                    hard.0.is_none_or(|lo| v >= lo) && hard.1.is_none_or(|hi| v <= hi)
                });
                let mut keys: Vec<i64> =
                    map.iter().filter(|(_, b)| b.count >= *min_doc_count).map(|(k, _)| int(k)).collect();
                if *min_doc_count == 0 {
                    let lo = keys.iter().copied().chain(bounds.0.map(step)).min();
                    let hi = keys.iter().copied().chain(bounds.1.map(step)).max();
                    if let (Some(lo), Some(hi)) = (lo, hi) {
                        keys = (lo..=hi).take(MAX_BUCKETS + 1).collect();
                    }
                }
                keys.sort_unstable();
                let v = keys.into_iter().map(|k| (Key::I(k), map.remove(&Key::I(k)).unwrap_or_default()));
                let mut buckets = Vec::new();
                for (k, b) in sorted(v.collect(), &a.subs, order, |_| around) {
                    buckets.push(self.bucket(a, head(&Key::F(key(int(&k)).to_bits()), written), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                shape(buckets, *keyed)
            }
            Kind::Range { ranges, keyed, zone, .. } => {
                let show = |v: f64| match written {
                    Written::Date(f) => Some(json!(f.write(v as i64, *zone))),
                    w => w.of(v),
                };
                let name = |v: &Option<f64>| match v {
                    None => "*".to_string(),
                    Some(v) if v.is_infinite() => "*".to_string(),
                    Some(v) => show(*v).map_or_else(|| java_text(*v), |s| plain(&s)),
                };
                let mut buckets = Vec::new();
                for (i, (key, lo, hi)) in ranges.iter().enumerate() {
                    let key = key.clone().unwrap_or_else(|| format!("{}-{}", name(lo), name(hi)));
                    let mut head = json!({"key": key});
                    for (n, v) in [("from", lo), ("to", hi)] {
                        if let Some(v) = v.as_ref().filter(|v| v.is_finite()) {
                            head[n] = json!(v);
                            if let Some(t) = show(*v) {
                                head[format!("{n}_as_string")] = t;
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
                        Grid::Hex => geo::hexagon_text(c),
                    };
                    buckets.push(self.bucket(a, json!({ "key": name }), b)?);
                }
                parents(&a.pipes, &mut buckets)?;
                json!({ "buckets": buckets })
            }
            Kind::Filters { queries, other, keyed } => {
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
                if !anonymous && !keyed {
                    // Sorted by name, with the one for all others at the end.
                    let mut l: Vec<(String, Value)> = match a.pipes.is_empty() {
                        true => names.into_iter().zip(all).collect(),
                        false => all.into_iter().map(|b| (plain(&b["key"]), b)).collect(),
                    };
                    l.sort_by(|a, b| {
                        let last = |n: &String| other.as_ref() == Some(n);
                        last(&a.0).cmp(&last(&b.0)).then(a.0.cmp(&b.0))
                    });
                    let l = l.into_iter().map(|(n, b)| {
                        let mut o = json!({ "key": n });
                        o.as_object_mut().unwrap().extend(b.as_object().cloned().unwrap_or_default());
                        o
                    });
                    json!({ "buckets": l.collect::<Vec<_>>() })
                } else if anonymous {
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
            kind => {
                let head = match kind {
                    Kind::Chance { seed, probability } => json!({"seed": seed, "probability": probability}),
                    _ => json!({}),
                };
                return self.bucket(a, head, map.remove(&Key::I(0)).unwrap_or_default());
            }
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
        let written = self.written(&a.input);
        let mut buckets = Vec::new();
        for (k, b) in v {
            let head = match written {
                Written::Date(f) => json!({"key_as_string": f.write(k, *zone), "key": k}),
                w => head(&Key::I(k), w),
            };
            buckets.push(self.bucket(a, head, b)?);
        }
        parents(&a.pipes, &mut buckets)?;
        Ok(json!({"buckets": buckets, "interval": format!("{size}{}", AUTO[unit].2)}))
    }

    /// How many documents are compared with, and in how many of them each term is.
    fn background(&mut self, field: &str, keys: &[Key], others: Option<&Value>) -> Result<(u64, Vec<u64>)> {
        let now = self.info.now;
        // Nobody learns anything from this about documents that they may not see.
        let among = match (&self.info.only, others) {
            (Some(only), q) => {
                let q = q.cloned().unwrap_or(json!({"match_all": {}}));
                Some(crate::query::limited(q, only))
            }
            (None, q) => q.cloned(),
        };
        let mut all = match &among {
            Some(q) => crate::search::counts(self.snap, q, None, now)?.iter().map(|c| c.1).sum(),
            None => crate::search::documents(self.snap)?,
        };
        let mut out = crate::search::frequencies(self.snap, field, keys, among.as_ref(), now)?;
        if let Some(m) = &mut self.more {
            all += match &among {
                Some(q) => m.visit.count(q, None, now, true)?.iter().map(|c| c.1).sum(),
                None => m.visit.documents(),
            };
            let far = m.visit.terms(field, keys, among.as_ref(), now)?;
            out.iter_mut().zip(far).for_each(|(a, b)| *a += b);
        }
        Ok((all, out))
    }

    fn clusters(&mut self, a: &Agg, mut l: Vec<(Cluster, Vec<Partial>)>) -> Result<Value> {
        let Kind::Clusters { buckets: wanted, .. } = &a.kind else { unreachable!() };
        l.sort_by(|a, b| a.0.center().total_cmp(&b.0.center()));
        let each: Vec<Cluster> = l.iter().map(|x| x.0.clone()).collect();
        let (mut list, number) = gather(&each, *wanted);
        let mut subs: Vec<Vec<Partial>> = list.iter().map(|_| vec![]).collect();
        l.into_iter().zip(number).for_each(|((_, s), n)| merge(&mut subs[n], s));
        // Segments that saw different values may have found clusters that overlap.
        for n in 1..list.len() {
            if list[n - 1].max > list[n].min {
                let half = (list[n - 1].max + list[n].min) / 2.0;
                (list[n - 1].max, list[n].min) = (half, half);
            }
        }
        let mut buckets = Vec::new();
        for (c, subs) in list.into_iter().zip(subs) {
            let mut head = json!({"min": c.min, "key": c.center(), "max": c.max});
            self.written(&a.input).add(&mut head, &["min", "key", "max"]);
            buckets.push(self.bucket(a, head, Bucket { count: c.count, subs })?);
        }
        parents(&a.pipes, &mut buckets)?;
        Ok(json!({ "buckets": buckets }))
    }

    fn categories(&mut self, a: &Agg, l: Vec<category::Category>) -> Result<Value> {
        let Kind::Categories { size, min_doc_count, threshold, .. } = &a.kind else { unreachable!() };
        let mut buckets = Vec::new();
        let l = category::together(l, *threshold);
        halt::check()?;
        for c in l.into_iter().filter(|c| c.count >= *min_doc_count).take(*size) {
            let head =
                json!({"key": c.words.join(" "), "regex": c.regex(), "max_matching_length": c.longest});
            buckets.push(self.bucket(a, head, Bucket { count: c.count, subs: c.subs })?);
        }
        parents(&a.pipes, &mut buckets)?;
        Ok(json!({ "buckets": buckets }))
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
                out[n].iter().try_for_each(|v| self.taken.add_value(v))?;
            }
        }
        Ok(out)
    }
}

/// Percentiles, or ranks, by what was asked for or as a list.
pub fn percentiles(
    at: &[f64],
    vals: &[Option<f64>],
    keyed: bool,
    text: impl Fn(f64) -> Option<Value>,
) -> Value {
    let text = |v: &Option<f64>| v.and_then(&text);
    let it = at.iter().zip(vals);
    if !keyed {
        let one = |(p, v): (&f64, &Option<f64>)| {
            let mut o = json!({"key": p, "value": v});
            if let Some(t) = text(v) {
                o["value_as_string"] = t;
            }
            o
        };
        return json!({"values": it.map(one).collect::<Vec<_>>()});
    }
    let mut o = Map::new();
    for (p, v) in it {
        o.insert(format!("{p:?}"), json!(v));
        if let Some(t) = text(v) {
            o.insert(format!("{p:?}_as_string"), t);
        }
    }
    json!({ "values": o })
}

/// How long the bucket of time is that starts here.
fn span(r: &Rounding, start: i64) -> (f64, Step) {
    let (a, b) = r.bucket(start);
    ((b - a) as f64, r.step)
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
