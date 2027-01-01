//! How numbers and dates are written: the patterns of Java that Elasticsearch takes as `format`.

use std::sync::LazyLock;

use crate::dates::{self, Fine, Zone};

/// A pattern longer than this is a mistake, or meant to make long answers.
const LONGEST: usize = 256;

/// A pattern for numbers, like `#,##0.00` or `0.0%`.
#[derive(Clone, Debug, PartialEq)]
pub struct Decimal {
    /// What is around a number, and around one below zero.
    around: (String, String),
    below: (String, String),
    /// Percentages are written a hundred times larger.
    times: f64,
    group: usize,
    /// The fewest and the most digits before and after the point.
    whole: (usize, usize),
    rest: (usize, usize),
    /// The fewest digits of the exponent, if there is one.
    exponent: Option<usize>,
    /// The point is there even with nothing after it.
    point: bool,
}

/// The text before or after the number, up to where the number or the next part begins.
fn affix(it: &mut std::iter::Peekable<std::str::Chars>, times: &mut f64) -> Result<String, String> {
    let (mut out, mut quoted) = (String::new(), false);
    while let Some(c) = it.peek().copied() {
        if c == '\'' {
            it.next();
            match it.next_if_eq(&'\'') {
                Some(_) => out.push('\''),
                None => quoted = !quoted,
            }
            continue;
        }
        if !quoted && matches!(c, '#' | '0' | ',' | '.' | ';') {
            break;
        }
        if !quoted && matches!(c, '%' | '\u{2030}') {
            if *times != 1.0 {
                return Err("Too many percent/per mille characters in pattern".into());
            }
            *times = if c == '%' { 100.0 } else { 1000.0 };
        }
        out.push(c);
        it.next();
    }
    if quoted {
        return Err("Malformed pattern".into());
    }
    Ok(out)
}

impl Decimal {
    pub fn parse(pattern: &str) -> Result<Decimal, String> {
        if pattern.len() > LONGEST {
            return Err(format!("a pattern can have {LONGEST} characters and no more"));
        }
        let wrong = |m: &str| format!("{m} \"{pattern}\"");
        let bad = |m: &str| Err(wrong(m));
        let mut d = Decimal {
            around: Default::default(),
            below: ("-".into(), String::new()),
            times: 1.0,
            group: 3,
            whole: (0, usize::MAX),
            rest: (0, usize::MAX),
            exponent: None,
            point: false,
        };
        if pattern.is_empty() {
            return Ok(d);
        }
        let mut it = pattern.chars().peekable();
        let before = affix(&mut it, &mut d.times).map_err(|m| wrong(&m))?;
        let (mut left, mut zeros, mut right) = (0, 0, 0);
        let (mut point, mut group) = (None, None);
        while let Some(c) = it.next_if(|c| matches!(c, '#' | '0' | ',' | '.')) {
            match c {
                '#' if zeros > 0 => right += 1,
                '#' => left += 1,
                '0' if right > 0 => return bad("Unexpected '0' in pattern"),
                '0' => zeros += 1,
                ',' => group = Some(0),
                _ if point.is_some() => return bad("Multiple decimal separators in pattern"),
                _ => point = Some(left + zeros + right),
            }
            if let (Some(g), None, true) = (&mut group, point, c != ',') {
                *g += 1;
            }
        }
        if it.next_if_eq(&'E').is_some() {
            let mut n = 0;
            while it.next_if_eq(&'0').is_some() {
                n += 1;
            }
            if n == 0 || left + zeros == 0 {
                return bad("Malformed exponential pattern");
            }
            d.exponent = Some(n);
        }
        let after = affix(&mut it, &mut d.times).map_err(|m| wrong(&m))?;
        // `#.##` has a digit before its point as well.
        if zeros == 0 && left > 0 {
            if let Some(p) = point {
                let n = p.max(1);
                (right, left, zeros) = (left - n, n - 1, 1);
            }
        }
        if point.is_some_and(|p| p < left || p > left + zeros) || group == Some(0) {
            return bad("Malformed pattern");
        }
        let all = left + zeros + right;
        let at = point.unwrap_or(all);
        d.whole.0 = at - left;
        d.whole.1 = if d.exponent.is_some() { left + d.whole.0 } else { usize::MAX };
        d.rest = point.map_or((0, 0), |p| (left + zeros - p, all - p));
        d.group = group.unwrap_or(0);
        d.point = point.is_some_and(|p| p == 0 || p == all);
        d.below = (format!("-{before}"), after.clone());
        d.around = (before, after);
        match it.next() {
            None => return Ok(d),
            Some(';') => {}
            Some(c) => return bad(&format!("Unquoted special character '{c}' in pattern")),
        }
        // Of the pattern for numbers below zero only what is around the number counts.
        let mut times = 1.0;
        let before = affix(&mut it, &mut times).map_err(|m| wrong(&m))?;
        while it.next_if(|c| matches!(c, '#' | '0' | ',' | '.')).is_some() {}
        let after = affix(&mut it, &mut times).map_err(|m| wrong(&m))?;
        if it.next().is_some() {
            return bad("Malformed pattern");
        }
        if (&before, &after) != (&d.around.0, &d.around.1) {
            d.below = (before, after);
        }
        Ok(d)
    }

    pub fn write(&self, v: f64) -> String {
        if v.is_nan() {
            return "NaN".into();
        }
        let (before, after) = if v.is_sign_negative() { &self.below } else { &self.around };
        let v = (v * self.times).abs();
        let mut out = before.clone();
        match self.exponent {
            _ if v.is_infinite() => out.push('\u{221e}'),
            Some(n) => self.scientific(v, n, &mut out),
            None => self.plain(v, &mut out),
        }
        out.push_str(after);
        out
    }

    /// The number at the beginning of what is between the two texts around it.
    pub fn read(&self, s: &str) -> Option<f64> {
        let inside = |(a, z): &(String, String)| s.strip_prefix(a.as_str())?.strip_suffix(z.as_str());
        let (t, sign) = match (inside(&self.below), inside(&self.around)) {
            (Some(t), _) if self.below != self.around => (t, -1.0),
            (_, Some(t)) => (t, 1.0),
            _ => return None,
        };
        let digits: String = t.chars().filter(|c| *c != ',' || self.group == 0).collect();
        let number = |c: char| c.is_ascii_digit() || matches!(c, '.' | 'E' | '-');
        digits[..digits.find(|c| !number(c)).unwrap_or(digits.len())]
            .parse::<f64>()
            .ok()
            .map(|f| sign * f / self.times)
    }

    fn plain(&self, v: f64, out: &mut String) {
        // The shortest text that is this number, unless there are fewer digits to show.
        let mut s = v.to_string();
        if s.split_once('.').is_some_and(|(_, r)| r.len() > self.rest.1) {
            s = format!("{v:.*}", self.rest.1);
        }
        let (whole, rest) = s.split_once('.').unwrap_or((&s, ""));
        let (whole, rest) = (whole.trim_start_matches('0'), rest.trim_end_matches('0'));
        let digits = whole.len().max(self.whole.0);
        let size = out.len();
        for (i, c) in std::iter::repeat_n('0', digits - whole.len()).chain(whole.chars()).enumerate() {
            out.push(c);
            let left = digits - 1 - i;
            if self.group > 0 && left > 0 && left % self.group == 0 {
                out.push(',');
            }
        }
        let some = self.rest.0 > 0 || !rest.is_empty();
        if !some && out.len() == size {
            out.push('0');
        }
        if some || self.point {
            out.push('.');
        }
        out.push_str(rest);
        out.extend(std::iter::repeat_n('0', self.rest.0.saturating_sub(rest.len())));
    }

    fn scientific(&self, v: f64, least: usize, out: &mut String) {
        let most = self.whole.1.saturating_add(self.rest.1).max(1);
        let mut s = format!("{v:e}");
        let has = s.bytes().take_while(|b| *b != b'e').filter(u8::is_ascii_digit).count();
        if has > most {
            // Half way between two, Java takes the even one, but for whole numbers the larger one.
            let last = s.split_once('e').and_then(|(_, e)| e.parse().ok()).unwrap_or(0) - most as i32;
            let half = 10f64.powi(last.max(0)) * 5.0;
            let up = has == most + 1 && v.fract() == 0.0 && (v / half) % 2.0 == 1.0;
            s = format!("{:.*e}", most - 1, if up { v + half } else { v });
        }
        let (digits, exponent) = s.split_once('e').unwrap_or((&s, "0"));
        let digits: String = digits.chars().filter(|c| *c != '.').collect();
        let digits = digits.trim_end_matches('0');
        // How many of the digits are before the point if there is no exponent.
        let at = if v == 0.0 { 0 } else { exponent.parse().unwrap_or(0) + 1 };
        let (min, max) = (self.whole.0 as i64, self.whole.1 as i64);
        let (mut exponent, ones) = match max > 1 && max > min {
            true if at >= 1 => ((at - 1) / max * max, 1),
            true => ((at - max) / max * max, 1),
            false => (at - min, min),
        };
        if v == 0.0 {
            exponent = 0;
        }
        let whole = if v == 0.0 { ones } else { at - exponent };
        let shown = (min + self.rest.0 as i64).max(whole).max(digits.len() as i64);
        let mut digits = digits.chars();
        for i in 0..shown {
            if i == whole {
                out.push('.');
            }
            out.push(digits.next().unwrap_or('0'));
        }
        if self.point && shown == whole {
            out.push('.');
        }
        out.push_str(if exponent < 0 { "E-" } else { "E" });
        out.push_str(&format!("{:0least$}", exponent.abs()));
    }
}

/// How dates are written, and what can be read as one: names and patterns with `||` between them.
#[derive(Clone, Debug, PartialEq)]
pub struct DateFormat {
    list: Vec<One>,
    pattern: String,
    names: Names,
}

/// What dates of fields without a `format` look like.
pub static USUAL: LazyLock<DateFormat> = LazyLock::new(DateFormat::default);
/// The other way in which new fields are seen to be dates.
pub static SLASHES: LazyLock<DateFormat> =
    LazyLock::new(|| DateFormat::parse("yyyy/MM/dd HH:mm:ss||yyyy/MM/dd||epoch_millis").unwrap_or_default());
/// The same as `USUAL` for `date_nanos`.
pub static USUAL_NANOS: LazyLock<DateFormat> =
    LazyLock::new(|| DateFormat::parse("strict_date_optional_time_nanos||epoch_millis").unwrap_or_default());

#[derive(Clone, Debug, PartialEq)]
enum One {
    /// ISO 8601, from the year alone up to fractions of a second and an offset.
    Iso(Iso),
    Millis,
    Seconds,
    Pattern(Vec<Piece>, Digits),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Iso {
    /// Every number has all of its digits.
    Strict,
    Loose,
    /// Strict, and a time goes down to the second.
    Full,
}

/// How many digits a number may have.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Digits {
    /// What the pattern says.
    Own,
    /// The same, but the fraction of a second is as long as it is.
    Named,
    /// Up to as many as there can be.
    Any,
}

#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Text(String),
    /// A letter, and how many of it.
    Field(char, usize),
    Maybe(Vec<Piece>),
}

const QUARTERS: [&str; 4] = ["1st quarter", "2nd quarter", "3rd quarter", "4th quarter"];
pub mod languages;

use languages::one_of;
pub use languages::Names;

const DAY: i64 = 86_400_000;

/// The pattern behind a name, where `α`, `β` and `γ` are the year, week and day of ISO 8601's weeks.
fn named(name: &str) -> Option<String> {
    if name == "date" {
        return Some("uuuu[-MM[-dd]]".into());
    }
    let name = name.strip_prefix("strict_").unwrap_or(name);
    let (name, end) = match name.strip_suffix("_no_millis") {
        Some(n) => (n, "XXX"),
        None => (name, ".SSSXXX"),
    };
    let whole = |p: &str| (end != "XXX").then(|| p.to_string());
    match name {
        "basic_date" => whole("uuuuMMdd"),
        "basic_ordinal_date" => whole("uuuuDDD"),
        "basic_week_date" => whole("αααα'W'ββγ"),
        "date" | "year_month_day" => whole("uuuu-MM-dd"),
        "date_hour" => whole("uuuu-MM-dd'T'HH"),
        "date_hour_minute" => whole("uuuu-MM-dd'T'HH:mm"),
        "date_hour_minute_second" => whole("uuuu-MM-dd'T'HH:mm:ss"),
        "date_hour_minute_second_fraction" | "date_hour_minute_second_millis" => {
            whole("uuuu-MM-dd'T'HH:mm:ss.SSS")
        }
        "hour" => whole("HH"),
        "hour_minute" => whole("HH:mm"),
        "hour_minute_second" => whole("HH:mm:ss"),
        "hour_minute_second_fraction" | "hour_minute_second_millis" => whole("HH:mm:ss.SSS"),
        "ordinal_date" => whole("uuuu-DDD"),
        "week_date" | "weekyear_week_day" => whole("αααα-'W'ββ-γ"),
        "weekyear" => whole("αααα"),
        "weekyear_week" => whole("αααα-'W'ββ"),
        "year" => whole("uuuu"),
        "year_month" => whole("uuuu-MM"),
        "basic_date_time" => Some(format!("uuuuMMdd'T'HHmmss{end}")),
        "basic_ordinal_date_time" => Some(format!("uuuuDDD'T'HHmmss{end}")),
        "basic_week_date_time" => Some(format!("αααα'W'ββγ'T'HHmmss{}", end.replace("XXX", "XX"))),
        "basic_time" => Some(format!("HHmmss{end}")),
        "basic_t_time" => Some(format!("'T'HHmmss{end}")),
        "date_time" => Some(format!("uuuu-MM-dd'T'HH:mm:ss{end}")),
        "ordinal_date_time" => Some(format!("uuuu-DDD'T'HH:mm:ss{end}")),
        "week_date_time" => Some(format!("αααα-'W'ββ-γ'T'HH:mm:ss{end}")),
        "time" => Some(format!("HH:mm:ss{end}")),
        "t_time" => Some(format!("'T'HH:mm:ss{end}")),
        _ => None,
    }
}

/// The pieces of a pattern, up to the `]` that ends an optional part.
fn pieces(it: &mut std::iter::Peekable<std::str::Chars>, inner: bool) -> Result<Vec<Piece>, String> {
    let mut out: Vec<Piece> = Vec::new();
    let text = |out: &mut Vec<Piece>, c: char| match out.last_mut() {
        Some(Piece::Text(t)) => t.push(c),
        _ => out.push(Piece::Text(c.into())),
    };
    while let Some(c) = it.next() {
        match c {
            '\'' if it.next_if_eq(&'\'').is_some() => text(&mut out, '\''),
            '\'' => loop {
                match it.next() {
                    Some('\'') if it.next_if_eq(&'\'').is_none() => break,
                    Some(c) => text(&mut out, c),
                    None => return Err("Pattern ends with an incomplete string literal".into()),
                }
            },
            '[' => out.push(Piece::Maybe(pieces(it, true)?)),
            ']' if inner => return Ok(out),
            ']' => return Err("Pattern invalid as it contains ] without previous [".into()),
            '{' | '}' | '#' => return Err(format!("Pattern includes reserved character: '{c}'")),
            c if c.is_ascii_alphabetic() || matches!(c, 'α' | 'β' | 'γ') => {
                let mut n = 1;
                while it.next_if_eq(&c).is_some() {
                    n += 1;
                }
                let most = match c {
                    'y' | 'u' | 'Y' | 'A' | 'n' | 'N' => 19,
                    'S' => 9,
                    'M' | 'L' | 'E' | 'e' | 'c' | 'Q' | 'q' | 'G' | 'x' | 'X' | 'Z' => 5,
                    'O' | 'z' | 'α' => 4,
                    'D' => 3,
                    'd' | 'H' | 'h' | 'k' | 'K' | 'm' | 's' | 'w' | 'V' | 'β' => 2,
                    'a' | 'W' | 'F' | 'γ' => 1,
                    _ => return Err(format!("Unknown pattern letter: {c}")),
                };
                if n > most {
                    return Err(format!("Too many pattern letters: {c}"));
                }
                out.push(Piece::Field(c, n));
            }
            c => text(&mut out, c),
        }
    }
    // Since 0.27 it ends with the pattern.
    if inner && crate::entry::level() < crate::storage::dated::SINCE {
        return Err("Pattern has a [ without a ]".into());
    }
    Ok(out)
}

/// The year, month and day of a day counted from 1970.
pub fn civil(day: i64) -> (i64, i64, i64) {
    // Counted from March 1st of the year 0, so that a leap day is the last of a year.
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let m = (5 * doy + 2) / 153;
    let month = if m < 10 { m + 3 } else { m - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, doy - (153 * m + 2) / 5 + 1)
}

/// The day of a date, counted from 1970.
pub fn day_of(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let doy = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let yoe = y.rem_euclid(400);
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// Monday is 0.
pub fn weekday(day: i64) -> i64 {
    (day + 3).rem_euclid(7)
}

/// The year and the week that a day belongs to. ISO's weeks start with Monday, and the first of a
/// year has at least four days of it. The other ones start with Sunday, and one day is enough.
fn week(day: i64, iso: bool) -> (i64, i64) {
    let decides = match iso {
        true => day - weekday(day) + 3,
        false => day - (weekday(day) + 1) % 7 + 6,
    };
    let year = civil(decides).0;
    (year, (decides - day_of(year, 1, 1)) / 7 + 1)
}

fn offset_text(ms: i64, n: usize, z: bool) -> String {
    if ms == 0 && z {
        return "Z".into();
    }
    let (m, sign) = (ms.abs() / 60_000, if ms < 0 { '-' } else { '+' });
    match n {
        1 if m % 60 == 0 => format!("{sign}{:02}", m / 60),
        1 | 2 | 4 => format!("{sign}{:02}{:02}", m / 60, m % 60),
        _ => format!("{sign}{:02}:{:02}", m / 60, m % 60),
    }
}

fn year_text(y: i64, n: usize) -> String {
    match n {
        2 => format!("{:02}", y.rem_euclid(100)),
        _ if y > 9999 && n >= 4 => format!("+{y}"),
        _ if y < 0 => format!("-{:0n$}", -y),
        _ => format!("{y:0n$}"),
    }
}

fn write(pieces: &[Piece], t: Fine, zone: Zone, names: Names, out: &mut String) {
    let Fine { ms, rest } = t;
    let offset = zone.offset(ms);
    let local = ms.saturating_add(offset);
    let (day, time) = (local.div_euclid(DAY), local.rem_euclid(DAY));
    let (year, month, date) = civil(day);
    let hour = time / 3_600_000;
    for p in pieces {
        let (c, n) = match p {
            Piece::Text(t) => {
                out.push_str(t);
                continue;
            }
            Piece::Maybe(l) => {
                write(l, t, zone, names, out);
                continue;
            }
            Piece::Field(c, n) => (*c, *n),
        };
        let pad = |v: i64| format!("{v:0n$}");
        let name = |i: i64, long: &[&str], short: &[&str]| match n {
            4 => long[i as usize].to_string(),
            5 => long[i as usize].chars().take(1).collect(),
            _ => short[i as usize].to_string(),
        };
        let l = names.0;
        let sunday = (weekday(day) + 1) % 7;
        let of_week = || name(weekday(day), &l.days, &l.short_days);
        out.push_str(&match c {
            // Years before the first one are counted backwards.
            'y' => year_text(if year < 1 { 1 - year } else { year }, n),
            'u' => year_text(year, n),
            'Y' => year_text(week(day, false).0, n),
            'α' => year_text(week(day, true).0, n),
            'w' => pad(week(day, false).1),
            'β' => pad(week(day, true).1),
            'γ' => (weekday(day) + 1).to_string(),
            'M' | 'L' if n == 5 && names.is_none() => month.to_string(),
            'M' | 'L' if n > 2 => name(month - 1, &l.months, &l.short_months),
            'M' | 'L' => pad(month),
            'd' => pad(date),
            'D' => pad(day - day_of(year, 1, 1) + 1),
            'E' => of_week(),
            'e' | 'c' if n > 2 => of_week(),
            'e' | 'c' => pad(sunday + 1),
            'W' => ((date - 1 + (sunday - date + 1).rem_euclid(7)) / 7 + 1).to_string(),
            'F' => ((date - 1) / 7 + 1).to_string(),
            'Q' | 'q' => match ((month - 1) / 3, n) {
                (q, 4) => QUARTERS[q as usize].into(),
                (q, 3) => format!("Q{}", q + 1),
                (q, 5) => (q + 1).to_string(),
                (q, _) => pad(q + 1),
            },
            'G' => match (year > 0, n) {
                (true, 4) => "Anno Domini",
                (false, 4) => "Before Christ",
                (true, 5) => "A",
                (false, 5) => "B",
                (true, _) => "AD",
                (false, _) => "BC",
            }
            .into(),
            'a' => l.halves[usize::from(hour >= 12)].into(),
            'H' => pad(hour),
            'k' => pad(if hour == 0 { 24 } else { hour }),
            'K' => pad(hour % 12),
            'h' => pad((hour + 11) % 12 + 1),
            'm' => pad(time / 60_000 % 60),
            's' => pad(time / 1000 % 60),
            'S' => format!("{:03}{rest:06}", time % 1000)[..n].into(),
            'A' => pad(time),
            'n' => pad(time % 1000 * dates::NANOS + i64::from(rest)),
            'N' => pad(time * dates::NANOS + i64::from(rest)),
            'x' => offset_text(offset, n, false),
            'X' => offset_text(offset, n, true),
            'Z' if n < 4 => offset_text(offset, 2, false),
            'Z' if n == 5 => offset_text(offset, 3, true),
            'O' if n < 4 => {
                let m = offset.abs() / 60_000;
                let sign = if offset < 0 { '-' } else { '+' };
                match (m / 60, m % 60) {
                    (0, 0) => "GMT".into(),
                    (h, 0) => format!("GMT{sign}{h}"),
                    (h, m) => format!("GMT{sign}{h}:{m:02}"),
                }
            }
            'O' | 'Z' if offset == 0 => "GMT".into(),
            'O' | 'Z' => format!("GMT{}", offset_text(offset, 3, false)),
            // The name of the zone, or its short form.
            _ => match zone {
                Zone::Named(z) if c == 'z' => dates::to_utc(ms).with_timezone(&z).format("%Z").to_string(),
                Zone::Named(z) => z.name().into(),
                Zone::Fixed(_) => offset_text(offset, 3, true),
            },
        });
    }
}

/// What has been read of a date.
#[derive(Clone, Default)]
struct Read {
    year: Option<i64>,
    /// The year, week and day of weeks, and whether those are ISO's.
    week: (Option<i64>, Option<i64>, Option<i64>, bool),
    month: Option<i64>,
    day: Option<i64>,
    of_year: Option<i64>,
    hour: Option<i64>,
    /// An hour of up to 12, and which half of the day it is in.
    half: (Option<i64>, bool),
    minute: Option<i64>,
    second: Option<i64>,
    nano: Option<i64>,
    zone: Option<Zone>,
    names: Names,
}

/// The nanoseconds that up to nine digits after the point of a second stand for.
fn fraction(digits: &str) -> Option<i64> {
    Some(digits.parse::<i64>().ok()? * 10i64.pow(9u32.checked_sub(digits.len() as u32)?))
}

/// Takes digits off the start of a text, at least and at most so many.
fn digits(s: &str, least: usize, most: usize) -> Option<(&str, &str)> {
    let n = s.bytes().take(most).take_while(u8::is_ascii_digit).count();
    (n >= least).then(|| s.split_at(n))
}

/// Reads a date of ISO 8601 the way Elasticsearch does, which is not all that the standard has.
/// Reads `2026-05-01T10:30:00Z`, with or without a fraction, which is what most dates look like.
/// Others, and what is wrong, are left to `read_iso`.
fn usual(s: &str) -> Option<Fine> {
    let b = s.as_bytes();
    let form = b"0000-00-00T00:00:00";
    let fits = |(c, f): (&u8, &u8)| if *f == b'0' { c.is_ascii_digit() } else { c == f };
    let (rest, main) = (b.get(form.len()..)?, &b[..form.len()]);
    if !main.iter().zip(form).all(fits) {
        return None;
    }
    let n = |at: std::ops::Range<usize>| main[at].iter().fold(0, |n, c| n * 10 + u32::from(c - b'0'));
    let digits = match rest.strip_suffix(b"Z")? {
        [] => &[],
        [b'.', d @ ..] if (1..=9).contains(&d.len()) && d.iter().all(u8::is_ascii_digit) => d,
        _ => return None,
    };
    let part = |i: usize| digits.get(i).map_or(0, |c| i64::from(c - b'0'));
    let day = chrono::NaiveDate::from_ymd_opt(n(0..4) as i32, n(5..7), n(8..10))?;
    let time = day.and_hms_opt(n(11..13), n(14..16), n(17..19))?.and_utc();
    let ms = time.timestamp() * 1000 + part(0) * 100 + part(1) * 10 + part(2);
    let rest = match digits.len() {
        ..=3 => 0,
        _ => (3..9).fold(0, |n, i| n * 10 + part(i) as u32),
    };
    Some(Fine { ms, rest })
}

fn read_iso(s: &str, how: Iso) -> Option<Read> {
    let mut r = Read::default();
    let loose = how == Iso::Loose;
    let two = |s: &'_ str| -> Option<(i64, usize)> {
        let (d, _) = digits(s, if loose { 1 } else { 2 }, 2)?;
        Some((d.parse().ok()?, d.len()))
    };
    let (sign, t) = s.strip_prefix('-').map_or((1, s), |t| (-1, t));
    let (y, mut t) = if loose { digits(t, 1, 9)? } else { digits(t, 4, 4)? };
    r.year = Some(sign * y.parse::<i64>().ok()?);
    for part in [&mut r.month, &mut r.day] {
        let Some(rest) = t.strip_prefix('-') else { break };
        let (v, n) = two(rest)?;
        (*part, t) = (Some(v), &rest[n..]);
    }
    let Some(rest) = t.strip_prefix('T') else { return t.is_empty().then_some(r) };
    if rest.is_empty() {
        return (how != Iso::Full).then_some(r);
    }
    r.day?;
    let (h, n) = two(rest)?;
    (r.hour, t) = (Some(h), &rest[n..]);
    for part in [&mut r.minute, &mut r.second] {
        let Some(rest) = t.strip_prefix(':') else { break };
        let (v, n) = two(rest)?;
        (*part, t) = (Some(v), &rest[n..]);
    }
    if how == Iso::Full {
        r.second?;
    }
    if let Some(rest) = t.strip_prefix(['.', ',']).filter(|_| r.second.is_some()) {
        let (d, rest) = digits(rest, 1, 9)?;
        (r.nano, t) = (fraction(d), rest);
    }
    if !t.is_empty() {
        r.zone = Some(Zone::parse(t)?);
    }
    Some(r)
}

/// A number of `unit` milliseconds since 1970, with up to so many digits after the point.
fn epoch(s: &str, unit: i64, most: usize) -> Option<Fine> {
    let (minus, t) = s.strip_prefix('-').map_or((false, s), |t| (true, t));
    let (whole, rest) = digits(t, 1, 19)?;
    let whole = whole.parse::<i64>().ok()?.checked_mul(unit)?;
    let (ms, rest) = match rest.strip_prefix('.') {
        None if rest.is_empty() => (0, 0),
        None => return None,
        Some(r) => {
            let (d, end) = digits(r, 1, most)?;
            end.is_empty().then_some(())?;
            // Of a second, or a thousand times as many as of a millisecond.
            let n = fraction(d)? * unit;
            (n / 1_000_000_000, n % 1_000_000_000 / 1000)
        }
    };
    let ms = whole.checked_add(ms)?;
    Some(match (minus, rest) {
        (false, n) => Fine { ms, rest: n as u32 },
        (true, 0) => (-ms).into(),
        (true, n) => Fine { ms: -ms - 1, rest: (dates::NANOS - n) as u32 },
    })
}

fn read<'a>(pieces: &[Piece], how: Digits, mut s: &'a str, r: &mut Read) -> Option<&'a str> {
    for p in pieces {
        let (c, n) = match p {
            Piece::Text(t) => {
                s = s.strip_prefix(t.as_str())?;
                continue;
            }
            Piece::Maybe(l) => {
                let mut with = r.clone();
                if let Some(rest) = read(l, how, s, &mut with) {
                    (s, *r) = (rest, with);
                }
                continue;
            }
            Piece::Field(c, n) => (*c, *n),
        };
        let number = |most: usize| {
            let (least, most) = match n {
                1 => (1, most),
                _ if how == Digits::Any => (1, most.max(n)),
                n => (n.min(most), n),
            };
            let (d, rest) = digits(s, least, most)?;
            Some((d.parse::<i64>().ok()?, rest))
        };
        s = match c {
            'y' | 'u' | 'Y' | 'α' => {
                let (y, rest) = match (n, s.strip_prefix(['+', '-'])) {
                    (2, _) => number(2).map(|(y, rest)| (2000 + y, rest))?,
                    (_, Some(_)) if how == Digits::Any && s.starts_with('+') => return None,
                    (_, Some(t)) if n != 2 => {
                        let (d, rest) = digits(t, if how == Digits::Any { 1 } else { 4 }, 9)?;
                        let y: i64 = d.parse().ok()?;
                        (if s.starts_with('-') { -y } else { y }, rest)
                    }
                    _ => number(9)?,
                };
                // Far more than there are milliseconds for.
                if y.abs() > 999_999_999 {
                    return None;
                }
                match c {
                    // There is no year 0 of an era, and none before.
                    'y' if y < 1 && how == Digits::Own => return None,
                    'y' | 'u' => r.year = Some(y),
                    _ => (r.week.0, r.week.3) = (Some(y), c == 'α'),
                }
                rest
            }
            'w' | 'β' => {
                let (w, rest) = number(2)?;
                (r.week.1, r.week.3) = (Some(w), c == 'β');
                rest
            }
            'e' | 'c' | 'γ' if n < 3 => {
                let (d, rest) = number(1)?;
                r.week.2 = Some(d - 1);
                rest
            }
            'E' | 'e' | 'c' => {
                let (d, rest) = one_of(s, if n < 4 { &r.names.0.short_days } else { &r.names.0.days })?;
                // Which day of the week it is follows from the date, if there is one.
                r.week.2 = Some(if r.week.3 { d } else { (d + 1) % 7 });
                rest
            }
            'M' | 'L' if n > 2 => {
                let (m, rest) = one_of(s, if n < 4 { &r.names.0.short_months } else { &r.names.0.months })?;
                r.month = Some(m + 1);
                rest
            }
            'Q' | 'q' => {
                let (q, rest) = digits(s.strip_prefix('Q').unwrap_or(s), 1, 2)?;
                r.month = Some(q.parse::<i64>().ok()? * 3 - 2);
                rest
            }
            'a' => {
                let (half, rest) = one_of(s, &r.names.0.halves)?;
                r.half.1 = half == 1;
                rest
            }
            'S' => {
                let (d, rest) = if how == Digits::Own { digits(s, n, n)? } else { digits(s, 1, 9)? };
                r.nano = fraction(d);
                rest
            }
            'x' | 'X' | 'Z' | 'O' => {
                let t = s.strip_prefix("GMT").unwrap_or(s);
                let end = match t.strip_prefix(['+', '-']) {
                    Some(d) => 1 + d.bytes().take_while(|b| b.is_ascii_digit() || *b == b':').count().min(5),
                    None => usize::from(t.starts_with('Z')),
                };
                if how == Digits::Own && matches!(c, 'x' | 'X') && n < 3 && t[..end].contains(':') {
                    return None;
                }
                r.zone = Some(if end == 0 && t.len() < s.len() {
                    Zone::UTC
                } else {
                    Zone::Fixed(dates::parse_offset(&t[..end])?)
                });
                &t[end..]
            }
            'z' | 'V' => {
                let known = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '+' | '-' | ':');
                let end = s.find(|c| !known(c)).unwrap_or(s.len());
                r.zone = Some(Zone::parse(&s[..end])?);
                &s[end..]
            }
            'A' | 'N' | 'n' => {
                let (v, rest) = number(18)?;
                match c {
                    'n' => r.nano = Some(v),
                    _ => {
                        let (v, rest) = if c == 'A' { (v, 0) } else { (v / dates::NANOS, v % dates::NANOS) };
                        (r.hour, r.minute) = (Some(v / 3_600_000), Some(v / 60_000 % 60));
                        (r.second, r.nano) = (Some(v / 1000 % 60), Some(v % 1000 * dates::NANOS + rest));
                    }
                }
                rest
            }
            'G' => {
                let l =
                    [("Anno Domini", 1), ("Before Christ", -1), ("AD", 1), ("BC", -1), ("A", 1), ("B", -1)];
                let (name, sign) = l.into_iter().find(|(t, _)| s.starts_with(t))?;
                if sign < 0 {
                    r.year = r.year.map(|y| 1 - y);
                }
                &s[name.len()..]
            }
            _ => {
                let (v, rest) = number(if c == 'D' { 3 } else { 2 })?;
                let to = match c {
                    'M' | 'L' => &mut r.month,
                    'd' => &mut r.day,
                    'D' => &mut r.of_year,
                    'H' => &mut r.hour,
                    'k' => {
                        r.hour = Some(v % 24);
                        s = rest;
                        continue;
                    }
                    'h' | 'K' if v <= 12 => {
                        r.half.0 = Some(v % 12);
                        s = rest;
                        continue;
                    }
                    'm' => &mut r.minute,
                    's' => &mut r.second,
                    // The week of a month says nothing that the day does not.
                    'W' | 'F' => &mut None,
                    _ => return None,
                };
                *to = Some(v);
                rest
            }
        };
    }
    Some(s)
}

impl Read {
    /// The time that was read. What it does not say is the first there is, or with `up` the last,
    /// but only of a day.
    fn time(&self, up: bool, zone: Zone) -> Option<Fine> {
        let day = match (self.week, self.of_year) {
            ((year, Some(w), of_week, iso), _) if self.month.is_none() && self.day.is_none() => {
                let year = year.or(self.year).unwrap_or(1970);
                let first = day_of(year, 1, if iso { 4 } else { 1 });
                let start = if iso { weekday(first) } else { (weekday(first) + 1) % 7 };
                let day = first - start + (w - 1) * 7 + of_week.unwrap_or(0);
                // The last weeks of a year may belong to the next one.
                (week(day, iso) == (year, w)).then_some(day)?
            }
            (_, Some(d)) => {
                let year = self.year.unwrap_or(1970);
                let day = day_of(year, 1, d);
                (d > 0 && civil(day).0 == year).then_some(day)?
            }
            ((year, ..), _) => {
                let (m, d) = (self.month.unwrap_or(1), self.day.unwrap_or(1));
                let year = match (self.year, year) {
                    // The first day of the year of weeks.
                    (None, Some(y)) if self.month.is_none() && self.day.is_none() => {
                        let first = day_of(y, 1, 4);
                        return Some(zone.moment((first - weekday(first)).checked_mul(DAY)?, None).into());
                    }
                    (y, w) => y.or(w).unwrap_or(1970),
                };
                let day = day_of(year, m, d);
                (civil(day) == (year, m, d)).then_some(day)?
            }
        };
        let or = |v: Option<i64>, last: i64| match v {
            Some(v) => (v <= last).then_some(v),
            None => Some(if up { last } else { 0 }),
        };
        let hour = self.hour.or(self.half.0.map(|h| if self.half.1 { h + 12 } else { h }));
        let nano = Fine::of(or(self.nano, 999_999_999)?);
        let time = ((or(hour, 23)? * 60 + or(self.minute, 59)?) * 60 + or(self.second, 59)?) * 1000 + nano.ms;
        let local = day.checked_mul(DAY)?.checked_add(time)?;
        Some(Fine { ms: self.zone.unwrap_or(zone).moment(local, None), rest: nano.rest })
    }
}

impl One {
    fn parse(s: &str) -> Result<One, String> {
        Ok(match s {
            "epoch_millis" => One::Millis,
            "epoch_second" => One::Seconds,
            "strict_date_optional_time" | "iso8601" => One::Iso(Iso::Strict),
            "date_optional_time" => One::Iso(Iso::Loose),
            "strict_date_optional_time_nanos" => One::Iso(Iso::Full),
            s => {
                let name = named(s);
                // In front of a pattern this once meant the newer kind.
                let pattern = name.as_deref().unwrap_or(s.strip_prefix('8').unwrap_or(s));
                if pattern.is_empty() {
                    return Err(format!("Invalid format: [{s}]: No date pattern provided"));
                }
                let p = pieces(&mut pattern.chars().peekable(), false).map_err(|m| {
                    match m.ends_with("literal") {
                        true => format!("{m}: {pattern}"),
                        false => m,
                    }
                });
                let digits = match name {
                    None => Digits::Own,
                    // Where nothing is between the numbers they have to be of one length.
                    Some(_) if s.starts_with("strict_") || s.starts_with("basic_") => Digits::Named,
                    Some(_) => Digits::Any,
                };
                One::Pattern(p.map_err(|m| format!("Invalid format: [{s}]: {m}"))?, digits)
            }
        })
    }

    fn read(&self, s: &str, up: bool, zone: Zone, names: Names, year: Option<i64>) -> Option<Fine> {
        match self {
            One::Iso(how) => match usual(s).filter(|_| !up) {
                None => read_iso(s, *how)?.time(up, zone),
                t => t,
            },
            // Up to the end of the millisecond or the second.
            One::Millis if up && !s.contains('.') => Some(Fine { rest: Fine::LAST, ..epoch(s, 1, 6)? }),
            One::Millis => epoch(s, 1, 6),
            One::Seconds if up && !s.contains('.') => {
                Some(Fine { ms: epoch(s, 1000, 9)?.ms.checked_add(999)?, rest: Fine::LAST })
            }
            One::Seconds => epoch(s, 1000, 9),
            One::Pattern(p, how) => {
                let mut r = Read { names, ..Read::default() };
                read(p, *how, s, &mut r).filter(|rest| rest.is_empty())?;
                if r.week.0.is_none() {
                    r.year = r.year.or(year);
                }
                r.time(up, zone)
            }
        }
    }
}

impl Default for DateFormat {
    fn default() -> Self {
        DateFormat {
            list: vec![One::Iso(Iso::Strict), One::Millis],
            pattern: "strict_date_optional_time||epoch_millis".into(),
            names: Names::default(),
        }
    }
}

impl DateFormat {
    pub fn parse(s: &str) -> Result<DateFormat, String> {
        if s.len() > LONGEST {
            return Err(format!("a format can have {LONGEST} characters and no more"));
        }
        if s.is_empty() {
            return Err("No date pattern provided".into());
        }
        if s.split("||").any(str::is_empty) {
            return Err(format!("Cannot have empty element in multi date format pattern: {s}"));
        }
        let list = s.split("||").map(One::parse).collect::<Result<_, _>>()?;
        Ok(DateFormat { list, pattern: s.into(), names: Names::default() })
    }

    /// The same with names of another language.
    pub fn speaking(self, names: Names) -> DateFormat {
        DateFormat { names, ..self }
    }

    pub fn names(&self) -> Names {
        self.names
    }

    /// A date as the first of the formats has it.
    pub fn write(&self, ms: i64, zone: Zone) -> String {
        self.write_fine(ms.into(), zone)
    }

    /// The same with its nanoseconds, if that has a place for them.
    pub fn write_fine(&self, t: Fine, zone: Zone) -> String {
        self.write_with(t, zone, self.names)
    }

    pub fn write_with(&self, t: Fine, zone: Zone, names: Names) -> String {
        let Fine { ms, rest } = t;
        match &self.list[0] {
            One::Iso(Iso::Full) => zone.format_fine(t),
            One::Iso(_) => zone.format_ms(ms),
            One::Millis if rest == 0 => ms.to_string(),
            One::Seconds if ms % 1000 == 0 && rest == 0 => (ms / 1000).to_string(),
            One::Pattern(p, _) => {
                let mut out = String::new();
                write(p, t, zone, names, &mut out);
                out
            }
            one => {
                let unit = if *one == One::Millis { 1 } else { 1000 } * i128::from(dates::NANOS);
                let ns = i128::from(ms) * i128::from(dates::NANOS) + i128::from(rest);
                let part = (unit + ns.abs() % unit).to_string();
                let (sign, whole) = (if ns < 0 { "-" } else { "" }, ns.abs() / unit);
                format!("{sign}{whole}.{}", part[1..].trim_end_matches('0'))
            }
        }
    }

    /// A date in one of the formats, and in no other way.
    pub fn exactly(&self, s: &str, up: bool, zone: Zone) -> Option<Fine> {
        self.list.iter().find_map(|f| f.read(s, up, zone, self.names, None))
    }

    /// A date with names of a language, in this year if it does not say in which.
    pub fn in_words(&self, s: &str, zone: Zone, names: Names) -> Option<Fine> {
        let year = civil(dates::now_ms().div_euclid(DAY)).0;
        self.list.iter().find_map(|f| f.read(s, false, zone, names, Some(year)))
    }

    /// The way it was written.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// Whether names of days or months are part of it.
    pub fn has_names(&self) -> bool {
        fn any(l: &[Piece]) -> bool {
            l.iter().any(|p| match p {
                Piece::Field(c, n) => matches!(c, 'E' | 'e' | 'c' | 'M' | 'L') && *n > 2 || *c == 'a',
                Piece::Maybe(l) => any(l),
                Piece::Text(_) => false,
            })
        }
        self.list.iter().any(|f| matches!(f, One::Pattern(p, _) if any(p)))
    }

    /// A date in one of the formats. With `up`, the time it leaves out is the last of the day.
    /// Without an offset of its own it is in `zone`. Where ISO 8601 is one of them, more of what
    /// it allows is read than Elasticsearch does, such as a space in place of the `T`.
    pub fn read(&self, s: &str, up: bool, zone: Zone) -> Option<Fine> {
        self.exactly(s, up, zone).or_else(|| {
            let iso = self.list.iter().any(|f| matches!(f, One::Iso(_)));
            iso.then(|| dates::read_iso(s, up, zone)).flatten()
        })
    }

    /// A date in a document that may have math after it, but nothing about now.
    pub fn exact_math(&self, s: &str, up: bool) -> Option<Fine> {
        if s.starts_with("now") {
            return None;
        }
        dates::math(s, 0, up, Zone::UTC, &|d, up| self.exactly(d, up, Zone::UTC))
    }

    /// A date in a request with nothing but math besides one of the formats.
    pub fn exactly_at(&self, s: &str, now: i64, up: bool, zone: Zone) -> Option<Fine> {
        dates::math(s, now, up, zone, &|d, up| self.exactly(d, up, zone))
    }

    /// A date in a query. There also numbers since 1970 are local times, if it says for which zone.
    pub fn asked(&self, s: &str, now: i64, up: bool, zone: Zone, exactly: bool) -> Option<Fine> {
        let read = |d: &str, up| if exactly { self.exactly(d, up, zone) } else { self.read(d, up, zone) };
        if zone == Zone::UTC {
            return dates::math(s, now, up, zone, &read);
        }
        let counted = |d: &str| {
            let one = self.list.iter().find(|f| f.read(d, false, zone, self.names, None).is_some());
            matches!(one, Some(One::Millis | One::Seconds))
        };
        let there = |t: Fine| Fine { ms: zone.moment(t.ms, None), ..t };
        dates::math(s, now, up, zone, &|d, up| read(d, up).map(|t| if counted(d) { there(t) } else { t }))
    }

    /// The same with date math: `now-1d`, `2024||+1M/d`.
    pub fn math(&self, s: &str, now: i64, up: bool, zone: Zone) -> Option<Fine> {
        dates::math(s, now, up, zone, &|d, up| self.read(d, up, zone))
    }
}

/// What a request asks for as `format`. Only the field tells whether it is about numbers or dates,
/// so what is wrong with it is said when that is known.
#[derive(Clone, Debug)]
pub struct Format {
    pub pattern: String,
    pub number: Result<Decimal, String>,
    pub date: Result<DateFormat, String>,
}

impl Format {
    pub fn parse(s: &str) -> Format {
        Format { pattern: s.into(), number: Decimal::parse(s), date: DateFormat::parse(s) }
    }
}

/// Any time there is, also one so far away that `chrono` does not know it.
pub fn iso(ms: i64) -> String {
    iso_in(ms, Zone::UTC)
}

pub fn iso_in(ms: i64, zone: Zone) -> String {
    let p = [
        Piece::Field('u', 4),
        Piece::Text("-".into()),
        Piece::Field('M', 2),
        Piece::Text("-".into()),
        Piece::Field('d', 2),
        Piece::Text("T".into()),
        Piece::Field('H', 2),
        Piece::Text(":".into()),
        Piece::Field('m', 2),
        Piece::Text(":".into()),
        Piece::Field('s', 2),
        Piece::Text(".".into()),
        Piece::Field('S', 3),
        Piece::Field('X', 3),
    ];
    let mut out = String::new();
    write(&p, ms.into(), zone, Names::default(), &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_short_way_is_the_same() {
        let slow = |s: &str| read_iso(s, Iso::Strict).and_then(|r| r.time(false, Zone::UTC));
        let mut n = 0u32;
        for year in ["0000", "0001", "1583", "1969", "1970", "2000", "2023", "2024", "9999", "2x24"] {
            for month in ["00", "01", "02", "04", "12", "13"] {
                for day in ["00", "01", "28", "29", "30", "31", "32"] {
                    for time in ["00:00:00", "23:59:59", "24:00:00", "12:60:00", "12:00:60", "1:00:00"] {
                        for end in
                            ["Z", ".1Z", ".12Z", ".129Z", ".123456789Z", ".1234567890Z", ".Z", "", "+01:00"]
                        {
                            let s = format!("{year}-{month}-{day}T{time}{end}");
                            let ms = usual(&s);
                            assert!(ms.is_none() || ms == slow(&s), "{s}: {ms:?} and {:?}", slow(&s));
                            n += u32::from(ms.is_some());
                        }
                    }
                }
            }
        }
        assert!(n > 900, "{n}");
    }

    #[test]
    fn numbers() {
        let of = [1234567.891, -0.5, 0.125, 2.5, 0.0, 1e21];
        for (p, to) in [
            ("0", ["1234568", "-0", "0", "2", "0", "1000000000000000000000"]),
            ("00000", ["1234568", "-00000", "00000", "00002", "00000", "1000000000000000000000"]),
            ("#", ["1234568", "-0", "0", "2", "0", "1000000000000000000000"]),
            ("0.##", ["1234567.89", "-0.5", "0.12", "2.5", "0", "1000000000000000000000"]),
            ("#.##", ["1234567.89", "-0.5", "0.12", "2.5", "0", "1000000000000000000000"]),
            ("#,###.0", ["1,234,567.9", "-.5", ".1", "2.5", ".0", "1,000,000,000,000,000,000,000.0"]),
            // Java writes the last one as 99999999999999990000000, which is the same number to a computer.
            ("0.0%", ["123456789.1%", "-50.0%", "12.5%", "250.0%", "0.0%", "100000000000000000000000.0%"]),
            ("0.00E0", ["1.23E6", "-5.00E-1", "1.25E-1", "2.50E0", "0.00E0", "1.00E21"]),
            ("0.0E0", ["1.2E6", "-5.0E-1", "1.2E-1", "2.5E0", "0.0E0", "1.0E21"]),
            ("##0.###E0", ["1.23457E6", "-500E-3", "125E-3", "2.5E0", "0E0", "1E21"]),
            ("$0", ["$1234568", "-$0", "$0", "$2", "$0", "$1000000000000000000000"]),
            ("0;(0)", ["1234568", "(0)", "0", "2", "0", "1000000000000000000000"]),
            ("'a'0", ["a1234568", "-a0", "a0", "a2", "a0", "a1000000000000000000000"]),
            ("", ["1,234,567.891", "-.5", ".125", "2.5", "0", "1,000,000,000,000,000,000,000"]),
            ("x", ["x1234568", "-x0", "x0", "x2", "x0", "x1000000000000000000000"]),
            ("0‰", ["1234567891‰", "-500‰", "125‰", "2500‰", "0‰", "1000000000000000000000000‰"]),
            ("00.00;-0", ["1234567.89", "-00.50", "00.12", "02.50", "00.00", "1000000000000000000000.00"]),
            ("#.", ["1234568.", "-0.", "0.", "2.", "0.", "1000000000000000000000."]),
            ("##,##.##", ["1,23,45,67.89", "-0.5", "0.12", "2.5", "0", "10,00,00,00,00,00,00,00,00,00,00"]),
            ("'#'#", ["#1234568", "-#0", "#0", "#2", "#0", "#1000000000000000000000"]),
            (
                "0 'it''s'",
                ["1234568 it's", "-0 it's", "0 it's", "2 it's", "0 it's", "1000000000000000000000 it's"],
            ),
        ] {
            let d = Decimal::parse(p).unwrap();
            assert_eq!(of.map(|v| d.write(v)), to, "{p}");
        }
        let whole = Decimal::parse("0.00E0").unwrap();
        let v = [4485.0, 3045.0, 3055.0, 448_500.0, 4484.0, 44_851.0, 44_849.0, 9995.0];
        let to = ["4.49E3", "3.05E3", "3.06E3", "4.49E5", "4.48E3", "4.49E4", "4.48E4", "1.00E4"];
        assert_eq!(v.map(|v| whole.write(v)), to);
        for p in ["0.0.0", "#0#0", "0,", "0E", "0%%", "'0", "0x0", "0;0;0"] {
            assert!(Decimal::parse(p).is_err(), "{p}");
        }
        assert!(Decimal::parse(&"0".repeat(1000)).is_err());
    }

    #[test]
    fn dates() {
        // A Monday, and the same moment east of Greenwich.
        let (ms, east) = (1736131922881, Zone::Fixed(19_800_000));
        for (f, utc, there) in [
            ("basic_date_time", "20250106T025202.881Z", "20250106T082202.881+05:30"),
            ("strict_week_date", "2025-W02-1", "2025-W02-1"),
            ("ordinal_date", "2025-006", "2025-006"),
            ("t_time", "T02:52:02.881Z", "T08:22:02.881+05:30"),
            ("date_time_no_millis", "2025-01-06T02:52:02Z", "2025-01-06T08:22:02+05:30"),
            ("hour", "02", "08"),
            ("weekyear_week", "2025-W02", "2025-W02"),
            ("epoch_second", "1736131922.881", "1736131922.881"),
            ("iso8601", "2025-01-06T02:52:02.881Z", "2025-01-06T08:22:02.881+05:30"),
            ("basic_week_date_time", "2025W021T025202.881Z", "2025W021T082202.881+0530"),
            (
                "e EEE EEEE a kk K A n",
                "2 Mon Monday AM 02 2 10322881 881000000",
                "2 Mon Monday AM 08 8 30122881 881000000",
            ),
            (
                "Q QQQ q VV z O xx XX xxx X Z",
                "1 Q1 1 Z Z GMT +0000 Z +00:00 Z +0000",
                "1 Q1 1 +05:30 +05:30 GMT+5:30 +0530 +0530 +05:30 +0530 +0530",
            ),
            (
                "ZZZZZ L LLL G yy y uuuu YYYY-'W'ww-e",
                "Z 1 Jan AD 25 2025 2025 2025-W02-2",
                "+05:30 1 Jan AD 25 2025 2025 2025-W02-2",
            ),
            ("DDD D W F S SS SSSS MMMMM HH'h'", "006 6 2 1 8 88 8810 J 02h", "006 6 2 1 8 88 8810 J 08h"),
            ("yyyy||MM", "2025", "2025"),
            // What is optional can end with the pattern.
            ("yyyy[-MM", "2025-01", "2025-01"),
        ] {
            let p = DateFormat::parse(f).unwrap();
            assert_eq!((p.write(ms, Zone::UTC).as_str(), p.write(ms, east).as_str()), (utc, there), "{f}");
        }
        assert_eq!(format_far(5164514510469427), "+165626-12-13T12:01:09.427Z");
        assert_eq!(format_far(i64::MAX), "+292278994-08-17T07:12:55.807Z");
        for f in ["nope", "qqqqqq", "yyyy'", "yyyy]", "{", ""] {
            assert!(DateFormat::parse(f).is_err(), "{f}");
        }
    }

    fn format_far(ms: i64) -> String {
        DateFormat::default().write(ms, Zone::UTC)
    }

    #[test]
    fn what_is_written_can_be_read() {
        let paris = Zone::parse("Europe/Paris").unwrap();
        for ms in [0, 1736131922881, 1719792000000, 951782400000, -86_400_000 * 400 + 5, 1735603200000] {
            for f in [
                "date_time",
                "week_date_time",
                "ordinal_date_time",
                "basic_week_date_time",
                "epoch_millis",
                "epoch_second",
                "yyyy-MM-dd HH:mm:ss.SSS",
                "dd/MMM/yyyy:hh:mm:ss.SSS a Z",
                "EEEE, d MMMM uuuu 'at' H:m:s SSS",
                "D yyyy A",
                "YYYY w e N",
                "strict_date_optional_time",
            ] {
                let p = DateFormat::parse(f).unwrap();
                for zone in [Zone::UTC, paris] {
                    let s = p.write(ms, zone);
                    assert_eq!(p.read(&s, false, zone), Some(ms.into()), "{f}: {s}");
                }
            }
        }
    }

    /// Neither what a column can hold nor what a request can say makes any of this fail.
    #[test]
    fn far_away() {
        let zones = [
            Zone::UTC,
            Zone::Fixed(50_400_000),
            Zone::Fixed(-43_200_000),
            Zone::parse("Asia/Tokyo").unwrap(),
        ];
        let formats = [
            "strict_date_optional_time||epoch_millis",
            "date_optional_time||epoch_second",
            "strict_date_optional_time_nanos",
            "yyyyyyyyyyyyyyyyyyy",
            "YYYY-ww-e",
            "date",
            "week_date",
            "ordinal_date",
            "EEEE d MMMM y G HH:mm:ss.SSSSSSSSS VV z O XXX A n N Q W F D",
        ];
        for f in formats {
            let f = DateFormat::parse(f).unwrap();
            for zone in zones {
                for ms in [i64::MIN, i64::MIN + 1, i64::MIN / 2, -1, 0, i64::MAX / 2, i64::MAX - 1, i64::MAX]
                {
                    f.write_fine(Fine { ms, rest: Fine::LAST }, zone);
                    let s = f.write(ms, zone);
                    f.read(&s, true, zone);
                    f.math(&format!("{s}||+1M/M"), ms, true, zone);
                }
                for s in [
                    "9999999999999999999",
                    "9223372036854775807",
                    "-9223372036854775808",
                    "999999999",
                    "-999999999-01-01",
                    "+999999999-12-31",
                    "999999999-W53-7",
                    "999999999-366",
                    "1e400",
                    "-0",
                    "٣",
                ] {
                    for up in [false, true] {
                        f.read(s, up, zone);
                        f.math(s, i64::MAX, up, zone);
                        f.math(&format!("{s}||-9223372036854775807y/y"), i64::MIN, up, zone);
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_since_1970() {
        let read = |f: &str, s: &str, up| DateFormat::parse(f).unwrap().read(s, up, Zone::UTC);
        let (ms, s) = ("epoch_millis", "epoch_second");
        for (f, text, up, want) in [
            (ms, "7", false, Some((7, 0))),
            (ms, "7", true, Some((7, 999_999))),
            (ms, "7.5", true, Some((7, 500_000))),
            (ms, "7.000001", false, Some((7, 1))),
            (ms, "7.0000001", false, None),
            (ms, "-7.25", false, Some((-8, 750_000))),
            (ms, "-7", false, Some((-7, 0))),
            (s, "7", false, Some((7000, 0))),
            (s, "7", true, Some((7999, 999_999))),
            (s, "7.123456789", false, Some((7123, 456_789))),
            (s, "-7.25", false, Some((-7250, 0))),
            (s, "-7.000000001", false, Some((-7001, 999_999))),
        ] {
            let t = read(f, text, up);
            assert_eq!(t, want.map(|(ms, rest)| Fine { ms, rest }), "{f}: {text} {up}");
            if let Some(t) = t.filter(|_| !up) {
                assert_eq!(DateFormat::parse(f).unwrap().write_fine(t, Zone::UTC), text, "{f}");
            }
        }
    }

    #[test]
    fn what_is_left_out() {
        let read = |f: &str, s: &str, up| {
            let t = DateFormat::parse(f).unwrap().math(s, 0, up, Zone::UTC)?;
            let whole = up && !s.contains("now") && !s.contains("||");
            assert_eq!(t.rest, if whole { Fine::LAST } else { 0 }, "{f}: {s}");
            Some(dates::format_ms(t.ms))
        };
        for (f, s, first, last) in [
            ("yyyy", "2024", "2024-01-01T00:00:00.000Z", "2024-01-01T23:59:59.999Z"),
            ("yyyy-MM", "2024-02", "2024-02-01T00:00:00.000Z", "2024-02-01T23:59:59.999Z"),
            ("dd/MM/yyyy", "05/03/2024", "2024-03-05T00:00:00.000Z", "2024-03-05T23:59:59.999Z"),
            ("yyyyMMddHH", "2024030507", "2024-03-05T07:00:00.000Z", "2024-03-05T07:59:59.999Z"),
            ("HH:mm", "10:30", "1970-01-01T10:30:00.000Z", "1970-01-01T10:30:59.999Z"),
            ("yyyy-MM-dd[ HH:mm]", "2024-03-05", "2024-03-05T00:00:00.000Z", "2024-03-05T23:59:59.999Z"),
            (
                "yyyy-MM-dd[ HH:mm]",
                "2024-03-05 07:01",
                "2024-03-05T07:01:00.000Z",
                "2024-03-05T07:01:59.999Z",
            ),
            ("MM/yyyy||yyyy", "2024", "2024-01-01T00:00:00.000Z", "2024-01-01T23:59:59.999Z"),
            ("yyyy", "2024||+1M/M", "2024-02-01T00:00:00.000Z", "2024-02-29T23:59:59.999Z"),
            ("yyyy", "now+1d", "1970-01-02T00:00:00.000Z", "1970-01-02T00:00:00.000Z"),
            ("weekyear_week", "2025-W01", "2024-12-30T00:00:00.000Z", "2024-12-30T23:59:59.999Z"),
        ] {
            assert_eq!(
                (read(f, s, false), read(f, s, true)),
                (Some(first.into()), Some(last.into())),
                "{f} {s}"
            );
        }
        for (f, s) in [
            ("yyyy", "2024-01"),
            ("dd/MM/yyyy", "31/02/2024"),
            ("dd/MM/yyyy", "1/2/2024"),
            ("yyyy-DDD", "2023-366"),
            ("HH:mm", "24:00"),
            ("weekyear_week", "2025-W53"),
            ("strict_date_optional_time", "1704067200000"),
            ("yyyy-MM-dd", "2024-03-05||+1x"),
        ] {
            assert_eq!(read(f, s, false), None, "{f} {s}");
        }
    }
}
