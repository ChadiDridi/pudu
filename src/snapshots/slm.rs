//! Snapshots by the clock: the policies of `_slm`.

use anyhow::Result;
use chrono::{Datelike, Duration as Days, NaiveDate};
use serde_json::{json, Map, Value};

use super::jobs::Job;
use super::make::{self, only, Spec};
use super::{repository, PATIENCE};
use crate::api::App;
use crate::dates::{format_ms, now_ms, parse_duration, to_utc};
use crate::error::EsError;
use crate::storage::date_name;

pub const POLICIES: &str = "slm_policy";
/// When each policy was carried out, and how that went.
pub const STATES: &str = "slm_state";
#[cfg(test)]
const DAY: i64 = 86_400_000;

/// When something is due.
#[derive(Debug, Clone, PartialEq)]
pub enum Schedule {
    Every(i64),
    Cron(Box<Cron>),
}

/// A cron expression as Elasticsearch has them: with seconds, and in UTC.
#[derive(Debug, Clone, PartialEq)]
pub struct Cron {
    /// Seconds, minutes and hours.
    time: [Vec<u32>; 3],
    days: Vec<u32>,
    /// `L`: the last day of the month.
    last: bool,
    months: Vec<u32>,
    /// 1 is Sunday.
    weekdays: Vec<u32>,
    years: Option<Vec<u32>>,
}

const MONTHS: [&str; 12] =
    ["JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC"];
const WEEKDAYS: [&str; 7] = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/// `*`, `5`, `1-5`, `*/10`, `3/20`, `MON-FRI`, and lists of these.
pub fn numbers(s: &str, from: u32, to: u32, names: &[&str]) -> Option<Vec<u32>> {
    let one = |s: &str| {
        let n = names.iter().position(|n| n.eq_ignore_ascii_case(s)).map(|n| n as u32 + from);
        n.or_else(|| s.parse().ok()).filter(|n| (from..=to).contains(n))
    };
    let mut out = Vec::new();
    for p in s.split(',') {
        let (range, step) = match p.split_once('/') {
            Some((r, s)) => (r, Some(s.parse::<u32>().ok().filter(|s| *s > 0)?)),
            None => (p, None),
        };
        let (a, b) = match range.split_once('-') {
            _ if range == "*" || range == "?" => (from, to),
            Some((a, b)) => (one(a)?, one(b)?),
            None => (one(range)?, if step.is_some() { to } else { one(range)? }),
        };
        let l: Vec<u32> = if a <= b { (a..=b).collect() } else { (a..=to).chain(from..=b).collect() };
        out.extend(l.into_iter().step_by(step.unwrap_or(1) as usize));
    }
    out.sort_unstable();
    out.dedup();
    Some(out)
}

impl Cron {
    fn parse(s: &str) -> Option<Cron> {
        let p: Vec<&str> = s.split_whitespace().collect();
        // One of the two has to be left open.
        if !(6..=7).contains(&p.len()) || (p[3] == "?") == (p[5] == "?") {
            return None;
        }
        let last = p[3] == "L";
        Some(Cron {
            time: [numbers(p[0], 0, 59, &[])?, numbers(p[1], 0, 59, &[])?, numbers(p[2], 0, 23, &[])?],
            days: if last { vec![] } else { numbers(p[3], 1, 31, &[])? },
            last,
            months: numbers(p[4], 1, 12, &MONTHS)?,
            weekdays: numbers(p[5], 1, 7, &WEEKDAYS)?,
            years: p
                .get(6)
                .filter(|y| **y != "*")
                .map(|y| numbers(y, 1970, 2199, &[]).ok_or(()))
                .transpose()
                .ok()?,
        })
    }

    fn has(&self, d: NaiveDate) -> bool {
        let last = || d.succ_opt().is_none_or(|n| n.month() != d.month());
        self.months.contains(&d.month())
            && self.weekdays.contains(&(d.weekday().num_days_from_sunday() + 1))
            && if self.last { last() } else { self.days.contains(&d.day()) }
            && self.years.as_ref().is_none_or(|y| y.contains(&(d.year() as u32)))
    }

    /// The first time after another one, both in milliseconds.
    fn after(&self, t: i64) -> Option<i64> {
        let first = to_utc(t).date_naive();
        for n in 0..366 * 8 {
            let d = first.checked_add_signed(Days::days(n))?;
            if !self.has(d) {
                continue;
            }
            let begin = d.and_hms_opt(0, 0, 0)?.and_utc().timestamp_millis();
            for h in &self.time[2] {
                for m in &self.time[1] {
                    let minute = begin + i64::from(h * 3600 + m * 60) * 1000;
                    if minute + 60_000 <= t {
                        continue;
                    }
                    if let Some(s) =
                        self.time[0].iter().map(|s| minute + i64::from(*s) * 1000).find(|x| *x > t)
                    {
                        return Some(s);
                    }
                }
            }
        }
        None
    }
}

impl Schedule {
    pub fn parse(s: &str) -> Result<Schedule, EsError> {
        let every = parse_duration(s).filter(|ms| *ms >= 60_000).map(Schedule::Every);
        every.or_else(|| Some(Schedule::Cron(Box::new(Cron::parse(s)?)))).ok_or_else(|| {
            let m = format!(
                "invalid schedule [{s}]: must be an interval such as [12h] or a cron expression with seconds, \
                 such as [0 30 1 * * ?] for 01:30 UTC every day"
            );
            EsError::bad("illegal_argument_exception", m)
        })
    }

    pub fn after(&self, t: i64) -> Option<i64> {
        match self {
            Schedule::Every(ms) => Some(t + ms),
            Schedule::Cron(c) => c.after(t),
        }
    }
}

/// Checks a policy.
pub fn check(app: &App, id: &str, b: &Value) -> Result<(), EsError> {
    let bad = |m: String| EsError::bad("illegal_argument_exception", m);
    if id.is_empty() || id.contains(|c: char| c.is_whitespace() || c == ',') || id.starts_with('_') {
        return Err(bad(format!("invalid policy name [{id}]")));
    }
    only(b, "slm", &["schedule", "name", "repository", "config", "retention"])?;
    let text =
        |k: &str| b[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| bad(format!("[{k}] is missing")));
    Schedule::parse(text("schedule")?)?;
    let repo = text("repository")?;
    make::check_name(repo, &name_for(text("name")?)?)?;
    if app.engine.state_get(super::REPOSITORIES, repo).is_none() {
        return Err(bad(format!("no such repository [{repo}]")));
    }
    Spec::parse(&b["config"])?;
    let r = &b["retention"];
    only(r, "retention", &["expire_after", "min_count", "max_count"])?;
    if !r["expire_after"].is_null() && r["expire_after"].as_str().and_then(parse_duration).is_none() {
        return Err(bad(format!("[expire_after] is not a duration: {}", r["expire_after"])));
    }
    for k in ["min_count", "max_count"] {
        if !r[k].is_null() && r[k].as_u64().is_none_or(|n| n == 0) {
            return Err(bad(format!("[{k}] must be a number above 0, not {}", r[k])));
        }
    }
    if r["min_count"].as_u64() > r["max_count"].as_u64() && !r["max_count"].is_null() {
        return Err(bad("[min_count] cannot be larger than [max_count]".into()));
    }
    Ok(())
}

/// A name with today's date, and something that makes it the only one.
fn name_for(pattern: &str) -> Result<String, EsError> {
    let n = date_name(pattern).map_err(|e| EsError::of(&e))?;
    Ok(format!("{n}-{:08x}", crate::entry::random() as u32))
}

fn number(v: &Value) -> i64 {
    v.as_i64().unwrap_or(0)
}

/// When a policy is due. What was missed while the server was off is made up for once.
fn next(p: &Value, state: &Value) -> Option<i64> {
    let s = Schedule::parse(p["policy"]["schedule"].as_str()?).ok()?;
    s.after(number(&p["modified_date_millis"]).max(number(&state["last"])))
}

/// The snapshots that a policy does not want to keep, given with the time they were made, the oldest
/// first.
fn expired(r: &Value, times: &[i64], now: i64) -> usize {
    let min = r["min_count"].as_u64().unwrap_or(0) as usize;
    let max = r["max_count"].as_u64().unwrap_or(u64::MAX) as usize;
    let age = r["expire_after"].as_str().and_then(parse_duration);
    let old = times.iter().take_while(|t| age.is_some_and(|a| now - **t > a)).count();
    old.min(times.len().saturating_sub(min)).max(times.len().saturating_sub(max))
}

impl App {
    fn policy_state(&self, id: &str) -> Value {
        self.engine.state_get(STATES, id).unwrap_or(json!({}))
    }

    /// Begins with the snapshots that are due.
    pub fn run_policies(&self) {
        let leads = self.engine.cluster().is_none_or(|c| c.is_sure());
        if !leads
            || self.engine.state_get("setting", "slm") == Some(json!(false))
            || self.jobs.running().is_some()
        {
            return;
        }
        let now = now_ms();
        for (id, p) in self.engine.state_list(POLICIES) {
            if next(&p, &self.policy_state(&id)).is_some_and(|t| t <= now) {
                // The others have their turn after this one.
                if let Err(e) = self.run_policy(&id, &p) {
                    eprintln!("error: snapshot policy {id}: {e:#}");
                }
                return;
            }
        }
    }

    /// Makes a snapshot as a policy wants it. Returns its name right away.
    pub fn run_policy(&self, id: &str, p: &Value) -> Result<String> {
        let p = &p["policy"];
        let name = name_for(p["name"].as_str().unwrap_or("snapshot"))?;
        let repo = p["repository"].as_str().unwrap_or_default();
        let mut spec = Spec::parse(&p["config"])?;
        if spec.metadata.is_null() {
            spec.metadata = json!({});
        }
        spec.metadata["policy"] = json!(id);
        let (id, retention) = (id.to_string(), p["retention"].clone());
        self.begin("create", repo, &name, PATIENCE, move |app, job| {
            let r = make::create(app, job, &spec);
            let mut s = app.policy_state(&id);
            s["last"] = json!(now_ms());
            let count = |s: &mut Value, k: &str, n: usize| s[k] = json!(number(&s[k]) + n as i64);
            let mut about = json!({"snapshot_name": job.snapshot, "start_time": job.begin, "time": now_ms()});
            match &r {
                Ok(_) => {
                    s["last_success"] = about;
                    count(&mut s, "taken", 1);
                    // Old ones are only deleted when there is a new one.
                    match expire(app, job, &id, &retention) {
                        Ok(n) => count(&mut s, "deleted", n),
                        Err(e) => {
                            eprintln!("error: snapshot policy {id}: cannot delete old snapshots: {e:#}");
                            count(&mut s, "delete_failures", 1);
                        }
                    }
                }
                Err(e) => {
                    about["details"] = json!(EsError::of(e).reason);
                    s["last_failure"] = about;
                    count(&mut s, "failed", 1);
                }
            }
            // Another node may lead by now, and will do it again.
            if app.engine.state_get(POLICIES, &id).is_some() && job.go_on(app).is_ok() {
                app.keep(STATES, &id, &s)?;
            }
            r
        })?;
        Ok(name)
    }

    /// Deletes what the policies do not want to keep.
    pub fn expire_snapshots(&self) -> Result<()> {
        let l = self.engine.state_list(POLICIES);
        let job = self.begin("expire", "*", "*", PATIENCE, move |app, job| {
            job.ready();
            for (id, p) in &l {
                let n = expire_in(
                    app,
                    p["policy"]["repository"].as_str().unwrap_or(""),
                    id,
                    &p["policy"]["retention"],
                )?;
                if n > 0 {
                    let mut s = app.policy_state(id);
                    s["deleted"] = json!(number(&s["deleted"]) + n as i64);
                    app.keep(STATES, id, &s)?;
                }
            }
            Ok(json!({"acknowledged": true}))
        })?;
        job.wait(true).unwrap_or(Ok(Value::Null))?;
        Ok(())
    }

    pub fn show_policy(&self, id: &str, p: &Value) -> Value {
        let s = self.policy_state(id);
        let mut v = p.clone();
        for k in ["last_success", "last_failure"] {
            if s[k].is_object() {
                v[k] = s[k].clone();
                v[k]["time_string"] = json!(format_ms(number(&s[k]["time"])));
            }
        }
        if let Some(t) = next(p, &s) {
            v["next_execution"] = json!(format_ms(t));
            v["next_execution_millis"] = json!(t);
        }
        v["stats"] = stats_of(id, &s).into();
        v
    }

    pub fn policy_stats(&self) -> Value {
        let l: Vec<Map<String, Value>> =
            self.engine.state_list(POLICIES).keys().map(|id| stats_of(id, &self.policy_state(id))).collect();
        let sum = |k: &str| l.iter().map(|s| number(&s[k])).sum::<i64>();
        json!({
            "retention_runs": 0, "retention_failed": 0, "retention_timed_out": 0, "retention_deletion_time": "0s",
            "retention_deletion_time_millis": 0, "total_snapshots_taken": sum("snapshots_taken"),
            "total_snapshots_failed": sum("snapshots_failed"), "total_snapshots_deleted": sum("snapshots_deleted"),
            "total_snapshot_deletion_failures": sum("snapshot_deletion_failures"), "policy_stats": l,
        })
    }
}

fn stats_of(id: &str, s: &Value) -> Map<String, Value> {
    let v = json!({
        "policy": id, "snapshots_taken": number(&s["taken"]), "snapshots_failed": number(&s["failed"]),
        "snapshots_deleted": number(&s["deleted"]), "snapshot_deletion_failures": number(&s["delete_failures"]),
    });
    v.as_object().cloned().unwrap_or_default()
}

fn expire(app: &App, job: &Job, id: &str, r: &Value) -> Result<usize> {
    expire_in(app, &job.repository, id, r)
}

fn expire_in(app: &App, repo: &str, id: &str, r: &Value) -> Result<usize> {
    if !r.is_object() {
        return Ok(0);
    }
    let repo = repository(app, repo)?;
    repo.check_writable()?;
    let all = repo.summaries(&app.jobs.cache)?;
    let own: Vec<_> = all.iter().filter(|s| s["metadata"]["policy"] == *id).cloned().collect();
    let times: Vec<i64> = own.iter().map(|s| number(&s["start_time_in_millis"])).collect();
    let now = now_ms();
    let n = expired(r, &times, now);
    if n > 0 {
        repo.remove(&all, &own[..n], now)?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dates::parse_iso;

    #[test]
    fn schedules() {
        let next = |s: &str, t: &str| {
            Schedule::parse(s).unwrap().after(parse_iso(t).unwrap()).map(format_ms).unwrap_or_default()
        };
        let at = "2026-12-26T01:30:00Z";
        assert_eq!(next("0 30 1 * * ?", at), "2026-12-27T01:30:00.000Z");
        assert_eq!(next("0 30 1 * * ?", "2026-12-26T01:29:59Z"), "2026-12-26T01:30:00.000Z");
        // The 26th is a Saturday.
        assert_eq!(next("0 0 3 ? * MON-FRI", at), "2026-12-28T03:00:00.000Z");
        assert_eq!(next("0 0 3 ? * 7", at), "2026-12-26T03:00:00.000Z");
        assert_eq!(next("0 0 0 L * ?", "2027-02-01T00:00:00Z"), "2027-02-28T00:00:00.000Z");
        assert_eq!(next("0 0 0 29 2 ?", at), "2028-02-29T00:00:00.000Z");
        assert_eq!(next("0 0/20 * * * ?", "2026-12-26T01:41:00Z"), "2026-12-26T02:00:00.000Z");
        assert_eq!(next("10,20 5 23 * * ?", "2026-12-31T23:05:10Z"), "2026-12-31T23:05:20.000Z");
        assert_eq!(next("0 0 0 1 1 ? 2030", at), "2030-01-01T00:00:00.000Z");
        assert_eq!(next("0 0 0 1 1 ? 2020", at), "");
        assert_eq!(next("12h", at), "2026-12-26T13:30:00.000Z");
        for s in [
            "",
            "30 1 * * *",
            "0 30 1 * * *",
            "0 30 25 * * ?",
            "0 0 0 1W * ?",
            "5s",
            "0 0 0 ? * ?",
            "0 0/0 * * * ?",
        ] {
            assert!(Schedule::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn what_expires() {
        let times: Vec<i64> = (0..10).map(|d| d * DAY).collect();
        let now = 9 * DAY + 5;
        let n = |r: Value| expired(&r, &times, now);
        assert_eq!(n(json!({})), 0);
        assert_eq!(n(json!({"expire_after": "3d"})), 7);
        assert_eq!(n(json!({"expire_after": "3d", "min_count": 5})), 5);
        assert_eq!(n(json!({"max_count": 4})), 6);
        assert_eq!(n(json!({"expire_after": "30d", "max_count": 8})), 2);
        assert_eq!(n(json!({"expire_after": "1m", "min_count": 20})), 0);
    }

    #[test]
    fn missed_while_off() {
        let p = json!({"modified_date_millis": 0, "policy": {"schedule": "1d"}});
        assert_eq!(next(&p, &json!({})), Some(DAY));
        assert_eq!(next(&p, &json!({"last": 40 * DAY})), Some(41 * DAY));
    }
}
