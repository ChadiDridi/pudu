//! What is known about a group of rows while they come, in parts that can be put together.

use rustc_hash::FxHashSet;
use serde::{Deserialize, Serialize};

use super::funcs::{percentile, sized, Bad, Res};
use super::val::{decimal, Ty, Val};
use crate::sketch::{Distinct, Quantiles};

/// So many numbers are kept as they are. More become an estimate.
const FEW: usize = 5000;

pub struct Agg {
    pub name: &'static str,
    /// Columns, and constants after them.
    pub args: usize,
    pub consts: (usize, usize),
    pub ty: fn(&[Ty]) -> Result<Ty, Bad>,
    start: fn(&[Val], &[Ty]) -> State,
}

/// Distances from the mean to the power of two, three and four.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct Moments {
    n: f64,
    mean: f64,
    m2: f64,
    m3: f64,
    m4: f64,
}

impl Moments {
    fn add(&mut self, o: Moments) {
        if o.n == 0.0 {
            return;
        }
        let a = *self;
        let n = a.n + o.n;
        let d = o.mean - a.mean;
        let dn = d / n;
        self.m4 = a.m4
            + o.m4
            + d * dn * dn * dn * a.n * o.n * (a.n * a.n - a.n * o.n + o.n * o.n)
            + 6.0 * dn * dn * (a.n * a.n * o.m2 + o.n * o.n * a.m2)
            + 4.0 * dn * (a.n * o.m3 - o.n * a.m3);
        self.m3 = a.m3 + o.m3 + d * dn * dn * a.n * o.n * (a.n - o.n) + 3.0 * dn * (a.n * o.m2 - o.n * a.m2);
        self.m2 = a.m2 + o.m2 + d * dn * a.n * o.n;
        self.mean = a.mean + dn * o.n;
        self.n = n;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum State {
    Rows(u64),
    Count(u64),
    Whole(i128, u64),
    /// The sum, what got lost in it, and how many.
    Real(f64, f64, u64),
    Extreme(Val, bool),
    Distinct(Distinct),
    Numbers(Vec<f64>, Option<Quantiles>),
    Values(FxHashSet<Val>),
    /// The best so far, how many, and whether those are the largest.
    Top(Vec<Val>, usize, bool),
    Moments(Moments),
    Squares(f64, u64),
    Weighted(f64, f64),
    Center(f64, f64, u64),
    /// West, east, north, south.
    Around(Option<[f64; 4]>),
    /// What it is ordered by, the value, and whether the last one is wanted.
    Edge(Option<(Val, Val)>, bool),
}

fn number(t: &[Ty], i: usize) -> Result<(), Bad> {
    if t[i].is_number() {
        Ok(())
    } else {
        Err((i, "numeric except unsigned_long or counter types"))
    }
}

fn double(t: &[Ty]) -> Result<Ty, Bad> {
    number(t, 0).map(|()| Ty::Double)
}

fn same(t: &[Ty]) -> Result<Ty, Bad> {
    match t[0] {
        Ty::Unsupported | Ty::Source | Ty::Point | Ty::Shape => {
            Err((0, "representable except unsigned_long and spatial types"))
        }
        t => Ok(t.plain()),
    }
}

fn any(t: &[Ty]) -> Result<Ty, Bad> {
    if t[0] == Ty::Unsupported {
        return Err((0, "any type except unsupported"));
    }
    Ok(Ty::Long)
}

fn point(t: &[Ty], ty: Ty) -> Result<Ty, Bad> {
    if matches!(t[0], Ty::Point | Ty::Null) {
        Ok(ty)
    } else {
        Err((0, "geo_point"))
    }
}

fn numbers(_: &[Val], _: &[Ty]) -> State {
    State::Numbers(vec![], None)
}

fn moments(_: &[Val], _: &[Ty]) -> State {
    State::Moments(Moments::default())
}

fn total(_: &[Val], t: &[Ty]) -> State {
    if t[0] == Ty::Double {
        State::Real(0.0, 0.0, 0)
    } else {
        State::Whole(0, 0)
    }
}

macro_rules! a {
    ($name:literal, $args:expr, $min:expr, $max:expr, $ty:expr, $start:expr) => {
        Agg { name: $name, args: $args, consts: ($min, $max), ty: $ty, start: $start }
    };
}

pub static ALL: &[Agg] = &[
    a!("rows", 0, 0, 0, |_| Ok(Ty::Long), |_, _| State::Rows(0)),
    a!("count", 1, 0, 0, any, |_, _| State::Count(0)),
    // How many rows have a value, which may be several.
    a!("count_rows", 1, 0, 0, any, |_, _| State::Rows(0)),
    a!("count_distinct", 1, 0, 1, any, |_, _| State::Distinct(Distinct::default())),
    a!(
        "sum",
        1,
        0,
        0,
        |t| {
            number(t, 0)?;
            Ok(if t[0] == Ty::Double { Ty::Double } else { Ty::Long })
        },
        total
    ),
    a!("avg", 1, 0, 0, double, total),
    a!("min", 1, 0, 0, same, |_, _| State::Extreme(Val::Null, false)),
    a!("max", 1, 0, 0, same, |_, _| State::Extreme(Val::Null, true)),
    a!("median", 1, 0, 0, double, numbers),
    a!("percentile", 1, 1, 1, double, numbers),
    a!("percentile_rank", 1, 1, 1, double, numbers),
    a!("median_absolute_deviation", 1, 0, 0, double, numbers),
    a!("std_dev", 1, 0, 0, double, moments),
    a!("variance", 1, 0, 0, double, moments),
    a!("stddev_samp", 1, 0, 0, double, moments),
    a!("var_samp", 1, 0, 0, double, moments),
    a!("skewness", 1, 0, 0, double, moments),
    a!("kurtosis", 1, 0, 0, double, moments),
    a!("sum_of_squares", 1, 0, 0, double, |_, _| State::Squares(0.0, 0)),
    a!("values", 1, 0, 0, same, |_, _| State::Values(FxHashSet::default())),
    a!("top", 1, 2, 2, same, |c, _| {
        let desc = c[1].as_str().is_some_and(|s| s.eq_ignore_ascii_case("desc"));
        State::Top(vec![], c[0].as_int().unwrap_or(1).clamp(0, 10_000) as usize, desc)
    }),
    a!(
        "weighted_avg",
        2,
        0,
        0,
        |t| {
            number(t, 1)?;
            double(t)
        },
        |_, _| State::Weighted(0.0, 0.0)
    ),
    a!("st_centroid_agg", 1, 0, 0, |t| point(t, Ty::Point), |_, _| State::Center(0.0, 0.0, 0)),
    a!("st_extent_agg", 1, 0, 0, |t| point(t, Ty::Shape), |_, _| State::Around(None)),
    a!("first", 2, 0, 0, same, |_, _| State::Edge(None, false)),
    a!("last", 2, 0, 0, same, |_, _| State::Edge(None, true)),
];

pub fn find(name: &str) -> Option<&'static Agg> {
    ALL.iter().find(|a| a.name == name)
}

impl Agg {
    pub fn start(&self, consts: &[Val], tys: &[Ty]) -> State {
        (self.start)(consts, tys)
    }
}

fn hash(v: &Val) -> u64 {
    match v {
        Val::Int(i) => crate::sketch::mix(*i as u64),
        Val::Num(f) => crate::sketch::mix(f.to_bits()),
        Val::Str(s) | Val::Ver(s) => crate::sketch::hash_bytes(s.as_bytes()),
        v => crate::sketch::hash_bytes(format!("{v:?}").as_bytes()),
    }
}

/// Adds without losing the small ones.
fn sum(s: &mut f64, lost: &mut f64, v: f64) {
    let y = v - *lost;
    let t = *s + y;
    // Infinite sums stay so.
    *lost = if t.is_finite() { (t - *s) - y } else { 0.0 };
    *s = t;
}

fn keep_best(l: &mut Vec<Val>, n: usize, desc: bool) {
    l.sort_by(|a, b| if desc { b.order(a) } else { a.order(b) });
    l.truncate(n);
}

impl State {
    /// Adds a row. Its size may grow by the number that is returned.
    pub fn add(&mut self, a: &[&Val]) -> usize {
        let mut grown = 0;
        match self {
            State::Rows(n) => *n += u64::from(a.first().is_none_or(|v| !v.is_null())),
            State::Count(n) => *n += a[0].all().len() as u64,
            State::Whole(s, n) => {
                for v in a[0].all() {
                    if let Val::Int(i) = v {
                        *s += i128::from(*i);
                        *n += 1;
                    }
                }
            }
            State::Real(s, lost, n) => {
                for v in a[0].all().iter().filter_map(Val::as_num) {
                    sum(s, lost, v);
                    *n += 1;
                }
            }
            State::Extreme(best, max) => {
                for v in a[0].all() {
                    let o = v.order(best);
                    if best.is_null() || (if *max { o.is_gt() } else { o.is_lt() }) {
                        *best = v.clone();
                    }
                }
            }
            State::Distinct(d) => a[0].all().iter().for_each(|v| {
                d.add(hash(v));
                grown += 8;
            }),
            State::Numbers(l, more) => {
                for v in a[0].all().iter().filter_map(Val::as_num) {
                    grown += 8;
                    match more {
                        Some(q) => q.add(v),
                        None => l.push(v),
                    }
                }
                if l.len() > FEW {
                    let q = more.get_or_insert_default();
                    l.drain(..).for_each(|v| q.add(v));
                }
            }
            State::Values(s) => {
                for v in a[0].all() {
                    if !s.contains(v) {
                        grown += v.size();
                        s.insert(v.clone());
                    }
                }
            }
            State::Top(l, n, desc) => {
                for v in a[0].all() {
                    grown += v.size();
                    l.push(v.clone());
                }
                if l.len() > *n * 2 + 16 {
                    keep_best(l, *n, *desc);
                }
            }
            State::Moments(m) => {
                for mean in a[0].all().iter().filter_map(Val::as_num) {
                    m.add(Moments { n: 1.0, mean, ..Default::default() });
                }
            }
            State::Squares(s, n) => {
                for v in a[0].all().iter().filter_map(Val::as_num) {
                    *s += v * v;
                    *n += 1;
                }
            }
            State::Weighted(s, w) => {
                if let (Some(v), Some(x)) = (a[0].as_num(), a[1].as_num()) {
                    *s += v * x;
                    *w += x;
                }
            }
            State::Center(y, x, n) => {
                for v in a[0].all() {
                    if let Val::Point(lat, lon) = v {
                        *y += lat;
                        *x += lon;
                        *n += 1;
                    }
                }
            }
            State::Around(b) => {
                for v in a[0].all() {
                    if let Val::Point(lat, lon) = v {
                        let o = [*lon, *lon, *lat, *lat];
                        *b = Some(b.map_or(o, |b| around(b, o)));
                    }
                }
            }
            State::Edge(best, last) => {
                let (v, by) = (a[0], a[1]);
                if !v.is_null() && !by.is_null() {
                    let better = |b: &(Val, Val)| {
                        let o = by.order(&b.0);
                        if *last {
                            o.is_gt()
                        } else {
                            o.is_lt()
                        }
                    };
                    if best.as_ref().is_none_or(better) {
                        *best = Some((by.clone(), v.clone()));
                    }
                }
            }
        }
        grown
    }

    pub fn merge(&mut self, o: State) {
        match (self, o) {
            (State::Rows(a), State::Rows(b)) | (State::Count(a), State::Count(b)) => *a += b,
            (State::Whole(a, n), State::Whole(b, m)) => {
                *a += b;
                *n += m;
            }
            (State::Real(a, lost, n), State::Real(b, more, m)) => {
                sum(a, lost, -more);
                sum(a, lost, b);
                *n += m;
            }
            (s @ State::Extreme(..), State::Extreme(b, _)) => {
                s.add(&[&b]);
            }
            (State::Distinct(a), State::Distinct(b)) => a.merge(b),
            (State::Numbers(l, more), State::Numbers(b, q)) => {
                l.extend(b);
                match (&mut *more, q) {
                    (Some(a), Some(b)) => a.merge(b),
                    (a @ None, b) => *a = b,
                    _ => {}
                }
                if l.len() > FEW || more.is_some() {
                    let q = more.get_or_insert_default();
                    l.drain(..).for_each(|v| q.add(v));
                }
            }
            (State::Values(a), State::Values(b)) => a.extend(b),
            (State::Top(a, n, desc), State::Top(b, ..)) => {
                a.extend(b);
                keep_best(a, *n, *desc);
            }
            (State::Moments(a), State::Moments(b)) => a.add(b),
            (State::Squares(a, n), State::Squares(b, m)) => {
                *a += b;
                *n += m;
            }
            (State::Weighted(a, n), State::Weighted(b, m)) => {
                *a += b;
                *n += m;
            }
            (State::Center(a, b, n), State::Center(c, d, m)) => {
                *a += c;
                *b += d;
                *n += m;
            }
            (State::Around(a), State::Around(b)) => {
                *a = match (*a, b) {
                    (Some(a), Some(b)) => Some(around(a, b)),
                    (a, b) => a.or(b),
                }
            }
            (s @ State::Edge(..), State::Edge(Some((by, v)), _)) => {
                s.add(&[&v, &by]);
            }
            _ => {}
        }
    }

    pub fn size(&self) -> usize {
        size_of::<State>()
            + match self {
                State::Numbers(l, _) => l.len() * 8,
                State::Values(s) => s.iter().map(Val::size).sum(),
                State::Top(l, ..) => l.iter().map(Val::size).sum(),
                State::Distinct(Distinct::Exact(s)) => s.len() * 8,
                State::Distinct(Distinct::Hll(b)) => b.len(),
                _ => 0,
            }
    }

    pub fn finish(self, name: &str, consts: &[Val]) -> Res {
        let real =
            |f: f64| if f.is_finite() { Ok(Val::Num(f)) } else { Err("not a finite double number".into()) };
        Ok(match self {
            State::Rows(n) | State::Count(n) => Val::Int(n as i64),
            State::Whole(_, 0) | State::Real(_, _, 0) | State::Squares(_, 0) | State::Center(_, _, 0) => {
                Val::Null
            }
            State::Whole(s, n) if name == "avg" => Val::Num(s as f64 / n as f64),
            State::Whole(s, _) => return sized(i64::try_from(s).ok(), Ty::Long),
            State::Real(s, _, n) if name == "avg" => return real(s / n as f64),
            State::Real(s, ..) | State::Squares(s, _) => return real(s),
            State::Extreme(v, _) => v,
            State::Distinct(d) => Val::Int(d.estimate() as i64),
            State::Numbers(mut l, q) => {
                let p = consts.first().and_then(Val::as_num).unwrap_or(50.0);
                let v = match q {
                    Some(q) if name == "median_absolute_deviation" => q.deviation(),
                    Some(q) if name == "percentile_rank" => q.rank(p),
                    Some(q) => q.at(&[p])[0],
                    None if l.is_empty() => None,
                    None => {
                        l.sort_by(f64::total_cmp);
                        match name {
                            "median_absolute_deviation" => {
                                let m = percentile(&l, 50.0);
                                let mut d: Vec<f64> = l.iter().map(|x| (x - m).abs()).collect();
                                d.sort_by(f64::total_cmp);
                                Some(percentile(&d, 50.0))
                            }
                            "percentile_rank" => {
                                Some(100.0 * l.partition_point(|x| *x <= p) as f64 / l.len() as f64)
                            }
                            _ => Some(percentile(&l, p.clamp(0.0, 100.0))),
                        }
                    }
                };
                v.map_or(Val::Null, Val::Num)
            }
            State::Values(s) => {
                let mut l: Vec<Val> = s.into_iter().collect();
                l.sort_by(Val::order);
                Val::many(l)
            }
            State::Top(mut l, n, desc) => {
                keep_best(&mut l, n, desc);
                Val::many(l)
            }
            State::Moments(m) => {
                let (n, var) = (m.n, m.m2 / m.n);
                let v = match name {
                    _ if n == 0.0 => return Ok(Val::Null),
                    "std_dev" => var.sqrt(),
                    "variance" => var,
                    "stddev_samp" | "var_samp" if n < 2.0 => return Ok(Val::Null),
                    "stddev_samp" => (m.m2 / (n - 1.0)).sqrt(),
                    "var_samp" => m.m2 / (n - 1.0),
                    _ if m.m2 == 0.0 => return Ok(Val::Null),
                    "skewness" => m.m3 / n / var.powf(1.5),
                    _ => m.m4 / n / (var * var),
                };
                return real(v);
            }
            State::Weighted(_, 0.0) => Val::Null,
            State::Weighted(s, w) => return real(s / w),
            State::Center(y, x, n) => Val::Point(y / n as f64, x / n as f64),
            State::Around(b) => b.map_or(Val::Null, |b| {
                Val::str(format!(
                    "BBOX ({}, {}, {}, {})",
                    decimal(b[0]),
                    decimal(b[1]),
                    decimal(b[2]),
                    decimal(b[3])
                ))
            }),
            State::Edge(b, _) => b.map_or(Val::Null, |b| b.1),
        })
    }
}

fn around(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0].min(b[0]), a[1].max(b[1]), a[2].max(b[2]), a[3].min(b[3])]
}
