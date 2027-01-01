//! Values that a request gives for aggregations and sorts, read the way the field reads them.

use std::cmp::Ordering;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dates::Zone;
use crate::docs::Type;
use crate::fields::{self, java_double, text, Moment, Num, Rules};
use crate::formats::{DateFormat, Decimal, Format};
use crate::geo;
use crate::mapping::Target;
use crate::query::{ip_num, ip_text, Ctx};
use crate::version::Version;

/// A value that means the same in every segment and every index.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Key {
    /// No value.
    Null,
    /// Integers, dates (ms), histogram steps, positions in a list of ranges or filters.
    I(i64),
    Bool(bool),
    /// Bits of a float.
    F(u64),
    S(String),
    Many(Vec<Key>),
    /// Integers that are too large for the others.
    U(u64),
    /// An address, those of version 4 as they are written in version 6.
    Ip(u128),
    /// A version, which is not in the order of its text.
    Version(Version),
}

impl Key {
    pub fn unsigned(n: u64) -> Key {
        i64::try_from(n).map_or(Key::U(n), Key::I)
    }

    pub fn real(f: f64) -> Key {
        Key::F(f.to_bits())
    }

    pub fn json(&self) -> Value {
        match self {
            Key::Null => Value::Null,
            Key::I(n) => json!(n),
            Key::U(n) => json!(n),
            Key::Bool(b) => json!(b),
            Key::F(f) => json!(f64::from_bits(*f)),
            Key::S(s) => json!(s),
            Key::Ip(n) => json!(ip_text(*n)),
            Key::Version(v) => json!(v.0),
            Key::Many(l) => l.iter().map(Key::json).collect(),
        }
    }

    pub fn text(&self) -> String {
        match self {
            Key::Null => "null".into(),
            Key::I(i) => i.to_string(),
            Key::U(i) => i.to_string(),
            Key::Bool(b) => b.to_string(),
            Key::F(f) => f64::from_bits(*f).to_string(),
            Key::S(s) => s.clone(),
            Key::Ip(n) => ip_text(*n),
            Key::Version(v) => v.0.clone(),
            Key::Many(l) => l.iter().map(Key::text).collect::<Vec<_>>().join("|"),
        }
    }

    /// `None` if it is no number.
    pub fn number(&self) -> Option<f64> {
        match self {
            Key::I(i) => Some(*i as f64),
            Key::U(i) => Some(*i as f64),
            Key::F(f) => Some(f64::from_bits(*f)),
            Key::Bool(b) => Some(f64::from(u8::from(*b))),
            Key::Null | Key::S(_) | Key::Ip(_) | Key::Version(_) | Key::Many(_) => None,
        }
    }

    /// Whether whole numbers have no place for it.
    pub fn has_part(&self) -> bool {
        matches!(self, Key::F(f) if f64::from_bits(*f).fract() != 0.0)
    }

    /// The same for all numbers that are equal, whatever their type.
    pub fn plain(self) -> Key {
        match self {
            Key::F(f) => match f64::from_bits(f) {
                f if f.fract() == 0.0 && f.abs() < 9.2e18 => Key::I(f as i64),
                f => Key::real(f),
            },
            k => k,
        }
    }

    pub fn order(&self, o: &Key) -> Ordering {
        match (self, o) {
            (Key::F(a), Key::F(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            // The same field can hold integers in one index and decimals in another.
            (Key::F(_), Key::I(_) | Key::U(_)) | (Key::I(_) | Key::U(_), Key::F(_)) => {
                self.number().unwrap_or(0.0).total_cmp(&o.number().unwrap_or(0.0))
            }
            (Key::I(_), Key::U(_)) => Ordering::Less,
            (Key::U(_), Key::I(_)) => Ordering::Greater,
            (Key::Many(a), Key::Many(b)) => {
                a.iter().zip(b).map(|(a, b)| a.order(b)).find(|c| c.is_ne()).unwrap_or(Ordering::Equal)
            }
            _ => Ord::cmp(self, o),
        }
    }
}

/// How the numbers of a field are written, besides as numbers.
#[derive(Clone, Debug)]
pub enum Look {
    Plain,
    Bool,
    Date(DateFormat),
}

impl Look {
    /// That of the values of a field.
    pub fn of(ctx: &Ctx<'_>, t: &Target) -> Look {
        match (t, kind(ctx, t, Type::Text)) {
            (_, Of::Bool) => Look::Bool,
            (_, Of::Date) => Look::Date(ctx.rules(t).format().clone()),
            _ => Look::Plain,
        }
    }
}

/// What the values of a field are compared as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Of {
    Whole,
    Unsigned,
    Real,
    Date,
    /// Dates as nanoseconds.
    Nanos,
    Bool,
    Ip,
    Version,
    Text,
    Geo,
}

fn typed(ty: Type) -> Of {
    match ty {
        Type::Long => Of::Whole,
        Type::Double => Of::Real,
        Type::Date => Of::Date,
        Type::Bool => Of::Bool,
        Type::Text => Of::Text,
        Type::Geo => Of::Geo,
    }
}

fn kind(ctx: &Ctx<'_>, t: &Target, other: Type) -> Of {
    match t {
        Target::Long(_) if ctx.rules(t).num == Some(Num::Unsigned) => Of::Unsigned,
        Target::Long(_) => Of::Whole,
        Target::Double(_) => Of::Real,
        Target::Date(_) => Of::Date,
        Target::Nanos(_) => Of::Nanos,
        Target::Bool(_) => Of::Bool,
        Target::Ip(_) => Of::Ip,
        Target::Version(_) => Of::Version,
        Target::Geo(_) => Of::Geo,
        Target::Runtime(b) => typed(b.ty),
        Target::Unmapped => typed(other),
        Target::Keyword(_)
        | Target::Shape(_)
        | Target::Words(..)
        | Target::Index(_)
        | Target::Text(_)
        | Target::Range(..)
        | Target::Completion(_)
        | Target::Weights(..)
        | Target::Queries(_)
        | Target::Vector(..) => Of::Text,
    }
}

/// Reads what a request says about the values of a field.
pub struct Asked<'a> {
    pub of: Of,
    rules: &'a Rules,
    format: Option<&'a DateFormat>,
    /// How numbers are written, and the pattern that says so.
    decimal: Option<(&'a Decimal, &'a str)>,
    zone: Zone,
    now: i64,
    exactly: bool,
}

type Read<T> = Result<T, String>;

/// From here on there are no whole numbers with a sign.
const TOO_LARGE: f64 = 9_223_372_036_854_775_808.0;

fn no_number(s: &str) -> String {
    if s.is_empty() {
        return "empty String".into();
    }
    format!("For input string: \"{s}\"")
}

impl<'a> Asked<'a> {
    /// For a field that this index does not have, `other` says what it would hold.
    pub fn new(ctx: &'a Ctx<'_>, t: &'a Target, other: Type, format: Option<&'a Format>) -> Asked<'a> {
        Asked {
            of: kind(ctx, t, other),
            rules: ctx.rules(t),
            format: format.and_then(|f| f.date.as_ref().ok()),
            decimal: format.and_then(|f| Some((f.number.as_ref().ok()?, f.pattern.as_str()))),
            zone: Zone::UTC,
            now: ctx.now,
            exactly: ctx.mapping.reject_malformed,
        }
    }

    /// With the times of another place.
    pub fn at(self, zone: Zone) -> Asked<'a> {
        Asked { zone, ..self }
    }

    pub fn time(&self, v: &Value) -> Read<i64> {
        self.rules.time(v, &self.moment())
    }

    fn moment(&self) -> Moment<'a> {
        let (now, zone, format, exactly) = (self.now, self.zone, self.format, self.exactly);
        Moment { now, up: false, zone, format, exactly, counted: false }
    }

    /// A date that has to mean the same tomorrow, as the number that the column has.
    fn fixed(&self, s: &str) -> Read<i64> {
        if s.starts_with("now") {
            return Err("could not read the current timestamp".into());
        }
        if self.of != Of::Nanos {
            return self.time(&json!(s));
        }
        Ok(self.rules.asked(&json!(s), &self.moment())?.check()?.ns())
    }

    /// The number that a text stands for.
    fn number(&self, s: &str) -> Read<f64> {
        match self.of {
            Of::Date => self.time(&json!(s)).map(|ms| ms as f64),
            Of::Bool => truth(s).map(|b| f64::from(u8::from(b))),
            _ => match self.decimal {
                Some((f, pattern)) => {
                    let m = || format!("Cannot parse the value [{s}] using the pattern [{pattern}]");
                    f.read(s).ok_or_else(m)
                }
                None => java_double(s).filter(|f| !f.is_nan()).ok_or_else(|| no_number(s)),
            },
        }
    }

    /// As exact as the field is. What is too large for it is endless.
    fn rounded(&self, v: &Value) -> Read<Key> {
        let f = java_double(&text(v)).filter(|f| !f.is_nan()).ok_or_else(|| no_number(&text(v)))?;
        Ok(Key::real(match self.rules.num {
            Some(Num::Float | Num::Half) => f64::from(f as f32),
            _ => f,
        }))
    }

    /// The whole number that a text stands for, without what comes after its point.
    fn whole(&self, s: &str) -> Read<Key> {
        match (self.of, s.parse()) {
            (Of::Date | Of::Nanos, _) => self.fixed(s).map(Key::I),
            (Of::Unsigned, _) => s.parse().map(Key::unsigned).map_err(|_| no_number(s)),
            (_, Ok(n)) => Ok(Key::I(n)),
            _ => java_double(s).map(|f| Key::I(f.floor() as i64)).ok_or_else(|| no_number(s)),
        }
    }

    /// What documents without a value count as.
    pub fn missing(&self, v: &Value) -> Read<Key> {
        let f = match (self.of, v) {
            (Of::Text, v) => return Ok(Key::S(text(v))),
            (Of::Ip, v) => return address(v),
            (Of::Version, v) => return Ok(version(v)),
            (Of::Geo, v) => {
                let p = geo::point(v).ok_or_else(|| format!("failed to parse [missing] as a point: [{v}]"));
                return p.map(|p| Key::I(geo::pack(p)));
            }
            (_, Value::Number(n)) if self.of != Of::Real && self.of != Of::Bool => match n.as_u64() {
                Some(n) if self.of == Of::Unsigned => return Ok(Key::unsigned(n)),
                _ => match n.as_i64() {
                    Some(i) => return Ok(Key::I(i)),
                    None => n.as_f64().unwrap_or(0.0),
                },
            },
            (_, Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            (_, v) => self.number(&text(v))?,
        };
        Ok(match self.of {
            Of::Bool => Key::Bool(f != 0.0),
            Of::Real => Key::real(f),
            _ if f.fract() != 0.0 || f.abs() >= TOO_LARGE => Key::real(f),
            Of::Unsigned if f >= 0.0 => Key::unsigned(f as u64),
            _ => Key::I(f as i64),
        })
    }

    /// One of the values that `include` and `exclude` list.
    pub fn listed(&self, v: &Value) -> Read<Key> {
        let s = text(v);
        Ok(match self.of {
            Of::Text | Of::Geo => Key::S(s),
            Of::Ip => address(&json!(s))?,
            Of::Version => Key::Version(Version(s)),
            Of::Bool => Key::Bool(truth(&s)?),
            Of::Real => Key::real(java_double(&s).ok_or_else(|| no_number(&s))?),
            Of::Whole | Of::Unsigned | Of::Date | Of::Nanos => self.whole(&s)?,
        })
    }

    /// Where the next page of a `composite` begins.
    pub fn after(&self, v: &Value) -> Read<Key> {
        match (self.of, v) {
            (_, Value::Null) => Ok(Key::Null),
            (Of::Text | Of::Ip | Of::Version | Of::Geo, v) if !v.is_string() => {
                Err(format!("invalid value, expected string, got [{v}]"))
            }
            (Of::Whole | Of::Date, Value::Number(n)) => {
                Ok(Key::I(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0).floor() as i64)))
            }
            // They are numbers in the answer, unless it was asked for something else.
            (Of::Date, v) if self.format.is_none() => {
                let s = text(v);
                s.parse().map(Key::I).map_err(|_| no_number(&s))
            }
            (_, v) => self.listed(v),
        }
    }

    /// An end of one of the ranges to count in. For a `date_range`, numbers are what the format
    /// makes of them.
    pub fn end(&self, v: &Value, dates: bool) -> Read<Option<f64>> {
        let f = match v {
            Value::Null => return Ok(None),
            Value::Number(n) if !dates => n.as_f64().unwrap_or(0.0),
            Value::Number(n) => {
                let whole = n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64);
                self.number(&whole.to_string())?
            }
            Value::String(_) => self.number(&text(v))?,
            v => return Err(format!("[range] does not support values like [{v}]")),
        };
        if f.is_nan() {
            return Err(no_number("NaN"));
        }
        Ok(Some(f))
    }

    /// The number as exact as the field keeps it.
    pub fn kept(&self, f: f64) -> Read<f64> {
        match self.rules.num {
            Some(n @ (Num::Float | Num::Half)) => {
                Some(n.round(f)).filter(|f| f.is_finite()).ok_or_else(|| {
                    let shown = if n == Num::Half { java_text(f) } else { "Infinity".into() };
                    format!("[{}] supports only finite values, but got [{shown}]", n.name())
                })
            }
            _ => Ok(f),
        }
    }

    /// An end of the buckets of time.
    pub fn bound(&self, v: &Value) -> Read<i64> {
        match (v, self.of) {
            (Value::Number(n), _) => n.as_i64().ok_or_else(|| no_number(&n.to_string())),
            (Value::String(_), Of::Date) => self.time(v),
            (Value::String(s), Of::Bool) => truth(s).map(i64::from),
            (Value::String(s), _) => s.parse().map_err(|_| no_number(s)),
            (v, _) => Err(format!("[bounds] does not support values like [{v}]")),
        }
    }

    /// What documents without a value are sorted as, in the form of the column.
    pub fn sorted_as(&self, v: &Value) -> Read<Key> {
        match (self.of, v) {
            (Of::Text, v) => Ok(Key::S(text(v))),
            (Of::Ip, v) => address(v),
            (Of::Version, v) => Ok(version(v)),
            (Of::Real, v) => self.rounded(v),
            (Of::Unsigned, Value::Number(n)) if n.is_u64() => Ok(Key::unsigned(n.as_u64().unwrap_or(0))),
            (_, Value::Number(n)) => {
                Ok(Key::I(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)))
            }
            (_, v) => text(v).parse().map(Key::I).map_err(|_| no_number(&text(v))),
        }
    }

    /// Where the next page of hits begins.
    pub fn next(&self, v: &Value) -> Read<Key> {
        match (self.of, v) {
            (_, Value::Null) => Ok(Key::Null),
            (Of::Real, v) => self.rounded(v),
            (Of::Bool, Value::Number(n)) => Ok(Key::I(n.as_i64().unwrap_or(0))),
            (Of::Bool, v) => truth(&text(v)).map(|b| Key::I(b.into())),
            (Of::Whole | Of::Date | Of::Nanos, Value::Number(n)) => {
                Ok(Key::I(n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64)))
            }
            (_, v) => self.listed(v),
        }
    }
}

fn version(v: &Value) -> Key {
    Key::Version(Version(text(v)))
}

fn address(v: &Value) -> Read<Key> {
    fields::ip(v).map(|ip| Key::Ip(ip_num(ip)))
}

fn truth(s: &str) -> Read<bool> {
    s.parse().map_err(|_| format!("Cannot parse boolean [{s}], expected either [true] or [false]"))
}

/// A number the way Java writes it, which is the way that ranges are named.
pub fn java_text(f: f64) -> String {
    if f == 0.0 || !f.is_finite() || (1e-3..1e7).contains(&f.abs()) {
        return format!("{f:?}").replace("inf", "Infinity");
    }
    let s = format!("{f:e}");
    let (digits, e) = s.split_once('e').unwrap_or((&s, "0"));
    let point = if digits.contains('.') { "" } else { ".0" };
    format!("{digits}{point}E{e}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn java() {
        for (f, s) in [
            (0.0, "0.0"),
            (-1.5, "-1.5"),
            (9_999_999.0, "9999999.0"),
            (3e9, "3.0E9"),
            (-1e20, "-1.0E20"),
            (1.8446744073709552e19, "1.8446744073709552E19"),
            (0.001, "0.001"),
            (0.00012, "1.2E-4"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(java_text(f), s);
        }
    }

    #[test]
    fn keys() {
        assert_eq!(Key::unsigned(5), Key::I(5));
        assert_eq!(Key::unsigned(u64::MAX).json(), json!(u64::MAX));
        assert_eq!(Key::real(5.0).plain(), Key::I(5));
        assert!(Key::real(5.5).plain().has_part());
        assert_eq!(Key::I(i64::MAX).order(&Key::unsigned(1 << 63)), Ordering::Less);
        assert_eq!(Key::real(1.5).order(&Key::I(1)), Ordering::Greater);
    }
}
