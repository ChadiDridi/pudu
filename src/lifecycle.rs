//! What happens to indices as they age: lifecycle policies (ILM), the retention of data streams,
//! and the `[[retention]]` rules of `pudu.toml`.
//!
//! Nothing is changed here. Each run looks at the indices and returns the API requests that
//! bring them where they should be, so that a cluster can carry them out on every node.

use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use crate::dates::{self, parse_duration};
use crate::error::EsError;
use crate::shards::read::{stats, Stat};
use crate::storage::{blocks, glob, setting, Engine, Idx};

/// A request to make, and why.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub method: &'static str,
    pub path: String,
    pub body: Value,
    pub why: String,
}

/// One condition of a rollover.
pub struct Condition {
    /// `[max_docs: 1000]`
    pub text: String,
    pub met: bool,
    min: bool,
}

const PHASES: [&str; 5] = ["hot", "warm", "cold", "frozen", "delete"];

/// `50gb`, `100mb`, `1024b`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim().to_ascii_lowercase();
    let at = s.find(|c: char| !c.is_ascii_digit() && c != '.')?;
    let n: f64 = s[..at].parse().ok()?;
    let shift = match &s[at..] {
        "b" => 0,
        "k" | "kb" => 10,
        "m" | "mb" => 20,
        "g" | "gb" => 30,
        "t" | "tb" => 40,
        _ => return None,
    };
    Some((n * (1u64 << shift) as f64) as u64)
}

/// Checks each rollover condition against an index.
pub fn conditions(i: &Idx, stats: &Stat, c: &Value) -> Result<Vec<Condition>> {
    let mut out = Vec::new();
    let Some(c) = c.as_object().filter(|c| !c.is_empty()) else {
        return Ok(out);
    };
    // Those about one shard are about the average one.
    let parts = i.groups().map_or(1, |g| g.len() as u64);
    let age = dates::now_ms() - i.created;
    for (k, v) in c {
        let text = crate::event::display(v);
        let bad = || EsError::bad("illegal_argument_exception", format!("bad rollover condition [{k}: {v}]"));
        let (min, what) = match k.split_once('_') {
            Some(("max", w)) => (false, w),
            Some(("min", w)) => (true, w),
            _ => return Err(bad().into()),
        };
        let met = match what {
            "age" => age >= parse_duration(&text).ok_or_else(bad)?,
            "docs" => stats.docs >= text.parse::<u64>().map_err(|_| bad())?,
            "primary_shard_docs" => stats.docs / parts >= text.parse::<u64>().map_err(|_| bad())?,
            "size" => stats.bytes >= parse_size(&text).ok_or_else(bad)?,
            "primary_shard_size" => stats.bytes / parts >= parse_size(&text).ok_or_else(bad)?,
            _ => return Err(bad().into()),
        };
        out.push(Condition { text: format!("[{k}: {text}]"), met, min });
    }
    Ok(out)
}

/// Whether to roll over: every `min_` and at least one `max_` condition is met.
pub fn fulfilled(c: &[Condition]) -> bool {
    c.iter().filter(|c| c.min).all(|c| c.met)
        && (c.iter().all(|c| c.min) || c.iter().any(|c| !c.min && c.met))
}

pub fn policy_of(i: &Idx) -> Option<String> {
    setting(&i.settings.read(), "lifecycle.name")?.as_str().filter(|n| !n.is_empty()).map(str::to_string)
}

/// What is remembered about an index between runs.
fn progress(i: &Idx) -> Map<String, Value> {
    setting(&i.settings.read(), "pudu.ilm").and_then(Value::as_object).cloned().unwrap_or_default()
}

/// When an index started to age: when it was rolled over, or created.
fn birth(i: &Idx, p: &Map<String, Value>) -> i64 {
    let origin = setting(&i.settings.read(), "lifecycle.origination_date")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.parse().ok()));
    origin.or_else(|| p.get("rolled")?.as_i64()).unwrap_or(i.created)
}

fn min_age(phase: &Value) -> i64 {
    phase["min_age"].as_str().and_then(parse_duration).unwrap_or(0)
}

fn save(i: &Idx, p: Map<String, Value>) -> Job {
    let body = json!({ "pudu.ilm": p });
    Job { method: "PUT", path: format!("/{}/_settings", i.name), body, why: String::new() }
}

/// The next steps of an index with a policy. An error is something the user has to fix.
fn step(e: &Engine, i: &Arc<Idx>, name: &str, now: i64) -> Result<Vec<Job>, String> {
    let Some(policy) = e.state_get("ilm_policy", name) else {
        return Err(format!("policy [{name}] does not exist"));
    };
    // Somebody wants that it stays as it is.
    i.check(blocks::CHANGE).map_err(|e| e.reason)?;
    let phases = &policy["policy"]["phases"];
    let mut p = progress(i);
    let stream = e.stream_of(&i.name);
    let is_target = |t: &str| e.existing_target(t).ok().flatten().is_some_and(|x| x.name == i.name);
    let job = |method, path: String, body, why: &str| Job { method, path, body, why: why.to_string() };
    if let (Some(roll), None) = (phases["hot"]["actions"].get("rollover"), p.get("rolled")) {
        let alias = setting(&i.settings.read(), "lifecycle.rollover_alias").map(crate::event::display);
        let Some(target) = stream.clone().or(alias) else {
            return Err(format!(
                "setting [index.lifecycle.rollover_alias] for index [{}] is empty or not defined",
                i.name
            ));
        };
        if is_target(&target) {
            let st = one(e, i).map_err(|e| e.to_string())?;
            let met = conditions(i, &st, roll).map_err(|e| e.to_string())?;
            if !fulfilled(&met) || st.docs == 0 {
                return Ok(vec![]);
            }
            let why = met.iter().filter(|c| c.met).map(|c| c.text.as_str()).collect::<Vec<_>>().join(" ");
            return Ok(vec![job("POST", format!("/{target}/_rollover"), json!({}), &why)]);
        }
        // Somebody else moved the alias on.
        p.insert("rolled".into(), json!(now));
        return Ok(vec![save(i, p)]);
    }
    let age = now - birth(i, &p);
    let mut out = Vec::new();
    let mut done: Vec<Value> = p.get("done").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut current = p.get("phase").and_then(Value::as_str).unwrap_or("").to_string();
    for phase in PHASES.iter().filter(|n| phases.get(**n).is_some_and(|p| age >= min_age(p))) {
        for (action, o) in phases[*phase]["actions"].as_object().into_iter().flatten() {
            let key = json!(format!("{phase}.{action}"));
            if done.contains(&key) {
                continue;
            }
            let why = format!("policy {name}, phase {phase}");
            match action.as_str() {
                "delete" => {
                    // The index being written to has to be rolled over first.
                    if stream.as_deref().is_some_and(is_target) || i.is_spared(now) {
                        continue;
                    }
                    return Ok(vec![job("DELETE", format!("/{}", i.name), Value::Null, &why)]);
                }
                // Not as long as something writes to it, or nobody can read it.
                "readonly" if stream.as_deref().is_some_and(is_target) => continue,
                "forcemerge" if i.is_closed() => continue,
                "readonly" => out.push(job("PUT", format!("/{}/_block/write", i.name), Value::Null, &why)),
                "forcemerge" => {
                    let n = o["max_num_segments"].as_u64().unwrap_or(1);
                    let path = format!("/{}/_forcemerge?max_num_segments={n}", i.name);
                    out.push(job("POST", path, Value::Null, &why));
                }
                // About shards, node roles and snapshots, which there are none of.
                _ => {}
            }
            done.push(key);
        }
        if current != *phase {
            current = phase.to_string();
            p.insert("phase".into(), json!(current));
            p.insert("since".into(), json!(now));
        }
    }
    p.insert("done".into(), Value::Array(done));
    if p != progress(i) && (p.len() > 1 || !p["done"].as_array().is_some_and(Vec::is_empty)) {
        out.push(save(i, p));
    }
    Ok(out)
}

fn one(e: &Engine, i: &Arc<Idx>) -> Result<Stat> {
    Ok(stats(e, std::slice::from_ref(i))?.remove(0))
}

/// Rollover for streams that only say how long to keep data.
fn auto_rollover(keep: Option<i64>) -> Value {
    const DAY: i64 = 86_400_000;
    let age = match keep {
        Some(k) if k <= DAY => "1h",
        Some(k) if k <= 14 * DAY => "1d",
        Some(k) if k <= 90 * DAY => "7d",
        _ => "30d",
    };
    json!({"max_age": age, "max_primary_shard_size": "50gb", "max_primary_shard_docs": 200_000_000})
}

pub fn check_retention(v: &Value) -> Result<()> {
    match v.get("data_retention") {
        Some(r) if r.as_str().and_then(parse_duration).is_none() => {
            let m = format!("failed to parse [data_retention] with value [{r}]");
            Err(EsError::bad("illegal_argument_exception", m).into())
        }
        _ => Ok(()),
    }
}

/// Everything that is due now.
pub fn jobs(e: &Engine, now: i64) -> Result<Vec<Job>> {
    let mut out = Vec::new();
    if e.state_get("setting", "ilm") != Some(json!(false)) {
        for i in e.all().into_iter().filter(|i| !i.is_restoring()) {
            let Some(name) = policy_of(&i) else { continue };
            // An error shows in `_ilm/explain`.
            out.extend(step(e, &i, &name, now).unwrap_or_default());
        }
    }
    for (name, d) in e.state_list("data_stream") {
        let l = &d["lifecycle"];
        if !l.is_object() || l["enabled"] == false {
            continue;
        }
        let list: Vec<Arc<Idx>> =
            e.stream(&name).unwrap_or_default().iter().filter_map(|i| e.index(i)).collect();
        // A policy wins over the simpler setting.
        let ours = |l: &Arc<Idx>| policy_of(l).is_none() && !l.is_restoring();
        let Some((last, older)) = list.split_last().filter(|(l, _)| ours(l)) else {
            continue;
        };
        let stays = |i: &Idx| i.is_spared(now) || i.check(blocks::CHANGE).is_err();
        let keep = l["data_retention"].as_str().and_then(parse_duration);
        let st = one(e, last)?;
        let free = last.check(blocks::CHANGE).is_ok();
        if free && st.docs > 0 && fulfilled(&conditions(last, &st, &auto_rollover(keep))?) {
            let why = "data stream lifecycle".to_string();
            out.push(Job { method: "POST", path: format!("/{name}/_rollover"), body: json!({}), why });
        }
        for i in older.iter().filter(|i| !stays(i)) {
            if keep.is_some_and(|k| now - birth(i, &progress(i)) > k) {
                let why = format!("data stream {name} keeps {}", l["data_retention"]);
                out.push(Job { method: "DELETE", path: format!("/{}", i.name), body: Value::Null, why });
            }
        }
    }
    retention(e, now, &mut out)?;
    let mut seen: Vec<(&str, String)> = Vec::new();
    out.retain(|j| {
        let k = (j.method, j.path.clone());
        let new = !seen.contains(&k);
        seen.push(k);
        new
    });
    Ok(out)
}

/// The rules of the configuration file.
fn retention(e: &Engine, now: i64, out: &mut Vec<Job>) -> Result<()> {
    const DAY: i64 = 86_400_000;
    for r in &e.cfg.retention {
        let mut list = Vec::new();
        let max_age = r.max_age.as_deref().and_then(parse_duration);
        let fits = |i: &Arc<Idx>| glob(&r.pattern, e.stream_of(&i.name).as_deref().unwrap_or(&i.name));
        let stays = |i: &Idx| i.is_spared(now) || i.check(blocks::CHANGE).is_err();
        let all: Vec<Arc<Idx>> = e.all().into_iter().filter(|i| fits(i) && !stays(i)).collect();
        for (st, i) in stats(e, &all)?.into_iter().zip(all) {
            let stream = e.stream_of(&i.name);
            // What a data stream writes to cannot be deleted, so it is replaced early enough.
            let writing = stream.as_ref().filter(|s| e.stream(s).is_some_and(|l| l.last() == Some(&i.name)));
            if let Some(s) = writing {
                let old = max_age.is_some_and(|a| now - i.created > (a / 10).max(DAY.min(a)));
                let big = r.max_size_mb.is_some_and(|m| st.bytes > (m << 20) / 10);
                if st.docs > 0 && (old || big) {
                    let why = format!("retention of {}", r.pattern);
                    out.push(Job { method: "POST", path: format!("/{s}/_rollover"), body: json!({}), why });
                }
            }
            list.push((st.newest.unwrap_or(i.created), (i, st.bytes), writing.is_some()));
        }
        list.sort_by_key(|(t, ..)| *t);
        let mut delete = |i: &Idx, why: String| {
            out.push(Job { method: "DELETE", path: format!("/{}", i.name), body: Value::Null, why });
        };
        if let Some(age) = max_age {
            // An index created recently may be about to receive old data: leave it alone.
            let old = |t: i64, i: &Idx| t < now - age && i.created < now - age.min(DAY);
            for (_, (i, _), _) in list.iter().filter(|(t, i, w)| !w && old(*t, &i.0)) {
                delete(i, format!("older than {}", r.max_age.as_deref().unwrap_or_default()));
            }
            list.retain(|(t, i, w)| *w || !old(*t, &i.0));
        }
        if let Some(max) = r.max_size_mb {
            let mut total: u64 = list.iter().map(|(_, i, _)| i.1).sum();
            // The newest index is being written to and always stays.
            let n = list.len().saturating_sub(1);
            for (_, (i, bytes), _) in list.iter().take(n).filter(|x| !x.2) {
                if total <= max << 20 {
                    break;
                }
                total -= bytes;
                delete(i, format!("{} is larger than {max} MB", r.pattern));
            }
        }
    }
    Ok(())
}

/// `2.5d`, the way Elasticsearch writes it.
fn show_age(ms: i64) -> String {
    for (u, n) in [("d", 86_400_000), ("h", 3_600_000), ("m", 60_000), ("s", 1000)] {
        if ms >= n {
            let v = format!("{:.2}", ms as f64 / n as f64);
            return format!("{}{u}", v.trim_end_matches('0').trim_end_matches('.'));
        }
    }
    format!("{ms}ms")
}

/// Whether a policy wants that something else is written to at some time.
fn rolls(e: &Engine, policy: &str) -> bool {
    let p = e.state_get("ilm_policy", policy).unwrap_or_default();
    p["policy"]["phases"]["hot"]["actions"].get("rollover").is_some()
}

/// The answer of `_ilm/explain` for one index.
pub fn explain(e: &Engine, i: &Arc<Idx>) -> Value {
    let Some(name) = policy_of(i) else {
        return json!({"index": i.name, "managed": false});
    };
    let now = dates::now_ms();
    let p = progress(i);
    let start = birth(i, &p);
    let mut o = json!({
        "index": i.name, "managed": true, "policy": name, "index_creation_date_millis": i.created,
        "time_since_index_creation": show_age(now - i.created), "lifecycle_date_millis": start,
        "age": show_age(now - start), "phase": p.get("phase").unwrap_or(&json!("hot")),
        "phase_time_millis": p.get("since").unwrap_or(&json!(i.created)),
    });
    let (action, step) = match step(e, i, &name, now) {
        Err(m) => {
            o["step_info"] = json!({"type": "illegal_argument_exception", "reason": m});
            ("rollover", "ERROR")
        }
        Ok(j) if !j.is_empty() => ("pending", "pending"),
        Ok(_) if p.get("rolled").is_none() && rolls(e, &name) => ("rollover", "check-rollover-ready"),
        Ok(_) => ("complete", "complete"),
    };
    o["action"] = json!(action);
    o["step"] = json!(step);
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_ages() {
        assert_eq!(parse_size("50gb"), Some(50 << 30));
        assert_eq!(parse_size("1.5kb"), Some(1536));
        assert_eq!(parse_size("5 apples"), None);
        assert_eq!(show_age(90_000), "1.5m");
        assert_eq!(show_age(86_400_000 * 3), "3d");
        assert!(check_retention(&json!({"data_retention": "7d"})).is_ok());
        assert!(check_retention(&json!({"data_retention": "week"})).is_err());
    }

    #[test]
    fn when_to_roll_over() {
        let c = |met, min| Condition { text: String::new(), met, min };
        assert!(fulfilled(&[]));
        assert!(fulfilled(&[c(true, false), c(false, false)]));
        assert!(!fulfilled(&[c(false, false)]));
        assert!(!fulfilled(&[c(true, false), c(false, true)]));
    }
}
