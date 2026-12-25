//! Date parsing and Elasticsearch-style date math. Timestamps are epoch milliseconds (UTC).

use chrono::{DateTime, Datelike, Duration, Months, NaiveDate, NaiveDateTime, TimeZone, Utc};

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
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
    for f in ["%Y-%m-%dT%H:%M:%S%.f%z", "%Y-%m-%dT%H:%M%z"] {
        if let Ok(d) = DateTime::parse_from_str(&s, f) {
            return Some(d.timestamp_millis());
        }
    }
    None
}

/// A date value as it appears in a document or query: ISO-8601 or epoch milliseconds.
pub fn parse_date(s: &str) -> Option<i64> {
    parse_iso(s).or_else(|| s.parse::<i64>().ok())
}

/// Date math: `now-15m`, `now/d`, `2024-01-01||+1M/d`. With `round_up`, a rounding step
/// resolves to the last millisecond of the unit (what `lte` and `gt` need).
pub fn parse_math(s: &str, now: i64, round_up: bool) -> Option<i64> {
    let s = s.trim();
    let (mut t, ops) = if let Some(rest) = s.strip_prefix("now") {
        (to_utc(now), rest)
    } else if let Some((base, ops)) = s.split_once("||") {
        (to_utc(parse_date(base)?), ops)
    } else {
        let ms = parse_date(s)?;
        // A bare day used as an inclusive upper bound covers the whole day.
        return Some(if round_up && s.len() == 10 && parse_iso(s).is_some() {
            ms + 86_400_000 - 1
        } else {
            ms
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
            t = floor(t, unit)?;
            if round_up {
                t = add(t, 1, unit)? - Duration::milliseconds(1);
            }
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

/// `+01:00`, `-0530`, `Z`, `UTC` to an offset in milliseconds. Named zones are not supported.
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
            ('Z' | 'X', _) => "%z",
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

/// Parses `s` with a chrono format. Dates with no year get the most recent matching one,
/// dates with no offset are shifted by `default_offset_ms`.
pub fn parse_with(s: &str, fmt: &str, default_offset_ms: i64) -> Option<i64> {
    if fmt.contains("%z") {
        if let Ok(d) = DateTime::parse_from_str(s, fmt) {
            return Some(d.timestamp_millis());
        }
        // chrono's %z rejects a literal Z.
        let z = s.strip_suffix('Z')?;
        return DateTime::parse_from_str(&format!("{z}+0000"), fmt).ok().map(|d| d.timestamp_millis());
    }
    let local = if fmt.contains("%Y") || fmt.contains("%y") {
        NaiveDateTime::parse_from_str(s, fmt)
            .ok()
            .or_else(|| NaiveDate::parse_from_str(s, fmt).ok()?.and_hms_opt(0, 0, 0))?
    } else {
        let now = Utc::now();
        let with_year =
            |y: i32| NaiveDateTime::parse_from_str(&format!("{y} {s}"), &format!("%Y {fmt}")).ok();
        match with_year(now.year()) {
            // A December line read in January belongs to last year.
            Some(d) if d.and_utc() > now + Duration::days(2) => with_year(now.year() - 1)?,
            Some(d) => d,
            None => with_year(now.year() - 1)?,
        }
    };
    Some(local.and_utc().timestamp_millis() - default_offset_ms)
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
        assert_eq!(parse_with("10/Oct/2000:13:55:36 -0700", &f, 0), parse_iso("2000-10-10T20:55:36Z"));
        let f = joda_to_chrono("yyyy-MM-dd'T'HH:mm:ss.SSS");
        assert_eq!(
            parse_with("2024-01-02T03:04:05.678", &f, 3_600_000),
            parse_iso("2024-01-02T02:04:05.678Z")
        );
        assert!(parse_with("Jan 12 06:49:42", &joda_to_chrono("MMM dd HH:mm:ss"), 0).is_some());
    }

    #[test]
    fn offsets() {
        assert_eq!(parse_offset("+01:30"), Some(5_400_000));
        assert_eq!(parse_offset("Europe/Paris"), None);
        assert_eq!(parse_duration("90s"), Some(90_000));
    }
}
