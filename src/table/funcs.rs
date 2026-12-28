//! What can be done with the values of one row.

use std::borrow::Cow;
use std::net::IpAddr;

use chrono::{Datelike, Timelike};
use rustc_hash::FxHashSet;

use super::val::{decimal, Ip, Ty, Val};
use crate::dates::{self, Zone};
use crate::geo;
use crate::query::{in_net, ip_num};
use crate::shape::{self, Relation};

/// An error is a warning, and the value is null.
pub type Res = Result<Val, Cow<'static, str>>;

/// An argument that does not fit, and what it should be.
pub type Bad = (usize, &'static str);

pub struct Cx {
    pub now: i64,
    pub zone: Zone,
    pub sql: bool,
}

/// What constants are turned into once, and not for every row.
#[derive(Default)]
pub enum Prep {
    #[default]
    None,
    Patterns(Vec<regex::Regex>),
    Nets(Vec<(IpAddr, u8)>),
    /// A format for `chrono`.
    Format(String),
    Step(Step),
    /// The first or the second of two shapes, if it is the same for all rows.
    First(Box<shape::Asked>),
    Second(Box<shape::Asked>),
    /// Spans of time in their order, with both ends.
    Spans(Vec<(i64, i64)>),
    /// A long list, and whether there is a null in it.
    Among(FxHashSet<Val>, bool),
}

/// What a function knows besides its arguments.
pub struct On<'a> {
    pub cx: &'a Cx,
    pub ty: Ty,
    pub tys: &'a [Ty],
    pub prep: &'a Prep,
}

pub struct Fun {
    pub name: &'static str,
    /// The least and the most arguments.
    pub count: (usize, usize),
    /// The type of the result.
    pub ty: fn(&[Ty]) -> Result<Ty, Bad>,
    pub run: fn(&On, &[Val]) -> Res,
    /// It wants to see nulls and lists. For others the result is null then.
    pub whole: bool,
}

const MANY: usize = usize::MAX;
/// Texts do not become longer than this.
const LONGEST: usize = 1 << 20;

fn want(t: &[Ty], i: usize, ok: impl Fn(Ty) -> bool, what: &'static str) -> Result<(), Bad> {
    match t.get(i) {
        Some(t) if !ok(*t) && *t != Ty::Null => Err((i, what)),
        _ => Ok(()),
    }
}

fn nums(t: &[Ty]) -> Result<(), Bad> {
    (0..t.len()).try_for_each(|i| want(t, i, Ty::is_number, "numeric"))
}

fn texts(t: &[Ty]) -> Result<(), Bad> {
    (0..t.len()).try_for_each(|i| want(t, i, Ty::is_text, "string"))
}

fn whole_at(t: &[Ty], i: usize) -> Result<(), Bad> {
    want(t, i, Ty::is_whole, "integer")
}

fn to_double(t: &[Ty]) -> Result<Ty, Bad> {
    nums(t).map(|()| Ty::Double)
}

fn same_number(t: &[Ty]) -> Result<Ty, Bad> {
    nums(t).map(|()| t[0])
}

fn text_to_text(t: &[Ty]) -> Result<Ty, Bad> {
    texts(t).map(|()| Ty::Keyword)
}

/// Texts first, and then whole numbers.
fn text_and_whole(t: &[Ty]) -> Result<Ty, Bad> {
    want(t, 0, Ty::is_text, "string")?;
    (1..t.len()).try_for_each(|i| whole_at(t, i))?;
    Ok(Ty::Keyword)
}

fn dated(t: &[Ty], i: usize) -> Result<(), Bad> {
    want(t, i, |t| t == Ty::Date, "datetime")
}

/// The type that all have in common.
pub fn common(t: &[Ty]) -> Result<Ty, Bad> {
    let mut out = Ty::Null;
    for (i, t) in t.iter().enumerate() {
        out = out.with(*t).ok_or((i, "of the same type as the ones before"))?;
    }
    Ok(out.plain())
}

fn text(v: &Val) -> &str {
    v.as_str().unwrap_or("")
}

fn int(v: &Val) -> i64 {
    v.as_int().unwrap_or(0)
}

fn num(v: &Val) -> f64 {
    v.as_num().unwrap_or(0.0)
}

fn finite(f: f64) -> Res {
    if f.is_finite() {
        Ok(Val::Num(f))
    } else {
        Err("not a finite double number".into())
    }
}

fn limited(s: String) -> Res {
    if s.len() > LONGEST {
        return Err("the text would be longer than 1048576 bytes".into());
    }
    Ok(Val::Str(s.into()))
}

/// Whole numbers of the size that the type has.
pub fn sized(n: Option<i64>, ty: Ty) -> Res {
    match n {
        Some(n) if ty != Ty::Int || i32::try_from(n).is_ok() => Ok(Val::Int(n)),
        _ => Err(if ty == Ty::Int { "integer overflow" } else { "long overflow" }.into()),
    }
}

fn math(o: &On, a: &[Val], whole: fn(i64, i64) -> Option<i64>, real: fn(f64, f64) -> f64) -> Res {
    match (&a[0], &a[1]) {
        (Val::Int(x), Val::Int(y)) if o.ty != Ty::Double => sized(whole(*x, *y), o.ty),
        (x, y) => finite(real(num(x), num(y))),
    }
}

fn math_type(t: &[Ty]) -> Result<Ty, Bad> {
    nums(t)?;
    common(t)
}

/// Dates and spans can be added too.
fn sum_type(t: &[Ty]) -> Result<Ty, Bad> {
    match (t[0], t[1]) {
        (Ty::Date, s) if s.is_span() => Ok(Ty::Date),
        (s, Ty::Date) if s.is_span() => Ok(Ty::Date),
        (Ty::Date, Ty::Null) | (Ty::Null, Ty::Date) => Ok(Ty::Date),
        (Ty::Period, Ty::Period) => Ok(Ty::Period),
        (a, b) if a.is_span() && b.is_span() => Ok(Ty::Duration),
        (a, b) if a.is_number() && b.is_number() => common(t),
        (a, _) if !a.is_number() && !a.is_span() && a != Ty::Date => Err((0, "numeric or datetime")),
        _ => Err((1, "numeric, or a date and a time span")),
    }
}

fn difference_type(t: &[Ty]) -> Result<Ty, Bad> {
    match (t[0], t[1]) {
        (s, Ty::Date) if s.is_span() => Err((1, "a time span")),
        _ => sum_type(t),
    }
}

/// Adds months and milliseconds to a date, in local time.
pub fn shift(ms: i64, months: i32, more: i64, zone: Zone) -> Option<i64> {
    let local = dates::to_utc(zone.to_local(ms));
    let moved = dates::add(local, months.into(), 'M')?.timestamp_millis();
    zone.from_local(moved).checked_add(more)
}

fn add(o: &On, a: &[Val], sign: i32) -> Res {
    let long = || Cow::Borrowed("the date is out of range");
    match (&a[0], &a[1]) {
        (Val::Int(d), Val::Span(m, ms)) | (Val::Span(m, ms), Val::Int(d)) => {
            shift(*d, m * sign, ms * i64::from(sign), o.cx.zone).map(Val::Int).ok_or_else(long)
        }
        (Val::Span(m, ms), Val::Span(n, more)) => Ok(Val::Span(m + n * sign, ms + more * i64::from(sign))),
        _ if sign > 0 => math(o, a, i64::checked_add, |a, b| a + b),
        _ => math(o, a, i64::checked_sub, |a, b| a - b),
    }
}

fn divide(o: &On, a: &[Val]) -> Res {
    if a[1].as_num() == Some(0.0) {
        return Err("/ by zero".into());
    }
    math(o, a, i64::checked_div, |a, b| a / b)
}

fn rest(o: &On, a: &[Val]) -> Res {
    if a[1].as_num() == Some(0.0) {
        return Err("/ by zero".into());
    }
    math(o, a, i64::checked_rem, |a, b| a % b)
}

fn compared(t: &[Ty]) -> Result<Ty, Bad> {
    if t[0] == Ty::Unsupported || t[1] == Ty::Unsupported {
        return Err((usize::from(t[0] != Ty::Unsupported), "of a type that can be compared"));
    }
    if t[0].with(t[1]).is_none() {
        return Err((1, t[0].name()));
    }
    Ok(Ty::Bool)
}

/// How to cut time, or numbers.
#[derive(Clone, Copy, Debug)]
pub enum Step {
    Ms(i64),
    Weeks(i64),
    Months(i64),
    Num(f64),
}

impl Step {
    pub fn of(v: &Val) -> Result<Step, Cow<'static, str>> {
        const DAY: i64 = 86_400_000;
        match v {
            Val::Span(0, ms) if *ms > 0 && ms % (7 * DAY) == 0 => Ok(Step::Weeks(ms / 7 / DAY)),
            Val::Span(0, ms) if *ms > 0 => Ok(Step::Ms(*ms)),
            Val::Span(m, 0) if *m > 0 => Ok(Step::Months((*m).into())),
            Val::Span(..) => Err("Zero, negative or mixed time interval is not supported".into()),
            v => match v.as_num() {
                Some(n) if n > 0.0 => Ok(Step::Num(n)),
                _ => Err("the interval must be more than 0".into()),
            },
        }
    }

    /// The start of what a value is in.
    pub fn floor(self, v: i64, zone: Zone) -> i64 {
        // The first Monday.
        const MONDAY: i64 = 4 * 86_400_000;
        let local = zone.to_local(v);
        let cut = |n: i64, from: i64| (local - from).div_euclid(n) * n + from;
        let start = match self {
            Step::Ms(n) => cut(n, 0),
            Step::Weeks(n) => cut(n * 7 * 86_400_000, MONDAY),
            Step::Months(n) => {
                let d = dates::to_utc(local);
                let m = i64::from(d.year()) * 12 + i64::from(d.month0());
                // Years count from the first one.
                let m = (m - 12).div_euclid(n) * n + 12;
                let (y, m) = (m.div_euclid(12) as i32, m.rem_euclid(12) as u32 + 1);
                let d = chrono::NaiveDate::from_ymd_opt(y, m, 1).and_then(|d| d.and_hms_opt(0, 0, 0));
                d.map_or(local, |d| d.and_utc().timestamp_millis())
            }
            Step::Num(_) => return v,
        };
        // Subtracting keeps the two hours apart that look the same when clocks go back.
        match self {
            Step::Ms(n) if n <= 3_600_000 => v - (local - start),
            _ => zone.from_local(start),
        }
    }

    pub fn cut(self, v: &Val, zone: Zone) -> Val {
        match (self, v) {
            (Step::Num(n), v) => Val::Num((num(v) / n).floor() * n),
            (s, Val::Int(d)) => Val::Int(s.floor(*d, zone)),
            _ => Val::Null,
        }
    }

    /// How long one is, about.
    fn next(self, v: i64, zone: Zone) -> i64 {
        match self {
            Step::Ms(n) => v + n,
            Step::Weeks(n) => v + n * 7 * 86_400_000,
            Step::Months(n) => shift(v, n as i32, 0, zone).unwrap_or(i64::MAX),
            Step::Num(_) => i64::MAX,
        }
    }

    /// The largest step that is easy to read and makes no more than so many parts.
    pub fn dates(parts: i64, from: i64, to: i64, zone: Zone) -> Step {
        const S: i64 = 1000;
        const M: i64 = 60 * S;
        const H: i64 = 60 * M;
        const ALL: [Step; 19] = [
            Step::Months(12),
            Step::Months(1),
            Step::Weeks(1),
            Step::Ms(24 * H),
            Step::Ms(12 * H),
            Step::Ms(3 * H),
            Step::Ms(H),
            Step::Ms(30 * M),
            Step::Ms(10 * M),
            Step::Ms(5 * M),
            Step::Ms(M),
            Step::Ms(30 * S),
            Step::Ms(10 * S),
            Step::Ms(5 * S),
            Step::Ms(S),
            Step::Ms(100),
            Step::Ms(50),
            Step::Ms(10),
            Step::Ms(1),
        ];
        let fits = |s: &Step| {
            let mut at = s.floor(from, zone);
            for _ in 0..parts {
                at = s.next(at, zone);
                if at >= to {
                    return true;
                }
            }
            false
        };
        let mut best = ALL[0];
        for s in &ALL[1..] {
            if !fits(s) {
                break;
            }
            best = *s;
        }
        best
    }

    pub fn numbers(parts: f64, from: f64, to: f64) -> Step {
        let exact = (to - from) / parts;
        let ten = 10f64.powf(exact.log10().ceil());
        Step::Num(if exact < ten / 2.0 { ten / 2.0 } else { ten })
    }
}

fn bucket_type(t: &[Ty]) -> Result<Ty, Bad> {
    want(t, 0, |t| t == Ty::Date || t.is_number(), "datetime or numeric")?;
    if t.len() == 3 {
        return Err((3, "there, as the end of the range"));
    }
    if t[0] == Ty::Date {
        if t.len() == 2 {
            want(t, 1, |t| t.is_span() || t.is_whole(), "integral, date_period or time_duration")?;
        }
        return Ok(Ty::Date);
    }
    want(t, 1, Ty::is_number, "numeric")?;
    Ok(Ty::Double)
}

/// Parts of a date, by the names that Java and SQL have for them.
pub fn part(what: &str, ms: i64, zone: Zone) -> Option<i64> {
    let local = zone.to_local(ms);
    let d = dates::to_utc(local);
    let day = local.rem_euclid(86_400_000);
    fn i(n: impl Into<i64>) -> i64 {
        n.into()
    }
    Some(match what {
        "year" | "years" | "yyyy" | "yy" | "year_of_era" => i(d.year()),
        "quarter" | "quarters" | "qq" | "q" => i(d.month0()) / 3 + 1,
        "month" | "months" | "mm" | "m" | "month_of_year" => i(d.month()),
        "proleptic_month" => i(d.year()) * 12 + i(d.month0()),
        "dayofyear" | "day_of_year" | "doy" | "dy" | "y" => i(d.ordinal()),
        "day" | "days" | "dd" | "d" | "dom" | "day_of_month" => i(d.day()),
        "week"
        | "weeks"
        | "wk"
        | "ww"
        | "iso_week"
        | "isoweek"
        | "iso_week_of_year"
        | "isowk"
        | "iw"
        | "aligned_week_of_year"
        | "week_of_year" => match what {
            "aligned_week_of_year" => i(d.ordinal0()) / 7 + 1,
            "week" | "weeks" | "wk" | "ww" | "week_of_year" => {
                // Weeks begin on Sunday here, and the first one has January 1st.
                let first = d.with_ordinal(1)?.weekday().num_days_from_sunday();
                (i(d.ordinal0()) + i(first)) / 7 + 1
            }
            _ => i(d.iso_week().week()),
        },
        "weekday" | "dw" | "dow" => i(d.weekday().num_days_from_sunday()) + 1,
        "day_of_week" | "iso_day_of_week" | "isodow" => i(d.weekday().number_from_monday()),
        "hour" | "hours" | "hh" | "hour_of_day" => i(d.hour()),
        "clock_hour_of_day" => (i(d.hour()) + 23) % 24 + 1,
        "hour_of_ampm" => i(d.hour()) % 12,
        "clock_hour_of_ampm" => (i(d.hour()) + 11) % 12 + 1,
        "ampm_of_day" => i(d.hour()) / 12,
        "minute" | "minutes" | "mi" | "n" | "minute_of_hour" => i(d.minute()),
        "minute_of_day" => day / 60_000,
        "second" | "seconds" | "ss" | "s" | "second_of_minute" => i(d.second()),
        "second_of_day" => day / 1000,
        "millisecond" | "milliseconds" | "ms" | "milli_of_second" => day % 1000,
        "milli_of_day" => day,
        "microsecond" | "microseconds" | "mcs" | "micro_of_second" => day % 1000 * 1000,
        "micro_of_day" => day * 1000,
        "nanosecond" | "nanoseconds" | "ns" | "nano_of_second" => day % 1000 * 1_000_000,
        "nano_of_day" => day * 1_000_000,
        "epoch_day" => local.div_euclid(86_400_000),
        "instant_seconds" | "epoch" => ms.div_euclid(1000),
        "offset_seconds" => zone.offset(ms) / 1000,
        "tz" | "tzoffset" => zone.offset(ms) / 60_000,
        "era" => i64::from(d.year() > 0),
        "aligned_day_of_week_in_month" => i(d.day0()) % 7 + 1,
        "aligned_day_of_week_in_year" => i(d.ordinal0()) % 7 + 1,
        "aligned_week_of_month" => i(d.day0()) / 7 + 1,
        _ => return None,
    })
}

/// How many units there are between two dates. Only whole ones, or the borders between them.
fn between(unit: &str, a: i64, b: i64, borders: bool) -> Option<i64> {
    let months = || {
        let (x, y) = (dates::to_utc(a), dates::to_utc(b));
        let m = |d: chrono::DateTime<chrono::Utc>| i64::from(d.year()) * 12 + i64::from(d.month0());
        let n = m(y) - m(x);
        if borders {
            return n;
        }
        // The last one may not be complete.
        let rest = |d: chrono::DateTime<chrono::Utc>, ms: i64| (d.day(), ms.rem_euclid(86_400_000));
        match n {
            n if n > 0 && rest(y, b) < rest(x, a) => n - 1,
            n if n < 0 && rest(y, b) > rest(x, a) => n + 1,
            n => n,
        }
    };
    const DAY: i64 = 86_400_000;
    let fixed = |ms: i64| {
        if !borders {
            return (b - a) / ms;
        }
        // Minutes are counted by their borders, and what is longer by whole minutes.
        let border = ms.min(60_000);
        (b.div_euclid(border) - a.div_euclid(border)) / (ms / border)
    };
    Some(match unit {
        "year" | "years" | "yyyy" | "yy" if borders => {
            i64::from(dates::to_utc(b).year()) - i64::from(dates::to_utc(a).year())
        }
        "year" | "years" | "yyyy" | "yy" => months() / 12,
        "quarter" | "quarters" | "qq" | "q" if borders => {
            let q = |ms| {
                let d = dates::to_utc(ms);
                i64::from(d.year()) * 4 + i64::from(d.month0()) / 3
            };
            q(b) - q(a)
        }
        "quarter" | "quarters" | "qq" | "q" => months() / 3,
        "month" | "months" | "mm" | "m" => months(),
        "dayofyear" | "dy" | "y" | "day" | "days" | "dd" | "d" | "weekday" | "weekdays" | "dw" => fixed(DAY),
        // Those of SQL begin on Sunday.
        "week" | "weeks" | "wk" | "ww" if borders => {
            (b + 4 * DAY).div_euclid(7 * DAY) - (a + 4 * DAY).div_euclid(7 * DAY)
        }
        "week" | "weeks" | "wk" | "ww" => fixed(7 * DAY),
        "hour" | "hours" | "hh" => fixed(3_600_000),
        "minute" | "minutes" | "mi" | "n" => fixed(60_000),
        "second" | "seconds" | "ss" | "s" => fixed(1000),
        "millisecond" | "milliseconds" | "ms" => b - a,
        "microsecond" | "microseconds" | "mcs" => (b - a).checked_mul(1000)?,
        "nanosecond" | "nanoseconds" | "ns" => (b - a).checked_mul(1_000_000)?,
        _ => return None,
    })
}

fn substring(s: &str, start: i64, len: Option<i64>) -> String {
    let n = s.chars().count() as i64;
    let from = match start {
        s if s > 0 => s - 1,
        s if s < 0 => (n + s).max(0),
        _ => 0,
    };
    let take = len.map_or(usize::MAX, |l| l.max(0) as usize);
    s.chars().skip(from as usize).take(take).collect()
}

fn hash(how: &str, s: &str) -> Res {
    use ring::digest;
    let hex = |b: &[u8]| Val::Str(b.iter().map(|b| format!("{b:02x}")).collect::<String>().into());
    let alg = match how.to_ascii_lowercase().replace('_', "-").as_str() {
        "md5" => return Ok(Val::str(crate::sources::databases::md5(s.as_bytes()))),
        "sha1" | "sha-1" | "sha" => &digest::SHA1_FOR_LEGACY_USE_ONLY,
        "sha256" | "sha-256" => &digest::SHA256,
        "sha384" | "sha-384" => &digest::SHA384,
        "sha512" | "sha-512" => &digest::SHA512,
        _ => return Err(format!("{how} MessageDigest not available").into()),
    };
    Ok(hex(digest::digest(alg, s.as_bytes()).as_ref()))
}

/// Anything as another type. `None` if it cannot be read as one.
pub fn cast(v: &Val, from: Ty, to: Ty, cx: &Cx) -> Res {
    let bad = |v: &Val| -> Cow<'static, str> {
        format!("Cannot parse [{}] as {}", v.text(from, Zone::UTC), to.name()).into()
    };
    let range = |v: &Val| -> Cow<'static, str> {
        format!("[{}] out of [{}] range", v.text(from, Zone::UTC), to.name()).into()
    };
    if let Val::Many(l) = v {
        // What cannot be converted is left out.
        let l: Vec<Val> = l.iter().filter_map(|v| cast(v, from, to, cx).ok()).collect();
        return Ok(Val::many(l));
    }
    if v.is_null() || from == to {
        return Ok(v.clone());
    }
    match to {
        Ty::Keyword | Ty::Text => limited(v.text(from, cx.zone)),
        Ty::Bool => match v {
            Val::Str(s) => Ok(Val::Bool(s.eq_ignore_ascii_case("true"))),
            v => v.as_num().map(|n| Val::Bool(n != 0.0)).ok_or_else(|| bad(v)),
        },
        Ty::Int | Ty::Long | Ty::Unsigned => {
            let n = match v {
                Val::Bool(b) => return Ok(Val::Int(i64::from(*b))),
                Val::Str(s) => match (s.trim().parse::<i64>(), s.trim().parse::<f64>()) {
                    (Ok(i), _) => Val::Int(i),
                    (_, Ok(f)) => Val::Num(f),
                    _ => return Err(bad(v)),
                },
                v => v.clone(),
            };
            let n = match n {
                Val::Int(i) => i,
                // Halves go up.
                Val::Num(f) if f.is_finite() && f.abs() < 9.3e18 => (f + 0.5).floor() as i64,
                _ => return Err(range(v)),
            };
            if to == Ty::Int && i32::try_from(n).is_err() || to == Ty::Unsigned && n < 0 {
                return Err(range(v));
            }
            Ok(Val::Int(n))
        }
        Ty::Double => match v {
            Val::Bool(b) => Ok(Val::Num(f64::from(u8::from(*b)))),
            Val::Str(s) => s.trim().parse().map(Val::Num).map_err(|_| bad(v)),
            v => v.as_num().map(Val::Num).ok_or_else(|| bad(v)),
        },
        Ty::Date => match v {
            Val::Str(s) => {
                let ms = match cx.sql {
                    true => dates::parse_math_in(s, cx.now, false, cx.zone),
                    false => dates::parse_iso(s).or_else(|| dates::short(s)),
                };
                ms.map(Val::Int).ok_or_else(|| {
                    format!("failed to parse date field [{s}] with format [strict_date_optional_time]").into()
                })
            }
            v => v.as_num().map(|n| Val::Int(n as i64)).ok_or_else(|| bad(v)),
        },
        Ty::Ip => {
            let ip = v.as_str().and_then(Ip::parse);
            ip.map(Val::Ip).ok_or_else(|| format!("'{}' is not an IP string literal.", text(v)).into())
        }
        Ty::Version => v.as_str().map(|s| Val::Ver(s.into())).ok_or_else(|| bad(v)),
        Ty::Point => {
            let wkt = |s: &&str| s.trim_start().get(..5).is_some_and(|p| p.eq_ignore_ascii_case("point"));
            let p = v.as_str().filter(wkt).and_then(|s| geo::point(&serde_json::Value::from(s)));
            p.map(|(a, b)| Val::Point(a, b)).ok_or_else(|| bad(v))
        }
        Ty::Shape => {
            let s = v.text(from, Zone::UTC);
            let read = shape::ASKED.read(&serde_json::Value::from(&*s));
            read.map(|s| Val::str(s.wkt())).map_err(|e| format!("Failed to parse WKT: {e}").into())
        }
        Ty::Period | Ty::Duration => match v.as_str().and_then(super::esql::span) {
            Some((s, t)) if t == to => Ok(s),
            _ => Err(bad(v)),
        },
        Ty::Null | Ty::Source | Ty::Unsupported => Err(bad(v)),
    }
}

/// Which types can become which others.
pub fn can_cast(from: Ty, to: Ty, sql: bool) -> bool {
    if from == to || from == Ty::Null || to == Ty::Keyword {
        return from != Ty::Unsupported && from != Ty::Source;
    }
    match to {
        Ty::Bool => from.is_number() || from.is_text(),
        Ty::Int | Ty::Long | Ty::Unsigned | Ty::Double => {
            from.is_number() || from.is_text() || from == Ty::Bool || from == Ty::Date
        }
        Ty::Date => from.is_whole() || from.is_text() || from == Ty::Double,
        Ty::Shape => from.is_text() || from == Ty::Point,
        Ty::Ip | Ty::Version | Ty::Point => from.is_text(),
        Ty::Period | Ty::Duration => from.is_text() && !sql,
        _ => false,
    }
}

/// The numbers of a list, or of one value.
fn numbers(v: &Val) -> Vec<f64> {
    v.all().iter().filter_map(Val::as_num).collect()
}

/// The value that `p` percent of sorted ones are below of, between two of them if need be.
pub fn percentile(l: &[f64], p: f64) -> f64 {
    let at = p / 100.0 * (l.len() - 1) as f64;
    let (lo, hi) = (l[at.floor() as usize], l[at.ceil() as usize]);
    lo + (hi - lo) * at.fract()
}

fn sorted(v: &Val) -> Vec<f64> {
    let mut l = numbers(v);
    l.sort_by(f64::total_cmp);
    l
}

/// As the type of the list has it: the middle of two whole numbers is a whole number.
fn like(o: &On, f: f64) -> Val {
    if o.ty == Ty::Double {
        Val::Num(f)
    } else {
        Val::Int(f.floor() as i64)
    }
}

fn first_type(t: &[Ty]) -> Result<Ty, Bad> {
    match t[0] {
        Ty::Unsupported => Err((0, "any type except unsupported")),
        t => Ok(t.plain()),
    }
}

fn list_number(t: &[Ty]) -> Result<Ty, Bad> {
    want(t, 0, Ty::is_number, "numeric")?;
    Ok(t[0])
}

fn add_all(o: &On, v: &Val) -> Res {
    if o.tys[0] == Ty::Double {
        return finite(numbers(v).iter().sum());
    }
    let n = v.all().iter().try_fold(0i64, |s, v| s.checked_add(int(v)));
    sized(n, o.ty)
}

fn between_shapes(t: &[Ty]) -> Result<Ty, Bad> {
    for i in 0..2 {
        want(t, i, |t| matches!(t, Ty::Point | Ty::Shape), "geo_point or geo_shape")?;
    }
    Ok(Ty::Bool)
}

/// How shapes relate, with the second one prepared for that. Several values are one shape.
pub fn relate(how: Relation, first: &Val, second: &shape::Asked) -> Result<bool, String> {
    let mut l = shape::Drawn::default();
    for v in first.all() {
        match v {
            Val::Point(lat, lon) => l.point(&[*lon, *lat, f64::NAN]),
            v => shape::ASKED.read(&text(v).into())?.draw(&mut l, false)?,
        }
    }
    Ok(second.answer(how, &l))
}

/// A value as the shape that others are compared with.
pub fn asked(v: &Val) -> Result<shape::Asked, String> {
    let read = |v: &Val| match v {
        Val::Point(lat, lon) => Ok(shape::Shape::Point([*lon, *lat, f64::NAN])),
        v => shape::ASKED.read(&text(v).into()),
    };
    shape::Asked::new(&match v.all() {
        [v] => read(v)?,
        l => shape::Shape::Many(l.iter().map(read).collect::<Result<_, _>>()?),
    })
}

fn relates(o: &On, a: &[Val], how: Relation) -> Res {
    if a[0].is_null() || a[1].is_null() {
        return Ok(Val::Null);
    }
    let yes = match o.prep {
        Prep::Second(s) => relate(how, &a[0], s),
        // Seen from the other one.
        Prep::First(s) => {
            let how = match how {
                Relation::Within => Relation::Contains,
                Relation::Contains => Relation::Within,
                how => how,
            };
            relate(how, &a[1], s)
        }
        _ => asked(&a[1]).and_then(|s| relate(how, &a[0], &s)),
    };
    yes.map(Val::Bool).map_err(Cow::from)
}

/// `*` and `?` for any text and any character.
pub fn wildcard(p: &str) -> Result<regex::Regex, Cow<'static, str>> {
    crate::query::wildcard(p, false).map(|r| r.0).map_err(|e| format!("{e:#}").into())
}

pub fn regexp(p: &str) -> Result<regex::Regex, Cow<'static, str>> {
    regex::RegexBuilder::new(&format!("^(?:{p})$"))
        .size_limit(1 << 20)
        .build()
        .map_err(|e| format!("invalid regular expression [{p}]: {e}").into())
}

fn pattern(o: &On, a: &[Val], make: fn(&str) -> Result<regex::Regex, Cow<'static, str>>) -> Res {
    let s = text(&a[0]);
    if let Prep::Patterns(l) = o.prep {
        return Ok(Val::Bool(l.iter().any(|r| r.is_match(s))));
    }
    for p in &a[1..] {
        if make(text(p))?.is_match(s) {
            return Ok(Val::Bool(true));
        }
    }
    Ok(Val::Bool(false))
}

pub fn net(s: &str) -> Option<(IpAddr, u8)> {
    let (ip, bits) = s.split_once('/').unwrap_or((s, ""));
    let ip: IpAddr = ip.parse().ok()?;
    let most = if ip.is_ipv4() { 32 } else { 128 };
    let bits = if bits.is_empty() { most } else { bits.parse().ok().filter(|b| *b <= most)? };
    Some((ip, bits))
}

fn address(v: &Val) -> IpAddr {
    let Val::Ip(ip) = v else { return IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED) };
    let a = std::net::Ipv6Addr::from_bits(ip.number());
    a.to_ipv4_mapped().map_or(IpAddr::V6(a), IpAddr::V4)
}

fn encode(b: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// Names of days and months.
fn called(o: &On, v: &Val, f: &str) -> Res {
    Ok(Val::str(dates::to_utc(o.cx.zone.to_local(int(v))).format(f).to_string()))
}

fn format_date(o: &On, v: &Val, f: Option<&Val>) -> Res {
    let ms = int(v);
    if let Prep::Format(f) = o.prep {
        return dates::write_as(ms, f, o.cx.zone)
            .map(|s| Val::Str(s.into()))
            .ok_or_else(|| "a bad date format".into());
    }
    match f {
        None => Ok(Val::Str(o.cx.zone.format_ms(ms).into())),
        Some(f) => dates::write_as(ms, &dates::to_write(text(f)), o.cx.zone)
            .map(|s| Val::Str(s.into()))
            .ok_or_else(|| "a bad date format".into()),
    }
}

fn parse_date(o: &On, s: &Val, f: Option<&Val>) -> Res {
    let s = text(s);
    let own;
    let zoned = f.and_then(|f| ["VV", "zzz", "z"].iter().find_map(|z| text(f).strip_suffix(z)));
    let year = (!o.cx.sql).then_some(1970);
    if let Some(p) = zoned {
        // The name of a zone comes last.
        let ms = s.rsplit_once(' ').and_then(|(s, z)| {
            dates::parse_with_year(s, &dates::joda_to_chrono(p.trim_end()), Zone::parse(z)?, year)
        });
        return ms.map(Val::Int).ok_or_else(|| format!("Text '{s}' could not be parsed").into());
    }
    let ms = match (f, o.prep) {
        (None, _) => dates::parse_iso(s).or_else(|| dates::short(s)),
        (Some(_), Prep::Format(f)) => dates::parse_with_year(s, f, o.cx.zone, year),
        (Some(f), _) => {
            own = dates::joda_to_chrono(text(f));
            dates::parse_with_year(s, &own, o.cx.zone, year)
        }
    };
    ms.map(Val::Int).ok_or_else(|| format!("Text '{s}' could not be parsed").into())
}

macro_rules! real {
    ($name:literal, $f:expr) => {
        Fun { name: $name, count: (1, 1), ty: to_double, run: |_, a| finite($f(num(&a[0]))), whole: false }
    };
}

macro_rules! f {
    ($name:literal, $min:expr, $max:expr, $ty:expr, $run:expr) => {
        Fun { name: $name, count: ($min, $max), ty: $ty, run: $run, whole: false }
    };
}

/// Those that look at lists and nulls themselves.
macro_rules! w {
    ($name:literal, $min:expr, $max:expr, $ty:expr, $run:expr) => {
        Fun { name: $name, count: ($min, $max), ty: $ty, run: $run, whole: true }
    };
}

macro_rules! compare {
    ($name:literal, $f:ident) => {
        f!($name, 2, 2, compared, |_, a| Ok(Val::Bool(a[0].order(&a[1]).$f())))
    };
}

macro_rules! dates {
    ($name:literal, $part:literal) => {
        f!(
            $name,
            1,
            1,
            |t| {
                dated(t, 0)?;
                Ok(Ty::Int)
            },
            |o, a| Ok(part($part, int(&a[0]), o.cx.zone).map_or(Val::Null, Val::Int))
        )
    };
}

/// All functions, by name. `and`, `or`, `case` and `coalesce` are not among them, since they need not
/// look at all of their arguments.
pub static ALL: &[Fun] = &[
    f!("+", 2, 2, sum_type, |o, a| add(o, a, 1)),
    f!("-", 2, 2, difference_type, |o, a| add(o, a, -1)),
    f!("*", 2, 2, math_type, |o, a| math(o, a, i64::checked_mul, |a, b| a * b)),
    f!("/", 2, 2, math_type, divide),
    f!("%", 2, 2, math_type, rest),
    f!(
        "neg",
        1,
        1,
        |t| {
            want(t, 0, |t| t.is_number() || t.is_span(), "numeric, date_period or time_duration")?;
            Ok(t[0])
        },
        |o, a| match &a[0] {
            Val::Int(i) => sized(i.checked_neg(), o.ty),
            Val::Span(m, ms) => Ok(Val::Span(-m, -ms)),
            v => finite(-num(v)),
        }
    ),
    compare!("==", is_eq),
    compare!("!=", is_ne),
    compare!("<", is_lt),
    compare!("<=", is_le),
    compare!(">", is_gt),
    compare!(">=", is_ge),
    // Of SQL. One function, since one of several values has to be between both.
    w!(
        "is between",
        3,
        3,
        |t| {
            compared(&t[..2])?;
            compared(&[t[0], t[2]]).map_err(|e| (2, e.1))
        },
        |_, a| {
            let known = |k: usize| !a[0].is_null() && !a[k].is_null();
            let (low, high) =
                (known(1).then(|| a[0].order(&a[1]).is_ge()), known(2).then(|| a[0].order(&a[2]).is_le()));
            Ok(match (low, high) {
                (Some(false), _) | (_, Some(false)) => Val::Bool(false),
                (Some(true), Some(true)) => Val::Bool(true),
                _ => Val::Null,
            })
        }
    ),
    // Of SQL. What is after the first argument is in `Prep`.
    f!("is during", 1, MANY, |_| Ok(Ty::Bool), |o, a| {
        let (Prep::Spans(l), Val::Int(i)) = (o.prep, &a[0]) else { return Ok(Val::Bool(false)) };
        let after = l.partition_point(|s| s.0 <= *i);
        Ok(Val::Bool(after > 0 && l[after - 1].1 >= *i))
    }),
    // Of SQL: two nulls are the same.
    w!("<=>", 2, 2, compared, |_, a| Ok(Val::Bool(a[0] == a[1]))),
    f!("not", 1, 1, |t| want(t, 0, |t| t == Ty::Bool, "boolean").map(|()| Ty::Bool), |_, a| Ok(Val::Bool(
        a[0] != Val::Bool(true)
    ))),
    // Of SQL: what an index does not find.
    w!("not true", 1, 1, |t| want(t, 0, |t| t == Ty::Bool, "boolean").map(|()| Ty::Bool), |_, a| Ok(
        Val::Bool(a[0] != Val::Bool(true))
    )),
    w!("is_null", 1, 1, |_| Ok(Ty::Bool), |_, a| Ok(Val::Bool(a[0].is_null()))),
    w!("is_not_null", 1, 1, |_| Ok(Ty::Bool), |_, a| Ok(Val::Bool(!a[0].is_null()))),
    w!(
        "in",
        2,
        MANY,
        |t| {
            for i in 1..t.len() {
                compared(&[t[0], t[i]]).map_err(|e| (i, e.1))?;
            }
            Ok(Ty::Bool)
        },
        |o, a| {
            if a[0].all().len() != 1 {
                return if a[0].is_null() { Ok(Val::Null) } else { Err(SINGLE.into()) };
            }
            let (found, null) = match o.prep {
                Prep::Among(l, null) => (l.contains(&a[0]), *null),
                _ => (a[1..].contains(&a[0]), a[1..].iter().any(Val::is_null)),
            };
            Ok(match found {
                true => Val::Bool(true),
                false if null => Val::Null,
                false => Val::Bool(false),
            })
        }
    ),
    f!("like", 2, MANY, |t| texts(t).map(|()| Ty::Bool), |o, a| pattern(o, a, wildcard)),
    f!("rlike", 2, MANY, |t| texts(t).map(|()| Ty::Bool), |o, a| pattern(o, a, regexp)),
    f!("equals_ignore_case", 2, 2, |t| texts(t).map(|()| Ty::Bool), |_, a| Ok(Val::Bool(
        text(&a[0]).to_lowercase() == text(&a[1]).to_lowercase()
    ))),
    // Numbers.
    f!("abs", 1, 1, same_number, |o, a| match &a[0] {
        Val::Int(i) => sized(i.checked_abs(), o.ty),
        v => Ok(Val::Num(num(v).abs())),
    }),
    f!("acos", 1, 1, to_double, |_, a| match num(&a[0]) {
        x if x.abs() > 1.0 => Err("Acos input out of range".into()),
        x => Ok(Val::Num(x.acos())),
    }),
    f!("asin", 1, 1, to_double, |_, a| match num(&a[0]) {
        x if x.abs() > 1.0 => Err("Asin input out of range".into()),
        x => Ok(Val::Num(x.asin())),
    }),
    real!("atan", f64::atan),
    f!("atan2", 2, 2, to_double, |_, a| finite(num(&a[0]).atan2(num(&a[1])))),
    real!("cbrt", f64::cbrt),
    f!("ceil", 1, 1, same_number, |_, a| match &a[0] {
        Val::Num(f) => Ok(Val::Num(f.ceil())),
        v => Ok(v.clone()),
    }),
    f!("floor", 1, 1, same_number, |_, a| match &a[0] {
        Val::Num(f) => Ok(Val::Num(f.floor())),
        v => Ok(v.clone()),
    }),
    real!("cos", f64::cos),
    f!("cosh", 1, 1, to_double, |_, a| finite(num(&a[0]).cosh()).map_err(|_| "cosh overflow".into())),
    f!("cot", 1, 1, to_double, |_, a| finite(1.0 / num(&a[0]).tan())),
    f!("copy_sign", 2, 2, to_double, |_, a| Ok(Val::Num(num(&a[0]).copysign(num(&a[1]))))),
    f!("e", 0, 0, |_| Ok(Ty::Double), |_, _| Ok(Val::Num(std::f64::consts::E))),
    f!("pi", 0, 0, |_| Ok(Ty::Double), |_, _| Ok(Val::Num(std::f64::consts::PI))),
    f!("tau", 0, 0, |_| Ok(Ty::Double), |_, _| Ok(Val::Num(std::f64::consts::TAU))),
    real!("exp", f64::exp),
    real!("expm1", f64::exp_m1),
    f!("hypot", 2, 2, to_double, |_, a| finite(num(&a[0]).hypot(num(&a[1])))),
    f!("log", 1, 2, to_double, |_, a| {
        let (base, x) = if a.len() == 2 { (Some(num(&a[0])), num(&a[1])) } else { (None, num(&a[0])) };
        if x <= 0.0 || base.is_some_and(|b| b <= 0.0) {
            return Err("Log of non-positive number".into());
        }
        if base == Some(1.0) {
            return Err("/ by zero".into());
        }
        finite(base.map_or(x.ln(), |b| x.ln() / b.ln()))
    }),
    f!("log10", 1, 1, to_double, |_, a| match num(&a[0]) {
        x if x <= 0.0 => Err("Log of non-positive number".into()),
        x => Ok(Val::Num(x.log10())),
    }),
    f!("pow", 2, 2, to_double, |_, a| finite(num(&a[0]).powf(num(&a[1])))),
    f!(
        "round",
        1,
        2,
        |t| {
            nums(t)?;
            whole_at(t, 1)?;
            Ok(t[0])
        },
        |_, a| {
            let digits = a.get(1).map_or(0, int).clamp(-400, 400) as i32;
            let ten = 10f64.powi(digits.abs());
            match &a[0] {
                Val::Int(i) if digits < 0 => {
                    let ten = 10i64.checked_pow(digits.unsigned_abs()).unwrap_or(0);
                    if ten == 0 {
                        return Ok(Val::Int(0));
                    }
                    let up = if i.rem_euclid(ten) * 2 >= ten { ten } else { 0 };
                    Ok(Val::Int(i.div_euclid(ten) * ten + up))
                }
                Val::Int(i) => Ok(Val::Int(*i)),
                v => {
                    let f = num(v);
                    let r = if digits < 0 { (f / ten).round() * ten } else { (f * ten).round() / ten };
                    Ok(Val::Num(if r.is_finite() { r } else { f }))
                }
            }
        }
    ),
    f!(
        "round_to",
        2,
        MANY,
        |t| {
            if t[0] == Ty::Date {
                (1..t.len()).try_for_each(|i| dated(t, i))?;
                return Ok(Ty::Date);
            }
            math_type(t)
        },
        |o, a| {
            let mut l = a[1..].to_vec();
            l.sort_by(Val::order);
            let v = l.iter().rev().find(|v| v.order(&a[0]).is_le()).unwrap_or(&l[0]);
            Ok(if o.ty == Ty::Double { Val::Num(num(v)) } else { v.clone() })
        }
    ),
    f!("scalb", 2, 2, to_double, |_, a| finite(num(&a[0]) * 2f64.powi(int(&a[1]).clamp(-5000, 5000) as i32))),
    f!("signum", 1, 1, to_double, |_, a| Ok(Val::Num(match num(&a[0]) {
        0.0 => 0.0,
        x => x.signum(),
    }))),
    real!("sin", f64::sin),
    f!("sinh", 1, 1, to_double, |_, a| finite(num(&a[0]).sinh()).map_err(|_| "sinh overflow".into())),
    f!("sqrt", 1, 1, to_double, |_, a| match num(&a[0]) {
        x if x < 0.0 => Err("Square root of negative".into()),
        x => Ok(Val::Num(x.sqrt())),
    }),
    real!("tan", f64::tan),
    real!("tanh", f64::tanh),
    real!("to_degrees", f64::to_degrees),
    real!("to_radians", f64::to_radians),
    f!("truncate", 1, 2, same_number, |_, a| {
        let digits = a.get(1).map_or(0, int).clamp(-300, 300) as i32;
        let ten = 10f64.powi(digits);
        Ok(match &a[0] {
            Val::Int(i) if digits < 0 => Val::Int(((*i as f64 * ten).trunc() / ten) as i64),
            Val::Num(f) => Val::Num((f * ten).trunc() / ten),
            v => v.clone(),
        })
    }),
    f!("random", 0, 1, to_double, |o, a| {
        // Without a seed it would be another one every time.
        let seed = a.first().map_or(o.cx.now, int);
        Ok(Val::Num(crate::docs::random(seed as u64, 0)))
    }),
    // Texts.
    f!("ascii", 1, 1, |t| texts(t).map(|()| Ty::Int), |_, a| Ok(text(&a[0])
        .chars()
        .next()
        .map_or(Val::Null, |c| Val::Int(i64::from(u32::from(c)))))),
    f!("bit_length", 1, 1, |t| texts(t).map(|()| Ty::Int), |_, a| Ok(Val::Int(text(&a[0]).len() as i64 * 8))),
    f!("byte_length", 1, 1, |t| texts(t).map(|()| Ty::Int), |_, a| Ok(Val::Int(text(&a[0]).len() as i64))),
    f!("char", 1, 1, |t| whole_at(t, 0).map(|()| Ty::Keyword), |_, a| Ok(u32::try_from(int(&a[0]))
        .ok()
        .and_then(char::from_u32)
        .map_or(Val::Null, |c| Val::str(c.to_string())))),
    f!("concat", 1, MANY, text_to_text, |_, a| limited(a.iter().map(text).collect())),
    f!("contains", 2, 2, |t| texts(t).map(|()| Ty::Bool), |_, a| Ok(Val::Bool(
        text(&a[0]).contains(text(&a[1]))
    ))),
    f!("ends_with", 2, 2, |t| texts(t).map(|()| Ty::Bool), |_, a| Ok(Val::Bool(
        text(&a[0]).ends_with(text(&a[1]))
    ))),
    f!("starts_with", 2, 2, |t| texts(t).map(|()| Ty::Bool), |_, a| Ok(Val::Bool(
        text(&a[0]).starts_with(text(&a[1]))
    ))),
    f!("from_base64", 1, 1, text_to_text, |_, a| {
        use base64::Engine as _;
        let b = base64::engine::general_purpose::STANDARD.decode(text(&a[0]));
        b.map(|b| Val::str(String::from_utf8_lossy(&b))).map_err(|e| e.to_string().into())
    }),
    f!("to_base64", 1, 1, text_to_text, |_, a| limited(encode(text(&a[0]).as_bytes()))),
    f!("hash", 2, 2, text_to_text, |_, a| hash(text(&a[0]), text(&a[1]))),
    f!("md5", 1, 1, text_to_text, |_, a| hash("md5", text(&a[0]))),
    f!("sha1", 1, 1, text_to_text, |_, a| hash("sha1", text(&a[0]))),
    f!("sha256", 1, 1, text_to_text, |_, a| hash("sha256", text(&a[0]))),
    f!(
        "insert",
        4,
        4,
        |t| {
            want(t, 0, Ty::is_text, "string")?;
            whole_at(t, 1)?;
            whole_at(t, 2)?;
            want(t, 3, Ty::is_text, "string").map(|()| Ty::Keyword)
        },
        |_, a| {
            let s: Vec<char> = text(&a[0]).chars().collect();
            let (at, n) = (int(&a[1]), int(&a[2]).max(0) as usize);
            if at < 1 || at as usize > s.len() + 1 {
                return Ok(a[0].clone());
            }
            let at = at as usize - 1;
            let end = at.saturating_add(n).min(s.len());
            limited(
                s[..at]
                    .iter()
                    .chain(text(&a[3]).chars().collect::<Vec<_>>().iter())
                    .chain(&s[end..])
                    .collect(),
            )
        }
    ),
    f!("left", 2, 2, text_and_whole, |_, a| Ok(Val::str(
        text(&a[0]).chars().take(int(&a[1]).max(0) as usize).collect::<String>()
    ))),
    f!("right", 2, 2, text_and_whole, |_, a| {
        let s = text(&a[0]);
        let skip = s.chars().count().saturating_sub(int(&a[1]).max(0) as usize);
        Ok(Val::str(s.chars().skip(skip).collect::<String>()))
    }),
    f!("length", 1, 1, |t| texts(t).map(|()| Ty::Int), |_, a| Ok(Val::Int(
        text(&a[0]).chars().count() as i64
    ))),
    f!(
        "locate",
        2,
        3,
        |t| {
            texts(&t[..2])?;
            whole_at(t, 2)?;
            Ok(Ty::Int)
        },
        |_, a| {
            let (s, what) = (text(&a[0]), text(&a[1]));
            let skip = a.get(2).map_or(0, |v| (int(v) - 1).max(0)) as usize;
            let from = s.char_indices().nth(skip).map_or(s.len(), |x| x.0);
            let found = s[from..].find(what).map(|n| s[..from + n].chars().count() as i64 + 1);
            Ok(Val::Int(found.unwrap_or(0)))
        }
    ),
    f!("ltrim", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).trim_start()))),
    f!("rtrim", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).trim_end()))),
    f!("trim", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).trim()))),
    f!("repeat", 2, 2, text_and_whole, |o, a| {
        let (s, n) = (text(&a[0]), int(&a[1]));
        if n <= 0 && o.cx.sql {
            return Ok(Val::Null);
        }
        if n < 0 {
            return Err(format!("Number parameter cannot be negative, found [{n}]").into());
        }
        if s.len().saturating_mul(n as usize) > LONGEST {
            return limited("x".repeat(LONGEST + 1));
        }
        Ok(Val::str(s.repeat(n as usize)))
    }),
    f!("space", 1, 1, |t| whole_at(t, 0).map(|()| Ty::Keyword), |_, a| match int(&a[0]) {
        n if n < 0 => Err(format!("Number parameter cannot be negative, found [{n}]").into()),
        n => limited(" ".repeat((n as usize).min(LONGEST + 1))),
    }),
    // Regular expressions in the one language, texts in the other.
    f!("replace", 3, 3, text_to_text, |o, a| {
        let (s, with) = (text(&a[0]), text(&a[2]));
        if o.cx.sql {
            return limited(s.replace(text(&a[1]), with));
        }
        // `$1` is a group in both, but here it must not go on with the next letters.
        let with = java_groups(with);
        let own;
        let re = match o.prep {
            Prep::Patterns(l) => &l[0],
            _ => {
                own = regex::Regex::new(text(&a[1])).map_err(|e| Cow::from(e.to_string()))?;
                &own
            }
        };
        limited(re.replace_all(s, with.as_str()).into_owned())
    }),
    f!("reverse", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).chars().rev().collect::<String>()))),
    f!("split", 2, 2, text_to_text, |_, a| {
        let (s, by) = (text(&a[0]), text(&a[1]));
        if by.is_empty() {
            return Err("a separator is needed".into());
        }
        Ok(Val::many(s.split(by).map(Val::str).collect()))
    }),
    f!("substring", 2, 3, text_and_whole, |o, a| {
        let len = a.get(2).map(int);
        if len.is_some_and(|l| l < 0) {
            return Err(format!("Length parameter cannot be negative, found [{}]", int(&a[2])).into());
        }
        let mut start = int(&a[1]);
        if o.cx.sql {
            // Before the beginning is the beginning.
            start = start.max(1);
        }
        Ok(Val::str(substring(text(&a[0]), start, len)))
    }),
    f!("to_lower", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).to_lowercase()))),
    f!("to_upper", 1, 1, text_to_text, |_, a| Ok(Val::str(text(&a[0]).to_uppercase()))),
    // Dates.
    f!("now", 0, 0, |_| Ok(Ty::Date), |o, _| Ok(Val::Int(o.cx.now))),
    f!("today", 0, 0, |_| Ok(Ty::Date), |o, _| Ok(Val::Int(Step::Ms(86_400_000).floor(o.cx.now, o.cx.zone)))),
    f!(
        "date_diff",
        3,
        3,
        |t| {
            want(t, 0, Ty::is_text, "string")?;
            dated(t, 1)?;
            dated(t, 2)?;
            Ok(Ty::Int)
        },
        |o, a| {
            let unit = text(&a[0]).to_ascii_lowercase();
            let (x, y) = (int(&a[1]), int(&a[2]));
            let n = match o.cx.sql {
                true => between(&unit, o.cx.zone.to_local(x), o.cx.zone.to_local(y), true),
                false => between(&unit, x, y, false),
            };
            match n {
                Some(n) => sized(Some(n), Ty::Int),
                None => Err(format!("Received value [{unit}] is not a valid date part to use").into()),
            }
        }
    ),
    f!(
        "date_add",
        3,
        3,
        |t| {
            want(t, 0, Ty::is_text, "string")?;
            whole_at(t, 1)?;
            dated(t, 2)?;
            Ok(Ty::Date)
        },
        |o, a| {
            let unit = text(&a[0]).to_ascii_lowercase();
            let (n, d) = (int(&a[1]), int(&a[2]));
            let one: Option<(i32, i64)> = match unit.as_str() {
                "year" | "years" | "yyyy" | "yy" => Some((12, 0)),
                "quarter" | "quarters" | "qq" | "q" => Some((3, 0)),
                "month" | "months" | "mm" | "m" => Some((1, 0)),
                "dayofyear" | "dy" | "y" | "day" | "days" | "dd" | "d" | "weekday" | "weekdays" | "dw" => {
                    Some((0, 86_400_000))
                }
                "week" | "weeks" | "wk" | "ww" => Some((0, 7 * 86_400_000)),
                "hour" | "hours" | "hh" => Some((0, 3_600_000)),
                "minute" | "minutes" | "mi" | "n" => Some((0, 60_000)),
                "second" | "seconds" | "ss" | "s" => Some((0, 1000)),
                "millisecond" | "milliseconds" | "ms" => Some((0, 1)),
                _ => None,
            };
            let Some((m, ms)) = one else {
                return Err(format!("[{unit}] is not a date part").into());
            };
            let far = || Cow::Borrowed("the date is out of range");
            let m = i32::try_from(n).ok().and_then(|n| n.checked_mul(m)).ok_or_else(far)?;
            let ms = n.checked_mul(ms).ok_or_else(far)?;
            shift(d, m, ms, o.cx.zone).map(Val::Int).ok_or_else(far)
        }
    ),
    f!(
        "date_extract",
        2,
        2,
        |t| {
            want(t, 0, Ty::is_text, "string")?;
            dated(t, 1)?;
            Ok(Ty::Long)
        },
        |o, a| {
            let what = text(&a[0]);
            let n = part(&what.to_ascii_lowercase(), int(&a[1]), o.cx.zone);
            n.map(Val::Int)
                .ok_or_else(|| format!("No enum constant ChronoField.{}", what.to_uppercase()).into())
        }
    ),
    f!(
        "date_format",
        1,
        2,
        |t| {
            if t.len() == 2 {
                want(t, 0, Ty::is_text, "string")?;
            }
            dated(t, t.len() - 1)?;
            Ok(Ty::Keyword)
        },
        |o, a| format_date(o, &a[a.len() - 1], (a.len() == 2).then(|| &a[0]))
    ),
    f!("date_parse", 1, 2, |t| texts(t).map(|()| Ty::Date), |o, a| parse_date(
        o,
        &a[a.len() - 1],
        (a.len() == 2).then(|| &a[0])
    )),
    f!(
        "date_trunc",
        2,
        2,
        |t| {
            want(t, 0, Ty::is_span, "dateperiod or timeduration")?;
            dated(t, 1)?;
            Ok(Ty::Date)
        },
        |o, a| {
            let s = if let Prep::Step(s) = o.prep { *s } else { Step::of(&a[0])? };
            Ok(s.cut(&a[1], o.cx.zone))
        }
    ),
    f!("bucket", 2, 4, bucket_type, |o, a| match o.prep {
        Prep::Step(s) => Ok(s.cut(&a[0], o.cx.zone)),
        _ => Ok(Step::of(&a[1])?.cut(&a[0], o.cx.zone)),
    }),
    f!("day_name", 1, 1, |t| dated(t, 0).map(|()| Ty::Keyword), |o, a| called(o, &a[0], "%A")),
    f!("month_name", 1, 1, |t| dated(t, 0).map(|()| Ty::Keyword), |o, a| called(o, &a[0], "%B")),
    dates!("year", "year"),
    dates!("quarter", "quarter"),
    dates!("month", "month"),
    dates!("week", "week"),
    dates!("iso_week", "iso_week"),
    dates!("day_of_year", "doy"),
    dates!("day_of_month", "dom"),
    dates!("day_of_week", "dow"),
    dates!("iso_day_of_week", "isodow"),
    dates!("hour", "hour"),
    dates!("minute_of_day", "minute_of_day"),
    dates!("minute", "minute"),
    dates!("second", "second"),
    // Addresses.
    f!(
        "cidr_match",
        2,
        MANY,
        |t| {
            want(t, 0, |t| t == Ty::Ip, "ip")?;
            texts(&t[1..]).map_err(|e| (e.0 + 1, e.1))?;
            Ok(Ty::Bool)
        },
        |o, a| {
            let ip = address(&a[0]);
            if let Prep::Nets(l) = o.prep {
                return Ok(Val::Bool(l.iter().any(|(n, b)| in_net(ip, *n, *b))));
            }
            let l = a[1..].iter().filter_map(|v| net(text(v)));
            Ok(Val::Bool(l.into_iter().any(|(n, b)| in_net(ip, n, b))))
        }
    ),
    f!(
        "ip_prefix",
        3,
        3,
        |t| {
            want(t, 0, |t| t == Ty::Ip, "ip")?;
            whole_at(t, 1)?;
            whole_at(t, 2)?;
            Ok(Ty::Ip)
        },
        |_, a| {
            let ip = address(&a[0]);
            let (bits, most) = if ip.is_ipv4() { (int(&a[1]), 32) } else { (int(&a[2]), 128) };
            if !(0..=most).contains(&bits) {
                return Err(format!(
                    "Prefix length v{} must be in range [0, {most}], found {bits}",
                    if most == 32 { 4 } else { 6 }
                )
                .into());
            }
            let free = (most - bits) as u32;
            let keep = u128::MAX.checked_shl(free).unwrap_or(0);
            let fixed = if most == 32 { ip_num("0.0.0.0".parse().unwrap_or(ip)) } else { 0 };
            Ok(Val::Ip(Ip::from(ip_num(ip) & keep | fixed)))
        }
    ),
    // Places.
    f!(
        "st_distance",
        2,
        2,
        |t| {
            want(t, 0, |t| t == Ty::Point, "geo_point")?;
            want(t, 1, |t| t == Ty::Point, "geo_point")?;
            Ok(Ty::Double)
        },
        |_, a| match (&a[0], &a[1]) {
            (Val::Point(a, b), Val::Point(c, d)) => Ok(Val::Num(geo::distance((*a, *b), (*c, *d)))),
            _ => Ok(Val::Null),
        }
    ),
    f!("st_x", 1, 1, |t| want(t, 0, |t| t == Ty::Point, "geo_point").map(|()| Ty::Double), |_, a| Ok(
        if let Val::Point(_, lon) = &a[0] { Val::Num(*lon) } else { Val::Null }
    )),
    f!("st_y", 1, 1, |t| want(t, 0, |t| t == Ty::Point, "geo_point").map(|()| Ty::Double), |_, a| Ok(
        if let Val::Point(lat, _) = &a[0] { Val::Num(*lat) } else { Val::Null }
    )),
    w!("st_intersects", 2, 2, between_shapes, |o, a| relates(o, a, Relation::Intersects)),
    w!("st_disjoint", 2, 2, between_shapes, |o, a| relates(o, a, Relation::Disjoint)),
    w!("st_within", 2, 2, between_shapes, |o, a| relates(o, a, Relation::Within)),
    w!("st_contains", 2, 2, between_shapes, |o, a| relates(o, a, Relation::Contains)),
    w!("mv_count", 1, 1, |t| first_type(t).map(|_| Ty::Int), |_, a| Ok(match a[0].all().len() {
        0 => Val::Null,
        n => Val::Int(n as i64),
    })),
    w!("mv_sum", 1, 1, list_number, |o, a| if a[0].is_null() { Ok(Val::Null) } else { add_all(o, &a[0]) }),
    w!("mv_avg", 1, 1, |t| list_number(t).map(|_| Ty::Double), |_, a| match numbers(&a[0]) {
        l if l.is_empty() => Ok(Val::Null),
        l => finite(l.iter().sum::<f64>() / l.len() as f64),
    }),
    w!("mv_min", 1, 1, first_type, |_, a| Ok(a[0]
        .all()
        .iter()
        .min_by(|a, b| a.order(b))
        .cloned()
        .unwrap_or_default())),
    w!("mv_max", 1, 1, first_type, |_, a| Ok(a[0]
        .all()
        .iter()
        .max_by(|a, b| a.order(b))
        .cloned()
        .unwrap_or_default())),
    w!("mv_first", 1, 1, first_type, |_, a| Ok(a[0].all().first().cloned().unwrap_or_default())),
    w!("mv_last", 1, 1, first_type, |_, a| Ok(a[0].all().last().cloned().unwrap_or_default())),
    w!("mv_median", 1, 1, list_number, |o, a| match sorted(&a[0]) {
        l if l.is_empty() => Ok(Val::Null),
        l => Ok(like(o, percentile(&l, 50.0))),
    }),
    w!("mv_median_absolute_deviation", 1, 1, list_number, |o, a| {
        let l = sorted(&a[0]);
        if l.is_empty() {
            return Ok(Val::Null);
        }
        let m = like(o, percentile(&l, 50.0)).as_num().unwrap_or(0.0);
        let mut d: Vec<f64> = l.iter().map(|x| (x - m).abs()).collect();
        d.sort_by(f64::total_cmp);
        Ok(like(o, percentile(&d, 50.0)))
    }),
    w!(
        "mv_percentile",
        2,
        2,
        |t| {
            want(t, 1, Ty::is_number, "numeric")?;
            list_number(t)
        },
        |o, a| {
            let l = sorted(&a[0]);
            let Some(p) = a[1].as_num().filter(|_| !l.is_empty()) else { return Ok(Val::Null) };
            if !(0.0..=100.0).contains(&p) {
                return Err(format!(
                    "Percentile parameter must be a number between 0 and 100, found [{}]",
                    decimal(p)
                )
                .into());
            }
            Ok(like(o, percentile(&l, p)))
        }
    ),
    w!("mv_dedupe", 1, 1, first_type, |_, a| {
        let mut l: Vec<Val> = a[0].all().to_vec();
        l.sort_by(Val::order);
        l.dedup();
        Ok(Val::many(l))
    }),
    w!(
        "mv_sort",
        1,
        2,
        |t| {
            want(t, 1, Ty::is_text, "string")?;
            first_type(t)
        },
        |_, a| {
            let mut l: Vec<Val> = a[0].all().to_vec();
            l.sort_by(Val::order);
            match a.get(1).map(|v| text(v).to_ascii_lowercase()).as_deref() {
                Some("desc") => l.reverse(),
                None | Some("asc") => {}
                Some(o) => {
                    return Err(format!("Invalid order value [{o}], expected one of [ASC, DESC]").into())
                }
            }
            Ok(Val::many(l))
        }
    ),
    w!("mv_concat", 2, 2, text_to_text, |_, a| {
        if a[0].is_null() || a[1].is_null() {
            return Ok(Val::Null);
        }
        limited(a[0].all().iter().map(text).collect::<Vec<_>>().join(text(&a[1])))
    }),
    w!("mv_append", 2, 2, common, |o, a| {
        if a.iter().any(Val::is_null) {
            return Ok(Val::Null);
        }
        let l = a.iter().flat_map(|v| v.all().iter().cloned());
        let l = l.map(|v| if o.ty == Ty::Double { v.as_num().map_or(v, Val::Num) } else { v });
        Ok(Val::many(l.collect()))
    }),
    w!(
        "mv_slice",
        2,
        3,
        |t| {
            whole_at(t, 1)?;
            whole_at(t, 2)?;
            first_type(t)
        },
        |_, a| {
            if a.iter().any(Val::is_null) {
                return Ok(Val::Null);
            }
            let l = a[0].all();
            let n = l.len() as i64;
            let (from, to) = (int(&a[1]), a.get(2).map_or(int(&a[1]), int));
            let at = |i: i64| if i < 0 { i + n } else { i };
            let (from, to) = (at(from), at(to).min(n - 1));
            if from > to || from >= n || to < 0 {
                return Ok(Val::Null);
            }
            Ok(Val::many(l[from.max(0) as usize..=to as usize].to_vec()))
        }
    ),
    w!("mv_zip", 2, 3, text_to_text, |_, a| {
        let by = a.get(2).map_or(",", text);
        let (x, y) = (a[0].all(), a[1].all());
        let l = (0..x.len().max(y.len())).map(|i| match (x.get(i), y.get(i)) {
            (Some(x), Some(y)) => Val::str(format!("{}{by}{}", text(x), text(y))),
            (Some(x), None) => x.clone(),
            (_, y) => y.cloned().unwrap_or_default(),
        });
        Ok(Val::many(l.collect()))
    }),
    w!("mv_contains", 2, 2, |t| compared(t), |_, a| Ok(Val::Bool(
        a[1].all().iter().all(|x| a[0].all().contains(x))
    ))),
    w!("mv_pseries_weighted_sum", 2, 2, |t| to_double(t), |_, a| {
        let Some(p) = a[1].as_num() else { return Ok(Val::Null) };
        match numbers(&a[0]) {
            l if l.is_empty() => Ok(Val::Null),
            l => finite(l.iter().enumerate().map(|(i, x)| x / ((i + 1) as f64).powf(p)).sum()),
        }
    }),
    w!("greatest", 1, MANY, common, |o, a| extreme(o, a, true)),
    w!("least", 1, MANY, common, |o, a| extreme(o, a, false)),
    w!(
        "nullif",
        2,
        2,
        |t| {
            compared(t)?;
            Ok(t[0])
        },
        |_, a| Ok(if a[0] == a[1] { Val::Null } else { a[0].clone() })
    ),
];

pub const SINGLE: &str = "single-value function encountered multi-value";

/// The largest or smallest of all. One null makes it null, except in SQL.
fn extreme(o: &On, a: &[Val], most: bool) -> Res {
    if !o.cx.sql && a.iter().any(Val::is_null) {
        return Ok(Val::Null);
    }
    let l = a.iter().flat_map(Val::all);
    let v = if most { l.max_by(|a, b| a.order(b)) } else { l.min_by(|a, b| a.order(b)) };
    Ok(match v {
        Some(v) if o.ty == Ty::Double => v.as_num().map_or(Val::Null, Val::Num),
        v => v.cloned().unwrap_or_default(),
    })
}

/// `$1x` as `${1}x`.
fn java_groups(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        match c {
            '\\' => match it.next() {
                Some('$') => out.push_str("$$"),
                Some(c) => out.push(c),
                None => {}
            },
            '$' if it.peek().is_some_and(char::is_ascii_digit) => {
                out.push_str("${");
                while let Some(d) = it.next_if(char::is_ascii_digit) {
                    out.push(d);
                }
                out.push('}');
            }
            c => out.push(c),
        }
    }
    out
}

pub fn find(name: &str) -> Option<&'static Fun> {
    static NAMES: std::sync::OnceLock<rustc_hash::FxHashMap<&'static str, &'static Fun>> =
        std::sync::OnceLock::new();
    NAMES.get_or_init(|| ALL.iter().map(|f| (f.name, f)).collect()).get(name).copied()
}
