//! Running aggregations on the segments of an index, and merging what comes out.

use std::cell::RefCell;
use std::collections::BinaryHeap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use indexmap::IndexSet;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tantivy::schema::Field;
use tantivy::{DocAddress, DocId, Score, SegmentReader};

use super::category::{Category, Sorter};
use super::sums::{best, gather, one, Chosen, Cluster, Compared, Line, Moments, Sample, Texts, Together};
use super::{auto_limit, limits, Agg, Cut, Filter, Grid, Input, Kind, Mode, Part, Pick, Rounding, AUTO};
use crate::analysis::{Analyzer, END};
use crate::asked::{Asked, Key, Look, Of};
use crate::columns::Col;
use crate::dates::Zone;
use crate::docs::{self, Bound, DocHost, Env, Lines, Type};
use crate::error::EsError;
use crate::fields;
use crate::formats::{DateFormat, Format};
use crate::geo;
use crate::halt;
use crate::lazy::{Sift, Sifted};
use crate::mapping::Target;
use crate::query::shapes::Drawings;
use crate::query::{ip_num, Ctx};
use crate::scan::Level;
use crate::script::V;
use crate::search::{self, At, Hit, Ranked, SortColumn, SortPlan};
use crate::shape::{Middle, MOST};
use crate::sketch::{hash_bytes, mix, Distinct, Quantiles};
use crate::version::Version;

mod gauge;
mod kin;
use gauge::Clock;
pub use gauge::{measure, names, told};
pub use kin::settle;
use kin::Sides;

/// A segment only reports its largest terms beyond this many.
const MAX_SEGMENT_TERMS: usize = 50_000;
/// Distinct (parent, key) pairs one segment may hold, to bound memory.
const MAX_SEGMENT_BUCKETS: usize = 2_000_000;

/// An aggregation resolved against one index.
pub struct Plan {
    agg: Agg,
    target: Target,
    filters: Vec<Sift>,
    /// The values that a bucket has several of, or that a metric needs besides its own.
    parts: Vec<Target>,
    /// What documents without a value count as, here and in each of the parts.
    missing: Option<Key>,
    missing_parts: Vec<Option<Key>>,
    /// What a bucket has to be for, and must not be for.
    lists: [Option<Listed>; 2],
    /// Where this page of a `composite` begins.
    after: Option<Vec<Key>>,
    /// The ranges, as exact as the column is.
    ends: Vec<(Option<f64>, Option<f64>)>,
    sort: Vec<SortPlan>,
    /// The `nested` field around this aggregation, and the one that it goes to.
    level: (Option<String>, Option<String>),
    /// There is no such field to go to, or those who ask do not see it.
    nowhere: bool,
    names: Field,
    env: Option<Arc<Env>>,
    /// Who the parents or children are that it is about.
    sides: Option<Sides>,
    subs: Vec<Plan>,
    /// Only for a search with `profile`.
    clock: Option<Arc<Clock>>,
}

impl Plan {
    pub fn needs_scores(&self) -> bool {
        self.agg.needs_scores()
    }
}

/// The terms that `include` and `exclude` are about.
enum Listed {
    These(FxHashSet<Key>),
    Like(Filter),
    After(Filter, Key),
}

impl Listed {
    fn new(name: &str, f: &Filter, asked: &Asked<'_>) -> Result<Listed, String> {
        match f {
            Filter::List(l) => {
                let keys = l.iter().map(|v| asked.listed(v).map(Key::plain));
                Ok(Listed::These(keys.collect::<Result<_, _>>()?))
            }
            Filter::Regex(_) if asked.of != Of::Text => Err(format!("Aggregation [{name}] cannot support regular expression style include/exclude settings as they can only be applied to string fields. Use an array of values for include/exclude clauses")),
            Filter::Start { after: Some(k), .. } => {
                Ok(Listed::After(f.clone(), asked.listed(&json!(k))?.plain()))
            }
            f => Ok(Listed::Like(f.clone())),
        }
    }

    fn has(&self, k: &Key) -> bool {
        match self {
            Listed::These(l) => l.contains(&k.clone().plain()),
            Listed::Like(f) => f.matches(&k.text()),
            Listed::After(f, a) => k.clone().plain() > *a && f.matches(&k.text()),
        }
    }
}

/// The same aggregation with what only its field could tell the meaning of.
fn settled(name: &str, kind: &Kind, asked: Asked<'_>) -> Result<Option<Kind>, String> {
    let mut out = kind.clone();
    match &mut out {
        Kind::Range { raw, ranges, date, zone, from: None, .. } => {
            let asked = asked.at(*zone);
            *ranges = raw
                .iter()
                .map(|(name, a, z)| Ok((name.clone(), asked.end(a, *date)?, asked.end(z, *date)?)))
                .collect::<Result<_, String>>()?;
            super::arrange(ranges);
        }
        Kind::DateHistogram { raw, bounds, hard, rounding, .. } if !raw.is_null() => {
            let asked = asked.at(rounding.zone);
            (*bounds, *hard) = limits(name, raw, |v| asked.bound(v)).map_err(|e| e.to_string())?;
        }
        _ => return Ok(None),
    }
    Ok(Some(out))
}

fn target(ctx: &Ctx<'_>, field: &str, input: &Input) -> Target {
    let of = (!field.is_empty()).then(|| ctx.column(field));
    match &input.script {
        Some((p, ty)) => {
            // What is made of numbers is a number, unless told otherwise.
            let ty = match &of {
                Some(Target::Long(_) | Target::Double(_)) if *ty == Type::Text => Type::Double,
                Some(Target::Date(_)) if *ty == Type::Text => Type::Date,
                _ => *ty,
            };
            Target::Runtime(Arc::new(Bound::script(p.clone(), ty, of, ctx.env())))
        }
        None => of.unwrap_or(Target::Unmapped),
    }
}

/// Fails if there is something wrong with how the values of a field are to be written.
fn check_format(kind: &Kind, f: Option<&Format>, t: &Target) -> Result<()> {
    let Some(f) = f else { return Ok(()) };
    let bad = |m: &str| Err(EsError::bad("illegal_argument_exception", m).into());
    let ty = match t {
        _ if matches!(
            kind,
            Kind::DateHistogram { .. } | Kind::AutoDate { .. } | Kind::Range { date: true, .. }
        ) =>
        {
            Type::Date
        }
        // They have fields of their own, all of them numbers.
        _ if matches!(kind, Kind::Weighted { .. } | Kind::Test { .. }) => Type::Double,
        // Another index may have the field, and there it can be a date.
        Target::Unmapped => return Ok(()),
        Target::Long(_) | Target::Double(_) => Type::Double,
        Target::Date(_) => Type::Date,
        Target::Runtime(b) if b.ty == Type::Long => Type::Double,
        Target::Runtime(b) => b.ty,
        _ => Type::Text,
    };
    match ty {
        Type::Date => f.date.as_ref().map_or_else(|m| bad(m), |_| Ok(())),
        Type::Double => f.number.as_ref().map_or_else(|m| bad(m), |_| Ok(())),
        _ => bad(&format!("Field {t:?} does not support custom formats")),
    }
}

/// Whether an aggregation makes no sense with texts.
fn numeric(kind: &Kind) -> bool {
    match kind {
        Kind::Metric { op, .. } => *op != super::Metric::Count,
        Kind::DateHistogram { .. }
        | Kind::AutoDate { .. }
        | Kind::Histogram { .. }
        | Kind::Range { .. }
        | Kind::Percentiles { .. }
        | Kind::Ranks { .. }
        | Kind::Deviation { .. } => true,
        _ => false,
    }
}

fn check(ctx: &Ctx<'_>, a: &Agg, name: Option<&str>, t: &Target) -> Result<()> {
    let kind = &a.kind;
    let bad = |m: String| Err(EsError::bad("illegal_argument_exception", m).into());
    let unfit = || {
        let (name, ty) = match t {
            Target::Index(_) => ("_index", "constant_keyword"),
            Target::Runtime(b) => (&*b.name, b.ty.name()),
            t => t.field().map_or(("", ""), |p| (p, ctx.mapping.type_name(p))),
        };
        bad(format!("Field [{name}] of type [{ty}] is not supported for aggregation [{}]", a.ty))
    };
    let geo = matches!(
        kind,
        Kind::Cells { .. } | Kind::Bounds { .. } | Kind::Centroid { .. } | Kind::Range { from: Some(_), .. }
    );
    // Those that take the words out of a text.
    let words = matches!(kind, Kind::Terms { words: Some(_), .. } | Kind::Categories { .. });
    let numbers = matches!(
        kind,
        Kind::Boxes { .. }
            | Kind::Clusters { .. }
            | Kind::Rate { .. }
            | Kind::Together { .. }
            | Kind::Test { .. }
    );
    let fits = match t {
        Target::Unmapped => true,
        Target::Text(_) if words => return Ok(()),
        _ if numbers => match t {
            Target::Long(_) | Target::Double(_) => true,
            Target::Bool(_) => !matches!(kind, Kind::Boxes { .. }),
            Target::Runtime(b) => matches!(b.ty, Type::Long | Type::Double | Type::Bool),
            _ => false,
        },
        Target::Double(_) if matches!(kind, Kind::Terms { pick: Pick::Rare(_), .. }) => {
            return bad("RareTerms aggregation does not support floating point fields.".into())
        }
        Target::Double(_) if matches!(kind, Kind::Terms { pick: Pick::Significant, .. }) => {
            return bad("No support for examining floating point numerics".into())
        }
        _ if words || matches!(kind, Kind::Text { .. }) => match t {
            Target::Keyword(_) | Target::Words(..) | Target::Index(_) => true,
            Target::Runtime(b) => b.ty == Type::Text,
            _ => false,
        },
        _ if matches!(kind, Kind::Prefix { .. }) => match t {
            Target::Ip(_) => true,
            Target::Runtime(b) => b.ty == Type::Text,
            _ => false,
        },
        _ => true,
    };
    if !fits && !matches!(t, Target::Text(_)) {
        return unfit();
    }
    ctx.sorts(name, t)?;
    match t {
        Target::Unmapped => Ok(()),
        Target::Geo(_) if matches!(kind, Kind::Cardinality { .. }) => Ok(()),
        Target::Geo(_)
            if !geo
                && !matches!(kind, Kind::Missing { .. } | Kind::Metric { op: super::Metric::Count, .. }) =>
        {
            unfit()
        }
        Target::Shape(_) => match kind {
            Kind::Cells { .. } | Kind::Bounds { .. } | Kind::Centroid { .. } => Ok(()),
            Kind::Cardinality { .. } | Kind::Metric { op: super::Metric::Count, .. } => {
                bad("scripts and term aggs are not supported by geo_shape or shape doc values".into())
            }
            _ => unfit(),
        },
        Target::Vector(..) if !matches!(kind, Kind::Missing { .. }) => unfit(),
        Target::Range(..)
            if matches!(
                kind,
                Kind::Missing { .. }
                    | Kind::Cardinality { .. }
                    | Kind::Metric { op: super::Metric::Count, .. }
            ) =>
        {
            Ok(())
        }
        Target::Range(..) => unfit(),
        Target::Runtime(b) if geo && b.ty != Type::Geo => unfit(),
        Target::Runtime(b) if b.ty == Type::Text && numeric(kind) && name.is_some_and(|n| n == b.name) => {
            unfit()
        }
        Target::Geo(_) | Target::Runtime(_) => Ok(()),
        _ if geo => unfit(),
        Target::Keyword(_) | Target::Version(_) | Target::Words(..) | Target::Ip(_) | Target::Index(_)
            if numeric(kind) =>
        {
            unfit()
        }
        t if matches!(kind, Kind::IpRange { .. }) && !matches!(t, Target::Ip(_)) => unfit(),
        _ => Ok(()),
    }
}

pub fn plan(aggs: &[Agg], ctx: &Ctx<'_>, info: &mut super::Info) -> Result<Vec<Plan>> {
    let mut out = Vec::new();
    for a in aggs {
        let target = a.kind.field().map_or(Target::Unmapped, |f| target(ctx, f, &a.input));
        check(ctx, a, a.kind.field(), &target)?;
        check_format(&a.kind, a.input.format.as_ref(), &target)?;
        let said = |m: String| anyhow::Error::from(EsError::bad("illegal_argument_exception", m));
        let holds = a.kind.holds();
        let asked = || Asked::new(ctx, &target, holds, a.input.format.as_ref());
        let known = !matches!(target, Target::Unmapped);
        if a.kind.field().is_some() {
            let look = match (known, holds) {
                (false, Type::Date) => Look::Date(DateFormat::default()),
                _ => Look::of(ctx, &target),
            };
            info.look(&a.input, known, look);
        }
        let missing = match (&a.input.missing, &a.kind) {
            (Some(m), Kind::IpRange { .. } | Kind::Prefix { .. }) => {
                Some(fields::ip(m).map(|ip| Key::Ip(ip_num(ip))).map_err(said)?)
            }
            (Some(m), _) => Some(asked().missing(m).map_err(said)?),
            _ => None,
        };
        let settled = settled(&a.name, &a.kind, asked()).map_err(said)?;
        if let Some(k) = &settled {
            info.settle(a, known, k.clone());
        }
        let mut ends = Vec::new();
        if let Some(Kind::Range { ranges, .. }) = &settled {
            let own = asked();
            let exact = |v: Option<f64>| v.map(|v| own.kept(v)).transpose();
            // The ends of a `date_range` are whole numbers.
            let date = matches!(a.kind, Kind::Range { date: true, .. });
            for (_, a, z) in ranges {
                ends.push(if date { (*a, *z) } else { (exact(*a).map_err(said)?, exact(*z).map_err(said)?) });
            }
        }
        let mut lists = [None, None];
        if let Kind::Terms { include, exclude, .. } = &a.kind {
            for (l, f) in lists.iter_mut().zip([include, exclude]) {
                *l = f.as_ref().map(|f| Listed::new(&a.name, f, &asked())).transpose().map_err(said)?;
            }
        }
        let queries: Vec<&Value> = match &a.kind {
            Kind::Filter { query } => vec![query],
            Kind::Filters { queries, .. } => queries.iter().map(|(_, q)| q).collect(),
            Kind::Matrix { queries, .. } => queries.iter().map(|(_, q)| q).collect(),
            Kind::Test { filters, .. } => filters.iter().flatten().collect(),
            _ => vec![],
        };
        let mut filters = Vec::new();
        for q in queries {
            filters.push(Sift::new(&*ctx.parse(q)?, ctx.searcher)?);
        }
        if let (Kind::Missing { field }, Target::Text(_)) = (&a.kind, &target) {
            // Text has no column; its field name is indexed instead.
            let q = ctx.parse(&json!({"exists": {"field": field}}))?;
            filters.push(Sift::new(&*q, ctx.searcher)?);
        }
        let mut level = (ctx.path.clone(), None);
        let mut nowhere = false;
        let mut inside = ctx.clone();
        match &a.kind {
            Kind::Nested { path } => {
                nowhere = !ctx.mapping.is_nested(path);
                level.1 = Some(path.clone());
                inside = ctx.inside(Some(path.clone()));
            }
            Kind::Reverse { path } => {
                if ctx.path.is_none() {
                    let m = format!(
                        "Reverse nested aggregation [{}] can only be used inside a [nested] aggregation",
                        a.name
                    );
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                // Only what is around these objects is a way back.
                let around = |p: &String| {
                    ctx.path.as_ref() == Some(p)
                        || ctx.path.iter().any(|at| ctx.mapping.nested_around(at).contains(p))
                };
                nowhere = path.as_ref().is_some_and(|p| !ctx.mapping.is_nested(p) || !around(p));
                level.1.clone_from(path);
                inside = ctx.inside(path.clone());
            }
            Kind::Kin { .. } => inside = ctx.inside(None),
            _ => {}
        }
        let list: Vec<&Part> = match &a.kind {
            Kind::Tuples { parts, .. } => parts.iter().collect(),
            Kind::Weighted { value, weight } => vec![&**value, &**weight],
            Kind::Together { parts, .. } => parts.iter().collect(),
            Kind::Test { a, b, .. } => vec![&**a, &**b],
            Kind::Line { point, sort, .. } => vec![&**point, &**sort],
            _ => vec![],
        };
        let mut parts: Vec<Target> = Vec::new();
        let mut missing_parts = Vec::new();
        let mut after = Vec::new();
        for (n, p) in list.into_iter().enumerate() {
            let t = self::target(ctx, &p.field, &p.input);
            let place =
                matches!(p.cut, Cut::Tile(_)) || matches!(a.kind, Kind::Line { .. }) && parts.is_empty();
            match &t {
                Target::Geo(_) | Target::Unmapped if place => {}
                t if matches!(a.kind, Kind::Line { .. })
                    && (place || !matches!(t, Target::Long(_) | Target::Double(_) | Target::Date(_))) =>
                {
                    let m = format!("[geo_line] cannot use {t:?} as its [{}]", p.name);
                    return Err(EsError::bad("illegal_argument_exception", m).into());
                }
                t => check(ctx, a, Some(&p.field), t)?,
            }
            check_format(&a.kind, p.input.format.as_ref(), &t)?;
            let holds = match p.cut {
                Cut::Value if matches!(a.kind, Kind::Tuples { .. }) => Type::Text,
                Cut::Date(_) => Type::Date,
                Cut::Tile(_) => Type::Geo,
                _ => Type::Double,
            };
            let known = !matches!(t, Target::Unmapped);
            info.look(&p.input, known, Look::of(ctx, &t));
            let asked = Asked::new(ctx, &t, holds, p.input.format.as_ref());
            let own = p.input.missing.as_ref().map(|m| asked.missing(m));
            missing_parts.push(own.transpose().map_err(said)?);
            if let Kind::Tuples { after: Some(all), .. } = &a.kind {
                let key = match (p.cut, &all[&p.name]) {
                    (_, Value::Null) => Ok(Key::Null),
                    (Cut::Tile(_), v) => Ok(Key::S(super::plain(v))),
                    (Cut::Interval(..), v) => super::number(v)
                        .map(Key::real)
                        .ok_or_else(|| format!("For input string: \"{}\"", super::plain(v))),
                    (Cut::Date(r), v) => asked.at(r.zone).after(v),
                    // What another index has, this one is not asked for.
                    (Cut::Value, v) if !known => asked.missing(v),
                    (Cut::Value, v) => asked.after(v),
                };
                after.push(key.map_err(|m| said(format!("Cannot set after key in the composite aggregation [{}] - incompatible value in the position {n}: {m}", a.name)))?);
            }
            parts.push(t);
        }
        if let Kind::TopMetrics { fields, request } = &a.kind {
            for f in fields {
                let t = ctx.column(f);
                check(ctx, a, Some(f), &t)?;
                info.name(f, !matches!(t, Target::Unmapped), Look::of(ctx, &t));
                parts.push(t);
            }
            for f in request.sort_fields() {
                let t = ctx.column(f);
                if let Of::Text | Of::Ip | Of::Version = Asked::new(ctx, &t, Type::Double, None).of {
                    return Err(said(format!(
                        "error building sort for field [{f}] of type [{}]: only supported on numeric fields",
                        ctx.mapping.type_name(f)
                    )));
                }
                info.name(f, !matches!(t, Target::Unmapped), Look::of(ctx, &t));
            }
        }
        let sort = match &a.kind {
            Kind::TopHits(r) => r.plan_sort(ctx)?,
            Kind::TopMetrics { request, .. } => request.plan_sort(ctx)?,
            _ => vec![],
        };
        let mut agg = a.clone();
        if let Some(k) = settled {
            agg.kind = k;
        }
        out.push(Plan {
            agg,
            target,
            filters,
            parts,
            missing,
            missing_parts,
            lists,
            after: matches!(&a.kind, Kind::Tuples { after: Some(_), .. }).then_some(after),
            ends,
            sort,
            level,
            nowhere,
            names: ctx.fields.names,
            env: match a.kind {
                Kind::Scripted(_)
                | Kind::Test { .. }
                | Kind::Categories { .. }
                | Kind::Terms { words: Some(_), .. } => Some(ctx.env()),
                _ => None,
            },
            sides: match &a.kind {
                Kind::Kin { up, child } => Sides::new(ctx, *up, child)?,
                _ => None,
            },
            subs: plan(&a.subs, &inside, info)?,
            clock: None,
        });
    }
    Ok(out)
}

/// The order of the buckets of a `composite` aggregation.
pub fn compare(parts: &[Part], a: &[Key], b: &[Key]) -> std::cmp::Ordering {
    use std::cmp::Ordering::{Equal, Greater, Less};
    for (p, (a, b)) in parts.iter().zip(a.iter().zip(b)) {
        let c = match (a, b) {
            (Key::Null, Key::Null) => Equal,
            (Key::Null, _) => {
                if p.missing_first {
                    Less
                } else {
                    Greater
                }
            }
            (_, Key::Null) => {
                if p.missing_first {
                    Greater
                } else {
                    Less
                }
            }
            _ if p.desc => a.order(b).reverse(),
            _ => a.order(b),
        };
        if c.is_ne() {
            return c;
        }
    }
    Equal
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Bucket {
    pub count: u64,
    pub subs: Vec<Partial>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Partial {
    /// Buckets, and how many documents a pruned term may have had.
    Buckets(FxHashMap<Key, Bucket>, u64),
    /// Those of an `auto_date_histogram`, and the smallest unit that can be right.
    Auto(FxHashMap<Key, Bucket>, usize),
    Stats(Stats),
    Distinct(Distinct),
    Quantiles(Quantiles),
    /// The sum of the products, and that of the weights.
    Weighted(f64, f64),
    Corners(Corners),
    /// How many points, and the sums of their coordinates.
    Center(u64, f64, f64),
    /// With the best score of all, if hits have scores.
    Hits(Vec<Hit>, Option<f32>),
    States(#[serde(with = "crate::shards::read::text")] Vec<Value>),
    Texts(Texts),
    Together(Together),
    /// Two groups, or the differences within one.
    Groups(Moments, Moments),
    Line(Line),
    Sample(Sample),
    Clusters(Vec<(Cluster, Vec<Partial>)>),
    Categories(Vec<Category>),
    /// How many documents had shapes with as many dimensions as this, and the middle of those.
    Middle(u64, Middle),
    /// What documents have in the field that says who their parents or children are, as numbers of the values in each
    /// segment. Only until `settle`, so no other node gets to see it.
    #[serde(skip)]
    Kin(Vec<(u32, Vec<u32>)>),
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Stats {
    pub count: u64,
    pub sum: f64,
    pub squares: f64,
    pub min: f64,
    pub max: f64,
}

impl Default for Stats {
    fn default() -> Self {
        Stats { count: 0, sum: 0.0, squares: 0.0, min: f64::INFINITY, max: f64::NEG_INFINITY }
    }
}

/// The outermost points, those in the west and in the east each for themselves: the smallest box
/// around them may be the one across the date line.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Corners {
    pub top: f64,
    pub bottom: f64,
    pub west: (f64, f64),
    pub east: (f64, f64),
}

impl Corners {
    fn add(&mut self, (lat, lon): geo::Point) {
        self.top = self.top.max(lat);
        self.bottom = self.bottom.min(lat);
        let side = if lon.is_sign_negative() { &mut self.west } else { &mut self.east };
        *side = (side.0.min(lon), side.1.max(lon));
    }
}

impl Default for Corners {
    fn default() -> Self {
        let none = (f64::INFINITY, f64::NEG_INFINITY);
        Corners { top: f64::NEG_INFINITY, bottom: f64::INFINITY, west: none, east: none }
    }
}

/// Adds the middle of some shapes to that of others. Lines do not count next to areas.
fn mingle(n: &mut u64, a: &mut Middle, m: u64, b: Middle) {
    if m == 0 || *n > 0 && a.dimensions > b.dimensions {
        return;
    }
    if *n == 0 || a.dimensions < b.dimensions {
        (*n, *a) = (m, b);
        return;
    }
    let all = a.weight + b.weight;
    let mix = |x: f64, y: f64| (x * a.weight + y * b.weight) / all;
    (*n, *a) = (*n + m, Middle { weight: all, lat: mix(a.lat, b.lat), lon: mix(a.lon, b.lon), ..*a });
}

impl Partial {
    pub(super) fn empty(k: &Kind) -> Partial {
        match k {
            Kind::Metric { .. } => Partial::Stats(Stats::default()),
            Kind::Cardinality { .. } => Partial::Distinct(Distinct::default()),
            Kind::Percentiles { .. } | Kind::Ranks { .. } | Kind::Deviation { .. } => {
                Partial::Quantiles(Quantiles::default())
            }
            Kind::Weighted { .. } => Partial::Weighted(0.0, 0.0),
            Kind::Bounds { .. } => Partial::Corners(Corners::default()),
            Kind::Centroid { .. } => Partial::Center(0, 0.0, 0.0),
            Kind::TopHits(_) | Kind::TopMetrics { .. } => Partial::Hits(vec![], None),
            Kind::Scripted(_) => Partial::States(vec![]),
            Kind::AutoDate { least, .. } => Partial::Auto(FxHashMap::default(), *least),
            Kind::Text { .. } => Partial::Texts(Texts::default()),
            Kind::Boxes { .. } => Partial::Quantiles(Quantiles::default()),
            Kind::Together { .. } => Partial::Together(Together::default()),
            Kind::Test { .. } => Partial::Groups(Moments::default(), Moments::default()),
            Kind::Rate { .. } => Partial::Stats(Stats::default()),
            Kind::Line { .. } => Partial::Line(Line::default()),
            Kind::Best { .. } => Partial::Sample(Sample::default()),
            Kind::Clusters { .. } => Partial::Clusters(vec![]),
            Kind::Categories { .. } => Partial::Categories(vec![]),
            Kind::Terms { .. }
            | Kind::Tuples { .. }
            | Kind::DateHistogram { .. }
            | Kind::Histogram { .. }
            | Kind::Range { .. }
            | Kind::IpRange { .. }
            | Kind::Prefix { .. }
            | Kind::Cells { .. }
            | Kind::Filters { .. }
            | Kind::Filter { .. }
            | Kind::Matrix { .. }
            | Kind::Nested { .. }
            | Kind::Reverse { .. }
            | Kind::Kin { .. }
            | Kind::Global
            | Kind::Chance { .. }
            | Kind::Missing { .. } => Partial::Buckets(FxHashMap::default(), 0),
        }
    }

    fn merge(&mut self, o: Partial) {
        match (self, o) {
            (Partial::Buckets(a, ea), Partial::Buckets(b, eb)) => {
                *ea += eb;
                join(a, b);
            }
            (Partial::Auto(a, ua), Partial::Auto(b, ub)) => {
                *ua = (*ua).max(ub);
                join(a, b);
            }
            (Partial::Stats(a), Partial::Stats(b)) => {
                a.count += b.count;
                a.sum += b.sum;
                a.squares += b.squares;
                a.min = a.min.min(b.min);
                a.max = a.max.max(b.max);
            }
            (Partial::Distinct(a), Partial::Distinct(b)) => a.merge(b),
            (Partial::Quantiles(a), Partial::Quantiles(b)) => a.merge(b),
            (Partial::Weighted(a, x), Partial::Weighted(b, y)) => (*a, *x) = (*a + b, *x + y),
            (Partial::Corners(a), Partial::Corners(b)) => {
                a.top = a.top.max(b.top);
                a.bottom = a.bottom.min(b.bottom);
                a.west = (a.west.0.min(b.west.0), a.west.1.max(b.west.1));
                a.east = (a.east.0.min(b.east.0), a.east.1.max(b.east.1));
            }
            (Partial::Center(n, a, b), Partial::Center(m, c, d)) => (*n, *a, *b) = (*n + m, *a + c, *b + d),
            (Partial::Middle(n, a), Partial::Middle(m, b)) => mingle(n, a, m, b),
            // One of them has nothing, or its index has points there. Shapes count more than those.
            (Partial::Middle(..), Partial::Center(..)) => {}
            (a @ Partial::Center(..), b @ Partial::Middle(..)) => *a = b,
            (Partial::Hits(a, x), Partial::Hits(b, y)) => {
                a.extend(b);
                *x = (*x).into_iter().chain(y).reduce(f32::max);
            }
            (Partial::States(a), Partial::States(b)) => a.extend(b),
            (Partial::Texts(a), Partial::Texts(b)) => a.merge(b),
            (Partial::Together(a), Partial::Together(b)) => a.merge(b),
            (Partial::Groups(a, x), Partial::Groups(b, y)) => {
                a.merge(b);
                x.merge(y);
            }
            (Partial::Line(a), Partial::Line(b)) => a.merge(b),
            (Partial::Sample(a), Partial::Sample(b)) => a.merge(b),
            (Partial::Clusters(a), Partial::Clusters(b)) => a.extend(b),
            (Partial::Categories(a), Partial::Categories(b)) => a.extend(b),
            (Partial::Kin(a), Partial::Kin(b)) => a.extend(b),
            _ => unreachable!("partial results of different aggregations"),
        }
    }
}

fn join(a: &mut FxHashMap<Key, Bucket>, b: FxHashMap<Key, Bucket>) {
    for (k, v) in b {
        match a.entry(k) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(v);
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let t = e.get_mut();
                t.count += v.count;
                merge(&mut t.subs, v.subs);
            }
        }
    }
}

pub fn merge(a: &mut Vec<Partial>, b: Vec<Partial>) {
    if a.is_empty() {
        *a = b;
    } else {
        a.iter_mut().zip(b).for_each(|(x, y)| x.merge(y));
    }
}

type Tuple = Vec<Option<u64>>;

#[allow(clippy::large_enum_variant)] // One per aggregation and segment.
enum Work {
    Terms {
        col: Col,
        dense: Vec<u32>,
        missing: bool,
    },
    Tuples {
        cols: Vec<Col>,
        parts: Vec<Part>,
        seen: IndexSet<Tuple>,
        dates: Vec<(i64, i64)>,
    },
    Date {
        col: Col,
        rounding: Rounding,
        cur: (i64, i64),
    },
    /// With the unit of each parent, and the buckets it has got in that.
    AutoDate {
        col: Col,
        zone: Zone,
        target: usize,
        units: Vec<(usize, FxHashSet<u64>)>,
        least: usize,
    },
    Histogram {
        col: Col,
        interval: f64,
        offset: f64,
    },
    Range {
        col: Col,
        ranges: Vec<(Option<f64>, Option<f64>)>,
        from: Option<(geo::Point, f64)>,
    },
    IpRange {
        col: Col,
        ips: Vec<u128>,
        ranges: Vec<(Option<u128>, Option<u128>)>,
        missing: Option<u128>,
    },
    Cells {
        col: Col,
        grid: Grid,
        precision: u32,
        bounds: Option<geo::Shape>,
        /// Whether a cell seen before touches the bounds.
        inside: FxHashMap<u64, bool>,
    },
    Filters(Vec<Sifted>, bool),
    Matrix(Vec<Sifted>),
    All,
    /// Counts of the texts in each bucket, by their raw values.
    Texts {
        col: Col,
        missing: Option<String>,
        seen: FxHashMap<(u32, u64), u64>,
        none: Vec<u64>,
    },
    Together {
        cols: Vec<(usize, Col)>,
        mode: Mode,
        out: Vec<Together>,
    },
    Groups {
        cols: [Col; 2],
        who: [Option<Sifted>; 2],
        paired: bool,
        out: Vec<(Moments, Moments)>,
    },
    Line {
        point: Col,
        sort: Col,
        size: usize,
        desc: bool,
        out: Vec<Line>,
    },
    /// The raw values are positions in the list of networks.
    Prefix {
        col: Col,
        ips: Vec<u128>,
        v6: bool,
        mask: u128,
        nets: IndexSet<u128>,
        missing: Option<u128>,
    },
    /// The words of texts, and hashes of so many in a row that were there before.
    Words {
        lines: Lines,
        /// How the field cuts them into words, in indices that have analyzers.
        cutter: Option<Arc<Analyzer>>,
        vocabulary: IndexSet<String>,
        new: bool,
        rows: FxHashSet<u64>,
    },
    /// With a value for documents that have none.
    Categories {
        texts: TextsOf,
        sorter: Sorter,
        threshold: f64,
        without: Vec<regex::Regex>,
        missing: Option<String>,
    },
    /// The best documents of each bucket, whose children only start when all have been seen.
    Best {
        col: Option<Col>,
        size: usize,
        per: usize,
        kept: Vec<Vec<Candidate>>,
    },
    Clusters {
        col: Col,
        fine: usize,
        first: usize,
        out: Vec<Clustered>,
    },
    /// The objects to go to, and the level the documents are of.
    Nested(Level, Level),
    /// The level to go back to, and the last document of it in each bucket.
    Reverse(Level, FxHashMap<u32, DocId>),
    /// The field that parents and children share, that with the kinds, the kind that counts, and what was in the
    /// first for each bucket.
    Kin(Col, Col, Option<u64>, FxHashSet<(u32, u64)>),
    Missing(Col, Option<Sifted>),
    Stats(Col, Vec<Stats>),
    Distinct {
        col: Col,
        hashes: Vec<u64>,
        missing: Option<u64>,
        out: Vec<Distinct>,
    },
    Quantiles(Col, Vec<Quantiles>),
    Weighted(Col, Col, Vec<(f64, f64)>),
    Corners(Col, Vec<Corners>),
    Center(Col, Vec<(u64, f64, f64)>),
    Middle(Drawings, Vec<(u64, Middle)>),
    Sides(Drawings, Vec<Corners>),
    /// The cells that shapes are in. The last one says that there were too many.
    Grid(Drawings, Grid, u32, Option<geo::Shape>, bool),
    Top {
        sort: Vec<SortColumn>,
        size: usize,
        /// In each bucket, and the best score there.
        best: Vec<(BinaryHeap<Ranked>, f32)>,
        scored: bool,
        metrics: Vec<(Col, Target)>,
    },
    Scripted {
        init: Option<DocHost>,
        map: DocHost,
        combine: DocHost,
        states: Vec<Option<V>>,
    },
}

/// Where whole texts come from.
enum TextsOf {
    Column(Col),
    Lines(Box<Lines>),
}

impl TextsOf {
    fn each(&mut self, d: DocId, mut f: impl FnMut(&str)) {
        match self {
            TextsOf::Column(c) => c.each(&[d], |_, v| f(&c.string(v))),
            TextsOf::Lines(l) => l.of(d).iter().for_each(|s| f(s)),
        }
    }
}

/// A document that may be among the best ones, and the raw value of what it is one of few with.
#[derive(Clone, Copy)]
struct Candidate {
    score: Score,
    doc: DocId,
    key: Option<u64>,
}

impl Candidate {
    fn order(&self, o: &Candidate) -> std::cmp::Ordering {
        o.score.total_cmp(&self.score).then(self.doc.cmp(&o.doc))
    }
}

/// The clusters in one bucket.
#[derive(Default)]
struct Clustered {
    /// Values from before there were any clusters.
    waiting: Vec<(f64, DocId, Score)>,
    list: Vec<Cluster>,
    /// The number of each one, as they get new neighbours.
    numbers: Vec<u64>,
    /// The usual distance between two.
    apart: f64,
}

impl Clustered {
    /// Makes clusters of the values that wait. Returns which document is in which one.
    fn start(&mut self, fine: usize) -> Vec<(DocId, u64, Score)> {
        let mut l = std::mem::take(&mut self.waiting);
        l.sort_by(|a, b| a.0.total_cmp(&b.0));
        let each: Vec<Cluster> = l.iter().map(|x| Cluster::of(x.0)).collect();
        let (list, number) = gather(&each, fine);
        if let (Some(a), Some(b)) = (list.first(), list.last()) {
            self.apart = (b.center() - a.center()) / list.len() as f64;
        }
        self.numbers = (0..list.len() as u64).collect();
        self.list = list;
        l.iter().zip(number).map(|(x, n)| (x.1, n as u64, x.2)).collect()
    }

    /// The number of the cluster for one more value.
    fn add(&mut self, v: f64, fine: usize) -> u64 {
        let after = self.list.partition_point(|c| c.center() < v);
        let far = |n: usize| self.list.get(n).map_or(f64::INFINITY, |c| (c.center() - v).abs());
        let before = after.wrapping_sub(1);
        let n = if far(before) <= far(after) { before } else { after };
        let c = &self.list[n];
        if (v < c.min || v > c.max) && far(n) > self.apart && self.list.len() < fine * 2 {
            let number = self.numbers.len() as u64;
            self.list.insert(after, Cluster::of(v));
            self.numbers.insert(after, number);
            return number;
        }
        self.list[n].add(v);
        self.numbers[n]
    }
}

/// The documents being collected and their scores.
type Scores = Rc<RefCell<(Vec<DocId>, Vec<Score>)>>;

/// An aggregation running on one segment.
pub struct Run {
    plan: Arc<Vec<Plan>>,
    nodes: Vec<Node>,
    at: At,
    scores: Scores,
    scored: bool,
}

#[derive(Default)]
struct Slots {
    ids: FxHashMap<(u32, u64), u32>,
    /// `(parent bucket, raw key)` of each bucket.
    keys: Vec<(u32, u64)>,
    counts: Vec<u64>,
    last: Option<((u32, u64), u32)>,
}

impl Slots {
    /// The number of a bucket.
    fn id(&mut self, parent: u32, key: u64) -> Option<u32> {
        let k = (parent, key);
        match self.last {
            Some((lk, id)) if lk == k => Some(id),
            _ => {
                if self.keys.len() >= MAX_SEGMENT_BUCKETS && !self.ids.contains_key(&k) {
                    return None; // reported as an error by `finish`
                }
                let id = *self.ids.entry(k).or_insert_with(|| {
                    self.keys.push(k);
                    self.counts.push(0);
                    self.keys.len() as u32 - 1
                });
                self.last = Some((k, id));
                Some(id)
            }
        }
    }
}

struct Node {
    work: Work,
    slots: Slots,
    subs: Vec<Node>,
    docs: Vec<DocId>,
    buckets: Vec<u32>,
    scores: Scores,
    clock: Option<Arc<Clock>>,
}

/// Raw key of the bucket for documents without a value.
const MISSING: u64 = u64::MAX;

/// The same number has to hash alike whatever the type of its column, and whole numbers must not
/// be rounded to decimal ones for that.
fn hash_whole(n: i128) -> u64 {
    match i64::try_from(n) {
        Ok(n) => mix(n as u64),
        Err(_) => mix(mix(n as u64)),
    }
}

fn hash_real(f: f64) -> u64 {
    match f.fract() == 0.0 && f.abs() < 1.8e19 {
        true => hash_whole(f as i128),
        false => mix(f.to_bits()),
    }
}

fn hash_number(c: &Col, raw: u64) -> u64 {
    match c {
        c if c.is_float() => hash_real(f64::from_bits(raw)),
        c if c.is_unsigned() => hash_whole(raw.into()),
        _ => hash_whole((raw as i64).into()),
    }
}

fn hash_key(k: &Key) -> u64 {
    match k {
        Key::I(i) => hash_whole((*i).into()),
        Key::U(u) => hash_whole((*u).into()),
        k => hash_real(k.number().unwrap_or(0.0)),
    }
}
const UNSET: u32 = u32::MAX;

/// The column with another value for documents that have none.
fn open(r: &SegmentReader, t: &Target, missing: Option<&Key>) -> tantivy::Result<Col> {
    let col = Col::open(r, t)?;
    Ok(match missing {
        Some(m) => col.or(m, t),
        None => col,
    })
}

/// The address that documents without one are to have.
fn address(m: &Key) -> u128 {
    if let Key::Ip(n) = m {
        *n
    } else {
        u128::MAX
    }
}

/// The addresses of documents, looked up in those of `addresses` if it knows them.
fn each_address(
    col: &Col,
    ips: &[u128],
    missing: Option<u128>,
    docs: &[DocId],
    mut f: impl FnMut(usize, u128),
) {
    let mut seen = vec![false; if missing.is_some() { docs.len() } else { 0 }];
    col.each(docs, |i, v| {
        if let Some(s) = seen.get_mut(i) {
            *s = true;
        }
        f(
            i,
            match ips.get(v as usize) {
                Some(ip) => *ip,
                None => col.string(v).parse().map_or(u128::MAX, ip_num),
            },
        );
    });
    if let Some(m) = missing {
        seen.iter().enumerate().filter(|(_, s)| !**s).for_each(|(i, _)| f(i, m));
    }
}

/// Gives documents to children after all have been seen, in their order.
fn hand_on(subs: &mut [Node], scores: &Scores, mut l: Vec<(DocId, u32, Score)>) {
    if subs.is_empty() {
        return;
    }
    l.sort_by_key(|x| x.0);
    let before = scores.take();
    let halt = halt::own();
    for l in l.chunks(64) {
        if halt.is_over() {
            break;
        }
        let docs: Vec<DocId> = l.iter().map(|x| x.0).collect();
        let buckets: Vec<u32> = l.iter().map(|x| x.1).collect();
        *scores.borrow_mut() = (docs.clone(), l.iter().map(|x| x.2).collect());
        subs.iter_mut().for_each(|s| s.collect(&docs, &buckets));
    }
    scores.replace(before);
}

impl Node {
    fn open(p: &Plan, r: &SegmentReader, root: bool, at: At, scores: &Scores) -> tantivy::Result<Node> {
        let begin = Instant::now();
        let missing = p.missing.as_ref();
        let special = matches!(
            p.agg.kind,
            Kind::Terms { .. }
                | Kind::Cardinality { .. }
                | Kind::Missing { .. }
                | Kind::Text { .. }
                | Kind::Categories { .. }
                | Kind::IpRange { .. }
                | Kind::Prefix { .. }
        );
        // There is no number that says that there is none.
        let special = special
            && !(matches!(p.agg.kind, Kind::Terms { .. }) && missing.is_some_and(|m| m.number().is_some()));
        let mut col = open(r, &p.target, missing.filter(|_| !special))?;
        if let Some(m) = missing.filter(|_| special) {
            col = col.with(m);
        }
        let part = |n: usize| open(r, &p.parts[n], p.missing_parts[n].as_ref());
        let lines = |fields: &[String]| Lines::new(p.env.clone().unwrap(), r, fields);
        let drawings = || Drawings::open(r, p.target.field().unwrap_or_default());
        let work = match &p.agg.kind {
            Kind::Terms { field, words: Some(w), .. }
                if !matches!(p.target, Target::Unmapped)
                    && (!w.from.is_empty() || matches!(p.target, Target::Text(_))) =>
            {
                let m = &p.env.as_ref().unwrap().mapping;
                let own = &[m.whole_of(field).unwrap_or(field).to_string()];
                Work::Words {
                    cutter: m.analyzer_of(m.real(field)).ok().filter(|_| m.analyzed),
                    lines: lines(if w.from.is_empty() { own } else { &w.from })?,
                    vocabulary: IndexSet::new(),
                    new: w.new,
                    rows: FxHashSet::default(),
                }
            }
            Kind::Text { .. } => {
                let missing = missing.map(Key::text);
                Work::Texts { col, missing, seen: FxHashMap::default(), none: vec![] }
            }
            Kind::Categories { field, threshold, without, .. } => Work::Categories {
                texts: match &p.target {
                    Target::Text(_) => TextsOf::Lines(Box::new(lines(std::slice::from_ref(field))?)),
                    _ => TextsOf::Column(col),
                },
                sorter: Sorter::default(),
                threshold: *threshold,
                without: without.clone(),
                missing: missing.map(Key::text),
            },
            Kind::Together { parts, mode } => {
                let mut cols = Vec::new();
                for (n, t) in p.parts.iter().enumerate().take(parts.len()) {
                    // A field that is not there says nothing about the others.
                    if !matches!(t, Target::Unmapped) {
                        cols.push((n, part(n)?));
                    }
                }
                Work::Together { cols, mode: *mode, out: vec![] }
            }
            Kind::Test { filters, how, .. } => {
                let mut sets = p.filters.iter().map(|f| f.open(r));
                let mut who = [None, None];
                for (w, f) in who.iter_mut().zip(filters) {
                    if f.is_some() {
                        *w = sets.next().transpose()?;
                    }
                }
                Work::Groups {
                    cols: [part(0)?, part(1)?],
                    who,
                    paired: *how == Compared::Paired,
                    out: vec![],
                }
            }
            Kind::Line { size, desc, .. } => {
                Work::Line { point: part(0)?, sort: part(1)?, size: *size, desc: *desc, out: vec![] }
            }
            Kind::Prefix { v6, bits, .. } => {
                let free = 128 - bits - if *v6 { 0 } else { 96 };
                let mask = u128::MAX.checked_shl(free).unwrap_or(0);
                let missing = missing.map(address);
                Work::Prefix { ips: col.addresses()?, col, v6: *v6, mask, nets: IndexSet::new(), missing }
            }
            Kind::Best { size, per, .. } => {
                Work::Best { col: (*per != usize::MAX).then_some(col), size: *size, per: *per, kept: vec![] }
            }
            Kind::Clusters { fine, first, .. } => {
                Work::Clusters { col, fine: *fine, first: *first, out: vec![] }
            }
            Kind::Terms { .. } => {
                let dense = match &col {
                    Col::S(_, s) if root && s.num_terms() <= 1 << 20 => vec![UNSET; s.num_terms()],
                    _ => vec![],
                };
                Work::Terms { col, dense, missing: special && missing.is_some() }
            }
            Kind::Tuples { parts, .. } => {
                let mut cols = Vec::new();
                for (t, m) in p.parts.iter().zip(&p.missing_parts) {
                    let c = Col::open(r, t)?;
                    cols.push(match m {
                        Some(m) => c.with(m),
                        None => c,
                    });
                }
                Work::Tuples {
                    cols,
                    parts: parts.clone(),
                    seen: IndexSet::new(),
                    dates: vec![(0, 0); parts.len()],
                }
            }
            Kind::DateHistogram { rounding, .. } => Work::Date { col, rounding: *rounding, cur: (0, 0) },
            Kind::AutoDate { target, least, zone, .. } => {
                Work::AutoDate { col, zone: *zone, target: *target, units: vec![], least: *least }
            }
            Kind::Histogram { interval, offset, .. } => {
                Work::Histogram { col, interval: *interval, offset: *offset }
            }
            Kind::Range { ranges, from, .. } => {
                let own = || ranges.iter().map(|r| (r.1, r.2)).collect();
                Work::Range { col, ranges: if from.is_some() { own() } else { p.ends.clone() }, from: *from }
            }
            Kind::IpRange { ranges, .. } => Work::IpRange {
                ips: col.addresses()?,
                col,
                ranges: ranges.iter().map(|r| (r.1, r.2)).collect(),
                missing: missing.map(address),
            },
            Kind::Cells { grid, precision, bounds, .. } if matches!(p.target, Target::Shape(_)) => {
                Work::Grid(drawings()?, *grid, *precision, bounds.clone(), false)
            }
            Kind::Cells { grid, precision, bounds, .. } => {
                let (bounds, inside) = (bounds.clone(), FxHashMap::default());
                Work::Cells { col, grid: *grid, precision: *precision, bounds, inside }
            }
            Kind::Filter { .. } | Kind::Filters { .. } => Work::Filters(
                p.filters.iter().map(|f| f.open(r)).collect::<tantivy::Result<_>>()?,
                matches!(p.agg.kind, Kind::Filters { other: Some(_), .. }),
            ),
            Kind::Matrix { .. } => {
                Work::Matrix(p.filters.iter().map(|f| f.open(r)).collect::<tantivy::Result<_>>()?)
            }
            Kind::Global | Kind::Chance { .. } => Work::All,
            Kind::Nested { .. } | Kind::Reverse { .. } if p.nowhere => Work::Filters(vec![], false),
            Kind::Nested { .. } => Work::Nested(
                Level::open(r, p.names, p.level.1.as_deref())?,
                Level::open(r, p.names, p.level.0.as_deref())?,
            ),
            Kind::Reverse { .. } => {
                Work::Reverse(Level::open(r, p.names, p.level.1.as_deref())?, FxHashMap::default())
            }
            // Then nothing is missing.
            Kind::Kin { .. } => match &p.sides {
                Some(s) => {
                    let (col, kinds) = s.open(r)?;
                    let kind = match &kinds {
                        Col::S(_, words) => words.dictionary().term_ord(&s.kind)?,
                        _ => None,
                    };
                    Work::Kin(col, kinds, kind, FxHashSet::default())
                }
                None => Work::Filters(vec![], false),
            },
            Kind::Missing { .. } if missing.is_some() => Work::Filters(vec![], false),
            Kind::Missing { .. } => Work::Missing(col, p.filters.first().map(|f| f.open(r)).transpose()?),
            Kind::Metric { .. } | Kind::Rate { .. } => Work::Stats(col, vec![]),
            Kind::Cardinality { .. } => {
                let mut hashes = Vec::new();
                if let Col::S(_, s) = &col {
                    hashes.reserve_exact(s.num_terms());
                    let mut st = s.dictionary().stream()?;
                    while st.advance() {
                        hashes.push(hash_bytes(st.key()));
                    }
                }
                let missing = missing.map(|m| match m.number() {
                    Some(_) => hash_key(m),
                    None => hash_bytes(m.text().as_bytes()),
                });
                Work::Distinct { col, hashes, missing, out: vec![] }
            }
            Kind::Percentiles { .. } | Kind::Ranks { .. } | Kind::Deviation { .. } | Kind::Boxes { .. } => {
                Work::Quantiles(col, vec![])
            }
            Kind::Weighted { .. } => Work::Weighted(part(0)?, part(1)?, vec![]),
            Kind::Bounds { .. } if matches!(p.target, Target::Shape(_)) => Work::Sides(drawings()?, vec![]),
            Kind::Bounds { .. } => Work::Corners(col, vec![]),
            Kind::Centroid { .. } if matches!(p.target, Target::Shape(_)) => {
                Work::Middle(drawings()?, vec![])
            }
            Kind::Centroid { .. } => Work::Center(col, vec![]),
            Kind::TopHits(req) => Work::Top {
                sort: search::open_sort(&p.sort, at, r)?,
                size: req.from + req.size,
                best: vec![],
                scored: req.wants_scores(),
                metrics: vec![],
            },
            Kind::TopMetrics { request, .. } => {
                let mut metrics = Vec::new();
                for t in &p.parts {
                    metrics.push((Col::open(r, t)?, t.clone()));
                }
                Work::Top {
                    sort: search::open_sort(&p.sort, at, r)?,
                    size: request.size,
                    best: vec![],
                    scored: false,
                    metrics,
                }
            }
            Kind::Scripted(s) => {
                let host = |p2| DocHost::new(p.env.clone().unwrap(), r, Some(p2));
                Work::Scripted {
                    init: s.init.as_ref().map(host),
                    map: host(&s.map),
                    combine: host(&s.combine),
                    states: vec![],
                }
            }
        };
        let node = Node {
            work,
            slots: Slots::default(),
            subs: p
                .subs
                .iter()
                .map(|s| Node::open(s, r, false, at, scores))
                .collect::<tantivy::Result<_>>()?,
            docs: vec![],
            buckets: vec![],
            scores: scores.clone(),
            clock: None,
        };
        Ok(node.timed(p, begin))
    }

    fn collect(&mut self, docs: &[DocId], parents: &[u32]) {
        let Some(c) = self.clock.clone() else { return self.take(docs, parents) };
        let t = Instant::now();
        self.take(docs, parents);
        c.collected(t, docs.len());
    }

    fn take(&mut self, docs: &[DocId], parents: &[u32]) {
        let Node { work, slots, subs, docs: out_docs, buckets: out, scores, .. } = self;
        let nest = !subs.is_empty();
        out_docs.clear();
        out.clear();
        fn grow<T: Default>(v: &mut Vec<T>, i: u32) -> &mut T {
            if v.len() <= i as usize {
                v.resize_with(i as usize + 1, T::default);
            }
            &mut v[i as usize]
        }
        let mut hit = |i: usize, key: u64| {
            let Some(id) = slots.id(parents[i], key) else { return };
            slots.counts[id as usize] += 1;
            if nest {
                out_docs.push(docs[i]);
                out.push(id);
            }
        };
        // Different values of one document can fall into the same bucket: count it once.
        let mut in_doc = (usize::MAX, Vec::new());
        let mut first = |i: usize, key: u64| {
            if in_doc.0 != i {
                in_doc = (i, vec![]);
            }
            let new = !in_doc.1.contains(&key);
            if new {
                in_doc.1.push(key);
            }
            new
        };
        match work {
            Work::Terms { col, dense, missing } => {
                if *missing {
                    let mut seen = vec![false; docs.len()];
                    col.each(docs, |i, v| {
                        seen[i] = true;
                        hit(i, v);
                    });
                    seen.iter().enumerate().filter(|(_, s)| !**s).for_each(|(i, _)| hit(i, MISSING));
                } else if !dense.is_empty() {
                    let Slots { keys, counts, .. } = slots;
                    let mut count = |v: u64| {
                        let slot = &mut dense[v as usize];
                        if *slot == UNSET {
                            *slot = keys.len() as u32;
                            keys.push((0, v));
                            counts.push(0);
                        }
                        counts[*slot as usize] += 1;
                        *slot
                    };
                    // Two loops, because this is where most of the time goes.
                    if nest {
                        col.each(docs, |i, v| {
                            out.push(count(v));
                            out_docs.push(docs[i]);
                        });
                    } else {
                        col.each(docs, |_, v| {
                            count(v);
                        });
                    }
                } else {
                    col.each(docs, hit);
                }
            }
            Work::Tuples { cols, parts, seen, dates } => {
                for (i, d) in docs.iter().enumerate() {
                    let mut all: Vec<Tuple> = vec![vec![]];
                    for (n, (c, p)) in cols.iter().zip(&*parts).enumerate() {
                        let mut vals: Vec<Option<u64>> = Vec::new();
                        c.each(&[*d], |_, raw| {
                            let v = match p.cut {
                                Cut::Value => raw,
                                Cut::Date(r) => {
                                    let (v, cur) = (c.as_i64(raw), &mut dates[n]);
                                    if v < cur.0 || v >= cur.1 {
                                        *cur = r.bucket(v);
                                    }
                                    cur.0 as u64
                                }
                                Cut::Interval(step, offset) => {
                                    (((c.as_f64(raw) - offset) / step).floor() * step + offset).to_bits()
                                }
                                Cut::Tile(z) => {
                                    let (x, y) = geo::tile(geo::unpack(raw as i64), z);
                                    u64::from(x) << 32 | u64::from(y)
                                }
                            };
                            if !vals.contains(&Some(v)) {
                                vals.push(Some(v));
                            }
                        });
                        if vals.is_empty() && (p.missing_bucket || p.input.missing.is_some()) {
                            vals.push(None);
                        }
                        all = all
                            .iter()
                            .flat_map(|t| vals.iter().map(move |v| t.iter().copied().chain([*v]).collect()))
                            .take(100_000)
                            .collect();
                    }
                    for t in all {
                        if seen.len() >= MAX_SEGMENT_BUCKETS && !seen.contains(&t) {
                            continue;
                        }
                        hit(i, seen.insert_full(t).0 as u64);
                    }
                }
            }
            Work::Date { col, rounding, cur } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let v = c.as_i64(v);
                    if v < cur.0 || v >= cur.1 {
                        *cur = rounding.bucket(v);
                    }
                    let key = cur.0 as u64;
                    if !multi || first(i, key) {
                        hit(i, key);
                    }
                });
            }
            Work::AutoDate { col, zone, target, units, least } => {
                col.each(docs, |i, v| {
                    let p = parents[i] as usize;
                    if units.len() <= p {
                        units.resize_with(p + 1, || (*least, FxHashSet::default()));
                    }
                    let u = &mut units[p];
                    if u.1.len() > auto_limit(u.0, *target) && u.0 + 1 < AUTO.len() {
                        *u = (u.0 + 1, FxHashSet::default());
                    }
                    let key =
                        Rounding { step: AUTO[u.0].0, offset: 0, zone: *zone }.bucket(col.as_i64(v)).0 as u64;
                    u.1.insert(key);
                    if first(i, key) {
                        hit(i, key);
                    }
                });
            }
            Work::Histogram { col, interval, offset } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let key = ((c.as_f64(v) - *offset) / *interval).floor() as i64 as u64;
                    if !multi || first(i, key) {
                        hit(i, key);
                    }
                });
            }
            Work::Range { col, ranges, from } => {
                let (c, multi) = (&*col, col.is_multi());
                c.each(docs, |i, v| {
                    let v = match from {
                        Some((p, unit)) => geo::distance(*p, geo::unpack(v as i64)) / *unit,
                        None => c.as_f64(v),
                    };
                    // They are in the order of where they begin.
                    let begun = ranges.partition_point(|r| r.0.is_none_or(|l| v >= l));
                    for (n, (_, hi)) in ranges[..begun].iter().enumerate() {
                        if hi.is_none_or(|h| v < h) && (!multi || first(i, n as u64)) {
                            hit(i, n as u64);
                        }
                    }
                });
            }
            Work::IpRange { col, ips, ranges, missing } => {
                each_address(col, ips, *missing, docs, |i, v| {
                    for (n, (lo, hi)) in ranges.iter().enumerate() {
                        if lo.is_none_or(|l| v >= l) && hi.is_none_or(|h| v < h) && first(i, n as u64) {
                            hit(i, n as u64);
                        }
                    }
                });
            }
            Work::Cells { col, grid, precision, bounds, inside } => col.each(docs, |i, raw| {
                let key = match grid {
                    Grid::Hash => geo::hash_cell(raw as i64, *precision),
                    Grid::Tile => {
                        let (x, y) = geo::tile(geo::unpack(raw as i64), *precision);
                        u64::from(x) << 32 | u64::from(y)
                    }
                    Grid::Hex => geo::hexagon(geo::unpack(raw as i64), *precision),
                };
                let inside = bounds.as_ref().is_none_or(|b| {
                    *inside.entry(key).or_insert_with(|| {
                        let cell = match grid {
                            Grid::Hash => geo::from_hash(&geo::hash_text(key, *precision)),
                            Grid::Tile => Some(geo::tile_box((key >> 32) as u32, key as u32, *precision)),
                            Grid::Hex => geo::around_hexagon(key),
                        };
                        cell.is_none_or(|c| b.overlaps(c))
                    })
                });
                if inside && first(i, key) {
                    hit(i, key);
                }
            }),
            Work::Grid(shapes, grid, precision, bounds, full) => {
                let halt = halt::own();
                for (i, d) in docs.iter().enumerate() {
                    if *full || halt.is_over() {
                        break;
                    }
                    let near = |c| bounds.as_ref().is_none_or(|b: &geo::Shape| b.overlaps(c));
                    match shapes.read(*d).cells(*grid, *precision, &near) {
                        Some(l) => l.into_iter().for_each(|c| hit(i, c)),
                        None => *full = true,
                    }
                }
            }
            Work::Filters(sets, other) => {
                for (n, s) in sets.iter().enumerate() {
                    (0..docs.len()).filter(|&i| s.contains(docs[i])).for_each(|i| hit(i, n as u64));
                }
                if *other {
                    let rest = |i: &usize| !sets.iter().any(|s| s.contains(docs[*i]));
                    (0..docs.len()).filter(rest).for_each(|i| hit(i, sets.len() as u64));
                }
            }
            Work::Matrix(sets) => {
                for (i, d) in docs.iter().enumerate() {
                    let own: Vec<usize> = (0..sets.len()).filter(|n| sets[*n].contains(*d)).collect();
                    for (n, x) in own.iter().enumerate() {
                        own[n..].iter().for_each(|y| hit(i, (x * sets.len() + y) as u64));
                    }
                }
            }
            Work::All => (0..docs.len()).for_each(|i| hit(i, 0)),
            Work::Texts { col, missing, seen, none } => {
                let mut has = vec![false; docs.len()];
                col.each(docs, |i, v| {
                    has[i] = true;
                    *seen.entry((parents[i], v)).or_default() += 1;
                });
                if missing.is_some() {
                    (0..docs.len()).filter(|i| !has[*i]).for_each(|i| *grow(none, parents[i]) += 1);
                }
            }
            Work::Together { cols, mode, out } => {
                let mut rows: Vec<Vec<(usize, f64)>> = vec![vec![]; docs.len()];
                for (n, c) in &*cols {
                    let mut own: Vec<Vec<f64>> = vec![vec![]; docs.len()];
                    c.each_number(docs, |i, v| own[i].push(c.as_f64(v)));
                    for (row, l) in rows.iter_mut().zip(&mut own) {
                        row.extend(one(*mode, l).map(|v| (*n, v)));
                    }
                }
                let whole = rows.iter().enumerate().filter(|(_, r)| !r.is_empty() && r.len() == cols.len());
                whole.for_each(|(i, r)| grow(out, parents[i]).add(r));
            }
            Work::Groups { cols: [a, b], who, paired, out } => {
                let inside = |n: usize, i: usize| who[n].as_ref().is_none_or(|w| w.contains(docs[i]));
                if *paired {
                    let mut pairs = vec![(None, None); docs.len()];
                    a.each_number(docs, |i, v| pairs[i].0 = pairs[i].0.or(Some(a.as_f64(v))));
                    b.each_number(docs, |i, v| pairs[i].1 = pairs[i].1.or(Some(b.as_f64(v))));
                    for (i, p) in pairs.iter().enumerate() {
                        if let (Some(a), Some(b)) = p {
                            grow(out, parents[i]).0.add(a - b);
                        }
                    }
                } else {
                    a.each_number(docs, |i, v| {
                        if inside(0, i) {
                            grow(out, parents[i]).0.add(a.as_f64(v));
                        }
                    });
                    b.each_number(docs, |i, v| {
                        if inside(1, i) {
                            grow(out, parents[i]).1.add(b.as_f64(v));
                        }
                    });
                }
            }
            Work::Line { point, sort, size, desc, out } => {
                let mut rows = vec![(None, None); docs.len()];
                point.each_number(docs, |i, v| rows[i].0 = rows[i].0.or(Some(v as i64)));
                sort.each_number(docs, |i, v| rows[i].1 = rows[i].1.or(Some(sort.as_f64(v))));
                for (i, r) in rows.iter().enumerate() {
                    if let (Some(p), Some(s)) = r {
                        let l = grow(out, parents[i]);
                        (l.size, l.desc) = (*size, *desc);
                        l.add(*s, *p);
                    }
                }
            }
            Work::Prefix { col, ips, v6, mask, nets, missing } => {
                let multi = col.is_multi();
                each_address(col, ips, *missing, docs, |i, ip| {
                    // Addresses of the other kind are in none of these networks.
                    if !*v6 && ip >> 32 != 0xffff {
                        return;
                    }
                    let n = nets.insert_full(ip & *mask).0 as u64;
                    if !multi || first(i, n) {
                        hit(i, n);
                    }
                });
            }
            Work::Words { lines, cutter, vocabulary, new, rows } => {
                let mut analyzer = crate::storage::analyzer();
                for (i, d) in docs.iter().enumerate() {
                    let mut l = Vec::new();
                    let mut add = |w: &String| {
                        l.push(match vocabulary.get_index_of(w) {
                            Some(n) => n as u64,
                            None => vocabulary.insert_full(w.clone()).0 as u64,
                        })
                    };
                    for text in lines.of(*d).iter() {
                        if let Some(a) = cutter {
                            a.each(text, |t| {
                                if t.kind != END {
                                    add(&t.text);
                                }
                            });
                            continue;
                        }
                        let mut st = analyzer.token_stream(text);
                        while st.advance() {
                            add(&st.token().text);
                        }
                    }
                    if *new {
                        // Six words in a row that were there before are a copy.
                        let mut copied = vec![false; l.len()];
                        let hash = |w: &[u64]| w.iter().fold(7u64, |h, w| mix(h ^ w));
                        let own: Vec<u64> = l.windows(6).map(hash).collect();
                        for (n, h) in own.iter().enumerate() {
                            if rows.contains(h) {
                                copied[n..n + 6].fill(true);
                            }
                        }
                        rows.extend(own);
                        let mut n = 0;
                        l.retain(|_| {
                            n += 1;
                            !copied[n - 1]
                        });
                    }
                    l.sort_unstable();
                    l.dedup();
                    l.into_iter().for_each(|w| hit(i, w));
                }
            }
            Work::Categories { texts, sorter, threshold, without, missing } => {
                for (i, d) in docs.iter().enumerate() {
                    let (mut own, mut some) = (Vec::new(), false);
                    let mut add = |s: &str, own: &mut Vec<usize>| {
                        let mut s = std::borrow::Cow::Borrowed(s);
                        for r in &*without {
                            s = r.replace_all(&s, "").into_owned().into();
                        }
                        if let Some(n) = sorter.add(parents[i], &s, *threshold) {
                            if !own.contains(&n) {
                                own.push(n);
                            }
                        }
                    };
                    texts.each(*d, |s| {
                        some = true;
                        add(s, &mut own);
                    });
                    if let (false, Some(m)) = (some, &*missing) {
                        add(m, &mut own);
                    }
                    own.into_iter().for_each(|n| hit(i, n as u64));
                }
            }
            Work::Best { col, size, per, kept } => {
                let mut keys: Vec<Option<u64>> = vec![None; if col.is_some() { docs.len() } else { 0 }];
                if let Some(c) = col {
                    c.each(docs, |i, v| keys[i] = keys[i].or(Some(v)));
                }
                let s = scores.borrow();
                for (i, doc) in docs.iter().enumerate() {
                    let score = s.0.binary_search(doc).ok().and_then(|n| s.1.get(n).copied()).unwrap_or(0.0);
                    let l = grow(kept, parents[i]);
                    l.push(Candidate { score, doc: *doc, key: keys.get(i).copied().flatten() });
                    if l.len() > *size * 2 + 1024 {
                        best(l, *size, *per, Candidate::order, |c| c.key);
                    }
                }
            }
            Work::Clusters { col, fine, first, out: all } => {
                let mut values = Vec::new();
                col.each_number(docs, |i, v| values.push((i, col.as_f64(v))));
                for (i, v) in values {
                    if !v.is_finite() {
                        continue;
                    }
                    let (c, score) = (grow(all, parents[i]), {
                        let s = scores.borrow();
                        s.0.binary_search(&docs[i]).ok().and_then(|n| s.1.get(n).copied()).unwrap_or(0.0)
                    });
                    if c.list.is_empty() {
                        c.waiting.push((v, docs[i], score));
                        if c.waiting.len() < *first {
                            continue;
                        }
                        let mut l = Vec::new();
                        for (d, n, s) in c.start(*fine) {
                            let Some(id) = slots.id(parents[i], n) else { continue };
                            slots.counts[id as usize] += 1;
                            l.push((d, id, s));
                        }
                        hand_on(subs, scores, l);
                        continue;
                    }
                    let n = c.add(v, *fine);
                    let Some(id) = slots.id(parents[i], n) else { continue };
                    slots.counts[id as usize] += 1;
                    if nest {
                        out_docs.push(docs[i]);
                        out.push(id);
                    }
                }
            }
            Work::Nested(objects, around) => {
                for (d, p) in docs.iter().zip(parents) {
                    let Some(id) = slots.id(*p, 0) else { continue };
                    for o in (around.start(*d)..*d).filter(|o| objects.contains(*o)) {
                        slots.counts[id as usize] += 1;
                        if nest {
                            out_docs.push(o);
                            out.push(id);
                        }
                    }
                }
            }
            Work::Reverse(level, last) => {
                for (d, p) in docs.iter().zip(parents) {
                    let (Some(id), Some(o)) = (slots.id(*p, 0), level.around(*d, DocId::MAX)) else {
                        continue;
                    };
                    if last.insert(id, o) != Some(o) {
                        slots.counts[id as usize] += 1;
                        if nest {
                            out_docs.push(o);
                            out.push(id);
                        }
                    }
                }
            }
            Work::Kin(col, kinds, kind, seen) => {
                let mut fits = vec![false; docs.len()];
                kinds.each(docs, |i, ord| fits[i] = Some(ord) == *kind);
                col.each(docs, |i, ord| {
                    if fits[i] {
                        seen.insert((parents[i], ord));
                    }
                });
            }
            Work::Missing(_, Some(present)) => {
                (0..docs.len()).filter(|&i| !present.contains(docs[i])).for_each(|i| hit(i, 0));
            }
            Work::Missing(col, None) => {
                let mut seen = vec![false; docs.len()];
                col.each(docs, |i, _| seen[i] = true);
                (0..docs.len()).filter(|&i| !seen[i]).for_each(|i| hit(i, 0));
            }
            Work::Stats(col, st) => {
                let c = &*col;
                c.each_number(docs, |i, v| {
                    let v = c.as_f64(v);
                    let s = grow(st, parents[i]);
                    s.count += 1;
                    s.sum += v;
                    s.squares += v * v;
                    s.min = s.min.min(v);
                    s.max = s.max.max(v);
                });
            }
            Work::Distinct { col, hashes, missing, out } => {
                let c = &*col;
                let mut seen = vec![false; if missing.is_some() { docs.len() } else { 0 }];
                c.each(docs, |i, v| {
                    if let Some(s) = seen.get_mut(i) {
                        *s = true;
                    }
                    let h = match c {
                        Col::S(..) => hashes[v as usize],
                        c if c.is_text() => hash_bytes(c.string(v).as_bytes()),
                        _ => hash_number(c, v),
                    };
                    grow(out, parents[i]).add(h);
                });
                if let Some(h) = missing {
                    seen.iter()
                        .enumerate()
                        .filter(|(_, s)| !**s)
                        .for_each(|(i, _)| grow(out, parents[i]).add(*h));
                }
            }
            Work::Quantiles(col, st) => {
                let c = &*col;
                c.each_number(docs, |i, v| grow(st, parents[i]).add(c.as_f64(v)));
            }
            Work::Weighted(values, weights, st) => {
                let mut w = vec![None; docs.len()];
                weights.each_number(docs, |i, v| w[i] = w[i].or(Some(weights.as_f64(v))));
                values.each_number(docs, |i, v| {
                    if let Some(w) = w[i] {
                        let s = grow(st, parents[i]);
                        *s = (s.0 + values.as_f64(v) * w, s.1 + w);
                    }
                });
            }
            Work::Corners(col, st) => col.each_number(docs, |i, v| {
                grow(st, parents[i]).add(geo::unpack(v as i64));
            }),
            Work::Sides(shapes, st) => {
                for (d, p) in docs.iter().zip(parents) {
                    shapes.read(*d).sides(&mut |at| grow(st, *p).add(at));
                }
            }
            Work::Center(col, st) => col.each_number(docs, |i, v| {
                let ((lat, lon), c) = (geo::unpack(v as i64), grow(st, parents[i]));
                *c = (c.0 + 1, c.1 + lat, c.2 + lon);
            }),
            Work::Middle(shapes, st) => {
                for (d, p) in docs.iter().zip(parents) {
                    if let Some(m) = shapes.read(*d).middle() {
                        let own = grow(st, *p);
                        mingle(&mut own.0, &mut own.1, 1, m);
                    }
                }
            }
            Work::Top { sort, size, best, .. } => {
                let s = scores.borrow();
                let score =
                    |d: &DocId| s.0.binary_search(d).ok().and_then(|i| s.1.get(i).copied()).unwrap_or(0.0);
                let mut keys = Vec::new();
                for (docs, parents) in docs.chunks(64).zip(parents.chunks(64)) {
                    let scores: Vec<Score> = docs.iter().map(score).collect();
                    search::rank(sort, docs, &scores, &mut keys);
                    for (i, ((k, d), p)) in keys.iter().zip(docs).zip(parents).enumerate() {
                        let (heap, max) = grow(best, *p);
                        *max = max.max(scores[i]);
                        heap.push((*k, *d, scores[i].to_bits()));
                        if heap.len() > *size {
                            heap.pop();
                        }
                    }
                }
            }
            Work::Scripted { init, map, states, .. } => {
                let s = scores.borrow();
                for (d, p) in docs.iter().zip(parents) {
                    let state = grow(states, *p).get_or_insert_with(|| {
                        let new = V::map(Default::default());
                        if let Some(h) = init {
                            h.state.replace(new.clone());
                            h.run(*d);
                        }
                        new
                    });
                    map.state.replace(state.clone());
                    let score = s.0.binary_search(d).ok().and_then(|i| s.1.get(i).copied());
                    map.score.set(score.unwrap_or(0.0).into());
                    map.run(*d);
                }
            }
        }
        if nest && !out.is_empty() {
            for s in subs {
                s.collect(out_docs, out);
            }
        }
    }

    /// Lets the children start that had to wait for all documents.
    fn wake(&mut self) {
        let Node { work, slots, subs, scores, .. } = self;
        let mut later = Vec::new();
        match work {
            Work::Best { size, per, kept, .. } => {
                for (parent, l) in kept.iter_mut().enumerate() {
                    best(l, *size, *per, Candidate::order, |c| c.key);
                    for (n, c) in l.iter().enumerate() {
                        let Some(id) = slots.id(parent as u32, n as u64) else { continue };
                        slots.counts[id as usize] += 1;
                        later.push((c.doc, id, c.score));
                    }
                }
            }
            Work::Clusters { fine, out, .. } => {
                for (parent, c) in out.iter_mut().enumerate().filter(|(_, c)| c.list.is_empty()) {
                    for (d, n, s) in c.start(*fine) {
                        let Some(id) = slots.id(parent as u32, n) else { continue };
                        slots.counts[id as usize] += 1;
                        later.push((d, id, s));
                    }
                }
            }
            _ => return,
        }
        hand_on(subs, scores, later);
    }

    /// What comes out, after `wake`.
    fn build(self, p: &Plan, parents: usize, at: At) -> tantivy::Result<Vec<Partial>> {
        fn wrap<T: Default>(mut v: Vec<T>, n: usize, f: impl Fn(T) -> Partial) -> Vec<Partial> {
            v.resize_with(n, T::default);
            v.into_iter().map(f).collect()
        }
        let mut work = match self.work {
            Work::Texts { col, missing, seen, none } => {
                let mut out: Vec<Texts> = none
                    .iter()
                    .map(|n| {
                        let mut t = Texts::default();
                        if let (Some(m), true) = (&missing, *n > 0) {
                            t.add(m, *n);
                        }
                        t
                    })
                    .collect();
                out.resize_with(parents, Texts::default);
                let raw: Vec<u64> = seen.keys().map(|k| k.1).collect();
                for ((k, n), s) in seen.iter().zip(col.strings(&raw)?) {
                    out[k.0 as usize].add(&s, *n);
                }
                return Ok(out.into_iter().map(Partial::Texts).collect());
            }
            Work::Together { out, .. } => return Ok(wrap(out, parents, Partial::Together)),
            Work::Groups { out, .. } => return Ok(wrap(out, parents, |(a, b)| Partial::Groups(a, b))),
            Work::Line { out, .. } => {
                return Ok(wrap(out, parents, |mut l| {
                    l.cut();
                    Partial::Line(l)
                }))
            }
            Work::Stats(_, v) => return Ok(wrap(v, parents, Partial::Stats)),
            Work::Distinct { out, .. } => return Ok(wrap(out, parents, Partial::Distinct)),
            Work::Quantiles(_, v) => return Ok(wrap(v, parents, Partial::Quantiles)),
            Work::Weighted(_, _, v) => return Ok(wrap(v, parents, |(a, b)| Partial::Weighted(a, b))),
            Work::Corners(_, v) | Work::Sides(_, v) => return Ok(wrap(v, parents, Partial::Corners)),
            Work::Middle(_, v) => return Ok(wrap(v, parents, |(n, m)| Partial::Middle(n, m))),
            Work::Grid(_, _, precision, _, true) => {
                return Err(tantivy::TantivyError::InvalidArgument(format!(
                    "aggregation [{}] found a shape that is in more than {MOST} cells of precision {precision}, use a smaller [precision]",
                    p.agg.name
                )))
            }
            Work::Center(_, v) => return Ok(wrap(v, parents, |(n, a, b)| Partial::Center(n, a, b))),
            Work::Top { sort, best, metrics, scored, .. } => {
                let hit = |(k, d, s): Ranked| {
                    let (sort, score) = search::sort_values(&sort, k);
                    let score = score.or(scored.then(|| f32::from_bits(s)));
                    let extra = metrics.iter().map(|(c, t)| {
                        let l = docs::values(c, t, d);
                        let nums: Vec<f64> = l.iter().filter_map(V::num).collect();
                        match l.first() {
                            Some(V::Time(t)) => json!(t.at.ms),
                            Some(V::Int(_) | V::Float(_)) if l.len() > 1 => {
                                json!(nums.iter().sum::<f64>() / nums.len() as f64)
                            }
                            v => v.map_or(Value::Null, V::json),
                        }
                    });
                    Hit {
                        index: at.index,
                        rank: at.rank,
                        addr: DocAddress::new(at.segment, d),
                        score,
                        sort,
                        group: None,
                        extra: extra.collect(),
                    }
                };
                let list = |h: BinaryHeap<Ranked>| h.into_sorted_vec().into_iter().map(hit).collect();
                return Ok(wrap(best, parents, |(h, max)| {
                    let max = (scored && !h.is_empty()).then_some(max);
                    Partial::Hits(list(h), max)
                }));
            }
            Work::Kin(_, _, _, seen) => {
                let mut out: Vec<Vec<u32>> = vec![vec![]; parents];
                seen.into_iter().for_each(|(b, ord)| out[b as usize].push(ord as u32));
                return Ok(out.into_iter().map(|l| Partial::Kin(vec![(at.segment, l)])).collect());
            }
            Work::Scripted { combine, states, .. } => {
                return Ok(wrap(states, parents, |s| {
                    let Some(s) = s else { return Partial::States(vec![]) };
                    combine.state.replace(s);
                    Partial::States(combine.run(0).iter().map(V::json).collect())
                }));
            }
            w => w,
        };
        let Slots { keys, counts, .. } = self.slots;
        let n = keys.len();
        if n >= MAX_SEGMENT_BUCKETS {
            return Err(tantivy::TantivyError::InvalidArgument(format!(
                "aggregation [{}] makes too many buckets, narrow the query",
                p.agg.name
            )));
        }
        let mut subs: Vec<std::vec::IntoIter<Partial>> = Vec::new();
        for (s, sp) in self.subs.into_iter().zip(&p.subs) {
            subs.push(s.finish(sp, n, at)?.into_iter());
        }
        match work {
            Work::Best { col, size, per, kept } => {
                let mut out: Vec<Sample> = Vec::new();
                out.resize_with(parents, || Sample { size, per, list: vec![] });
                for (parent, n) in &keys {
                    let c = &kept[*parent as usize][*n as usize];
                    let key = c.key.zip(col.as_ref()).map(|(k, col)| match col.is_text() {
                        true => hash_bytes(col.string(k).as_bytes()),
                        false => hash_number(col, k),
                    });
                    out[*parent as usize].list.push(Chosen {
                        score: c.score,
                        at: at.index,
                        place: (at.rank, c.doc),
                        key,
                        subs: subs.iter_mut().map(|s| s.next().unwrap()).collect(),
                    });
                }
                return Ok(out.into_iter().map(Partial::Sample).collect());
            }
            Work::Clusters { out: all, .. } => {
                let mut by: FxHashMap<(u32, u64), Vec<Partial>> = FxHashMap::default();
                for k in &keys {
                    by.insert(*k, subs.iter_mut().map(|s| s.next().unwrap()).collect());
                }
                let mut out: Vec<Vec<(Cluster, Vec<Partial>)>> = Vec::new();
                for (parent, c) in all.into_iter().enumerate() {
                    let of = |n: u64| by.remove(&(parent as u32, n)).unwrap_or_default();
                    let parts: Vec<Vec<Partial>> = c.numbers.into_iter().map(of).collect();
                    out.push(c.list.into_iter().zip(parts).collect());
                }
                return Ok(wrap(out, parents, Partial::Clusters));
            }
            Work::Categories { sorter, .. } => {
                let mut out: Vec<Vec<Category>> = vec![vec![]; parents];
                for ((parent, n), count) in keys.iter().zip(&counts) {
                    let subs = subs.iter_mut().map(|s| s.next().unwrap()).collect();
                    out[*parent as usize].push(Category {
                        count: *count,
                        subs,
                        ..sorter.category(*parent, *n as usize)
                    });
                }
                return Ok(out.into_iter().map(Partial::Categories).collect());
            }
            _ => {}
        }
        let mut out: Vec<(FxHashMap<Key, Bucket>, u64)> = vec![Default::default(); parents];
        // Rare terms are dropped when there are too many to name.
        let mut floor = 0;
        if let Kind::Terms { order, pick, .. } = &p.agg.kind {
            if n > MAX_SEGMENT_TERMS
                && order[0].0 == "_count"
                && !order[0].1
                && !matches!(pick, Pick::Rare(_))
            {
                let mut c = counts.clone();
                floor = *c.select_nth_unstable_by(MAX_SEGMENT_TERMS, |a, b| b.cmp(a)).1;
                out.iter_mut().for_each(|o| o.1 = floor);
            }
        }
        let mut names = match &work {
            Work::Terms { col, .. } if col.is_text() => {
                let kept = keys.iter().zip(&counts).filter(|((_, o), c)| **c >= floor && *o != MISSING);
                col.strings(&kept.map(|((_, o), _)| *o).collect::<Vec<_>>())?
            }
            _ => vec![],
        }
        .into_iter();
        let mut tuples = match &mut work {
            Work::Tuples { cols, seen, parts, .. } => tuple_keys(cols, p, parts, std::mem::take(seen))?,
            _ => vec![],
        };
        let has = |l: &Option<Listed>, k: &Key, or| l.as_ref().map_or(or, |l| l.has(k));
        let allowed = |k: &Key| has(&p.lists[0], k, true) && !has(&p.lists[1], k, false);
        for (&(parent, raw), &count) in keys.iter().zip(&counts) {
            let subs: Vec<Partial> = subs.iter_mut().map(|s| s.next().unwrap()).collect();
            if count < floor {
                continue;
            }
            let key = match &work {
                Work::Terms { col, missing, .. } => match &p.missing {
                    Some(m) if raw == MISSING && *missing => m.clone(),
                    _ if col.is_text() => named(names.next().unwrap_or_default(), &p.target),
                    _ => key_of(col, &p.target, raw),
                },
                Work::Words { vocabulary, .. } => Key::S(vocabulary[raw as usize].clone()),
                // Written so that they sort like the numbers.
                Work::Prefix { nets, .. } => Key::S(format!("{:032x}", nets[raw as usize])),
                Work::AutoDate { zone, units, .. } => {
                    // Those from before the unit became larger.
                    let unit = units.get(parent as usize).map_or(0, |u| u.0);
                    let r = Rounding { step: AUTO[unit].0, offset: 0, zone: *zone };
                    Key::I(r.bucket(raw as i64).0)
                }
                // A tuple belongs to one place in the list, but to several parents.
                Work::Tuples { .. } => Key::Many(tuples[raw as usize].clone()),
                _ => Key::I(raw as i64),
            };
            if !allowed(&key) {
                continue;
            }
            let b = out[parent as usize].0.entry(key).or_default();
            b.count += count;
            merge(&mut b.subs, subs);
        }
        tuples.clear();
        if let Kind::Tuples { composite: true, parts, size, .. } = &p.agg.kind {
            for (all, _) in &mut out {
                // Only the first ones can be among the first ones of all segments.
                let list = |k: &Key| if let Key::Many(l) = k { l.clone() } else { vec![] };
                let mut keys: Vec<Vec<Key>> = all.keys().map(list).collect();
                if let Some(a) = &p.after {
                    keys.retain(|k| compare(parts, k, a).is_gt());
                }
                keys.sort_by(|a, b| compare(parts, a, b));
                keys.truncate(*size);
                let mut kept = FxHashMap::default();
                for k in keys {
                    let k = Key::Many(k);
                    if let Some(b) = all.remove(&k) {
                        kept.insert(k, b);
                    }
                }
                *all = kept;
            }
        }
        if let Work::AutoDate { units, least, .. } = &work {
            let unit = |i: usize| units.get(i).map_or(*least, |u| u.0);
            return Ok(out.into_iter().enumerate().map(|(i, (b, _))| Partial::Auto(b, unit(i))).collect());
        }
        Ok(out.into_iter().map(|(b, e)| Partial::Buckets(b, e)).collect())
    }
}

/// The keys for raw values of several columns, looking up each text once.
fn tuple_keys(
    cols: &[Col],
    plan: &Plan,
    parts: &[Part],
    seen: IndexSet<Tuple>,
) -> tantivy::Result<Vec<Vec<Key>>> {
    let mut out: Vec<Vec<Key>> = seen.iter().map(|_| Vec::with_capacity(parts.len())).collect();
    for (n, ((c, t), p)) in cols.iter().zip(&plan.parts).zip(parts).enumerate() {
        let text = c.is_text() && matches!(p.cut, Cut::Value);
        let mut names = vec![].into_iter();
        if text {
            names = c.strings(&seen.iter().filter_map(|t| t[n]).collect::<Vec<_>>())?.into_iter();
        }
        for (o, tuple) in out.iter_mut().zip(&seen) {
            o.push(match (tuple[n], p.cut) {
                (None, _) => plan.missing_parts[n].clone().unwrap_or(Key::Null),
                (Some(_), Cut::Value) if text => named(names.next().unwrap_or_default(), t),
                (Some(v), Cut::Value) => key_of(c, t, v),
                (Some(v), Cut::Date(_)) => Key::I(v as i64),
                (Some(v), Cut::Interval(..)) => Key::F(v),
                (Some(v), Cut::Tile(z)) => Key::S(format!("{z}/{}/{}", v >> 32, v as u32)),
            });
        }
    }
    Ok(out)
}

/// The key for a text, which may be an address.
fn named(s: String, t: &Target) -> Key {
    match (t, s.parse()) {
        (Target::Ip(_), Ok(ip)) => Key::Ip(ip_num(ip)),
        (Target::Version(_), _) => Key::Version(Version(s)),
        _ => Key::S(s),
    }
}

/// The key for a raw value that is not a text.
fn key_of(col: &Col, t: &Target, raw: u64) -> Key {
    match (col, t) {
        (c, _) if c.is_bool() => Key::Bool(raw == 1),
        // Only documents without a value.
        (c, Target::Bool(_)) => Key::Bool(c.as_f64(raw) != 0.0),
        (c, Target::Double(_)) => Key::real(c.as_f64(raw)),
        (c, _) if c.is_real() => Key::F(raw),
        (c, Target::Runtime(_)) if c.is_float() => Key::F(raw),
        (c, _) if c.is_unsigned() => Key::unsigned(raw),
        (c, _) => Key::I(c.as_i64(raw)),
    }
}

impl Run {
    pub fn open(plan: Arc<Vec<Plan>>, r: &SegmentReader, at: At) -> tantivy::Result<Run> {
        let scores = Scores::default();
        let nodes =
            plan.iter().map(|p| Node::open(p, r, true, at, &scores)).collect::<tantivy::Result<_>>()?;
        let scored = plan.iter().any(Plan::needs_scores);
        Ok(Run { plan, nodes, at, scores, scored })
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn collect(&mut self, docs: &[DocId], scores: &[Score]) {
        const ZEROS: [u32; 64] = [0; 64];
        for (n, c) in docs.chunks(64).enumerate() {
            if self.scored {
                let own = scores.get(n * 64..).unwrap_or_default();
                *self.scores.borrow_mut() = (c.to_vec(), own[..own.len().min(c.len())].to_vec());
            }
            self.nodes.iter_mut().for_each(|n| n.collect(c, &ZEROS[..c.len()]));
        }
    }

    pub fn finish(self) -> tantivy::Result<Vec<Partial>> {
        let mut out = Vec::new();
        for (n, p) in self.nodes.into_iter().zip(self.plan.iter()) {
            out.push(n.finish(p, 1, self.at)?.pop().unwrap());
        }
        Ok(out)
    }
}
