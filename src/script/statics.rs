//! Functions of classes (`Math.max`, `Time.at`), dates and formats.

use base64::Engine as _;
use chrono::{DateTime, Datelike, Timelike, Utc};

use super::{index_of, Block, Map, Op, Res, Run, Ty, V};
use crate::dates::{self, Zone};

/// Classes a script may name.
const CLASSES: &[&str] = &[
    "Math",
    "Integer",
    "Long",
    "Double",
    "Float",
    "Short",
    "Byte",
    "Boolean",
    "String",
    "Character",
    "Objects",
    "Collections",
    "MovingFunctions",
    "Arrays",
    "List",
    "Map",
    "Set",
    "Optional",
    "Instant",
    "ZonedDateTime",
    "LocalDateTime",
    "ZoneId",
    "ZoneOffset",
    "DateTimeFormatter",
    "ChronoUnit",
    "Duration",
    "System",
    "UUID",
    "Collectors",
    "Time",
    "Date",
    "DateTime",
    "JSON",
    "Base64",
    "URI",
    "CGI",
    "Hash",
    "Array",
    "NilClass",
    "TrueClass",
    "FalseClass",
    "Numeric",
    "Symbol",
    "StandardError",
    "RuntimeError",
    "ArgumentError",
    "TypeError",
    "Exception",
    "Regexp",
    "Random",
    "SecureRandom",
    "Digest::SHA256",
    "LogStash::Event",
    "LogStash::Timestamp",
    "LogStash::Json",
    "Number",
    "Comparator",
    "Kernel",
    "Map.Entry",
    "Iterator",
    "Pattern",
    "Matcher",
    "StringBuilder",
    "ArrayList",
    "HashMap",
    "HashSet",
    "TreeMap",
    "LinkedHashMap",
    "ArrayDeque",
    "LinkedList",
    "Object",
    "Date::ISO8601",
    "BigDecimal",
    "KeyError",
    "NoMethodError",
    "JSON::ParserError",
    "ZeroDivisionError",
    "IndexError",
    "TextStyle",
    "Locale",
    "DayOfWeek",
    "Month",
];

pub fn is_class(n: &str) -> bool {
    CLASSES.contains(&n) || n.ends_with("Exception") || (n.ends_with("Error") && !n.contains('.'))
}

pub fn is_a(v: &V, class: &str) -> bool {
    match class {
        "String" | "Symbol" => matches!(v, V::Str(_)),
        "Integer" | "Long" | "Short" | "Byte" => matches!(v, V::Int(_)),
        "Float" | "Double" => matches!(v, V::Float(_)),
        "Numeric" | "Number" => v.num().is_some(),
        "Hash" | "Map" | "HashMap" => matches!(v, V::Map(_)),
        "Array" | "List" | "ArrayList" => matches!(v, V::List(_)),
        "NilClass" => matches!(v, V::Null),
        "TrueClass" => matches!(v, V::Bool(true)),
        "FalseClass" => matches!(v, V::Bool(false)),
        "Boolean" => matches!(v, V::Bool(_)),
        "Time" | "Date" | "DateTime" | "LogStash::Timestamp" | "ZonedDateTime" | "Instant" => {
            matches!(v, V::Time(..))
        }
        "Regexp" | "Pattern" => matches!(v, V::Regex(_)),
        "Object" => true,
        _ => false,
    }
}

pub fn base64_encode(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn base64_decode(s: &str) -> Res<String> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let b = base64::engine::general_purpose::STANDARD.decode(s).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&b).into_owned())
}

pub fn sha256(s: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(s).iter().map(|b| format!("{b:02x}")).collect()
}

pub fn strftime(ms: i64, z: Zone, f: &str) -> Res<String> {
    use std::fmt::Write;
    let local = dates::to_utc(z.to_local(ms));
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

/// `printf` with the usual conversions.
pub fn format(f: &str, args: &[V]) -> Res<String> {
    let mut out = String::new();
    let mut args = args.iter();
    let mut it = f.chars().peekable();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut flags = String::new();
        while let Some(c) = it.next_if(|c| "-+ 0,#".contains(*c)) {
            flags.push(c);
        }
        let number = |it: &mut std::iter::Peekable<std::str::Chars>| {
            let mut n = String::new();
            while let Some(d) = it.next_if(char::is_ascii_digit) {
                n.push(d);
            }
            n.parse::<usize>().ok().map(|n| n.min(10_000))
        };
        let width = number(&mut it).unwrap_or(0);
        let precision = it.next_if_eq(&'.').and_then(|_| number(&mut it));
        let conv = it.next().ok_or("the format ends in the middle")?;
        if conv == '%' {
            out.push('%');
            continue;
        }
        if conv == 'n' {
            out.push('\n');
            continue;
        }
        let v = args.next().ok_or("too few values for the format")?;
        let n = || match v {
            V::Str(s) => s.trim().parse::<f64>().map_err(|_| format!("{s:?} is not a number")),
            v => v.num().ok_or_else(|| format!("{} is not a number", v.kind())),
        };
        let mut s = match conv {
            'd' | 'i' | 'u' => match v {
                V::Int(i) => i.to_string(),
                _ => (n()?.floor() as i64).to_string(),
            },
            'f' => format!("{:.*}", precision.unwrap_or(6), n()?),
            'e' => format!("{:.*e}", precision.unwrap_or(6), n()?),
            'g' => n()?.to_string(),
            'x' => format!("{:x}", n()? as i64),
            'X' => format!("{:X}", n()? as i64),
            'o' => format!("{:o}", n()? as i64),
            'b' => format!("{:b}", n()? as i64),
            'c' => v.text(),
            's' | 'p' => match precision {
                Some(p) => v.text().chars().take(p).collect(),
                None => v.text(),
            },
            c => return Err(format!("format %{c} is not supported").into()),
        };
        let numeric = !matches!(conv, 's' | 'p' | 'c');
        if numeric && flags.contains(',') {
            let end = s.find('.').unwrap_or(s.len());
            let start = usize::from(s.starts_with('-'));
            let mut i = end;
            while i > start + 3 {
                i -= 3;
                s.insert(i, ',');
            }
        }
        if numeric && flags.contains('+') && !s.starts_with('-') {
            s.insert(0, '+');
        }
        let pad = width.saturating_sub(s.chars().count());
        if flags.contains('-') {
            out.push_str(&s);
            out.extend(std::iter::repeat_n(' ', pad));
        } else if numeric && flags.contains('0') {
            let sign = usize::from(s.starts_with(['-', '+']));
            out.push_str(&s[..sign]);
            out.extend(std::iter::repeat_n('0', pad));
            out.push_str(&s[sign..]);
        } else {
            out.extend(std::iter::repeat_n(' ', pad));
            out.push_str(&s);
        }
    }
    Ok(out)
}

const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The values of `DayOfWeek` and `Month`, which are `V::Obj` with a number from 1.
fn enum_values(kind: &str) -> Option<&'static [&'static str]> {
    match kind {
        "DayOfWeek" => Some(&DAYS),
        "Month" => Some(&MONTHS),
        _ => None,
    }
}

pub(super) fn enum_name(kind: &str, n: u32) -> Option<String> {
    Some(enum_values(kind)?[n as usize - 1].to_uppercase())
}

pub(super) fn enum_method(kind: &'static str, n: u32, name: &str, args: &[V]) -> Res<Option<V>> {
    let Some(all) = enum_values(kind) else { return Ok(None) };
    let full = all[n as usize - 1];
    let step = |d: i64| V::Obj(kind, (i64::from(n) - 1 + d).rem_euclid(all.len() as i64) as u32 + 1);
    Ok(Some(match (name, args) {
        ("getValue" | "value", []) => V::Int(n.into()),
        ("ordinal", []) => V::Int(i64::from(n) - 1),
        ("name" | "toString", []) => full.to_uppercase().into(),
        ("getDisplayName", [V::Str(style), ..]) => match style.trim_end_matches("_STANDALONE") {
            "FULL" => full.into(),
            "SHORT" => full[..3].into(),
            _ => full[..1].into(),
        },
        ("plus", [V::Int(d)]) => step(d % 84),
        ("minus", [V::Int(d)]) => step(-(d % 84)),
        ("equals", [o]) => V::Bool(matches!(o, V::Obj(k, m) if *k == kind && *m == n)),
        ("compareTo", [V::Obj(k, m)]) if *k == kind => V::Int(i64::from(n) - i64::from(*m)),
        _ => return Err(format!("{kind}.{name} is not supported").into()),
    }))
}

fn unit(name: &str) -> Option<i64> {
    Some(match name.to_ascii_lowercase().trim_end_matches('s') {
        "milli" => 1,
        "second" => 1000,
        "minute" => 60_000,
        "hour" => 3_600_000,
        "halfday" => 43_200_000,
        "day" => 86_400_000,
        "week" => 604_800_000,
        _ => return None,
    })
}

fn months(t: DateTime<Utc>, n: i64) -> Option<DateTime<Utc>> {
    let m = chrono::Months::new(n.unsigned_abs().min(120_000) as u32);
    if n < 0 {
        t.checked_sub_months(m)
    } else {
        t.checked_add_months(m)
    }
}

pub(super) fn time_method(ms: i64, z: Zone, name: &str, args: &[V], ruby: bool) -> Res<Option<V>> {
    let t = dates::to_utc(z.to_local(ms));
    let i = |n: i64| Ok(Some(V::Int(n)));
    let num = |v: Option<&V>| match v {
        Some(V::Int(i)) => Ok(*i),
        Some(V::Float(f)) => Ok(*f as i64),
        _ => Err("expected a number".to_string()),
    };
    match (name, args) {
        ("toEpochMilli" | "getMillis" | "millis" | "toMillis" | "getTime", []) => i(ms),
        ("to_i" | "toEpochSecond" | "getEpochSecond", []) => i(ms.div_euclid(1000)),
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
        ("getSecond" | "getSecondOfMinute" | "second" | "secondOfMinute" | "sec", []) => i(t.second().into()),
        ("getMillisOfSecond" | "millisOfSecond", []) => i(ms.rem_euclid(1000)),
        ("getNano" | "nano" | "nsec", []) => i(ms.rem_euclid(1000) * 1_000_000),
        ("usec", []) => i(ms.rem_euclid(1000) * 1000),
        ("getDayOfWeek" | "dayOfWeek" | "getDayOfWeekEnum" | "dayOfWeekEnum", []) => {
            Ok(Some(V::Obj("DayOfWeek", t.weekday().number_from_monday())))
        }
        ("getMonth", []) => Ok(Some(V::Obj("Month", t.month()))),
        ("wday", []) => i(t.weekday().num_days_from_sunday().into()),
        ("getDayOfYear" | "dayOfYear" | "yday", []) => i(t.ordinal().into()),
        ("getHours" | "getMinutes" | "getSeconds", []) => Err("this method of dates is not supported".into()),
        (
            "toInstant" | "toLocalDateTime" | "toLocalDate" | "time" | "to_time" | "to_datetime" | "to_date"
            | "utc" | "gmtime" | "getutc",
            _,
        ) => Ok(Some(V::Time(ms, if name.starts_with(['u', 'g']) { Zone::UTC } else { z }))),
        ("localtime" | "getlocal" | "atZone" | "withZoneSameInstant" | "atOffset", l) => {
            let z = match l.first() {
                Some(V::Str(s)) => Zone::parse(s).ok_or_else(|| format!("unknown zone {s}"))?,
                Some(V::Time(_, z)) => *z,
                _ => Zone::UTC,
            };
            Ok(Some(V::Time(ms, z)))
        }
        ("strftime", [V::Str(f)]) => Ok(Some(strftime(ms, z, f)?.into())),
        ("iso8601" | "xmlschema", _) => {
            let digits = args.first().map_or(Ok(0), |v| num(Some(v)))?;
            let f = if digits > 0 { "%Y-%m-%dT%H:%M:%S.%L" } else { "%Y-%m-%dT%H:%M:%S" };
            Ok(Some((strftime(ms, z, f)? + &z.suffix(ms)).into()))
        }
        ("format", [f]) => match f {
            V::Str(f) => Ok(Some(strftime(ms, z, f)?.into())),
            _ => Ok(Some(z.format_ms(ms).into())),
        },
        ("isBefore", [V::Time(o, _)]) => Ok(Some(V::Bool(ms < *o))),
        ("isAfter", [V::Time(o, _)]) => Ok(Some(V::Bool(ms > *o))),
        ("isEqual", [V::Time(o, _)]) => Ok(Some(V::Bool(ms == *o))),
        ("truncatedTo", [V::Str(u)]) => {
            let u = unit(u).ok_or("unknown unit")?;
            let local = z.to_local(ms);
            Ok(Some(V::Time(z.from_local(local - local.rem_euclid(u)), z)))
        }
        ("plus" | "minus", [n, V::Str(u)]) => {
            let n = num(Some(n))? * unit(u).ok_or("unknown unit")?;
            Ok(Some(V::Time(if name == "plus" { ms + n } else { ms - n }, z)))
        }
        (n, [v]) if n.starts_with("plus") || n.starts_with("minus") => {
            let (u, sign) = n.strip_prefix("plus").map_or_else(|| (&n[5..], -1), |u| (u, 1));
            let k = num(Some(v))?.saturating_mul(sign);
            Ok(match (u, unit(u)) {
                (_, Some(u)) if u >= 86_400_000 => {
                    // Days are calendar days, whatever the clocks do.
                    Some(V::Time(z.from_local(z.to_local(ms) + k.saturating_mul(u)), z))
                }
                (_, Some(u)) => Some(V::Time(ms.saturating_add(k.saturating_mul(u)), z)),
                ("Months" | "Years", _) => {
                    let k = if u == "Years" { k.saturating_mul(12) } else { k };
                    let t = months(t, k).ok_or("date out of range")?;
                    Some(V::Time(z.from_local(t.timestamp_millis()), z))
                }
                _ => None,
            })
        }
        _ => {
            let _ = ruby;
            Ok(None)
        }
    }
}

impl Run<'_> {
    pub(super) fn class_method(&mut self, c: &str, name: &str, args: Vec<V>, b: Option<&Block>) -> Res {
        let ruby = self.ruby();
        let unknown = || -> super::Stop { format!("{c}.{name} is not supported").into() };
        let f = |i: usize| -> Res<f64> {
            args.get(i).and_then(V::num).ok_or_else(|| format!("{c}.{name} needs a number").into())
        };
        let text = |i: usize| -> Res<String> {
            match args.get(i) {
                Some(V::Str(s)) => Ok(s.to_string()),
                Some(V::Null) | None => Err(format!("{c}.{name} needs text").into()),
                Some(v) => Ok(v.text()),
            }
        };
        let time = |s: &str, z: Zone| -> Res {
            dates::parse_date_in(s, z)
                .map(|ms| V::Time(ms, z))
                .ok_or_else(|| format!("cannot parse date {s:?}").into())
        };
        Ok(match (c, name) {
            ("Math", _) => match name {
                "PI" => V::Float(std::f64::consts::PI),
                "E" => V::Float(std::f64::consts::E),
                "abs" => return self.method(args.first().cloned().unwrap_or(V::Null), "abs", vec![], None),
                "max" | "min" => {
                    let (a, z) = (f(0)?, f(1)?);
                    let first = if name == "max" { a >= z } else { a <= z };
                    let v = args[usize::from(!first)].clone();
                    // One of them being a decimal makes the result one.
                    match v {
                        V::Int(i) if args.iter().any(|a| matches!(a, V::Float(_))) => V::Float(i as f64),
                        v => v,
                    }
                }
                "round" => V::Int((f(0)? + 0.5).floor() as i64),
                "floorDiv" => V::Int((f(0)? as i64).div_euclid((f(1)? as i64).max(1))),
                "floorMod" => {
                    let m = f(1)? as i64;
                    if m == 0 {
                        return Err("/ by zero".into());
                    }
                    let r = (f(0)? as i64).wrapping_rem(m);
                    V::Int(if r != 0 && (r < 0) != (m < 0) { r + m } else { r })
                }
                "random" => V::Float(random() as f64 / u64::MAX as f64),
                _ => V::Float(match name {
                    "sqrt" => f(0)?.sqrt(),
                    "cbrt" => f(0)?.cbrt(),
                    "pow" => f(0)?.powf(f(1)?),
                    "exp" => f(0)?.exp(),
                    "log" if args.len() == 2 => f(0)?.log(f(1)?),
                    "log" => f(0)?.ln(),
                    "log10" => f(0)?.log10(),
                    "log2" => f(0)?.log2(),
                    "log1p" => f(0)?.ln_1p(),
                    "floor" => f(0)?.floor(),
                    "ceil" => f(0)?.ceil(),
                    "rint" => f(0)?.round_ties_even(),
                    "signum" => {
                        if f(0)? == 0.0 {
                            0.0
                        } else {
                            f(0)?.signum()
                        }
                    }
                    "sin" => f(0)?.sin(),
                    "cos" => f(0)?.cos(),
                    "tan" => f(0)?.tan(),
                    "asin" => f(0)?.asin(),
                    "acos" => f(0)?.acos(),
                    "atan" => f(0)?.atan(),
                    "atan2" => f(0)?.atan2(f(1)?),
                    "sinh" => f(0)?.sinh(),
                    "cosh" => f(0)?.cosh(),
                    "tanh" => f(0)?.tanh(),
                    "hypot" => f(0)?.hypot(f(1)?),
                    "toRadians" => f(0)?.to_radians(),
                    "toDegrees" => f(0)?.to_degrees(),
                    _ => return Err(unknown()),
                }),
            },
            ("Integer" | "Long" | "Short" | "Byte", _) => match name {
                "parseInt" | "parseLong" | "valueOf" | "()" => match args.first() {
                    Some(V::Str(s)) => {
                        let radix = args.get(1).and_then(V::num).unwrap_or(10.0) as u32;
                        let t = s.replace(if ruby { "_" } else { "\0" }, "");
                        let v = i64::from_str_radix(t.trim(), radix.clamp(2, 36));
                        V::Int(v.map_err(|_| format!("For input string: {s:?}"))?)
                    }
                    Some(v @ (V::Int(_) | V::Float(_))) => self.cast(Ty::Long, v.clone())?,
                    Some(v) => return Err(format!("cannot make a number of {}", v.kind()).into()),
                    None => return Err(unknown()),
                },
                "MAX_VALUE" => V::Int(if c == "Integer" { i32::MAX.into() } else { i64::MAX }),
                "MIN_VALUE" => V::Int(if c == "Integer" { i32::MIN.into() } else { i64::MIN }),
                "toString" => V::from(args.first().map_or(String::new(), V::text)),
                "toHexString" => format!("{:x}", f(0)? as i64).into(),
                "toBinaryString" => format!("{:b}", f(0)? as i64).into(),
                "compare" => self.bin(Op::Cmp, args[0].clone(), args.get(1).cloned().unwrap_or(V::Null))?,
                "signum" => V::Int((f(0)? as i64).signum()),
                "sum" => self.bin(Op::Add, args[0].clone(), args.get(1).cloned().unwrap_or(V::Null))?,
                "max" | "min" | "abs" => return self.class_method("Math", name, args, None),
                _ => return Err(unknown()),
            },
            ("Double" | "Float" | "BigDecimal", _) => match name {
                "parseDouble" | "parseFloat" | "valueOf" | "()" => match args.first() {
                    Some(V::Str(s)) => {
                        V::Float(s.trim().parse().map_err(|_| format!("For input string: {s:?}"))?)
                    }
                    _ => V::Float(f(0)?),
                },
                "MAX_VALUE" => V::Float(f64::MAX),
                "MIN_VALUE" => V::Float(5e-324),
                "NaN" => V::Float(f64::NAN),
                "POSITIVE_INFINITY" | "INFINITY" => V::Float(f64::INFINITY),
                "NEGATIVE_INFINITY" => V::Float(f64::NEG_INFINITY),
                "isNaN" => V::Bool(f(0)?.is_nan()),
                "isInfinite" => V::Bool(f(0)?.is_infinite()),
                "isFinite" => V::Bool(f(0)?.is_finite()),
                "toString" => args[0].text().into(),
                "compare" => self.bin(Op::Cmp, args[0].clone(), args.get(1).cloned().unwrap_or(V::Null))?,
                "sum" => V::Float(f(0)? + f(1)?),
                "max" | "min" | "abs" => return self.class_method("Math", name, args, None),
                _ => return Err(unknown()),
            },
            ("MovingFunctions", _) => {
                let l = args.first().map(|l| self.items(l)).transpose()?.unwrap_or_default();
                let l: Vec<f64> = l.iter().filter_map(V::num).collect();
                let more: Vec<f64> = args.iter().skip(1).filter_map(V::num).collect();
                V::Float(moving(name, &l, &more, matches!(args.last(), Some(V::Bool(true))))?)
            }
            ("Boolean", "parseBoolean" | "valueOf") => V::Bool(text(0)?.eq_ignore_ascii_case("true")),
            ("Boolean", "TRUE" | "FALSE") => V::Bool(name == "TRUE"),
            ("String" | "Kernel", "valueOf" | "copyValueOf" | "()") => match args.first() {
                Some(v) if ruby => return self.method(v.clone(), "to_s", vec![], None),
                Some(v) => v.text().into(),
                None => "".into(),
            },
            ("String", "join") => {
                let items = match args.get(1) {
                    Some(l @ V::List(_)) => self.items(l)?,
                    _ => args[1.min(args.len())..].to_vec(),
                };
                self.str(items.iter().map(V::text).collect::<Vec<_>>().join(&text(0)?))?
            }
            ("String" | "Kernel", "format" | "sprintf") => {
                // Java takes them as one array too.
                let rest = match &args[1.min(args.len())..] {
                    [V::List(l)] if !ruby => l.borrow().clone(),
                    l => l.to_vec(),
                };
                let s = format(&text(0)?, &rest)?;
                self.str(s)?
            }
            ("Character", _) => {
                let s = text(0)?;
                let ch = s.chars().next().unwrap_or('\0');
                match name {
                    "isDigit" => V::Bool(ch.is_numeric()),
                    "isLetter" | "isAlphabetic" => V::Bool(ch.is_alphabetic()),
                    "isLetterOrDigit" => V::Bool(ch.is_alphanumeric()),
                    "isWhitespace" => V::Bool(ch.is_whitespace()),
                    "isUpperCase" => V::Bool(ch.is_uppercase()),
                    "isLowerCase" => V::Bool(ch.is_lowercase()),
                    "toString" => s.into(),
                    "getNumericValue" => V::Int(ch.to_digit(36).map_or(-1, i64::from)),
                    _ => return Err(unknown()),
                }
            }
            ("Objects", _) => match (name, &args[..]) {
                ("equals", [a, b]) => V::Bool(a.same(b)),
                ("isNull", [a]) => V::Bool(matches!(a, V::Null)),
                ("nonNull", [a]) => V::Bool(!matches!(a, V::Null)),
                ("toString", [a]) => a.text().into(),
                ("toString", [V::Null, d]) => d.clone(),
                ("requireNonNullElse", [a, b]) => if matches!(a, V::Null) { b } else { a }.clone(),
                ("requireNonNull", [a, ..]) if !matches!(a, V::Null) => a.clone(),
                _ => return Err(unknown()),
            },
            ("Collections", _) => match (name, &args[..]) {
                ("sort" | "reverse", [l @ V::List(v)]) => {
                    let new =
                        self.method(l.clone(), if name == "sort" { "sorted" } else { name }, vec![], b)?;
                    let new = self.items(&new)?;
                    *v.borrow_mut() = new;
                    V::Null
                }
                ("max" | "min", [l]) => return self.method(l.clone(), name, vec![], b),
                ("emptyList" | "emptySet", []) => V::list(vec![]),
                ("emptyMap", []) => V::map(Map::new()),
                ("singletonList" | "singleton", [v]) => V::list(vec![v.clone()]),
                ("unmodifiableList" | "unmodifiableMap" | "unmodifiableSet", [v]) => v.clone(),
                _ => return Err(unknown()),
            },
            ("Arrays", "asList" | "stream") => match &args[..] {
                [l @ V::List(_)] => l.clone(),
                _ => self.list(args)?,
            },
            ("Arrays", "sort") => return self.class_method("Collections", "sort", args, b),
            ("List" | "Set", "of" | "copyOf") => self.list(args)?,
            ("Map", "of") => V::map(
                args.chunks(2).map(|c| (super::key(&c[0]), c.get(1).cloned().unwrap_or(V::Null))).collect(),
            ),
            ("Array", "()") => match args.first() {
                Some(l @ V::List(_)) => l.clone(),
                None | Some(V::Null) => V::list(vec![]),
                Some(v) => V::list(vec![v.clone()]),
            },
            ("Optional", "ofNullable" | "of") => args.first().cloned().unwrap_or(V::Null),
            ("Optional", "empty") => V::Null,
            ("ArrayList" | "HashSet" | "ArrayDeque" | "LinkedList" | "Array" | "Set", "new") => {
                match args.first() {
                    Some(l @ (V::List(_) | V::Field(..))) => {
                        let l = self.items(l)?;
                        self.list(l)?
                    }
                    Some(V::Int(n)) if c == "Array" => {
                        let n = index_of(*n, 1 << 20).ok_or("array too large")?;
                        self.list(vec![args.get(1).cloned().unwrap_or(V::Null); n])?
                    }
                    _ => V::list(vec![]),
                }
            }
            ("HashMap" | "TreeMap" | "LinkedHashMap" | "Hash", "new") => match args.first() {
                Some(m @ V::Map(_)) => return self.method(m.clone(), "clone", vec![], None),
                Some(V::Null) | None => V::map(Map::new()),
                Some(V::Int(_)) if !ruby => V::map(Map::new()),
                Some(_) => return Err("Hash.new with a default value is not supported".into()),
            },
            ("StringBuilder", "new") => V::Buf(std::rc::Rc::new(std::cell::RefCell::new(
                args.first().map_or(String::new(), |v| match v {
                    V::Int(_) => String::new(),
                    v => v.text(),
                }),
            ))),
            ("String", "new") => args.first().map_or(String::new(), V::text).into(),
            ("Object", "new") => V::map(Map::new()),
            (e, "new") if e.ends_with("Error") || e.ends_with("Exception") => {
                let m = args.first().map_or_else(|| e.to_string(), V::text);
                V::map([("message".to_string(), V::from(m))].into_iter().collect())
            }
            ("Regexp", "new") => match args.first() {
                Some(r @ V::Regex(_)) => r.clone(),
                _ => V::Regex(super::pattern(&text(0)?, "")?),
            },
            ("Regexp", "escape" | "quote") => regex::escape(&text(0)?).into(),
            ("Regexp", "last_match") => {
                let i = args.first().and_then(V::num).unwrap_or(0.0) as usize;
                self.groups.get(i).cloned().flatten().map_or(V::Null, V::from)
            }
            ("Instant", "ofEpochMilli") => V::Time(f(0)? as i64, Zone::UTC),
            ("Instant", "ofEpochSecond") => V::Time((f(0)? * 1000.0) as i64, Zone::UTC),
            ("Instant" | "ZonedDateTime" | "LocalDateTime", "parse") => time(&text(0)?, Zone::UTC)?,
            ("Instant" | "ZonedDateTime" | "Time" | "DateTime" | "LogStash::Timestamp", "now") => {
                V::Time(dates::now_ms(), Zone::UTC)
            }
            ("ZonedDateTime" | "LocalDateTime", "ofInstant") => {
                return self.method(args[0].clone(), "atZone", args[1..].to_vec(), None)
            }
            ("ZonedDateTime" | "LocalDateTime", "of")
            | ("Time", "new" | "utc" | "gm" | "mktime" | "local") => {
                if args.is_empty() {
                    return Ok(V::Time(dates::now_ms(), Zone::UTC));
                }
                let n = |i: usize, d: f64| args.get(i).and_then(V::num).unwrap_or(d) as u32;
                let d = chrono::NaiveDate::from_ymd_opt(f(0)? as i32, n(1, 1.0), n(2, 1.0));
                let d = d.and_then(|d| d.and_hms_opt(n(3, 0.0), n(4, 0.0), n(5, 0.0))).ok_or("not a date")?;
                let z = args.last().and_then(|v| if let V::Str(s) = v { Zone::parse(s) } else { None });
                let z = z.unwrap_or_default();
                V::Time(z.from_local(d.and_utc().timestamp_millis()), z)
            }
            ("ZoneId" | "ZoneOffset", "of" | "ofHours") => match args.first() {
                Some(V::Int(h)) => V::from(format!("{:+03}:00", h)),
                _ => {
                    let s = text(0)?;
                    Zone::parse(&s).ok_or_else(|| format!("unknown zone {s}"))?;
                    s.into()
                }
            },
            ("ZoneOffset", "UTC") => "Z".into(),
            ("DateTimeFormatter", "ofPattern") => dates::joda_to_chrono(&text(0)?).into(),
            ("DateTimeFormatter", n) if n.starts_with("ISO_") => match n {
                "ISO_LOCAL_DATE" | "ISO_DATE" => "%Y-%m-%d".into(),
                "ISO_LOCAL_TIME" => "%H:%M:%S.%L".into(),
                "ISO_LOCAL_DATE_TIME" => "%Y-%m-%dT%H:%M:%S.%L".into(),
                _ => V::Null,
            },
            ("ChronoUnit", _) => {
                let Some((u, n)) = name.split_once('.') else { return Ok(name.into()) };
                match (unit(u), n, &args[..]) {
                    (Some(u), "between", [V::Time(a, _), V::Time(z, _)]) => V::Int((z - a) / u),
                    _ => return Err(unknown()),
                }
            }
            ("Duration", "between") => match &args[..] {
                // Milliseconds; `toMinutes()` and the like are not there.
                [V::Time(a, _), V::Time(z, _)] => V::Time(z - a, Zone::UTC),
                _ => return Err(unknown()),
            },
            ("System", "currentTimeMillis") => V::Int(dates::now_ms()),
            ("System", "nanoTime") => V::Int(dates::now_ms() * 1_000_000),
            ("UUID", "randomUUID") | ("SecureRandom", "uuid") => {
                let (a, z) = (random(), random());
                format!(
                    "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
                    a >> 32,
                    a >> 16 & 0xffff,
                    a & 0xfff,
                    (z >> 48 & 0x3fff) | 0x8000,
                    z & 0xffff_ffff_ffff
                )
                .into()
            }
            ("SecureRandom", "hex") => format!("{:016x}{:016x}", random(), random()).into(),
            ("Random" | "Kernel", "rand") => match args.first() {
                Some(V::Int(n)) if *n > 0 => V::Int((random() % *n as u64) as i64),
                _ => V::Float(random() as f64 / u64::MAX as f64),
            },
            ("Collectors", "toList" | "toSet") => V::Null,
            ("Collectors", "joining") => {
                let sep = args.first().cloned().unwrap_or_else(|| "".into());
                V::map([("joining".to_string(), sep)].into_iter().collect())
            }
            ("Time" | "LogStash::Timestamp", "at") => match args.first() {
                Some(t @ V::Time(..)) => t.clone(),
                _ => {
                    let extra = args.get(1).and_then(V::num).unwrap_or(0.0) / 1000.0;
                    V::Time((f(0)? * 1000.0 + extra).round() as i64, Zone::UTC)
                }
            },
            ("LogStash::Timestamp", "new" | "coerce" | "parse_iso8601") => match args.first() {
                None => V::Time(dates::now_ms(), Zone::UTC),
                Some(t @ V::Time(..)) => t.clone(),
                Some(_) => time(&text(0)?, Zone::UTC)?,
            },
            ("Date", "new") => match args.first() {
                None => V::Time(dates::now_ms(), Zone::UTC),
                Some(V::Int(ms)) => V::Time(*ms, Zone::UTC),
                _ => return Err(unknown()),
            },
            ("Time" | "Date" | "DateTime", "parse" | "iso8601") => {
                let s = text(0)?;
                // Keeps the offset that was written.
                let z = dates::offset_of(&s).unwrap_or_default();
                time(&s, z)?
            }
            ("Time" | "Date" | "DateTime", "strptime") => {
                let (s, f) = (text(0)?, text(1)?);
                let ms = match f.as_str() {
                    "%s" => s.parse::<f64>().ok().map(|v| (v * 1000.0) as i64),
                    f => dates::parse_with(&s, f, Zone::UTC),
                };
                V::Time(ms.ok_or_else(|| format!("cannot parse date {s:?} as {f:?}"))?, Zone::UTC)
            }
            ("JSON" | "LogStash::Json", "parse" | "load") => {
                let s = text(0)?;
                self.grow(s.len() * 4)?;
                let v: serde_json::Value =
                    serde_json::from_str(&s).map_err(|e| format!("invalid JSON: {e}"))?;
                V::from(&v)
            }
            ("JSON" | "LogStash::Json", "generate" | "dump" | "pretty_generate") => {
                let v = args.first().map_or(serde_json::Value::Null, V::json);
                let s = if name == "pretty_generate" {
                    serde_json::to_string_pretty(&v)
                } else {
                    serde_json::to_string(&v)
                };
                self.str(s.map_err(|e| e.to_string())?)?
            }
            ("Base64", "encode64" | "strict_encode64" | "urlsafe_encode64") => {
                let s = base64_encode(text(0)?.as_bytes());
                match name {
                    "encode64" => s + "\n",
                    "urlsafe_encode64" => s.replace('+', "-").replace('/', "_"),
                    _ => s,
                }
                .into()
            }
            ("Base64", "decode64" | "strict_decode64" | "urlsafe_decode64") => {
                base64_decode(&text(0)?.replace('-', "+").replace('_', "/"))?.into()
            }
            ("URI" | "CGI", "decode_www_form_component" | "unescape" | "decode") => {
                let s = text(0)?;
                crate::filters::url_decode(&s, true).ok_or("invalid percent-encoding")?.into()
            }
            ("URI" | "CGI", "encode_www_form_component" | "escape") => {
                crate::outputs::url_encode(&text(0)?).replace("%20", "+").into()
            }
            ("Digest::SHA256", "hexdigest") => sha256(&text(0)?).into(),
            ("LogStash::Event", "new") => {
                let v = args.first().cloned().unwrap_or(V::Null);
                self.host.call("", 0, "new_event", &[v])?
            }
            ("TextStyle", _) => name.into(),
            ("DayOfWeek" | "Month", _) => {
                let kind = if c == "Month" { "Month" } else { "DayOfWeek" };
                let all = enum_values(kind).unwrap_or_default();
                let at = match args.first() {
                    Some(V::Int(n)) if name == "of" => {
                        usize::try_from(*n - 1).ok().filter(|n| *n < all.len())
                    }
                    Some(V::Str(s)) if name == "valueOf" => all.iter().position(|v| v.to_uppercase() == **s),
                    _ => all.iter().position(|v| v.to_uppercase() == name),
                };
                V::Obj(kind, at.ok_or_else(unknown)? as u32 + 1)
            }
            ("Comparator" | "Locale", _) => V::Null,
            // As in `(value.class == String)` and `String === x`.
            (_, "class" | "name" | "to_s") => c.into(),
            _ => return Err(unknown()),
        })
    }
}

fn random() -> u64 {
    crate::entry::random()
}

/// What `moving_fn` can do with a window of numbers.
fn moving(name: &str, l: &[f64], args: &[f64], multiply: bool) -> Res<f64> {
    let arg = |i: usize| args.get(i).copied().ok_or_else(|| format!("{name} needs more arguments"));
    // Not `sum`, which is -0.0 for an empty window.
    let (n, sum) = (l.len() as f64, l.iter().fold(0.0, |a, b| a + b));
    Ok(match name {
        _ if l.is_empty() && name != "sum" => f64::NAN,
        "max" => l.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "min" => l.iter().copied().fold(f64::INFINITY, f64::min),
        "sum" => sum,
        "unweightedAvg" => sum / n,
        "stdDev" => {
            let avg = arg(0)?;
            (l.iter().map(|v| (v - avg).powi(2)).sum::<f64>() / n).sqrt()
        }
        "linearWeightedAvg" => {
            let all: f64 = l.iter().zip(1..).map(|(v, i)| v * f64::from(i)).sum();
            all / (n * (n + 1.0) / 2.0)
        }
        "ewma" => {
            let a = arg(0)?;
            l[1..].iter().fold(l[0], |s, v| v * a + s * (1.0 - a))
        }
        "holt" => {
            let (a, b) = (arg(0)?, arg(1)?);
            let step = |(s, t): (f64, f64), v: &f64| {
                let new = a * v + (1.0 - a) * (s + t);
                (new, b * (new - s) + (1.0 - b) * t)
            };
            l[1..].iter().fold((l[0], 0.0), step).0
        }
        "holtWinters" => {
            let (a, b, g, p) = (arg(0)?, arg(1)?, arg(2)?, arg(3)? as usize);
            if p == 0 || l.len() < p * 2 {
                return Err(format!("Holt-Winters aggregation requires at least (2 * period == 2 * {p} == {}) data-points to function.  Only [{}] were provided.", 2 * p, l.len()).into());
            }
            // Dividing by a season must not be dividing by zero.
            let l: Vec<f64> = l.iter().map(|v| if multiply { v + 1e-10 } else { *v }).collect();
            let period = p as f64;
            let mut s = l[..p].iter().sum::<f64>() / period;
            // The trend from season to season, which Elasticsearch works out and then leaves out.
            let mut t = 0.0;
            let mut season: Vec<f64> = l[..p].iter().map(|v| if s == 0.0 { 0.0 } else { v / s }).collect();
            for i in p..l.len() {
                let old = season[i - p];
                let v = if multiply { l[i] / old } else { l[i] - old };
                let new = a * v + (1.0 - a) * (s + t);
                let trend = b * (new - s) + (1.0 - b) * t;
                let own = if multiply { l[i] / (s + t) } else { l[i] - (s - t) };
                season.push(g * own + (1.0 - g) * old);
                (s, t) = (new, trend);
            }
            let next = season[l.len() - p];
            if multiply {
                (s + t) * next
            } else {
                s + t + next
            }
        }
        _ => return Err(format!("MovingFunctions.{name} is not supported").into()),
    })
}
