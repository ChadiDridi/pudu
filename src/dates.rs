//! Date parsing and Elasticsearch-style date math. Timestamps are epoch milliseconds (UTC).

use chrono::format::{Parsed, StrftimeItems};
use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, NaiveDateTime, TimeZone, Utc};

pub fn now_ms() -> i64 {
    crate::entry::now().unwrap_or_else(|| Utc::now().timestamp_millis())
}

/// A time zone: a fixed offset, or a named one with its daylight saving rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zone {
    /// Milliseconds east of UTC.
    Fixed(i64),
    Named(chrono_tz::Tz),
}

impl Default for Zone {
    fn default() -> Self {
        Zone::UTC
    }
}

impl Zone {
    pub const UTC: Zone = Zone::Fixed(0);

    /// `+01:00`, `Z` or `Europe/Paris`.
    pub fn parse(s: &str) -> Option<Zone> {
        parse_offset(s).map(Zone::Fixed).or_else(|| s.parse().ok().map(Zone::Named))
    }

    /// Milliseconds to add to a UTC time to get the local one.
    pub fn offset(&self, utc: i64) -> i64 {
        match self {
            Zone::Fixed(o) => *o,
            Zone::Named(z) => {
                use chrono::Offset;
                i64::from(z.offset_from_utc_datetime(&to_utc(utc).naive_utc()).fix().local_minus_utc()) * 1000
            }
        }
    }

    pub fn to_local(&self, utc: i64) -> i64 {
        utc.saturating_add(self.offset(utc))
    }

    /// The UTC time of a local one. Of two that fit, when clocks go back, the first; in the
    /// gap when they go forward, the moment they do.
    pub fn from_local(&self, local: i64) -> i64 {
        let Zone::Named(z) = self else {
            return local.saturating_sub(self.offset(0));
        };
        match z.offset_from_local_datetime(&to_utc(local).naive_utc()) {
            chrono::LocalResult::Single(o) | chrono::LocalResult::Ambiguous(o, _) => {
                use chrono::Offset;
                local - i64::from(o.fix().local_minus_utc()) * 1000
            }
            chrono::LocalResult::None => {
                // The clocks changed within the last three hours: find the minute.
                let (mut lo, mut hi) = (local - 27 * 3_600_000, local + 27 * 3_600_000);
                let before = self.offset(lo);
                while hi - lo > 1 {
                    let mid = lo + (hi - lo) / 2;
                    if self.offset(mid) == before {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                hi
            }
        }
    }

    /// `+01:00`, or `Z` for UTC itself.
    pub fn suffix(&self, utc: i64) -> String {
        let m = self.offset(utc) / 60_000;
        if *self == Zone::UTC {
            return "Z".into();
        }
        format!("{}{:02}:{:02}", if m < 0 { '-' } else { '+' }, m.abs() / 60, m.abs() % 60)
    }

    pub fn format_ms(&self, utc: i64) -> String {
        let s = format_ms(self.to_local(utc));
        format!("{}{}", s.trim_end_matches('Z'), self.suffix(utc))
    }
}

pub fn to_utc(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

pub fn format_ms(ms: i64) -> String {
    to_utc(ms).format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Parses ISO-8601 dates, from `2024-01-02` up to nanoseconds and an offset.
/// Without an offset the date is read as UTC, like Elasticsearch does.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 10 || !b[..4].iter().all(u8::is_ascii_digit) || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if b.len() == 10 {
        let d = NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
        return Some(d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis());
    }
    if b[10] != b'T' && b[10] != b' ' {
        return None;
    }
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    let s = s.replacen(' ', "T", 1).replace(',', ".");
    let naive = s.strip_suffix('Z').unwrap_or(&s);
    for f in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"] {
        if let Ok(d) = NaiveDateTime::parse_from_str(naive, f) {
            return Some(d.and_utc().timestamp_millis());
        }
    }
    for f in ["%Y-%m-%dT%H:%M:%S%.f%#z", "%Y-%m-%dT%H:%M%#z"] {
        if let Ok(d) = DateTime::parse_from_str(&s, f) {
            return Some(d.timestamp_millis());
        }
    }
    None
}

/// The offset at the end of an ISO-8601 date.
pub fn offset_of(s: &str) -> Option<Zone> {
    let t = s.get(11..)?;
    if t.ends_with('Z') {
        return Some(Zone::UTC);
    }
    parse_offset(&t[t.rfind(['+', '-'])?..]).map(Zone::Fixed)
}

/// Like [`parse_iso`], but a date without an offset is in `zone`.
pub fn parse_date_in(s: &str, zone: Zone) -> Option<i64> {
    let ms = parse_iso(s)?;
    Some(if offset_of(s).is_some() { ms } else { zone.from_local(ms) })
}

/// A date value as it appears in a document or query: ISO-8601 or epoch milliseconds.
pub fn parse_date(s: &str) -> Option<i64> {
    parse_iso(s).or_else(|| short(s)).or_else(|| s.parse::<i64>().ok())
}

/// `2024`, `2024-01` and `2024-01-02T10`.
pub fn short(s: &str) -> Option<i64> {
    let full = match s.len() {
        4 => format!("{s}-01-01"),
        7 => format!("{s}-01"),
        13 => format!("{s}:00"),
        _ => return None,
    };
    parse_iso(&full)
}

/// The unit that the text of a date ends with, if it could have said more.
fn precision(s: &str) -> Option<char> {
    let end = s.get(11..).and_then(|t| t.find(['Z', '+', '-'])).map_or(s.len(), |i| i + 11);
    match end {
        // Of a year or a month it is the first day, in Elasticsearch.
        4 | 7 | 10 => Some('d'),
        13 => Some('h'),
        16 => Some('m'),
        19 => Some('s'),
        _ => None,
    }
}

/// A date in one of the named formats, or a pattern of Java's.
pub fn format_as(ms: i64, format: &str) -> serde_json::Value {
    match format.split("||").next().unwrap_or(format) {
        "epoch_millis" => ms.to_string().into(),
        "epoch_second" => (ms / 1000).to_string().into(),
        "strict_date_time"
        | "date_time"
        | "date_optional_time"
        | "strict_date_optional_time"
        | "strict_date_optional_time_nanos"
        | "iso8601" => format_ms(ms).into(),
        "date" | "strict_date" | "basic_date" | "year_month_day" => to_utc(ms)
            .format(if format.starts_with("basic") { "%Y%m%d" } else { "%Y-%m-%d" })
            .to_string()
            .into(),
        f => to_utc(ms).format(&joda_to_chrono(f)).to_string().into(),
    }
}

/// A pattern of Java's for `write_as`. Fractions of seconds that `chrono` cannot write are marked.
pub fn to_write(p: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut it = p.chars().peekable();
    while let Some(c) = it.next() {
        quoted ^= c == '\'';
        if quoted || c != 'S' {
            out.push(c);
            continue;
        }
        out.push(FRACTION);
        while it.next_if_eq(&'S').is_some() {
            out.push(FRACTION);
        }
    }
    joda_to_chrono(&out)
}

const FRACTION: char = '\u{2}';

/// A date in a zone, with a format of `to_write`.
pub fn write_as(ms: i64, f: &str, zone: Zone) -> Option<String> {
    use std::fmt::Write as _;
    let off = chrono::FixedOffset::east_opt((zone.offset(ms) / 1000) as i32)?;
    let mut s = String::new();
    write!(s, "{}", to_utc(ms).with_timezone(&off).format(f)).ok()?;
    let digits = format!("{:03}000000", ms.rem_euclid(1000));
    let mut n = 0;
    let digit = |c: char| {
        n = if c == FRACTION { n + 1 } else { 0 };
        if n > 0 {
            digits.chars().nth(n - 1).unwrap_or('0')
        } else {
            c
        }
    };
    Some(s.chars().map(digit).collect())
}

/// Date math: `now-15m`, `now/d`, `2024-01-01||+1M/d`. With `round_up`, a rounding step
/// resolves to the last millisecond of the unit (what `lte` and `gt` need).
pub fn parse_math(s: &str, now: i64, round_up: bool) -> Option<i64> {
    parse_math_in(s, now, round_up, Zone::UTC)
}

/// Like [`parse_math`], with days that start at midnight in `zone`. Dates that carry no
/// offset of their own are in that zone too.
pub fn parse_math_in(s: &str, now: i64, round_up: bool, zone: Zone) -> Option<i64> {
    let base = |d: &str| {
        let ms = parse_date(d)?;
        let own = d.ends_with('Z') || d.get(10..).is_some_and(|t| t.contains(['+', '-']));
        let iso = parse_iso(d).is_some() || short(d).is_some();
        Some(if own || !iso { ms } else { zone.from_local(ms) })
    };
    let s = s.trim();
    let (mut t, ops) = if let Some(rest) = s.strip_prefix("now") {
        (to_utc(now), rest)
    } else if let Some((date, ops)) = s.split_once("||") {
        (to_utc(base(date)?), ops)
    } else {
        let ms = base(s)?;
        // A bare day used as an inclusive upper bound covers the whole day.
        let unit = precision(s).filter(|_| round_up && (parse_iso(s).is_some() || short(s).is_some()));
        return Some(match unit {
            Some(u) => add(to_utc(ms), 1, u)?.timestamp_millis() - 1,
            None => ms,
        });
    };
    let b = ops.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let op = b[i];
        i += 1;
        if op == b'/' {
            let unit = *b.get(i)? as char;
            i += 1;
            let local = floor(to_utc(zone.to_local(t.timestamp_millis())), unit)?;
            let edge = if round_up { add(local, 1, unit)? } else { local };
            t = to_utc(zone.from_local(edge.timestamp_millis()) - i64::from(round_up));
            continue;
        }
        let sign = match op {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let start = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        let n: i64 = if start == i { 1 } else { ops[start..i].parse().ok()? };
        let unit = *b.get(i)? as char;
        i += 1;
        t = add(t, sign * n, unit)?;
    }
    Some(t.timestamp_millis())
}

pub fn add(t: DateTime<Utc>, n: i64, unit: char) -> Option<DateTime<Utc>> {
    let months = |m: i64| {
        let abs = Months::new(u32::try_from(m.unsigned_abs()).ok()?);
        if m < 0 {
            t.checked_sub_months(abs)
        } else {
            t.checked_add_months(abs)
        }
    };
    let ms = match unit {
        's' => 1_000,
        'm' => 60_000,
        'h' | 'H' => 3_600_000,
        'd' => 86_400_000,
        'w' => 7 * 86_400_000,
        'M' => return months(n),
        'q' => return months(n.checked_mul(3)?),
        'y' => return months(n.checked_mul(12)?),
        _ => return None,
    };
    t.checked_add_signed(Duration::try_milliseconds(n.checked_mul(ms)?)?)
}

pub fn floor(t: DateTime<Utc>, unit: char) -> Option<DateTime<Utc>> {
    let ms = t.timestamp_millis();
    let fixed =
        |step: i64, off: i64| Utc.timestamp_millis_opt((ms - off).div_euclid(step) * step + off).single();
    let ymd = |y, m| Some(NaiveDate::from_ymd_opt(y, m, 1)?.and_hms_opt(0, 0, 0)?.and_utc());
    match unit {
        's' => fixed(1_000, 0),
        'm' => fixed(60_000, 0),
        'h' | 'H' => fixed(3_600_000, 0),
        'd' => fixed(86_400_000, 0),
        // Weeks start on Monday; 1970-01-05 was one.
        'w' => fixed(7 * 86_400_000, 4 * 86_400_000),
        'M' => ymd(t.year(), t.month()),
        'q' => ymd(t.year(), (t.month() - 1) / 3 * 3 + 1),
        'y' => ymd(t.year(), 1),
        _ => None,
    }
}

/// `30s`, `5m`, `1h`, `7d`, `500ms` to milliseconds.
pub fn parse_duration(s: &str) -> Option<i64> {
    let s = s.trim();
    let split = s.find(|c: char| !c.is_ascii_digit())?;
    let n: i64 = s[..split].parse().ok()?;
    let mult = match &s[split..] {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// `+01:00`, `-0530`, `Z`, `UTC` to an offset in milliseconds.
pub fn parse_offset(s: &str) -> Option<i64> {
    if matches!(s, "Z" | "UTC" | "GMT" | "Etc/UTC") {
        return Some(0);
    }
    let sign = match s.as_bytes().first()? {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let digits: String = s[1..].chars().filter(|c| *c != ':').collect();
    if digits.len() != 4 && digits.len() != 2 {
        return None;
    }
    let h: i64 = digits[..2].parse().ok()?;
    let m: i64 = if digits.len() == 4 { digits[2..].parse().ok()? } else { 0 };
    Some(sign * (h * 60 + m) * 60_000)
}

/// Translates a Joda/Java date pattern (`yyyy-MM-dd HH:mm:ss`) to a chrono format string.
pub fn joda_to_chrono(p: &str) -> String {
    let c: Vec<char> = p.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i] == '\'' {
            if c.get(i + 1) == Some(&'\'') {
                out.push('\'');
                i += 2;
                continue;
            }
            i += 1;
            while i < c.len() && c[i] != '\'' {
                if c[i] == '%' {
                    out.push('%');
                }
                out.push(c[i]);
                i += 1;
            }
            i += 1;
            continue;
        }
        let start = i;
        while i < c.len() && c[i] == c[start] {
            i += 1;
        }
        let n = i - start;
        let spec = match (c[start], n) {
            ('y' | 'Y' | 'u', 2) => "%y",
            ('y' | 'Y' | 'u', _) => "%Y",
            ('x', 4) => "%G",
            ('w', _) => "%V",
            ('M', 4..) => "%B",
            ('M', 3) => "%b",
            ('M', 2) => "%m",
            ('M', _) => "%-m",
            ('d', 2) => "%d",
            ('d', _) => "%-d",
            ('D', _) => "%j",
            ('E', 4..) => "%A",
            ('E', _) => "%a",
            ('H', 2) => "%H",
            ('H', _) => "%-H",
            ('h', 2) => "%I",
            ('h', _) => "%-I",
            ('a', _) => "%p",
            ('m', 2) => "%M",
            ('m', _) => "%-M",
            ('s', 2) => "%S",
            ('s', _) => "%-S",
            ('x' | 'X', 3) => "%:z",
            ('Z' | 'X' | 'x', _) => "%z",
            ('S', _) => {
                // Fractions: chrono swallows the preceding dot with %.f.
                if out.ends_with('.') {
                    out.pop();
                    out.push_str(if n == 3 { "%.3f" } else { "%.f" });
                } else {
                    out.push_str("%3f");
                }
                continue;
            }
            ('%', _) => {
                out.push_str(&"%%".repeat(n));
                continue;
            }
            (ch, _) => {
                out.extend(std::iter::repeat_n(ch, n));
                continue;
            }
        };
        out.push_str(spec);
    }
    out
}

/// Parses `s` with a chrono format. Dates with no year get the most recent matching one, dates with no
/// offset are in `zone`, and of everything else that is not said it is the first.
pub fn parse_with(s: &str, fmt: &str, zone: Zone) -> Option<i64> {
    let p = parts(s, fmt)?;
    let now = to_utc(now_ms());
    let ms = in_year(&p, zone, Some(now.year()));
    if has_year(&p) {
        return ms;
    }
    // A December line read in January belongs to last year.
    let late = (now + Duration::days(2)).timestamp_millis();
    ms.filter(|ms| *ms <= late).or_else(|| in_year(&p, zone, Some(now.year() - 1)))
}

/// The same, but a date with no year is in `year`, or not a date.
pub fn parse_with_year(s: &str, fmt: &str, zone: Zone, year: Option<i32>) -> Option<i64> {
    in_year(&parts(s, fmt)?, zone, year)
}

fn parts(s: &str, fmt: &str) -> Option<Parsed> {
    let read = |s: &str| {
        let mut p = Parsed::new();
        chrono::format::parse(&mut p, s, StrftimeItems::new(fmt)).ok().map(|()| p)
    };
    let zoned = fmt.contains("%z") || fmt.contains("%:z");
    // chrono's %z rejects a literal Z.
    read(s).or_else(|| read(&format!("{}+0000", s.strip_suffix('Z').filter(|_| zoned)?)))
}

fn has_year(p: &Parsed) -> bool {
    p.year().or(p.year_mod_100()).or(p.isoyear()).or(p.isoyear_mod_100()).is_some() || p.timestamp().is_some()
}

fn in_year(p: &Parsed, zone: Zone, year: Option<i32>) -> Option<i64> {
    let mut p = p.clone();
    if p.timestamp().is_none() {
        if !has_year(&p) {
            p.set_year(year?.into()).ok()?;
        }
        if p.isoweek().is_some() {
            if p.weekday().is_none() {
                p.set_weekday(chrono::Weekday::Mon).ok()?;
            }
        } else if p.ordinal().is_none() {
            if p.month().is_none() {
                p.set_month(1).ok()?;
            }
            if p.day().is_none() {
                p.set_day(1).ok()?;
            }
        }
        if p.hour_mod_12().is_none() {
            p.set_hour(0).ok()?;
        } else if p.hour_div_12().is_none() {
            p.set_ampm(false).ok()?;
        }
        if p.minute().is_none() {
            p.set_minute(0).ok()?;
        }
    }
    let ms = p.to_naive_datetime_with_offset(0).ok()?.and_utc().timestamp_millis();
    Some(match p.offset() {
        Some(o) => ms - i64::from(o) * 1000,
        None => zone.from_local(ms),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso() {
        assert_eq!(parse_iso("1970-01-02"), Some(86_400_000));
        assert_eq!(parse_iso("1970-01-01T01:00:00+01:00"), Some(0));
        assert_eq!(parse_iso("1970-01-01T00:00:00.123456789Z"), Some(123));
        assert_eq!(parse_iso("1970-01-01 00:00:01,500"), Some(1500));
        assert_eq!(parse_iso("not a date"), None);
        assert_eq!(format_ms(1500), "1970-01-01T00:00:01.500Z");
    }

    #[test]
    fn incomplete() {
        let p = |s, f| parse_with(s, &joda_to_chrono(f), Zone::UTC).map(format_ms);
        for (s, f, want) in [
            ("2024", "yyyy", "2024-01-01T00:00"),
            ("24", "yy", "2024-01-01T00:00"),
            ("202405", "yyyyMM", "2024-05-01T00:00"),
            ("2024-05-06 07", "yyyy-MM-dd HH", "2024-05-06T07:00"),
            ("2024-05-06 07:08", "yyyy-MM-dd HH:mm", "2024-05-06T07:08"),
            ("2024-05-06 07 PM", "yyyy-MM-dd hh a", "2024-05-06T19:00"),
            ("2024-100", "yyyy-DDD", "2024-04-09T00:00"),
            ("2024-05-06 07 +0200", "yyyy-MM-dd HH Z", "2024-05-06T05:00"),
            ("2024-05-06T07:08Z", "yyyy-MM-dd'T'HH:mmZ", "2024-05-06T07:08"),
        ] {
            assert_eq!(p(s, f), Some(format!("{want}:00.000Z")), "{s} {f}");
        }
        for (s, f) in [("2024-13", "yyyy-MM"), ("2024-02-30", "yyyy-MM-dd"), ("2024 x", "yyyy"), ("", "yyyy")]
        {
            assert_eq!(p(s, f), None, "{s} {f}");
        }
        let y = |s, f, y| parse_with_year(s, &joda_to_chrono(f), Zone::UTC, y).map(format_ms);
        assert_eq!(y("10:20", "HH:mm", Some(1970)).as_deref(), Some("1970-01-01T10:20:00.000Z"));
        assert_eq!(y("10:20", "HH:mm", None), None);
    }

    #[test]
    fn math() {
        let now = parse_iso("2024-03-31T10:20:30Z").unwrap();
        let m = |s, up| format_ms(parse_math(s, now, up).unwrap());
        assert_eq!(m("now-15m", false), "2024-03-31T10:05:30.000Z");
        assert_eq!(m("now/d", false), "2024-03-31T00:00:00.000Z");
        assert_eq!(m("now/d", true), "2024-03-31T23:59:59.999Z");
        assert_eq!(m("now-1M/M", false), "2024-02-01T00:00:00.000Z");
        assert_eq!(m("2024-01-01||+1d", false), "2024-01-02T00:00:00.000Z");
        assert_eq!(m("now/w", false), "2024-03-25T00:00:00.000Z");
        assert!(parse_math("nope", now, false).is_none());
    }

    #[test]
    fn joda() {
        let f = joda_to_chrono("dd/MMM/yyyy:HH:mm:ss Z");
        assert_eq!(f, "%d/%b/%Y:%H:%M:%S %z");
        assert_eq!(
            parse_with("10/Oct/2000:13:55:36 -0700", &f, Zone::UTC),
            parse_iso("2000-10-10T20:55:36Z")
        );
        let f = joda_to_chrono("yyyy-MM-dd'T'HH:mm:ss.SSS");
        assert_eq!(
            parse_with("2024-01-02T03:04:05.678", &f, Zone::Fixed(3_600_000)),
            parse_iso("2024-01-02T02:04:05.678Z")
        );
        assert!(parse_with("Jan 12 06:49:42", &joda_to_chrono("MMM dd HH:mm:ss"), Zone::UTC).is_some());
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_offset("+01:30"), Some(5_400_000));
        assert_eq!(parse_offset("Europe/Paris"), None);
        assert_eq!(parse_duration("90s"), Some(90_000));
    }

    #[test]
    fn zones() {
        let z = Zone::parse("Europe/Paris").unwrap();
        let t = |s: &str| parse_iso(s).unwrap();
        assert_eq!(z.format_ms(t("2024-07-01T10:00:00Z")), "2024-07-01T12:00:00.000+02:00");
        assert_eq!(z.from_local(t("2024-01-01T00:00:00Z")), t("2023-12-31T23:00:00Z"));
        // 02:30 did not exist on that day, and 02:30 happened twice on the other.
        assert_eq!(z.from_local(t("2024-03-31T02:30:00Z")), t("2024-03-31T01:00:00Z"));
        assert_eq!(z.from_local(t("2024-10-27T02:30:00Z")), t("2024-10-27T00:30:00Z"));
        let now = t("2024-07-01T22:30:00Z");
        assert_eq!(parse_math_in("now/d", now, false, z), Some(t("2024-07-01T22:00:00Z")));
        assert_eq!(parse_math_in("2024-07-01", now, false, z), Some(t("2024-06-30T22:00:00Z")));
        assert_eq!(parse_math_in("2024-07-01T00:00:00Z", now, false, z), Some(t("2024-07-01T00:00:00Z")));
        assert_eq!(Zone::parse("Nowhere/Else"), None);
    }
}
