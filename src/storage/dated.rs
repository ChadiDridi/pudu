//! Names with dates in them, which are filled in when they are used: `<logs-{now/d}>`, or
//! `<logs-{now/M{yyyy.MM|+01:00}}-000001>` with a format and a time zone. Made after the rules of Elasticsearch 7.10,
//! which was under the Apache license.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Result;
use serde_json::{json, Map, Value};

use super::Idx;
use crate::dates::{self, Zone};
use crate::entry;
use crate::error::EsError;
use crate::formats::DateFormat;

/// From this `entry::LEVEL` on, the formats are those of fields, there are time zones and names of aliases with dates,
/// an index remembers the name that it was made with, and one that cannot get its aliases is not made.
pub const SINCE: u64 = 15;
/// The setting with the name that an index was made with, if there is a date in it.
pub const PROVIDED: &str = "provided_name";

/// Whether something else than what it says is meant by a name.
pub fn is_dated(name: &str) -> bool {
    name.len() > 1 && name.starts_with('<') && name.ends_with('>')
}

fn bad(m: String) -> anyhow::Error {
    EsError::bad("parse_exception", m).into()
}

/// A name with its dates filled in. Others stay as they are.
pub fn date_name(s: &str) -> Result<Cow<'_, str>> {
    if !is_dated(s) {
        return Ok(s.into());
    }
    if entry::level() < SINCE {
        return older(s, dates::now_ms()).map(Cow::from);
    }
    let rest = &s[1..];
    let wrong = |m: &str| Err(bad(format!("invalid dynamic name expression [{rest}]. {m}")));
    let (mut out, mut inside) = (String::new(), None::<String>);
    // Whether the format has begun, and whether the character before was a `\`.
    let (mut format, mut escaped) = (false, false);
    for (at, c) in s.chars().enumerate().skip(1).take(s.chars().count() - 2) {
        if c == '\\' && !escaped {
            escaped = true;
            continue;
        }
        let plain = std::mem::take(&mut escaped);
        match (&mut inside, c) {
            (None, '{') if !plain => inside = Some(String::new()),
            (None, '}') if !plain => {
                return wrong(&format!(
                    "invalid character at position [{at}]. `{{` and `}}` are reserved characters and should be \
                     escaped when used as part of the index name using `\\` (e.g. `\\{{text\\}}`)"
                ));
            }
            (None, c) => out.push(c),
            (Some(x), c) if plain && format => x.push(c),
            (Some(_), '{') if format => {
                return wrong(&format!("invalid character in placeholder at position [{at}]"));
            }
            (Some(x), '{') => {
                format = true;
                x.push(c);
            }
            (Some(x), '}') if format => {
                format = false;
                x.push(c);
            }
            (Some(x), '}') => {
                out.push_str(&fill(x)?);
                inside = None;
            }
            (Some(x), c) => x.push(c),
        }
    }
    if inside.is_some() {
        return wrong("date math placeholder is open ended");
    }
    if out.is_empty() {
        return Err(bad("nothing captured".into()));
    }
    Ok(out.into())
}

/// What `now/d{yyyy.MM|+01:00}` is now.
fn fill(x: &str) -> Result<String> {
    let wrong = |m: &str| Err(bad(format!("invalid dynamic name expression [{x}]. {m}")));
    let (math, format, zone) = match x.split_once('{') {
        None => (x, "uuuu.MM.dd", Zone::UTC),
        Some((math, f)) => {
            let Some(f) = f.strip_suffix('}') else {
                return wrong("missing closing `}` for date math format");
            };
            if f.is_empty() {
                return wrong("missing date format");
            }
            match f.split_once('|') {
                None => (math, f, Zone::UTC),
                Some((f, z)) => {
                    let m =
                        || EsError::bad("illegal_argument_exception", format!("Unknown time-zone ID: {z}"));
                    (math, f, Zone::parse(z).ok_or_else(m)?)
                }
            }
        }
    };
    let f = DateFormat::parse(format).map_err(|m| EsError::bad("illegal_argument_exception", m))?;
    let time = f.exactly_at(math, dates::now_ms(), false, zone);
    Ok(f.write_fine(time.ok_or_else(|| bad(why_not(math, &f, zone)))?, zone))
}

/// What is wrong with a date that cannot be read.
fn why_not(math: &str, f: &DateFormat, zone: Zone) -> String {
    let (date, ops) = match math.strip_prefix("now") {
        Some(ops) => ("now", ops),
        None => math.split_once("||").unwrap_or((math, "")),
    };
    if date.is_empty() {
        return "cannot parse empty datetime".into();
    }
    if date != "now" && f.exactly(date, false, zone).is_none() {
        let m = format!("failed to parse date field [{date}] with format [{}]", f.pattern());
        return format!("{m}: [{m}]");
    }
    dates::wrong_math(ops).unwrap_or_else(|| format!("[{math}] is out of range"))
}

/// How versions before 0.27 did that, which did not know time zones and had other formats.
fn older(s: &str, now: i64) -> Result<String> {
    let bad = || EsError::bad("invalid_index_name_exception", format!("bad date math in [{s}]"));
    let mut out = String::new();
    let mut rest = &s[1..s.len() - 1];
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let mut depth = 0;
        let end = rest[i..].find(|c| {
            depth += i32::from(c == '{') - i32::from(c == '}');
            depth == 0
        });
        let body = &rest[i + 1..i + end.ok_or_else(bad)?];
        let (math, format) = match body.split_once('{') {
            Some((m, f)) => (m, f.trim_end_matches('}').split('|').next().unwrap_or("")),
            None => (body, "yyyy.MM.dd"),
        };
        let t = dates::parse_math(math, now, false).ok_or_else(bad)?;
        out.push_str(&dates::to_utc(t).format(&dates::joda_to_chrono(format)).to_string());
        rest = &rest[i + end.unwrap_or(0) + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Before version 0.27, an alias got the name that `_rollover` was asked for, with the date not filled in. So it led
/// nowhere, and could not be changed any more. This gives it the index that was made.
pub fn fill_in(aliases: &mut BTreeMap<String, Map<String, Value>>, indices: &[Arc<Idx>]) {
    for t in aliases.values_mut() {
        // No index has a name that begins with `<`.
        while let Some(name) = t.keys().find(|n| is_dated(n)).cloned() {
            let options = t.shift_remove(&name);
            let made = |i: &&Arc<Idx>| older(&name, i.created).is_ok_and(|n| n == i.name);
            if let Some(i) = indices.iter().find(made) {
                t.entry(i.name.clone()).or_insert_with(|| options.unwrap_or_default());
            }
        }
    }
}

/// The name that follows: `logs-1` is followed by `logs-000002`, and `<logs-{now/d}-1>` by `<logs-{now/d}-000002>`.
pub fn following(name: &str) -> Result<String> {
    let now = date_name(name)?;
    let (rest, end) = match is_dated(name) {
        true => (&name[..name.len() - 1], ">"),
        false => (name, ""),
    };
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (base, n) = rest.rsplit_once('-').map_or((None, rest), |(base, n)| (Some(base), n));
    match base {
        Some(base) if number(n) => {
            Ok(format!("{base}-{:06}{end}", n.parse::<u64>().unwrap_or(0).saturating_add(1)))
        }
        // The number is that of a date.
        _ if now.rsplit_once('-').is_some_and(|(_, n)| number(n)) => {
            Err(EsError::bad("number_format_exception", format!("For input string: \"{n}\"")).into())
        }
        _ => {
            let m = format!("index name [{name}] does not match pattern '^.*-\\d+$'");
            Err(EsError::bad("illegal_argument_exception", m).into())
        }
    }
}

/// No index has a name like this, and nobody should get fewer of them without hearing that.
pub fn check_start(name: &str) -> Result<(), EsError> {
    if !name.starts_with('_') {
        return Ok(());
    }
    let m = format!("Invalid index name [{name}], must not start with '_'.");
    let more = Map::from_iter([("index".to_string(), json!(name))]);
    Err(EsError::bad("invalid_index_name_exception", m).with(more))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::{setting, AliasAction, Check, Engine, Op, ROLLS};
    use super::*;
    use crate::config::Config;

    /// On Thursday, December 31 in 2026, at 22:30.
    const NOW: i64 = 1_798_756_200_000;

    fn at<R>(level: u64, f: impl FnOnce() -> R) -> R {
        entry::run(1, NOW, level, f).unwrap()
    }

    #[test]
    fn names() {
        for (name, now) in [
            ("logs", "logs"),
            ("<logs", "<logs"),
            ("<logs>", "logs"),
            ("<logs-{now/d}>", "logs-2026.12.31"),
            ("<logs-{now/M}-000001>", "logs-2026.12.01-000001"),
            ("<{now/d{yyyy}}-{now{HH:mm}}-x>", "2026-22:30-x"),
            ("<a-{now-1d/d{yyyy-MM-dd}}>", "a-2026-12-30"),
            // There it is the next year already.
            ("<a-{now/d{yyyy.MM.dd|+02:00}}>", "a-2027.01.01"),
            ("<a-{now/h{yyyy.MM.dd.HH|Asia/Tokyo}}>", "a-2027.01.01.07"),
            ("<a-{now/y{yyyy|Europe/Berlin}}>", "a-2026"),
            ("<a-{2024.02.10||/M{yyyy.MM.dd}}>", "a-2024.02.01"),
            ("<a-{now/d{yyyy.'x'MM}}>", "a-2026.x12"),
            ("<a-{now/s{epoch_second}}>", "a-1798756200"),
            (r"<a\{b\}\\-{now/y{yyyy}}>", r"a{b}\-2026"),
            (r"<a-{now\/M\{yyyy\|+02:00}\}>", "a-2027"),
            ("<ä-{now/y{yyyy}}-ö>", "ä-2026-ö"),
        ] {
            assert_eq!(at(SINCE, || date_name(name).unwrap().into_owned()), now, "{name}");
        }
        for (name, why) in [
            ("<>", "nothing captured"),
            ("<a-{}>", "cannot parse empty datetime"),
            ("<a-{||/d}>", "cannot parse empty datetime"),
            (
                "<a-{now/d>",
                "invalid dynamic name expression [a-{now/d>]. date math placeholder is open ended",
            ),
            (r"<a-{now/d{yyyy\}}>", r"expression [a-{now/d{yyyy\}}>]. date math placeholder is open ended"),
            ("<a-{now/d{yyyy}>", "expression [a-{now/d{yyyy}>]. date math placeholder is open ended"),
            ("<a-{now/d{yyyy{x}}}>", "invalid character in placeholder at position [14]"),
            ("<a-now/d}>", "invalid character at position [8]. `{` and `}` are reserved"),
            ("<a-{now/d{}}>", "expression [now/d{}]. missing date format"),
            ("<a-{now/d{yyyy}x}>", "expression [now/d{yyyy}x]. missing closing `}` for date math format"),
            ("<a-{nope}>", "failed to parse date field [nope] with format [uuuu.MM.dd]: [failed"),
            ("<a-{2024-02-10||/M}>", "failed to parse date field [2024-02-10] with format [uuuu.MM.dd]"),
            ("<a-{now/x}>", "unit [x] not supported for date math [/x]"),
            ("<a-{now+5}>", "truncated date math [+5]"),
            ("<a-{now/2d}>", "rounding `/` can only be used on single unit types [/2d]"),
            ("<a-{now-1d5}>", "operator not supported for date math [-1d5]"),
            ("<a-{now+999999999y}>", "[now+999999999y] is out of range"),
            ("<a-{now/d{yyyy|Nowhere}}>", "Unknown time-zone ID: Nowhere"),
            ("<a-{now/d{yyyyb}}>", "Invalid format: [yyyyb]"),
        ] {
            let e = at(SINCE, || date_name(name).unwrap_err());
            let e = EsError::of(&e);
            assert!(e.reason.contains(why) && e.status == 400, "{name}: {e:?}");
        }
        // What was written for older versions.
        for (name, now) in [
            ("<a-{now/d{yyyy.MM.dd|+02:00}}>", "a-2026.12.31"),
            ("<a-{now/d}-1>", "a-2026.12.31-1"),
            ("<a-{2020-02-03||/M{yyyy.MM}}>", "a-2020.02"),
            ("<>", ""),
        ] {
            assert_eq!(at(SINCE - 1, || date_name(name).unwrap().into_owned()), now, "{name}");
        }
    }

    fn engine(name: &str) -> (Engine, PathBuf) {
        let d = std::env::temp_dir().join(format!("pudu-dated-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap(), d)
    }

    /// The machine stopped when the next index was made, but no alias was for it.
    #[test]
    fn unfinished() {
        let (e, d) = engine("unfinished");
        let why = |r: Result<(String, String)>| EsError::of(&r.unwrap_err()).reason;
        e.create("r-1", &json!({"aliases": {"r": {"is_write_index": true}, "x": {}}})).unwrap();
        let half = |alias: &str, n: &str| e.create_from(n, &json!({}), n, json!({ROLLS: alias})).unwrap();
        let old = half("r", "r-000002");
        assert_eq!(e.rollover("r", None, &json!({})).unwrap(), ("r-1".into(), "r-000002".into()));
        assert_ne!(e.index("r-000002").unwrap().uuid, old.uuid);
        assert_eq!(e.existing_target("r").unwrap().unwrap().name, "r-000002");
        // Somebody else has made these, or uses them.
        e.create("r-000003", &json!({})).unwrap();
        assert!(why(e.rollover("r", None, &json!({}))).contains("already exists"));
        e.delete("r-000003").unwrap();
        half("x", "r-000003");
        assert!(why(e.rollover("r", None, &json!({}))).contains("already exists"));
        e.delete("r-000003").unwrap();
        let doc = Op::Index {
            id: Some("1".into()),
            source: "{}".into(),
            create: false,
            check: Check::default(),
            routing: None,
        };
        half("r", "r-000003").apply(vec![doc]).unwrap();
        assert!(why(e.rollover("r", None, &json!({}))).contains("already exists"));
        e.delete("r-000003").unwrap();
        e.rollover("r", None, &json!({})).unwrap();
        // It is in the alias, so the next one is another one.
        assert!(why(e.rollover("r", Some("r-000003"), &json!({}))).contains("already exists"));
        drop(e);
        let _ = std::fs::remove_dir_all(d);
    }

    /// What entries of the log mean that were written for nodes with an older version. Those do all of this, so the
    /// others have to do the same.
    #[test]
    fn nodes_that_know_it_or_not() {
        let (e, d) = engine("levels");
        let n = std::cell::Cell::new(0);
        let at = |level, f: &dyn Fn() -> Result<()>| {
            n.set(n.get() + 1);
            entry::run(n.get(), NOW, level, || f().is_ok()).unwrap()
        };
        let make = |i: &str, a: &str| e.create(i, &json!({"aliases": {a: {}}})).map(|_| ());
        let given = |i: &str| setting(&e.index(i).unwrap().settings.read(), PROVIDED).cloned();
        let has = |i: &str| e.index(i).is_some();
        assert!(!at(SINCE - 1, &|| make("a", "_wrong")) && has("a"));
        assert!(!at(SINCE, &|| make("b", "_wrong")) && !has("b"));
        assert!(!at(SINCE - 1, &|| make("c", "<x-{now/y{yyyy}}>")) && !at(SINCE - 1, &|| make("d", "Up")));
        assert!(at(SINCE, &|| make("e", "<x-{now/y{yyyy}}>")) && at(SINCE, &|| make("f", "Up")));
        assert!(e.aliases().contains_key("x-2026"));
        assert!(at(SINCE - 1, &|| make("<g-{now/d}-1>", "g")) && given("g-2026.12.31-1").is_none());
        assert!(at(SINCE, &|| make("<h-{now/d}-1>", "h")) && given("h-2026.12.31-1").is_some());
        let roll = |a: &str| e.rollover(a, None, &json!({})).map(|_| ());
        // On the next day.
        let later = |level, f: &dyn Fn() -> Result<()>| {
            n.set(n.get() + 1);
            entry::run(n.get(), NOW + 86_400_000, level, || f().is_ok()).unwrap()
        };
        assert!(later(SINCE - 1, &|| roll("h")) && has("h-2026.12.31-000002"));
        assert!(at(SINCE, &|| make("<i-{now/d}-1>", "i")) && later(SINCE, &|| roll("i")));
        assert!(has("i-2027.01.01-000002"));
        drop(e);
        let _ = std::fs::remove_dir_all(d);
    }

    /// Older versions left an alias with a name that is none after `_rollover/<r-{now/d}-2>`.
    #[test]
    fn aliases_that_lead_nowhere() {
        let (e, d) = engine("nowhere");
        let n = std::cell::Cell::new(0);
        let at = |level, f: &dyn Fn() -> Result<()>| {
            n.set(n.get() + 1);
            entry::run(n.get(), NOW, level, || f().is_ok()).unwrap()
        };
        let broken = |e: &Engine, a: &str| {
            let first = format!("{a}-1");
            let like = json!({"aliases": {a: {"is_write_index": true, "filter": {"match_all": {}}}}});
            e.create(&first, &like)?;
            e.rollover(a, Some(&format!("<{a}-{{now/d}}-2>")), &json!({})).map(|_| ())
        };
        assert!(at(SINCE - 1, &|| broken(&e, "r")) && at(SINCE - 1, &|| broken(&e, "s")));
        // That one has been deleted since then.
        e.indices.write().remove("s-2026.12.31-2").unwrap();
        std::fs::remove_dir_all(d.join("indices/s-2026.12.31-2")).unwrap();
        let of = |e: &Engine, a: &str| e.behind(a).join(",");
        let add = [AliasAction::Add("other".into(), "r-1".into(), json!({}))];
        // The others in the cluster would not do it.
        assert!(at(SINCE - 1, &|| e.alias_all(&add)) && of(&e, "r") == "r-1,<r-{now/d}-2>");
        e.save_state(&e.state.read()).unwrap();
        let before = std::fs::read(d.join("state.json")).unwrap();
        let good = |e: &Engine| {
            assert_eq!((of(e, "r"), of(e, "s")), ("r-1,r-2026.12.31-2".into(), "s-1".into()));
            assert_eq!(e.existing_target("r").unwrap().unwrap().name, "r-2026.12.31-2");
            e.rollover("r", None, &json!({})).unwrap();
            e.delete("r-2026.12.31-000003").unwrap();
        };
        // On another day.
        entry::run(9, NOW + 3 * 86_400_000, SINCE, || e.alias_all(&add)).unwrap().unwrap();
        good(&e);
        drop(e);
        // A server with such data repairs them when it starts.
        std::fs::write(d.join("state.json"), before).unwrap();
        let e = Engine::open(Config { data: d.clone(), ..Config::default() }).unwrap();
        good(&e);
        // Nothing leads to an index that is deleted.
        assert!(at(SINCE - 1, &|| broken(&e, "t")));
        e.delete("t-2026.12.31-2").unwrap();
        assert_eq!(of(&e, "t"), "t-1");
        drop(e);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn what_follows() {
        let next = |n: &str| at(SINCE, || following(n).map_err(|e| EsError::of(&e).reason));
        for (name, then) in [
            ("a-1", "a-000002"),
            ("a-000009", "a-000010"),
            ("a-9999999", "a-10000000"),
            ("<a-{now/d}-000001>", "<a-{now/d}-000002>"),
            ("<a-7>", "<a-000008>"),
        ] {
            assert_eq!(next(name).unwrap(), then);
        }
        assert_eq!(next("<a-{now/y{yyyy}}>").unwrap_err(), "For input string: \"{now/y{yyyy}}\"");
        for n in ["a", "a-", "a-x", "<a-{now/d}>", "a-1x"] {
            assert_eq!(next(n).unwrap_err(), format!("index name [{n}] does not match pattern '^.*-\\d+$'"));
        }
    }
}
