//! When something is to be done, as the plugins of Logstash have it: `*/5 * * * *`, with seconds in front,
//! with a time zone behind, or `every 10s`.

use anyhow::{Context, Result};
use chrono::{Datelike, Days};

use crate::dates::{parse_duration, to_utc, Zone};
use crate::snapshots::slm::numbers;

#[derive(Debug, Clone)]
pub enum Times {
    Every(i64),
    Cron(Box<Cron>),
}

#[derive(Debug, Clone)]
pub struct Cron {
    seconds: Vec<u32>,
    minutes: Vec<u32>,
    hours: Vec<u32>,
    days: Vec<u32>,
    months: Vec<u32>,
    /// 0 is Sunday.
    weekdays: Vec<u32>,
    /// If both are limited, one of them is enough.
    either: bool,
    zone: Zone,
}

const MONTHS: [&str; 12] =
    ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

impl Cron {
    fn parse(s: &str) -> Option<Cron> {
        let mut p: Vec<&str> = s.split_whitespace().collect();
        let mut zone = Zone::UTC;
        if let Some(z) =
            p.last().filter(|z| z.len() > 3 && !z.contains([',', '*'])).and_then(|z| Zone::parse(z))
        {
            zone = z;
            p.pop();
        }
        if p.len() == 5 {
            p.insert(0, "0");
        }
        let [s, m, h, d, mo, w] = p[..] else { return None };
        let mut weekdays = numbers(w, 0, 7, &WEEKDAYS)?;
        if weekdays.contains(&7) {
            weekdays.insert(0, 0);
        }
        Some(Cron {
            seconds: numbers(s, 0, 59, &[])?,
            minutes: numbers(m, 0, 59, &[])?,
            hours: numbers(h, 0, 23, &[])?,
            days: numbers(d, 1, 31, &[])?,
            months: numbers(mo, 1, 12, &MONTHS)?,
            weekdays,
            either: !d.starts_with('*') && !w.starts_with('*'),
            zone,
        })
    }

    fn after(&self, t: i64) -> Option<i64> {
        let first = to_utc(self.zone.to_local(t)).date_naive();
        for n in 0..366 * 8 {
            let d = first.checked_add_days(Days::new(n))?;
            let (day, week) =
                (self.days.contains(&d.day()), self.weekdays.contains(&d.weekday().num_days_from_sunday()));
            if !self.months.contains(&d.month()) || !(day && week || self.either && (day || week)) {
                continue;
            }
            let begin = d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
            for h in &self.hours {
                for m in &self.minutes {
                    let minute = begin + i64::from(h * 3600 + m * 60) * 1000;
                    if self.zone.from_local(minute) + 60_000 <= t {
                        continue;
                    }
                    let times =
                        self.seconds.iter().map(|s| self.zone.from_local(minute + i64::from(*s) * 1000));
                    if let Some(x) = { times }.find(|x| *x > t) {
                        return Some(x);
                    }
                }
            }
        }
        None
    }
}

impl Times {
    pub fn parse(s: &str) -> Result<Times> {
        let every = s.trim().strip_prefix("every ").unwrap_or(s);
        let ms = parse_duration(&every.replace(' ', "")).filter(|ms| *ms >= 100);
        ms.map(Times::Every).or_else(|| Some(Times::Cron(Box::new(Cron::parse(s)?)))).with_context(|| {
            format!("'{s}' is no schedule. Expected one such as '*/5 * * * *', or 'every 10s'")
        })
    }

    /// The next time, both in milliseconds.
    pub fn after(&self, t: i64) -> Option<i64> {
        match self {
            Times::Every(ms) => Some(t + ms),
            Times::Cron(c) => c.after(t),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::{format_ms, parse_iso};

    #[test]
    fn crons() {
        for (s, from, to) in [
            ("* * * * *", "2026-03-01T10:00:00Z", "2026-03-01T10:01:00.000Z"),
            ("*/10 * * * * *", "2026-03-01T10:00:51Z", "2026-03-01T10:01:00.000Z"),
            ("30 4 * * MON-FRI", "2026-02-28T10:00:00Z", "2026-03-02T04:30:00.000Z"),
            ("0 0 * * 7", "2026-02-27T10:00:00Z", "2026-03-01T00:00:00.000Z"),
            // The 13th, or a Friday.
            ("0 0 13 * 5", "2026-01-02T00:00:00Z", "2026-01-09T00:00:00.000Z"),
            ("0 9 * * * Europe/Paris", "2026-07-01T07:00:00Z", "2026-07-02T07:00:00.000Z"),
            ("0 9 * * * +02:00", "2026-07-01T06:00:00Z", "2026-07-01T07:00:00.000Z"),
            // There is no such hour on this day.
            ("30 2 * * * Europe/Paris", "2026-03-28T12:00:00Z", "2026-03-29T01:00:00.000Z"),
            ("every 10s", "2026-03-01T10:00:51Z", "2026-03-01T10:01:01.000Z"),
            ("5m", "2026-03-01T10:00:00Z", "2026-03-01T10:05:00.000Z"),
        ] {
            let n = Times::parse(s).unwrap().after(parse_iso(from).unwrap()).unwrap();
            assert_eq!(format_ms(n), to, "{s}");
        }
        for bad in ["", "* * * *", "60 * * * *", "* * * * * * *", "soon", "* * 0 * *", "* * * * * Mars/Base"]
        {
            assert!(Times::parse(bad).is_err(), "{bad}");
        }
        assert!(Times::parse("0 0 31 2 *").unwrap().after(0).is_none());
    }
}
