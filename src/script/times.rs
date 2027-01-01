//! Dates and times in scripts: the classes that Java has for them, and the `Time` of Ruby.

use std::rc::Rc;

use chrono::{DateTime, Datelike, Months, NaiveDate, NaiveTime, Timelike, Utc};

use super::{Res, V};
use crate::dates::{self, Fine, Zone, NANOS};
use crate::formats::DateFormat;

/// Which class a time is of.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    /// Ruby's, or that of an event.
    Stamp,
    Zoned,
    Instant,
    /// These three are as if they were in UTC.
    DateTime,
    Date,
    Time,
    Duration,
}

/// A time, or how long it is between two of them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct When {
    pub at: Fine,
    pub zone: Zone,
    pub kind: Kind,
}

impl From<When> for V {
    fn from(w: When) -> V {
        V::Time(Rc::new(w))
    }
}

const DAY: i64 = 86_400_000;
const SECOND: i64 = 1_000_000_000;
/// Before the name of a format of Java's, or a pattern.
const FORMAT: char = '\u{1}';

/// What a unit of time has in nanoseconds, if it always has as many.
fn unit(name: &str) -> Option<i64> {
    Some(match name.to_ascii_lowercase().trim_end_matches('s') {
        "nano" => 1,
        "micro" => 1000,
        "milli" => NANOS,
        "second" => SECOND,
        "minute" => 60 * SECOND,
        "hour" => 3600 * SECOND,
        "halfday" => 12 * 3600 * SECOND,
        "day" => DAY * NANOS,
        "week" => 7 * DAY * NANOS,
        _ => return None,
    })
}

/// How many months others have.
fn in_months(name: &str) -> Option<i64> {
    Some(match name.to_ascii_lowercase().as_str() {
        "month" | "months" => 1,
        "year" | "years" => 12,
        "decades" => 120,
        "centuries" => 1200,
        _ => return None,
    })
}

fn months(t: DateTime<Utc>, n: i64) -> Option<DateTime<Utc>> {
    let m = Months::new(n.unsigned_abs().min(120_000) as u32);
    if n < 0 {
        t.checked_sub_months(m)
    } else {
        t.checked_add_months(m)
    }
}

fn all(t: Fine) -> i128 {
    i128::from(t.ms) * i128::from(NANOS) + i128::from(t.rest)
}

fn fine(ns: i128) -> Res<Fine> {
    let ms = i64::try_from(ns.div_euclid(NANOS.into())).map_err(|_| "date out of range")?;
    Ok(Fine { ms, rest: ns.rem_euclid(NANOS.into()) as u32 })
}

fn whole(v: Option<&V>) -> Res<i64> {
    match v {
        Some(V::Int(i)) => Ok(*i),
        Some(V::Float(f)) => Ok(*f as i64),
        _ => Err("expected a number".into()),
    }
}

/// A zone that somebody names.
fn zone_of(v: Option<&V>) -> Res<Zone> {
    match v {
        Some(V::Str(s)) => Zone::parse(s).ok_or_else(|| format!("unknown zone {s}").into()),
        Some(V::Time(t)) => Ok(t.zone),
        _ => Ok(Zone::UTC),
    }
}

pub(super) fn strftime(t: Fine, z: Zone, f: &str) -> Res<String> {
    use std::fmt::Write;
    let ms = t.ms;
    let local = dates::to_utc(z.to_local(ms)) + chrono::Duration::nanoseconds(t.rest.into());
    let suffix = z.suffix(ms);
    let offset = if suffix == "Z" { "+0000".to_string() } else { suffix.replace(':', "") };
    let f = f.replace("%z", &offset).replace("%Z", if suffix == "Z" { "UTC" } else { &offset });
    let f = f
        .replace("%s", &(ms.div_euclid(1000)).to_string())
        .replace("%L", &format!("{:03}", ms.rem_euclid(1000)));
    let mut out = String::new();
    write!(out, "{}", local.format(&f)).map_err(|_| "bad date format".to_string())?;
    Ok(out)
}

/// How many digits of a second there are.
#[derive(Clone, Copy, PartialEq)]
enum Show {
    /// Three, six or nine, and none at all if they are 0. Without seconds too if `bool` and those are 0.
    Groups(bool),
    /// As many as it takes.
    All,
    /// The same, but at least three.
    Three,
}

impl When {
    pub fn stamp(ms: i64, zone: Zone) -> When {
        When { at: ms.into(), zone, kind: Kind::Stamp }
    }

    /// One of a field.
    pub fn of_field(at: Fine) -> When {
        When { at, zone: Zone::UTC, kind: Kind::Zoned }
    }

    fn plain(at: Fine, kind: Kind) -> When {
        When { at, zone: Zone::UTC, kind }
    }

    /// The day and the time there.
    fn local(&self) -> DateTime<Utc> {
        dates::to_utc(self.zone.to_local(self.at.ms))
    }

    fn offset(&self) -> String {
        match self.zone.offset(self.at.ms) {
            0 => "Z".into(),
            _ => self.zone.suffix(self.at.ms),
        }
    }

    fn day(&self) -> String {
        dates::format_ms(self.zone.to_local(self.at.ms)).split('T').next().unwrap_or_default().into()
    }

    fn time(&self, show: Show) -> String {
        let t = self.local();
        let nano = self.at.ms.rem_euclid(1000) * NANOS + i64::from(self.at.rest);
        let mut s = format!("{:02}:{:02}", t.hour(), t.minute());
        if show == Show::Groups(true) && nano == 0 && t.second() == 0 {
            return s;
        }
        s.push_str(&format!(":{:02}", t.second()));
        let digits = format!("{nano:09}");
        let least = digits.trim_end_matches('0').len();
        let n = match show {
            Show::Groups(_) => least.div_ceil(3) * 3,
            Show::All => least,
            Show::Three => least.max(3),
        };
        if n > 0 {
            s.push('.');
            s.push_str(&digits[..n]);
        }
        s
    }

    fn name(&self) -> String {
        match self.zone {
            Zone::Named(z) => z.name().into(),
            Zone::Fixed(_) => self.offset(),
        }
    }

    /// What `toString()` gives.
    pub fn text(&self) -> String {
        let short = Show::Groups(true);
        match self.kind {
            Kind::Stamp => self.zone.format_ms(self.at.ms),
            Kind::Zoned => match self.zone {
                Zone::Named(z) => {
                    format!("{}T{}{}[{}]", self.day(), self.time(short), self.offset(), z.name())
                }
                Zone::Fixed(_) => format!("{}T{}{}", self.day(), self.time(short), self.offset()),
            },
            Kind::Instant => format!("{}T{}Z", self.day(), self.time(Show::Groups(false))),
            Kind::DateTime => format!("{}T{}", self.day(), self.time(short)),
            Kind::Date => self.day(),
            Kind::Time => self.time(short),
            Kind::Duration => duration_text(all(self.at)),
        }
    }

    /// How it is written into an answer.
    pub fn json(&self) -> String {
        match self.kind {
            Kind::Zoned | Kind::Instant => {
                format!("{}T{}{}", self.day(), self.time(Show::Three), self.offset())
            }
            _ => self.text(),
        }
    }

    /// The same moment, or the same time of the day, in a zone.
    fn there(&self, zone: Zone, same_local: bool) -> When {
        let ms = match same_local {
            true => zone.from_local(self.zone.to_local(self.at.ms)),
            false => self.at.ms,
        };
        let kind = if self.kind == Kind::Stamp { Kind::Stamp } else { Kind::Zoned };
        When { at: Fine { ms, ..self.at }, zone, kind }
    }

    fn with_local(&self, t: DateTime<Utc>) -> When {
        let ms = self.zone.from_local(t.timestamp_millis());
        When { at: Fine { ms, ..self.at }, ..*self }
    }

    fn plus(&self, n: i64, name: &str) -> Res<When> {
        let far = || "date out of range".to_string();
        if let Some(m) = in_months(name) {
            return Ok(self.with_local(months(self.local(), n.saturating_mul(m)).ok_or_else(far)?));
        }
        let u = unit(name).ok_or("unknown unit")?;
        if u >= DAY * NANOS && !matches!(self.kind, Kind::Instant | Kind::Duration) {
            // Days are calendar days, whatever the clocks do.
            let local = self.zone.to_local(self.at.ms);
            let ms = local.saturating_add(n.saturating_mul(u / NANOS));
            return Ok(When { at: Fine { ms: self.zone.from_local(ms), ..self.at }, ..*self });
        }
        self.later(i128::from(n) * i128::from(u))
    }

    fn later(&self, ns: i128) -> Res<When> {
        let mut at = fine(all(self.at) + ns)?;
        if self.kind == Kind::Time {
            at.ms = at.ms.rem_euclid(DAY);
        }
        Ok(When { at, ..*self })
    }

    fn truncated(&self, name: &str) -> Res<When> {
        let u = unit(name).ok_or("unknown unit")?;
        if u > DAY * NANOS {
            return Err("Unit is too large to be used for truncation".into());
        }
        let local = self.zone.to_local(self.at.ms);
        let day = local - local.rem_euclid(DAY);
        let of_day = (local - day) * NANOS + i64::from(self.at.rest);
        let n = Fine::of(of_day - of_day.rem_euclid(u));
        Ok(When { at: Fine { ms: self.zone.from_local(day + n.ms), rest: n.rest }, ..*self })
    }

    /// With a pattern or the name of a format that `formatter` made.
    fn format(&self, f: &str) -> Res<String> {
        let (day, time, end) = (|| self.day(), || self.time(Show::All), || self.offset());
        // Without a zone they have none to show.
        let end = || if matches!(self.kind, Kind::Zoned | Kind::Stamp) { end() } else { String::new() };
        let t = self.local();
        Ok(match f {
            "ISO_INSTANT" => When { zone: Zone::UTC, kind: Kind::Instant, ..*self }.text(),
            "ISO_LOCAL_DATE" => day(),
            "ISO_DATE" | "ISO_OFFSET_DATE" => day() + &end(),
            "ISO_LOCAL_TIME" => time(),
            "ISO_TIME" | "ISO_OFFSET_TIME" => time() + &end(),
            "ISO_LOCAL_DATE_TIME" => format!("{}T{}", day(), time()),
            "ISO_OFFSET_DATE_TIME" => format!("{}T{}{}", day(), time(), end()),
            "ISO_DATE_TIME" | "ISO_ZONED_DATE_TIME" => {
                let zone = match self.zone {
                    Zone::Named(z) => format!("[{}]", z.name()),
                    Zone::Fixed(_) => String::new(),
                };
                format!("{}T{}{}{zone}", day(), time(), end())
            }
            "BASIC_ISO_DATE" => day().replace('-', "") + &end().replace(':', ""),
            "ISO_ORDINAL_DATE" => format!("{:04}-{:03}{}", t.year(), t.ordinal(), end()),
            "ISO_WEEK_DATE" => {
                let w = t.iso_week();
                let of_week = t.weekday().number_from_monday();
                format!("{:04}-W{:02}-{of_week}{}", w.year(), w.week(), end())
            }
            f if f.starts_with("ISO_") || f == "RFC_1123_DATE_TIME" => {
                return Err(format!("DateTimeFormatter.{f} is not supported").into())
            }
            f => DateFormat::parse(f)?.write_fine(self.at, self.zone),
        })
    }

    pub(super) fn method(&self, name: &str, args: &[V], ruby: bool) -> Res<Option<V>> {
        if self.kind == Kind::Duration {
            return self.of_duration(name, args);
        }
        let (Fine { ms, rest }, z, t) = (self.at, self.zone, self.local());
        let some = |w: When| Ok(Some(w.into()));
        let i = |n: i64| Ok(Some(V::Int(n)));
        let text = |s: String| Ok(Some(V::from(s)));
        let local = || Fine { ms: z.to_local(ms), rest };
        let nano = ms.rem_euclid(1000) * NANOS + i64::from(rest);
        match (name, args) {
            ("toEpochMilli" | "getMillis" | "millis" | "toMillis" | "getTime", []) => i(ms),
            ("to_i" | "toEpochSecond" | "getEpochSecond", []) => i(ms.div_euclid(1000)),
            ("toEpochDay", []) => i(z.to_local(ms).div_euclid(DAY)),
            ("toNanoOfDay", []) => i(z.to_local(ms).rem_euclid(DAY) * NANOS + i64::from(rest)),
            ("toSecondOfDay", []) => i(z.to_local(ms).rem_euclid(DAY) / 1000),
            ("to_f" | "to_r", []) => Ok(Some(V::Float(ms as f64 / 1000.0))),
            ("getYear" | "year", []) => i(t.year().into()),
            ("getMonthValue" | "getMonthOfYear" | "monthValue" | "monthOfYear" | "mon", []) => {
                i(t.month().into())
            }
            ("month", []) if ruby => i(t.month().into()),
            ("month", []) => Ok(Some(V::Obj("Month", t.month()))),
            ("getDayOfMonth" | "dayOfMonth" | "day" | "mday", []) => i(t.day().into()),
            ("getHour" | "getHourOfDay" | "hour" | "hourOfDay", []) => i(t.hour().into()),
            ("getMinute" | "getMinuteOfHour" | "minute" | "minuteOfHour" | "min", []) => i(t.minute().into()),
            ("getSecond" | "getSecondOfMinute" | "second" | "secondOfMinute" | "sec", []) => {
                i(t.second().into())
            }
            ("getMillisOfSecond" | "millisOfSecond", []) => i(ms.rem_euclid(1000)),
            ("getNano" | "nano" | "nsec", []) => i(nano),
            ("usec", []) => i(nano / 1000),
            ("getDayOfWeek" | "dayOfWeek" | "getDayOfWeekEnum" | "dayOfWeekEnum", []) => {
                Ok(Some(V::Obj("DayOfWeek", t.weekday().number_from_monday())))
            }
            ("getMonth", []) => Ok(Some(V::Obj("Month", t.month()))),
            ("wday", []) => i(t.weekday().num_days_from_sunday().into()),
            ("getDayOfYear" | "dayOfYear" | "yday", []) => i(t.ordinal().into()),
            ("isLeapYear", []) => Ok(Some(V::Bool(NaiveDate::from_ymd_opt(t.year(), 2, 29).is_some()))),
            ("lengthOfYear", []) => i(365 + i64::from(NaiveDate::from_ymd_opt(t.year(), 2, 29).is_some())),
            ("lengthOfMonth", []) => {
                let last = (28..=31).rev().find(|d| t.with_day(*d).is_some());
                i(last.unwrap_or(28).into())
            }
            ("getHours" | "getMinutes" | "getSeconds", []) => {
                Err("this method of dates is not supported".into())
            }
            ("toInstant", []) => some(When::plain(self.at, Kind::Instant)),
            ("toLocalDateTime", []) => some(When::plain(local(), Kind::DateTime)),
            ("toLocalDate", []) => {
                let t = local().ms;
                some(When::plain((t - t.rem_euclid(DAY)).into(), Kind::Date))
            }
            ("toLocalTime", []) => {
                let t = local();
                some(When::plain(Fine { ms: t.ms.rem_euclid(DAY), ..t }, Kind::Time))
            }
            ("atStartOfDay", []) => some(When { kind: Kind::DateTime, ..*self }),
            ("atStartOfDay", [z]) => some(self.there(zone_of(Some(z))?, true)),
            (
                "toZonedDateTime" | "toOffsetDateTime" | "time" | "to_time" | "to_datetime" | "to_date"
                | "round" | "floor",
                _,
            ) => some(*self),
            ("utc" | "gmtime" | "getutc", _) => some(When { zone: Zone::UTC, ..*self }),
            (
                "localtime"
                | "getlocal"
                | "atZone"
                | "withZoneSameInstant"
                | "withZoneSameLocal"
                | "atOffset",
                l,
            ) => {
                let same_local = name == "withZoneSameLocal" || self.kind == Kind::DateTime;
                some(self.there(zone_of(l.first())?, same_local))
            }
            ("getZone" | "zone", []) => text(self.name()),
            ("getOffset" | "offset", []) => text(self.offset()),
            ("strftime", [V::Str(f)]) => text(strftime(self.at, z, f)?),
            ("iso8601" | "xmlschema", _) => {
                let digits = args.first().map_or(Ok(0), |v| whole(Some(v)))?;
                let f = if digits > 0 { "%Y-%m-%dT%H:%M:%S.%L" } else { "%Y-%m-%dT%H:%M:%S" };
                text(strftime(self.at, z, f)? + &z.suffix(ms))
            }
            ("format", [V::Str(f)]) => match f.strip_prefix(FORMAT) {
                // One with a zone of its own.
                Some(f) => text(match f.split_once(FORMAT) {
                    Some((f, zone)) => self.there(zone_of(Some(&zone.into()))?, false).format(f)?,
                    None => self.format(f)?,
                }),
                None => text(strftime(self.at, z, f)?),
            },
            ("format", [_]) => text(self.json()),
            ("isBefore", [V::Time(o)]) => Ok(Some(V::Bool(self.at < o.at))),
            ("isAfter", [V::Time(o)]) => Ok(Some(V::Bool(self.at > o.at))),
            ("isEqual", [V::Time(o)]) => Ok(Some(V::Bool(self.at == o.at))),
            ("truncatedTo", [V::Str(u)]) => some(self.truncated(u)?),
            ("until", [V::Time(o), V::Str(u)]) => i(between(u, self, o)?),
            ("plus" | "minus", [V::Time(d)]) if d.kind == Kind::Duration => {
                some(self.later(if name == "plus" { all(d.at) } else { -all(d.at) })?)
            }
            ("plus" | "minus", [n, V::Str(u)]) => {
                let n = whole(Some(n))?;
                some(self.plus(if name == "plus" { n } else { n.saturating_neg() }, u)?)
            }
            (n, [v]) if n.starts_with("with") => {
                let (n, v) = (&n[4..], whole(Some(v))?);
                let bad = || format!("Invalid value for {n}: {v}");
                let v = u32::try_from(v).map_err(|_| bad())?;
                let t = match n {
                    "Nano" if i64::from(v) < SECOND => {
                        let n = Fine::of(v.into());
                        let ms = ms - ms.rem_euclid(1000) + n.ms;
                        return some(When { at: Fine { ms, rest: n.rest }, ..*self });
                    }
                    "Second" => t.with_second(v),
                    "Minute" => t.with_minute(v),
                    "Hour" => t.with_hour(v),
                    "DayOfMonth" => t.with_day(v),
                    "DayOfYear" => t.with_ordinal(v),
                    // The last day there is, if the other month or year has fewer.
                    "Month" if (1..=12).contains(&v) => months(t, i64::from(v) - i64::from(t.month())),
                    "Year" => months(t, (i64::from(v) - i64::from(t.year())) * 12),
                    "Nano" | "Month" => None,
                    _ => return Ok(None),
                };
                some(self.with_local(t.ok_or_else(bad)?))
            }
            (n, [v]) if n.starts_with("plus") || n.starts_with("minus") => {
                let (u, sign) = n.strip_prefix("plus").map_or_else(|| (&n[5..], -1), |u| (u, 1));
                if unit(u).is_none() && in_months(u).is_none() {
                    return Ok(None);
                }
                some(self.plus(whole(Some(v))?.saturating_mul(sign), u)?)
            }
            _ => Ok(None),
        }
    }

    fn of_duration(&self, name: &str, args: &[V]) -> Res<Option<V>> {
        let ns = all(self.at);
        let i = |n: i128| Ok(Some(V::Int(i64::try_from(n).map_err(|_| "long overflow")?)));
        let of = |ns: i128| Ok(Some(When::plain(fine(ns)?, Kind::Duration).into()));
        // Of a part of a second, the whole one before it counts here.
        let seconds = ns.div_euclid(SECOND.into());
        match (name, args) {
            ("toNanos", []) => i(ns),
            ("toMillis", []) => i(ns / i128::from(NANOS)),
            ("toSeconds" | "getSeconds" | "seconds", []) => i(seconds),
            ("toMinutes", []) => i(seconds / 60),
            ("toHours", []) => i(seconds / 3600),
            ("toDays" | "toDaysPart", []) => i(seconds / 86_400),
            ("toHoursPart", []) => i(seconds / 3600 % 24),
            ("toMinutesPart", []) => i(seconds / 60 % 60),
            ("toSecondsPart", []) => i(seconds % 60),
            ("getNano" | "nano" | "toNanosPart", []) => i(ns.rem_euclid(SECOND.into())),
            ("toMillisPart", []) => i(ns.rem_euclid(SECOND.into()) / i128::from(NANOS)),
            ("isNegative", []) => Ok(Some(V::Bool(ns < 0))),
            ("isZero", []) => Ok(Some(V::Bool(ns == 0))),
            ("negated", []) => of(-ns),
            ("abs", []) => of(ns.abs()),
            ("plus", [V::Time(o)]) => of(ns + all(o.at)),
            ("minus", [V::Time(o)]) => of(ns - all(o.at)),
            ("multipliedBy", [n]) => of(ns.saturating_mul(whole(Some(n))?.into())),
            ("dividedBy", [V::Time(o)]) if all(o.at) != 0 => i(ns / all(o.at)),
            ("dividedBy", [n]) => match whole(Some(n))? {
                0 => Err("Cannot divide by zero".into()),
                n => of(ns / i128::from(n)),
            },
            (n, [v]) if n.starts_with("plus") || n.starts_with("minus") => {
                let (u, sign) = n.strip_prefix("plus").map_or_else(|| (&n[5..], -1), |u| (u, 1));
                let Some(u) = unit(u) else { return Ok(None) };
                of(ns + i128::from(whole(Some(v))?) * i128::from(u) * sign)
            }
            _ => Ok(None),
        }
    }
}

/// `PT1H0.5S`, as Java writes how long something is.
fn duration_text(ns: i128) -> String {
    let (seconds, part) = (ns / i128::from(SECOND), (ns % i128::from(SECOND)).abs());
    let (h, m, s) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    let mut out = String::from("PT");
    if h != 0 {
        out.push_str(&format!("{h}H"));
    }
    if m != 0 {
        out.push_str(&format!("{m}M"));
    }
    if s != 0 || part != 0 || out.len() == 2 {
        out.push_str(&if s == 0 && ns < 0 { "-0".into() } else { s.to_string() });
        if part != 0 {
            out.push('.');
            out.push_str(format!("{part:09}").trim_end_matches('0'));
        }
        out.push('S');
    }
    out
}

/// How many whole units there are from one time to another.
fn between(name: &str, a: &When, b: &When) -> Res<i64> {
    // In the zone of the first one.
    let b = When { zone: a.zone, ..*b };
    let (from, to) = (a.zone.to_local(a.at.ms), a.zone.to_local(b.at.ms));
    if let Some(n) = in_months(name) {
        let (x, y) = (a.local(), b.local());
        let months = |t: DateTime<Utc>| i64::from(t.year()) * 12 + i64::from(t.month());
        let of_month = |t: DateTime<Utc>, w: &When| (t.day(), t.time(), w.at.rest);
        let (mut all, x, y) = (months(y) - months(x), of_month(x, a), of_month(y, &b));
        if all > 0 && y < x {
            all -= 1;
        } else if all < 0 && y > x {
            all += 1;
        }
        return Ok(all / n);
    }
    let u = unit(name).ok_or("unknown unit")?;
    let calendar = u >= DAY * NANOS && a.kind != Kind::Instant;
    let ns = match calendar {
        true => all(Fine { ms: to, ..b.at }) - all(Fine { ms: from, ..a.at }),
        false => all(b.at) - all(a.at),
    };
    i64::try_from(ns / i128::from(u)).map_err(|_| "long overflow".into())
}

/// A text as a time of one of the classes, with a format or the one that the class has.
fn parse(kind: Kind, s: &str, format: Option<&V>) -> Res<When> {
    let bad = || format!("Text '{s}' could not be parsed");
    let f = match format {
        Some(V::Str(f)) => f.strip_prefix(FORMAT).map(|f| f.split(FORMAT).next().unwrap_or(f)),
        _ => None,
    };
    if kind == Kind::Time && f.is_none() {
        let t: NaiveTime = s.parse().map_err(|_| bad())?;
        let ns = i64::from(t.num_seconds_from_midnight()) * SECOND + i64::from(t.nanosecond());
        return Ok(When::plain(Fine::of(ns), kind));
    }
    // It keeps the zone that was written.
    let (s, name) = match s.strip_suffix(']').and_then(|s| s.split_once('[')) {
        Some((s, zone)) => (s, Some(zone_of(Some(&zone.into()))?)),
        None => (s, None),
    };
    let at = match f.filter(|f| !f.starts_with("ISO_")) {
        Some(f) => DateFormat::parse(f)?.exactly(s, false, Zone::UTC),
        None => dates::read_iso(s, false, Zone::UTC),
    };
    let at = at.ok_or_else(bad)?;
    let zone = name.or_else(|| dates::offset_of(s)).unwrap_or_default();
    let w = When { at, zone, kind: Kind::Zoned };
    Ok(match kind {
        Kind::Zoned => w,
        Kind::Instant => When::plain(at, kind),
        // The time there, as it is written.
        _ => {
            let ms = zone.to_local(at.ms);
            let ms = match kind {
                Kind::Date => ms - ms.rem_euclid(DAY),
                Kind::Time => ms.rem_euclid(DAY),
                _ => ms,
            };
            When::plain(Fine { ms, ..at }, kind)
        }
    })
}

/// A formatter of Java's: the name of one it has, or a pattern.
fn formatter(name: &str, args: &[V]) -> Res<V> {
    Ok(match (name, args) {
        ("ofPattern", [p, ..]) => {
            let p = p.text();
            DateFormat::parse(&p)?;
            format!("{FORMAT}{p}").into()
        }
        (n, _) => format!("{FORMAT}{n}").into(),
    })
}

/// What a formatter that `formatter` made can do. `None` for other texts.
pub(super) fn of_formatter(s: &str, name: &str, args: &[V]) -> Res<Option<V>> {
    let Some(f) = s.strip_prefix(FORMAT) else { return Ok(None) };
    let f = f.split(FORMAT).next().unwrap_or(f);
    Ok(match (name, args) {
        ("format", [V::Time(t)]) => t.method("format", &[s.into()], false)?,
        ("withZone", [z]) => {
            zone_of(Some(z))?;
            Some(format!("{FORMAT}{f}{FORMAT}{}", z.text()).into())
        }
        ("withLocale", [_]) => Some(s.into()),
        ("parse", [t]) => Some(parse(Kind::Zoned, &t.text(), Some(&s.into()))?.into()),
        _ => None,
    })
}

/// The functions of Java's classes for times. `None` for what they do not have.
pub(super) fn of_class(class: &str, name: &str, args: &[V]) -> Res<Option<V>> {
    let n = |i: usize| match args.get(i) {
        None => Ok(0),
        v => whole(v),
    };
    let kind = match class {
        "Instant" => Kind::Instant,
        "ZonedDateTime" => Kind::Zoned,
        "LocalDateTime" => Kind::DateTime,
        "LocalDate" => Kind::Date,
        "LocalTime" => Kind::Time,
        "Duration" => Kind::Duration,
        _ => Kind::Stamp,
    };
    let now = || When { at: dates::now_ms().into(), zone: Zone::UTC, kind: Kind::Zoned };
    let to = |w: When, kind: Kind| -> Res<Option<V>> {
        match kind {
            Kind::DateTime => w.method("toLocalDateTime", &[], false),
            Kind::Date => w.method("toLocalDate", &[], false),
            Kind::Time => w.method("toLocalTime", &[], false),
            kind => Ok(Some(When { kind, ..w }.into())),
        }
    };
    /// The time of the day from the argument with the hour on.
    fn clock(n: &dyn Fn(usize) -> Res<i64>, from: usize) -> Res<Fine> {
        let (h, m, s, nano) = (n(from)?, n(from + 1)?, n(from + 2)?, n(from + 3)?);
        if !(0..24).contains(&h)
            || !(0..60).contains(&m)
            || !(0..60).contains(&s)
            || !(0..SECOND).contains(&nano)
        {
            return Err("not a time of the day".into());
        }
        let nano = Fine::of(nano);
        Ok(Fine { ms: ((h * 60 + m) * 60 + s) * 1000 + nano.ms, rest: nano.rest })
    }
    let day = || -> Res<i64> {
        let month = match args.get(1) {
            Some(V::Obj("Month", m)) => i64::from(*m),
            _ => n(1)?,
        };
        let part = |v: i64| u32::try_from(v).unwrap_or(0);
        let d = NaiveDate::from_ymd_opt(n(0)? as i32, part(month), part(n(2)?)).ok_or("not a date")?;
        Ok(d.and_time(NaiveTime::MIN).and_utc().timestamp_millis())
    };
    Ok(Some(match (class, name) {
        ("Instant", "EPOCH") => When::plain(Fine::default(), kind).into(),
        ("Instant", "ofEpochMilli") => When::plain(n(0)?.into(), kind).into(),
        ("Instant", "ofEpochSecond") => {
            When::plain(fine(i128::from(n(0)?) * i128::from(SECOND) + i128::from(n(1)?))?, kind).into()
        }
        ("LocalDateTime", "ofEpochSecond") => {
            let at = fine(i128::from(n(0)?) * i128::from(SECOND) + i128::from(n(1)?))?;
            return to(When { at, zone: zone_of(args.get(2))?, kind: Kind::Zoned }, kind);
        }
        ("LocalDate", "ofEpochDay") => When::plain(n(0)?.saturating_mul(DAY).into(), kind).into(),
        ("LocalDate", "ofYearDay") => {
            let d = NaiveDate::from_yo_opt(n(0)? as i32, n(1)? as u32).ok_or("not a date")?;
            When::plain(d.and_time(NaiveTime::MIN).and_utc().timestamp_millis().into(), kind).into()
        }
        ("LocalDate", "of") => When::plain(day()?.into(), kind).into(),
        ("LocalTime", "of") => When::plain(clock(&n, 0)?, kind).into(),
        ("LocalTime", "MIDNIGHT" | "MIN") => When::plain(Fine::default(), kind).into(),
        ("LocalTime", "NOON") => When::plain((DAY / 2).into(), kind).into(),
        ("LocalDateTime" | "ZonedDateTime", "of") => {
            let zone = if kind == Kind::Zoned { zone_of(args.last())? } else { Zone::UTC };
            let local = match args {
                [V::Time(d), V::Time(t), ..] => Fine { ms: d.at.ms + t.at.ms, rest: t.at.rest },
                [V::Time(d), ..] => d.at,
                _ => {
                    let t = clock(&n, 3)?;
                    Fine { ms: day()? + t.ms, rest: t.rest }
                }
            };
            When { at: Fine { ms: zone.from_local(local.ms), ..local }, zone, kind }.into()
        }
        ("LocalDateTime" | "ZonedDateTime" | "LocalDate" | "LocalTime", "ofInstant") => {
            let Some(V::Time(t)) = args.first() else { return Ok(None) };
            return to(When { at: t.at, zone: zone_of(args.get(1))?, kind: Kind::Zoned }, kind);
        }
        ("Instant" | "ZonedDateTime" | "LocalDateTime" | "LocalDate" | "LocalTime", "parse") => {
            let Some(s) = args.first() else { return Ok(None) };
            parse(kind, &s.text(), args.get(1))?.into()
        }
        ("Instant" | "ZonedDateTime" | "LocalDateTime" | "LocalDate" | "LocalTime", "now") => {
            return to(When { zone: zone_of(args.first())?, ..now() }, kind)
        }
        ("Duration", "ZERO") => When::plain(Fine::default(), kind).into(),
        ("Duration", "between") => match args {
            [V::Time(a), V::Time(b)] => When::plain(fine(all(b.at) - all(a.at))?, kind).into(),
            _ => return Ok(None),
        },
        ("Duration", "of") => match args {
            [n, V::Str(u)] => {
                let u = unit(u).ok_or("unknown unit")?;
                When::plain(fine(i128::from(whole(Some(n))?) * i128::from(u))?, kind).into()
            }
            _ => return Ok(None),
        },
        ("Duration", "ofSeconds") => {
            When::plain(fine(i128::from(n(0)?) * i128::from(SECOND) + i128::from(n(1)?))?, kind).into()
        }
        ("Duration", f) => match f.strip_prefix("of").and_then(unit) {
            Some(u) => When::plain(fine(i128::from(n(0)?) * i128::from(u))?, kind).into(),
            None => return Ok(None),
        },
        ("ZoneId" | "ZoneOffset", "of" | "ofHours") => match args.first() {
            Some(V::Int(h)) => V::from(format!("{h:+03}:00")),
            Some(s) => {
                zone_of(Some(&s.text().into()))?;
                s.text().into()
            }
            None => return Ok(None),
        },
        ("ZoneOffset", "UTC") => "Z".into(),
        ("DateTimeFormatter", n) => formatter(n, args)?,
        ("ChronoUnit", _) => match (name.split_once('.'), args) {
            (None, _) => name.into(),
            (Some((u, "between")), [V::Time(a), V::Time(b)]) => V::Int(between(u, a, b)?),
            _ => return Ok(None),
        },
        _ => return Ok(None),
    }))
}
