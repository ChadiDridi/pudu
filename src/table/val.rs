//! What is in the cells of a table, and the types of its columns.

use std::cmp::Ordering;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::dates::{self, Zone};
use crate::query::{ip_num, ip_text};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Ty {
    Null,
    Bool,
    Int,
    Long,
    Unsigned,
    Double,
    Keyword,
    Text,
    Date,
    Ip,
    Version,
    Point,
    /// Only what a request gives, never a field.
    Shape,
    Period,
    Duration,
    Source,
    Unsupported,
}

impl Ty {
    pub fn is_whole(self) -> bool {
        matches!(self, Ty::Int | Ty::Long | Ty::Unsigned | Ty::Null)
    }

    pub fn is_number(self) -> bool {
        self.is_whole() || self == Ty::Double
    }

    pub fn is_text(self) -> bool {
        matches!(self, Ty::Keyword | Ty::Text | Ty::Null)
    }

    pub fn is_span(self) -> bool {
        matches!(self, Ty::Period | Ty::Duration)
    }

    /// Texts are one type once something is done with them.
    pub fn plain(self) -> Ty {
        if self == Ty::Text {
            Ty::Keyword
        } else {
            self
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Ty::Null => "null",
            Ty::Bool => "boolean",
            Ty::Int => "integer",
            Ty::Long => "long",
            Ty::Unsigned => "unsigned_long",
            Ty::Double => "double",
            Ty::Keyword => "keyword",
            Ty::Text => "text",
            Ty::Date => "date",
            Ty::Ip => "ip",
            Ty::Version => "version",
            Ty::Point => "geo_point",
            Ty::Shape => "geo_shape",
            Ty::Period => "date_period",
            Ty::Duration => "time_duration",
            Ty::Source => "_source",
            Ty::Unsupported => "unsupported",
        }
    }

    /// Of a field in a mapping.
    pub fn of(name: &str) -> Ty {
        match name {
            "boolean" => Ty::Bool,
            "integer" | "short" | "byte" | "token_count" => Ty::Int,
            "long" => Ty::Long,
            "unsigned_long" => Ty::Unsigned,
            "double" | "float" | "half_float" | "scaled_float" => Ty::Double,
            "keyword" | "constant_keyword" | "wildcard" | "_index" | "_id" => Ty::Keyword,
            "text" | "match_only_text" | "search_as_you_type" | "semantic_text" => Ty::Text,
            "date" | "date_nanos" => Ty::Date,
            "ip" => Ty::Ip,
            "version" => Ty::Version,
            "geo_point" => Ty::Point,
            _ => Ty::Unsupported,
        }
    }

    /// By the names that casts use.
    pub fn parse(name: &str) -> Option<Ty> {
        Some(match name {
            "bool" | "boolean" | "bit" => Ty::Bool,
            "int" | "integer" | "short" | "byte" | "smallint" | "tinyint" => Ty::Int,
            "long" | "bigint" => Ty::Long,
            "unsigned_long" => Ty::Unsigned,
            "double" | "float" | "half_float" | "scaled_float" | "real" | "decimal" | "numeric" => Ty::Double,
            "keyword" | "string" | "text" | "varchar" | "char" => Ty::Keyword,
            "date" | "datetime" | "timestamp" => Ty::Date,
            "ip" => Ty::Ip,
            "version" => Ty::Version,
            "geo_point" => Ty::Point,
            "geo_shape" => Ty::Shape,
            "date_period" => Ty::Period,
            "time_duration" => Ty::Duration,
            _ => return None,
        })
    }

    /// What two values have in common, when they are compared or put in one column.
    pub fn with(self, o: Ty) -> Option<Ty> {
        Some(match (self, o) {
            (a, b) if a == b => a,
            (Ty::Null, t) | (t, Ty::Null) => t,
            (Ty::Keyword, Ty::Text) | (Ty::Text, Ty::Keyword) => Ty::Keyword,
            (a, b) if a.is_number() && b.is_number() => match (a, b) {
                (Ty::Double, _) | (_, Ty::Double) => Ty::Double,
                (Ty::Unsigned, _) | (_, Ty::Unsigned) => Ty::Unsigned,
                _ => Ty::Long,
            },
            _ => return None,
        })
    }
}

/// An address, so that the numbers of others stay small.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Ip([u8; 16]);

impl Ip {
    pub fn parse(s: &str) -> Option<Ip> {
        Some(Ip(ip_num(s.trim().parse().ok()?).to_be_bytes()))
    }

    pub fn number(self) -> u128 {
        u128::from_be_bytes(self.0)
    }

    pub fn from(n: u128) -> Ip {
        Ip(n.to_be_bytes())
    }
}

#[derive(Clone, Debug, Default)]
pub enum Val {
    #[default]
    Null,
    Bool(bool),
    /// Whole numbers of all sizes, and dates.
    Int(i64),
    Num(f64),
    Str(Arc<str>),
    Ip(Ip),
    Ver(Arc<str>),
    /// Latitude and longitude.
    Point(f64, f64),
    /// Months and milliseconds.
    Span(i32, i64),
    /// At least two values.
    Many(Arc<[Val]>),
}

impl Val {
    pub fn str(s: impl AsRef<str>) -> Val {
        Val::Str(Arc::from(s.as_ref()))
    }

    /// Several values as one.
    pub fn many(mut l: Vec<Val>) -> Val {
        l.retain(|v| !v.is_null());
        match l.len() {
            0 => Val::Null,
            1 => l.remove(0),
            _ => Val::Many(l.into()),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Val::Null)
    }

    /// All values, however many they are.
    pub fn all(&self) -> &[Val] {
        match self {
            Val::Null => &[],
            Val::Many(l) => l,
            v => std::slice::from_ref(v),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Val::Str(s) | Val::Ver(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Val::Int(i) => Some(*i),
            Val::Num(f) if f.fract() == 0.0 && f.abs() < 9.3e18 => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_num(&self) -> Option<f64> {
        match self {
            Val::Int(i) => Some(*i as f64),
            Val::Num(f) => Some(*f),
            _ => None,
        }
    }

    fn kind(&self) -> u8 {
        match self {
            Val::Null => 0,
            Val::Bool(_) => 1,
            Val::Int(_) | Val::Num(_) => 2,
            Val::Str(_) => 3,
            Val::Ip(_) => 4,
            Val::Ver(_) => 5,
            Val::Point(..) => 6,
            Val::Span(..) => 7,
            Val::Many(_) => 8,
        }
    }

    /// The order of single values of the same type.
    pub fn order(&self, o: &Val) -> Ordering {
        match (self, o) {
            (Val::Bool(a), Val::Bool(b)) => a.cmp(b),
            (Val::Int(a), Val::Int(b)) => a.cmp(b),
            (Val::Str(a), Val::Str(b)) => a.cmp(b),
            (Val::Ip(a), Val::Ip(b)) => a.cmp(b),
            (Val::Ver(a), Val::Ver(b)) => version(a, b),
            (Val::Point(a, b), Val::Point(c, d)) => a.total_cmp(c).then(b.total_cmp(d)),
            (Val::Span(a, b), Val::Span(c, d)) => (a, b).cmp(&(c, d)),
            (Val::Many(a), Val::Many(b)) => {
                let l = a.iter().zip(b.iter()).map(|(a, b)| a.order(b)).find(|c| c.is_ne());
                l.unwrap_or_else(|| a.len().cmp(&b.len()))
            }
            (a, b) => match (a.as_num(), b.as_num()) {
                (Some(x), Some(y)) if x == y => Ordering::Equal,
                (Some(x), Some(y)) => x.total_cmp(&y),
                _ => a.kind().cmp(&b.kind()),
            },
        }
    }

    pub fn json(&self, ty: Ty) -> Value {
        match self {
            Val::Null => Value::Null,
            Val::Bool(b) => json!(b),
            Val::Int(i) if ty == Ty::Date => json!(dates::format_ms(*i)),
            Val::Int(i) => json!(i),
            Val::Num(f) if ty == Ty::Unsigned => json!(*f as u64),
            Val::Num(f) => json!(f),
            Val::Str(s) if ty == Ty::Source => serde_json::from_str(s).unwrap_or_default(),
            Val::Many(l) => l.iter().map(|v| v.json(ty)).collect(),
            v => json!(v.text(ty, Zone::UTC)),
        }
    }

    /// As people read it, and `TO_STRING` returns it.
    pub fn text(&self, ty: Ty, zone: Zone) -> String {
        match self {
            Val::Null => String::new(),
            Val::Bool(b) => b.to_string(),
            Val::Int(i) if ty == Ty::Date => zone.format_ms(*i),
            Val::Int(i) => i.to_string(),
            Val::Num(f) if ty == Ty::Unsigned => (*f as u64).to_string(),
            Val::Num(f) => decimal(*f),
            Val::Str(s) | Val::Ver(s) => s.to_string(),
            Val::Ip(n) => ip_text(n.number()),
            Val::Point(lat, lon) => format!("POINT ({} {})", decimal(*lon), decimal(*lat)),
            Val::Span(m, ms) if ty == Ty::Period => {
                let (y, m, d) = (m / 12, m % 12, ms / 86_400_000);
                let part = |n: i64, u: &str| if n == 0 { String::new() } else { format!("{n}{u}") };
                let s = part(y.into(), "Y") + &part(m.into(), "M") + &part(d, "D");
                format!("P{}", if s.is_empty() { "0D".into() } else { s })
            }
            Val::Span(_, ms) => format!("PT{}S", *ms as f64 / 1000.0),
            Val::Many(l) => {
                format!("[{}]", l.iter().map(|v| v.text(ty, zone)).collect::<Vec<_>>().join(", "))
            }
        }
    }

    /// A span of time as SQL writes it, such as `P1Y2M` or `PT24H`.
    pub fn span(&self) -> String {
        let Val::Span(months, ms) = self else { return String::new() };
        let part = |n: i64, u: &str| if n == 0 { String::new() } else { format!("{n}{u}") };
        if *months != 0 {
            return format!("P{}{}", part((months / 12).into(), "Y"), part((months % 12).into(), "M"));
        }
        let s = part(ms / 3_600_000, "H") + &part(ms / 60_000 % 60, "M");
        match ms % 60_000 {
            0 if s.is_empty() => "PT0S".into(),
            0 => format!("PT{s}"),
            ms => format!("PT{s}{}S", decimal(ms as f64 / 1000.0).trim_end_matches(".0")),
        }
    }

    /// About how much memory it needs.
    pub fn size(&self) -> usize {
        size_of::<Val>()
            + match self {
                Val::Str(s) | Val::Ver(s) => s.len() + 16,
                Val::Many(l) => 16 + l.iter().map(Val::size).sum::<usize>(),
                _ => 0,
            }
    }
}

impl PartialEq for Val {
    fn eq(&self, o: &Val) -> bool {
        self.order(o).is_eq()
    }
}

impl Eq for Val {}

impl Hash for Val {
    fn hash<H: Hasher>(&self, h: &mut H) {
        match self {
            Val::Null => h.write_u8(0),
            Val::Bool(b) => h.write_u8(1 + u8::from(*b)),
            Val::Int(i) => h.write_i64(*i),
            // The same as a whole number, since they are equal then.
            Val::Num(f) if f.fract() == 0.0 && f.abs() < 9e15 => h.write_i64(*f as i64),
            Val::Num(f) => h.write_u64(f.to_bits()),
            Val::Str(s) | Val::Ver(s) => h.write(s.as_bytes()),
            Val::Ip(i) => h.write(&i.0),
            Val::Point(a, b) => {
                h.write_u64(a.to_bits());
                h.write_u64(b.to_bits());
            }
            Val::Span(a, b) => {
                h.write_i32(*a);
                h.write_i64(*b);
            }
            Val::Many(l) => l.iter().for_each(|v| v.hash(h)),
        }
    }
}

/// How values travel between nodes.
#[derive(Serialize, Deserialize)]
enum Plain {
    Null,
    Bool(bool),
    Int(i64),
    Num(f64),
    Str(String),
    Ip(Ip),
    Ver(String),
    Point(f64, f64),
    Span(i32, i64),
    Many(Vec<Val>),
}

impl Serialize for Val {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.clone() {
            Val::Null => Plain::Null,
            Val::Bool(b) => Plain::Bool(b),
            Val::Int(i) => Plain::Int(i),
            Val::Num(f) => Plain::Num(f),
            Val::Str(s) => Plain::Str(s.to_string()),
            Val::Ip(i) => Plain::Ip(i),
            Val::Ver(s) => Plain::Ver(s.to_string()),
            Val::Point(a, b) => Plain::Point(a, b),
            Val::Span(a, b) => Plain::Span(a, b),
            Val::Many(l) => Plain::Many(l.to_vec()),
        }
        .serialize(s)
    }
}

impl<'de> Deserialize<'de> for Val {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Val, D::Error> {
        Ok(match Plain::deserialize(d)? {
            Plain::Null => Val::Null,
            Plain::Bool(b) => Val::Bool(b),
            Plain::Int(i) => Val::Int(i),
            Plain::Num(f) => Val::Num(f),
            Plain::Str(s) => Val::Str(s.into()),
            Plain::Ip(i) => Val::Ip(i),
            Plain::Ver(s) => Val::Ver(s.into()),
            Plain::Point(a, b) => Val::Point(a, b),
            Plain::Span(a, b) => Val::Span(a, b),
            Plain::Many(l) => Val::Many(l.into()),
        })
    }
}

/// A number the way Java writes it: `1.0`, `1.5E-5`.
pub fn decimal(f: f64) -> String {
    let a = f.abs();
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if a == 0.0 || (1e-3..1e7).contains(&a) {
        return format!("{f:?}");
    }
    let s = format!("{f:e}");
    let (m, e) = s.split_once('e').unwrap_or((&s, "0"));
    format!("{m}{}E{e}", if m.contains('.') { "" } else { ".0" })
}

/// `1.2.10` is after `1.2.9`, and `1.0.0-rc1` before `1.0.0`. What is no version comes last.
pub fn version(a: &str, b: &str) -> Ordering {
    type Parts<'a> = (Vec<u64>, Option<&'a str>);
    fn parts(s: &str) -> Option<Parts<'_>> {
        let s = s.split('+').next()?;
        let (main, pre) = match s.split_once('-') {
            Some((m, p)) => (m, Some(p)),
            None => (s, None),
        };
        Some((main.split('.').map(|n| n.parse().ok()).collect::<Option<_>>()?, pre))
    }
    fn pre(a: &str, b: &str) -> Ordering {
        let (mut a, mut b) = (a.split('.'), b.split('.'));
        loop {
            let c = match (a.next(), b.next()) {
                (None, None) => return Ordering::Equal,
                (None, _) => return Ordering::Less,
                (_, None) => return Ordering::Greater,
                (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    (Ok(_), _) => Ordering::Less,
                    (_, Ok(_)) => Ordering::Greater,
                    _ => x.cmp(y),
                },
            };
            if c.is_ne() {
                return c;
            }
        }
    }
    match (parts(a), parts(b)) {
        (Some((x, p)), Some((y, q))) => x.cmp(&y).then_with(|| match (p, q) {
            (None, None) => a.cmp(b),
            (None, _) => Ordering::Greater,
            (_, None) => Ordering::Less,
            (Some(p), Some(q)) => pre(p, q).then_with(|| a.cmp(b)),
        }),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        _ => a.cmp(b),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_java() {
        for (f, s) in [
            (1.0, "1.0"),
            (0.001, "0.001"),
            (1e7, "1.0E7"),
            (1.25e-5, "1.25E-5"),
            (-123456.75, "-123456.75"),
            (0.0, "0.0"),
        ] {
            assert_eq!(decimal(f), s);
        }
        assert_eq!(Val::Point(10.0, 30.5).text(Ty::Point, Zone::UTC), "POINT (30.5 10.0)");
        assert_eq!(size_of::<Val>(), 24);
    }

    #[test]
    fn versions() {
        let l = ["1.0.0-alpha", "1.0.0-alpha.1", "1.0.0-rc1", "1.0.0", "1.2.9", "1.2.10", "2", "bad"];
        for w in l.windows(2) {
            assert!(version(w[0], w[1]).is_lt(), "{w:?}");
        }
    }

    #[test]
    fn equal_is_equal() {
        use std::collections::HashSet;
        let l: HashSet<Val> = [Val::Int(3), Val::Num(3.0), Val::Num(3.5), Val::str("3")].into();
        assert_eq!(l.len(), 3);
        assert_eq!(Val::many(vec![Val::Null, Val::Int(1)]), Val::Int(1));
    }
}
