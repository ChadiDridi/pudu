//! Alerts: searches that run every so often, and tell someone when a number is too high or too low.
//!
//! What is kept (rules, what fires, which messages still have to go out) only changes through
//! API requests, so that in a cluster every node knows it and another one can take over.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::Smtp as SmtpConfig;
use crate::dates::{self, parse_duration};
use crate::error::EsError;
use crate::event::{Event, Template};
use crate::net::{ClientTls, Http};
use crate::outputs::{self, Mail, Smtp};

/// Where every message is recorded, a data stream.
pub const HISTORY: &str = "pudu-alerts";
/// How often to try to deliver a message. The pauses double up to an hour, so for about five hours.
const TRIES: u32 = 14;
const TIMEOUT: Duration = Duration::from_secs(10);

fn duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let s = String::deserialize(d)?;
    parse_duration(&s)
        .ok_or_else(|| serde::de::Error::custom(format!("bad duration {s:?}, use 30s, 5m, 1h or 1d")))
}

fn maybe<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    duration(d).map(Some)
}

fn one_or_more<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum L {
        One(String),
        Many(Vec<String>),
    }
    Ok(match L::deserialize(d)? {
        L::One(s) if s.is_empty() => vec![],
        L::One(s) => vec![s],
        L::Many(l) => l,
    })
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Metric {
    /// Matching documents.
    #[default]
    Count,
    Avg,
    Sum,
    Min,
    Max,
    /// Different values.
    Cardinality,
    Percentile,
    /// How many percent of the documents also match `match`.
    Share,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    #[serde(default)]
    pub name: String,
    #[serde(default = "yes")]
    pub enabled: bool,
    pub index: String,
    /// Lucene syntax, or a query object.
    #[serde(default)]
    pub query: Value,
    #[serde(default = "timestamp")]
    pub time_field: String,
    /// How far back each run looks.
    #[serde(default = "minutes5", deserialize_with = "duration")]
    pub window: i64,
    /// Time between runs.
    #[serde(default = "minute", deserialize_with = "duration")]
    pub every: i64,
    #[serde(default)]
    pub metric: Metric,
    pub field: Option<String>,
    /// Which percentile, such as 95.
    pub percentile: Option<f64>,
    /// For `share`: what is counted among the documents of `query`.
    #[serde(default, rename = "match")]
    pub matching: Value,
    /// Watch each value of these fields on its own.
    #[serde(default, deserialize_with = "one_or_more")]
    pub group_by: Vec<String>,
    /// The most groups looked at.
    #[serde(default = "thousand")]
    pub groups: usize,
    /// How long a group without any document is still expected to send some.
    #[serde(default = "day", deserialize_with = "duration")]
    pub remember: i64,
    pub above: Option<f64>,
    pub below: Option<f64>,
    /// The limit has to be crossed for this long.
    #[serde(default, rename = "for", deserialize_with = "duration")]
    pub lasting: i64,
    /// Tell again after this long.
    #[serde(default, deserialize_with = "maybe")]
    pub remind: Option<i64>,
    /// How many of the newest matching documents to quote.
    #[serde(default)]
    pub documents: usize,
    /// Text of the message, instead of the usual one.
    pub message: Option<String>,
    #[serde(default)]
    pub actions: Vec<Action>,
    /// Set by the server: when the rule was changed.
    #[serde(default)]
    pub updated: i64,
    /// No messages before this time.
    #[serde(default)]
    pub muted_until: i64,
}

fn yes() -> bool {
    true
}
fn timestamp() -> String {
    "@timestamp".into()
}
fn minute() -> i64 {
    60_000
}
fn minutes5() -> i64 {
    300_000
}
fn day() -> i64 {
    86_400_000
}
fn thousand() -> usize {
    1000
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Firing,
    Recovered,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Status::Firing => "firing",
            Status::Recovered => "recovered",
        }
    }
}

fn both() -> Vec<Status> {
    vec![Status::Firing, Status::Recovered]
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Action {
    /// Any HTTP request.
    Webhook {
        url: String,
        #[serde(default = "post")]
        method: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        /// Text, or JSON whose strings are templates. Everything about the alert if missing.
        #[serde(default)]
        body: Value,
        ca: Option<PathBuf>,
        #[serde(default)]
        insecure: bool,
        #[serde(default = "both")]
        on: Vec<Status>,
    },
    /// An incoming webhook of Slack, Mattermost, Rocket.Chat or Discord (with `/slack`).
    Slack {
        url: String,
        #[serde(default = "both")]
        on: Vec<Status>,
    },
    /// Through the server of `[smtp]` in `pudu.toml`.
    Email {
        #[serde(deserialize_with = "one_or_more")]
        to: Vec<String>,
        subject: Option<String>,
        #[serde(default = "both")]
        on: Vec<Status>,
    },
    /// A line in the log of the server.
    Log {
        #[serde(default = "both")]
        on: Vec<Status>,
    },
}

fn post() -> String {
    "POST".into()
}

impl Action {
    fn on(&self) -> &[Status] {
        match self {
            Action::Webhook { on, .. }
            | Action::Slack { on, .. }
            | Action::Email { on, .. }
            | Action::Log { on } => on,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Action::Webhook { .. } => "webhook",
            Action::Slack { .. } => "slack",
            Action::Email { .. } => "email",
            Action::Log { .. } => "log",
        }
    }

    /// Removes what must not get into the history: addresses often contain a secret.
    fn clean(&self, text: String) -> String {
        match self {
            Action::Webhook { url, .. } | Action::Slack { url, .. } => {
                text.replace(url.as_str(), &host_of(url))
            }
            _ => text,
        }
    }
}

/// `https://example.org/…`
fn host_of(url: &str) -> String {
    let at = url.find("://").map_or(0, |i| i + 3);
    let end = url[at..].find(['/', '?', '#']).map_or(url.len(), |i| at + i);
    let host = url[at..end].rsplit('@').next().unwrap_or_default();
    format!("{}{host}/…", &url[..at])
}

/// The rule as shown to users who may only read.
pub fn masked(rule: &Value) -> Value {
    let mut r = rule.clone();
    for a in r["actions"].as_array_mut().into_iter().flatten() {
        if let Some(u) = a.get("url").and_then(Value::as_str).map(host_of) {
            a["url"] = json!(u);
        }
        for v in a.get_mut("headers").and_then(Value::as_object_mut).into_iter().flatten() {
            *v.1 = json!("…");
        }
        if a.get("body").is_some() {
            a["body"] = json!("…");
        }
    }
    r
}

/// Reads and checks a rule.
pub fn parse(v: &Value, smtp: Option<&SmtpConfig>) -> Result<Rule> {
    let read = || -> Result<Rule> {
        let r = Rule::deserialize(v)?;
        ensure!(!r.index.trim().is_empty(), "index is missing");
        ensure!(r.above.is_some() || r.below.is_some(), "a rule needs a limit: above, below or both");
        ensure!(r.every >= 1000, "every must be at least 1s");
        ensure!(r.window > 0, "window must not be 0");
        ensure!((1..=10_000).contains(&r.groups), "groups must be between 1 and 10000");
        ensure!(r.documents <= 20, "documents must be at most 20");
        let field = r.field.as_deref().is_some_and(|f| !f.is_empty());
        match r.metric {
            Metric::Count => {}
            Metric::Share => ensure!(!r.matching.is_null(), "metric share needs match"),
            _ => ensure!(field, "this metric needs a field"),
        }
        ensure!(
            r.metric != Metric::Percentile || r.percentile.is_some_and(|p| (0.0..=100.0).contains(&p)),
            "metric percentile needs percentile, between 0 and 100"
        );
        if let Some(m) = &r.message {
            Template::mustache(m)?;
        }
        for a in &r.actions {
            match a {
                Action::Webhook { url, method, body, ca, headers, .. } => {
                    ensure!(url.starts_with("http://") || url.starts_with("https://"), "bad url {url:?}");
                    ensure!(
                        matches!(method.as_str(), "POST" | "PUT" | "GET" | "PATCH" | "DELETE"),
                        "bad method {method:?}"
                    );
                    ensure!(
                        headers.iter().all(|(k, v)| !format!("{k}{v}").contains(['\r', '\n'])),
                        "a header contains a line break"
                    );
                    render(body, &Event::default())?;
                    http(ca, false)?;
                }
                Action::Slack { url, .. } => {
                    ensure!(url.starts_with("http://") || url.starts_with("https://"), "bad url {url:?}");
                }
                Action::Email { to, subject, .. } => {
                    ensure!(smtp.is_some(), "email needs a mail server: set [smtp] in pudu.toml");
                    ensure!(
                        !to.is_empty() && to.iter().all(|t| t.contains('@')),
                        "email needs addresses in to"
                    );
                    Template::mustache(subject.as_deref().unwrap_or_default())?;
                }
                Action::Log { .. } => {}
            }
        }
        Ok(r)
    };
    read().map_err(|e| EsError::bad("illegal_argument_exception", format!("bad alert rule: {e:#}")).into())
}

/// An id made of the name, such as `too-many-errors`.
pub fn id_of(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let id: String = out.trim_matches('-').chars().take(60).collect();
    if id.is_empty() {
        "alert".into()
    } else {
        id
    }
}

// ---- Searching ---------------------------------------------------------------------------------

/// The number of one group. No number when no document has the field.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// The values of `group_by`, empty without groups.
    pub group: Vec<String>,
    pub value: Option<f64>,
}

#[derive(Debug, Default)]
pub struct Readings {
    pub list: Vec<Reading>,
    /// There are more groups than were looked at.
    pub cut: bool,
}

fn query(v: &Value) -> Value {
    match v {
        Value::Null => json!({"match_all": {}}),
        Value::Object(o) if o.is_empty() => json!({"match_all": {}}),
        Value::String(s) if s.trim().is_empty() || s.trim() == "*" => json!({"match_all": {}}),
        Value::String(s) => json!({"query_string": {"query": s, "default_operator": "AND"}}),
        v => v.clone(),
    }
}

impl Rule {
    /// Groups that went silent have to be noticed, so more than the window is looked at.
    fn silence(&self) -> bool {
        !self.group_by.is_empty() && self.below.is_some() && self.metric == Metric::Count
    }

    pub fn request(&self, now: i64) -> Value {
        let range = |back: i64| json!({"range": {&self.time_field: {"gte": now - back, "lt": now, "format": "epoch_millis"}}});
        let f = self.field.as_deref().unwrap_or_default();
        let metric = match self.metric {
            Metric::Count => Value::Null,
            Metric::Avg => json!({"avg": {"field": f}}),
            Metric::Sum => json!({"sum": {"field": f}}),
            Metric::Min => json!({"min": {"field": f}}),
            Metric::Max => json!({"max": {"field": f}}),
            Metric::Cardinality => json!({"cardinality": {"field": f}}),
            Metric::Percentile => {
                json!({"percentiles": {"field": f, "percents": [self.percentile.unwrap_or(95.0)], "keyed": false}})
            }
            Metric::Share => json!({"filter": query(&self.matching)}),
        };
        let mut aggs = Map::new();
        if !metric.is_null() {
            aggs.insert("value".into(), metric);
        }
        let mut back = self.window;
        if !self.group_by.is_empty() {
            if self.silence() {
                back = self.window.max(self.remember);
                aggs.insert("value".into(), json!({"filter": range(self.window)}));
            }
            let way = if self.above.is_some() { "desc" } else { "asc" };
            let by = match self.metric {
                Metric::Avg | Metric::Sum | Metric::Min | Metric::Max | Metric::Cardinality => "value",
                _ => "_count",
            };
            let mut terms = json!({"size": self.groups, "order": {by: way}});
            let kind = match &self.group_by[..] {
                [f] => {
                    terms["field"] = json!(f);
                    "terms"
                }
                l => {
                    terms["terms"] = l.iter().map(|f| json!({"field": f})).collect();
                    "multi_terms"
                }
            };
            let mut g = json!({kind: terms});
            if !aggs.is_empty() {
                g["aggs"] = Value::Object(std::mem::take(&mut aggs));
            }
            aggs.insert("groups".into(), g);
        }
        json!({
            "size": 0, "track_total_hits": true,
            "query": {"bool": {"filter": [range(back), query(&self.query)]}}, "aggs": aggs,
        })
    }

    /// Finds the newest documents behind a message.
    pub fn quote(&self, n: &Notice) -> Option<Value> {
        if self.documents == 0 || n.status != Status::Firing {
            return None;
        }
        let mut must = vec![
            json!({"range": {&self.time_field: {"gte": n.time - self.window, "lt": n.time, "format": "epoch_millis"}}}),
            query(&self.query),
        ];
        if self.metric == Metric::Share {
            must.push(query(&self.matching));
        }
        if !self.group_by.is_empty() {
            let groups = n.fires.iter().take(100).map(|f| {
                let l = self.group_by.iter().zip(&f.group).map(|(k, v)| json!({"term": {k: v}}));
                json!({"bool": {"filter": l.collect::<Vec<_>>()}})
            });
            must.push(json!({"bool": {"should": groups.collect::<Vec<_>>()}}));
        }
        let q = json!({"bool": {"filter": must}});
        Some(json!({"size": self.documents, "sort": [{&self.time_field: "desc"}], "query": q}))
    }

    /// One line for each document that was found.
    pub fn quoted(r: &Value) -> Vec<String> {
        let line = |h: &Value| {
            let s = &h["_source"];
            let text = match s.get("message").or_else(|| s.get("event").and_then(|e| e.get("original"))) {
                Some(Value::String(m)) => m.clone(),
                _ => s.to_string(),
            };
            let text = text.trim();
            let mut line: String = text.chars().take(300).collect();
            if line.len() < text.len() {
                line.push('…');
            }
            line.replace(['\r', '\n'], " ")
        };
        r["hits"]["hits"].as_array().into_iter().flatten().map(line).collect()
    }

    fn number(&self, b: &Value, count: &Value) -> Option<f64> {
        let v = &b["value"];
        match self.metric {
            Metric::Count if self.silence() => v["doc_count"].as_f64(),
            Metric::Count => count.as_f64(),
            Metric::Percentile => v["values"][0]["value"].as_f64(),
            Metric::Share => {
                let all = count.as_f64().filter(|n| *n > 0.0)?;
                Some(v["doc_count"].as_f64()? * 100.0 / all)
            }
            // The sum of nothing is no sum, whatever the answer says.
            _ => v["value"].as_f64().filter(|_| count.as_f64() != Some(0.0)),
        }
    }

    pub fn readings(&self, r: &Value) -> Readings {
        let mut out = Readings::default();
        let a = &r["aggregations"];
        if self.group_by.is_empty() {
            let value = self.number(a, &r["hits"]["total"]["value"]);
            out.list.push(Reading { group: vec![], value });
        }
        for b in a["groups"]["buckets"].as_array().into_iter().flatten() {
            let text = b.get("key_as_string").filter(|_| !b["key"].is_array());
            let group = match text.unwrap_or(&b["key"]) {
                Value::Array(l) => l.iter().map(crate::event::display).collect(),
                k => vec![crate::event::display(k)],
            };
            out.list.push(Reading { group, value: self.number(b, &b["doc_count"]) });
        }
        out.cut = a["groups"]["sum_other_doc_count"].as_u64().is_some_and(|n| n > 0);
        out
    }

    pub fn crossed(&self, v: Option<f64>) -> bool {
        v.is_some_and(|v| self.above.is_some_and(|a| v > a) || self.below.is_some_and(|b| v < b))
    }

    /// `average of took over 5m`
    fn what(&self) -> String {
        let f = self.field.as_deref().unwrap_or_default();
        let m = match self.metric {
            Metric::Count => "documents".to_string(),
            Metric::Avg => format!("average of {f}"),
            Metric::Sum => format!("sum of {f}"),
            Metric::Min => format!("smallest {f}"),
            Metric::Max => format!("largest {f}"),
            Metric::Cardinality => format!("different values of {f}"),
            Metric::Percentile => format!("percentile {} of {f}", number(self.percentile.unwrap_or(95.0))),
            Metric::Share => "percent of documents".to_string(),
        };
        format!("{m} in {}", length(self.window))
    }

    fn limit(&self) -> String {
        match (self.above, self.below) {
            (Some(a), Some(b)) => format!("above {} or below {}", number(a), number(b)),
            (Some(a), None) => format!("above {}", number(a)),
            (None, Some(b)) => format!("below {}", number(b)),
            (None, None) => String::new(),
        }
    }
}

/// At most three digits after the point.
fn number(v: f64) -> String {
    let r = (v * 1000.0).round() / 1000.0;
    if r == 0.0 && v != 0.0 {
        format!("{v:e}")
    } else {
        format!("{r}")
    }
}

/// `5m`, `90s`.
fn length(ms: i64) -> String {
    let units = [(86_400_000, "d"), (3_600_000, "h"), (60_000, "m"), (1000, "s"), (1, "ms")];
    let (n, u) = units.into_iter().find(|(n, _)| ms % n == 0).unwrap_or((1, "ms"));
    format!("{}{u}", ms / n)
}

// ---- What fires --------------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Fire {
    pub group: Vec<String>,
    pub since: i64,
    /// When a message was last made about it, `None` while it only just began.
    pub told: Option<i64>,
    pub value: Option<f64>,
    /// It began while the rule was muted. Nobody knows yet.
    #[serde(default)]
    pub quiet: bool,
}

/// A message on its way.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
pub struct Notice {
    pub status: Status,
    pub time: i64,
    pub reminder: bool,
    pub fires: Vec<Fire>,
    pub documents: Vec<String>,
    /// Actions still to be done, by their position in the rule.
    pub left: Vec<usize>,
    pub tries: u32,
    /// When to try next.
    pub next: i64,
}

/// What is remembered about a rule between its runs.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct State {
    pub fires: Vec<Fire>,
    pub notices: Vec<Notice>,
}

impl Rule {
    fn notice(&self, status: Status, reminder: bool, time: i64, fires: Vec<Fire>) -> Notice {
        // Nobody wants to hear the end of what they were not told about.
        let known = status == Status::Firing || fires.iter().any(|f| !f.quiet);
        let on = |a: &Action| a.on().contains(&status) && time >= self.muted_until && known;
        let left = self.actions.iter().enumerate().filter(|(_, a)| on(a)).map(|(i, _)| i).collect();
        Notice { status, time, reminder, fires, documents: vec![], left, tries: 0, next: time }
    }

    /// Compares new readings with what was known, and returns the messages this gives.
    pub fn step(&self, s: &mut State, r: &Readings, now: i64) -> Vec<Notice> {
        let (mut new, mut again, mut over) = (vec![], vec![], vec![]);
        let mut fires = Vec::new();
        for x in &r.list {
            let old = s.fires.iter().position(|f| f.group == x.group).map(|i| s.fires.remove(i));
            if !self.crossed(x.value) {
                over.extend(old.filter(|f| f.told.is_some()).map(|f| Fire { value: x.value, ..f }));
                continue;
            }
            let new_fire =
                || Fire { group: x.group.clone(), since: now, told: None, value: None, quiet: false };
            let mut f = old.unwrap_or_else(new_fire);
            let muted = now < self.muted_until;
            match f.told {
                Some(_) if f.quiet && !muted => {
                    (f.told, f.value, f.quiet) = (Some(now), x.value, false);
                    new.push(f.clone());
                }
                None if now - f.since >= self.lasting => {
                    (f.told, f.value, f.quiet) = (Some(now), x.value, muted);
                    new.push(f.clone());
                }
                Some(t) if !muted && self.remind.is_some_and(|r| now - t >= r) => {
                    (f.told, f.value) = (Some(now), x.value);
                    again.push(f.clone());
                }
                _ => {}
            }
            fires.push(f);
        }
        // Groups that are not in the answer: gone, or not among the first `groups` ones.
        for f in s.fires.drain(..) {
            if r.cut {
                fires.push(f);
            } else if f.told.is_some() {
                over.push(Fire { value: None, ..f });
            }
        }
        s.fires = fires;
        let mut out = Vec::new();
        for (list, status, reminder) in
            [(over, Status::Recovered, false), (new, Status::Firing, false), (again, Status::Firing, true)]
        {
            if !list.is_empty() {
                out.push(self.notice(status, reminder, now, list));
            }
        }
        out
    }

    /// The text of a message.
    pub fn text(&self, id: &str, n: &Notice) -> Result<String> {
        let usual = self.usual(id, n);
        match &self.message {
            Some(m) => Ok(Template::mustache(m)?.render(&self.event(id, n, &usual))),
            None => Ok(usual),
        }
    }

    fn title(&self, id: &str) -> String {
        if self.name.is_empty() {
            id.to_string()
        } else {
            self.name.clone()
        }
    }

    fn usual(&self, id: &str, n: &Notice) -> String {
        let say = |f: &Fire| f.value.map_or("no data".into(), number);
        let mut out = self.title(id);
        let still = if n.reminder { "still " } else { "" };
        let one = n.fires.len() == 1;
        let end = match n.status {
            Status::Firing => format!("{still}{}", self.limit()),
            Status::Recovered => format!("no longer {}", self.limit()),
        };
        if one && self.group_by.is_empty() {
            out += &format!(": {} {}, {end}", say(&n.fires[0]), self.what());
        } else {
            out += &format!(": {}, {end}", self.what());
            for f in n.fires.iter().take(20) {
                out += &format!("\n- {}: {}", f.group.join(", "), say(f));
            }
            if n.fires.len() > 20 {
                out += &format!("\n- and {} more", n.fires.len() - 20);
            }
        }
        for d in &n.documents {
            out += &format!("\n> {d}");
        }
        out
    }

    /// Everything a message is about, as JSON.
    pub fn details(&self, id: &str, n: &Notice, message: &str) -> Value {
        let fires = n.fires.iter().map(|f| {
            let group: Map<String, Value> =
                self.group_by.iter().cloned().zip(f.group.iter().map(|g| json!(g))).collect();
            json!({"group": group, "value": f.value, "since": dates::format_ms(f.since)})
        });
        json!({
            "rule": {"id": id, "name": self.title(id), "index": self.index}, "status": n.status.name(),
            "reminder": n.reminder, "time": dates::format_ms(n.time), "limit": self.limit(), "what": self.what(),
            "message": message, "alerts": fires.collect::<Vec<_>>(), "documents": n.documents,
        })
    }

    /// The names that `{{...}}` can use.
    fn event(&self, id: &str, n: &Notice, message: &str) -> Event {
        let mut d = self.details(id, n, message);
        d["value"] = n.fires.first().and_then(|f| f.value).map_or(Value::Null, |v| json!(number(v)));
        d["group"] = json!(n.fires.iter().map(|f| f.group.join(", ")).collect::<Vec<_>>().join("; "));
        d["count"] = json!(n.fires.len());
        d["documents"] = json!(n.documents.join("\n"));
        outputs::event(d)
    }

    /// Does one action.
    fn act(&self, id: &str, n: &Notice, a: &Action, smtp: Option<&SmtpConfig>) -> Result<()> {
        let text = self.text(id, n)?;
        let e = self.event(id, n, &text);
        match a {
            Action::Webhook { url, method, headers, body, ca, insecure, .. } => {
                let http = http(ca, *insecure)?;
                let list = || headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
                let (ctype, body) = match render(body, &e)? {
                    Value::Null => ("application/json", self.details(id, n, &text).to_string()),
                    Value::String(s) => ("text/plain; charset=utf-8", s),
                    v => ("application/json", v.to_string()),
                };
                let mut h: Vec<(&str, &str)> = list().collect();
                if !list().any(|(k, _)| k.eq_ignore_ascii_case("content-type")) {
                    h.push(("content-type", ctype));
                }
                let body = if method == "GET" { "" } else { &body };
                good(http.send(method, url, &h, body.as_bytes())?)
            }
            Action::Slack { url, .. } => {
                let mark = if n.status == Status::Firing { ":red_circle:" } else { ":large_green_circle:" };
                let text = text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                let b = json!({"text": format!("{mark} {text}")}).to_string();
                good(http(&None, false)?.send(
                    "POST",
                    url,
                    &[("content-type", "application/json")],
                    b.as_bytes(),
                )?)
            }
            Action::Email { to, subject, .. } => {
                let c = smtp.context("there is no [smtp] in pudu.toml")?;
                let subject = match subject {
                    Some(s) => Template::mustache(s)?.render(&e),
                    None => {
                        let what = if n.status == Status::Firing { "ALERT" } else { "OK" };
                        format!("[{what}] {}", self.title(id))
                    }
                };
                server(c).send(&Mail {
                    from: c.from.clone(),
                    to: to.clone(),
                    bcc: vec![],
                    subject,
                    text,
                    html: None,
                })
            }
            Action::Log { .. } => {
                eprintln!("alert: {}", text.replace('\n', " | "));
                Ok(())
            }
        }
    }

    /// Does what is left of a message, everything at the same time. Returns how it went.
    pub fn deliver(&self, id: &str, n: &mut Notice, smtp: Option<&SmtpConfig>, now: i64) -> Vec<Value> {
        let todo: Vec<(usize, &Action)> =
            n.left.iter().filter_map(|i| Some((*i, self.actions.get(*i)?))).collect();
        let sent: Vec<(usize, &Action, Result<()>)> = std::thread::scope(|s| {
            let n = &*n;
            let run: Vec<_> =
                todo.iter().map(|(i, k)| (*i, *k, s.spawn(move || self.act(id, n, k, smtp)))).collect();
            let join = |t: std::thread::ScopedJoinHandle<'_, Result<()>>| {
                t.join().unwrap_or_else(|_| Err(anyhow::anyhow!("internal error")))
            };
            run.into_iter().map(|(i, k, t)| (i, k, join(t))).collect()
        });
        n.next = now + (5_000 << n.tries.min(10)).min(3_600_000);
        n.tries += 1;
        n.left.clear();
        let mut out = Vec::new();
        for (i, k, r) in sent {
            let mut v = json!({"type": k.name(), "ok": r.is_ok()});
            if let Err(e) = r {
                let e = k.clean(format!("{e:#}"));
                eprintln!("error: alert {id}: {}: {e}", k.name());
                v["error"] = json!(e);
                n.left.push(i);
            }
            out.push(v);
        }
        if n.tries >= TRIES && !n.left.is_empty() {
            eprintln!("error: alert {id}: giving up on a message after {TRIES} tries");
            n.left.clear();
        }
        out
    }
}

/// Fills in the templates of all strings.
fn render(v: &Value, e: &Event) -> Result<Value> {
    Ok(match v {
        Value::String(s) => Value::String(Template::mustache(s)?.render(e)),
        Value::Array(l) => l.iter().map(|v| render(v, e)).collect::<Result<_>>()?,
        Value::Object(o) => {
            let o: Result<Map<_, _>> = o.iter().map(|(k, v)| Ok((k.clone(), render(v, e)?))).collect();
            o?.into()
        }
        v => v.clone(),
    })
}

fn http(ca: &Option<PathBuf>, insecure: bool) -> Result<Http> {
    Http::new(&ClientTls { ca: ca.clone(), insecure, identity: None }, TIMEOUT)
}

fn good(a: crate::net::Answer) -> Result<()> {
    if !(200..300).contains(&a.status) {
        let text: String = String::from_utf8_lossy(&a.body).chars().take(300).collect();
        bail!("status {}: {}", a.status, text.trim());
    }
    Ok(())
}

pub fn server(c: &SmtpConfig) -> Smtp {
    Smtp {
        host: c.host.clone(),
        port: c.port,
        user: c.user.clone(),
        password: c.password.clone(),
        starttls: c.starttls,
        tls: ClientTls { ca: c.ca.clone(), insecure: c.insecure, identity: None },
        domain: c.domain.clone(),
    }
}

/// The index template of the history: kept for 90 days, unless someone changes it.
pub fn template() -> Value {
    let k = || json!({"type": "keyword"});
    json!({
        "index_patterns": [HISTORY], "priority": 500, "data_stream": {},
        "template": {
            "lifecycle": {"data_retention": "90d"},
            "mappings": {"properties": {
                "@timestamp": {"type": "date"}, "message": {"type": "text"}, "status": k(), "group": k(),
                "rule": {"properties": {"id": k(), "name": k(), "index": k()}},
                "alerts": {"type": "object", "enabled": false}, "error": {"type": "text"},
                "actions": {"type": "object", "enabled": false}, "muted": {"type": "boolean"},
            }}
        },
        "_meta": {"description": "What Pudu's alert rules reported"}
    })
}

// ---- Running -----------------------------------------------------------------------------------

/// How the last run of a rule went. Not kept over a restart.
#[derive(Debug, Clone)]
pub struct Last {
    pub updated: i64,
    pub time: i64,
    pub took: i64,
    /// The number, of the group that is worst.
    pub value: Option<f64>,
    pub groups: usize,
    pub error: Option<String>,
    pub next: Instant,
}

pub type Lasts = HashMap<String, Last>;

/// The reading to show for the whole rule: the largest, or the smallest if that is what matters.
pub fn worst(rule: &Rule, l: &[Reading]) -> Option<f64> {
    let v = l.iter().filter_map(|r| r.value);
    if rule.above.is_some() {
        v.reduce(f64::max)
    } else {
        v.reduce(f64::min)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(v: Value) -> Rule {
        let mut r = json!({"index": "logs"});
        r.as_object_mut().unwrap().extend(v.as_object().unwrap().clone());
        parse(&r, None).unwrap()
    }

    fn read(l: &[(&str, f64)]) -> Readings {
        let list = l.iter().map(|(g, v)| {
            let group = if g.is_empty() { vec![] } else { vec![g.to_string()] };
            Reading { group, value: (!v.is_nan()).then_some(*v) }
        });
        Readings { list: list.collect(), ..Default::default() }
    }

    fn told(n: &[Notice]) -> Vec<String> {
        let one = |n: &Notice| {
            let g: Vec<String> = n.fires.iter().map(|f| f.group.join("/")).collect();
            format!("{}{} {}", if n.reminder { "again " } else { "" }, n.status.name(), g.join(","))
        };
        n.iter().map(one).collect()
    }

    #[test]
    fn tells_once_and_when_it_is_over() {
        let r = rule(json!({"above": 10, "actions": [{"type": "log"}]}));
        let mut s = State::default();
        assert!(r.step(&mut s, &read(&[("", 10.0)]), 0).is_empty());
        let n = r.step(&mut s, &read(&[("", 11.0)]), 60_000);
        assert_eq!(told(&n), ["firing "]);
        assert_eq!(r.text("x", &n[0]).unwrap(), "x: 11 documents in 5m, above 10");
        assert!(r.step(&mut s, &read(&[("", 15.0)]), 120_000).is_empty());
        let n = r.step(&mut s, &read(&[("", 3.0)]), 180_000);
        assert_eq!(told(&n), ["recovered "]);
        assert_eq!(r.text("x", &n[0]).unwrap(), "x: 3 documents in 5m, no longer above 10");
        assert_eq!(s, State::default());
    }

    #[test]
    fn waits_and_reminds() {
        let r = rule(json!({"above": 10, "for": "2m", "remind": "5m"}));
        let mut s = State::default();
        let min = 60_000;
        let mut log = Vec::new();
        for (m, v) in [(0, 11.0), (1, 5.0), (2, 11.0), (3, 11.0), (4, 11.0), (6, 11.0), (9, 11.0), (10, 1.0)]
        {
            log.extend(
                told(&r.step(&mut s, &read(&[("", v)]), m * min)).into_iter().map(|t| format!("{m} {t}")),
            );
        }
        assert_eq!(log, ["4 firing ", "9 again firing ", "10 recovered "]);
    }

    #[test]
    fn watches_groups() {
        let r =
            rule(json!({"above": 1, "group_by": "host", "name": "Load", "metric": "avg", "field": "load"}));
        let mut s = State::default();
        let n = r.step(&mut s, &read(&[("a", 3.0), ("b", 2.5), ("c", 1.0)]), 0);
        assert_eq!(told(&n), ["firing a,b"]);
        assert_eq!(r.text("x", &n[0]).unwrap(), "Load: average of load in 5m, above 1\n- a: 3\n- b: 2.5");
        let n = r.step(&mut s, &read(&[("b", 2.0), ("c", 1.5)]), 1);
        assert_eq!(told(&n), ["recovered a", "firing c"]);
        // More groups than fit: those that are not listed may still be over the limit.
        let mut cut = read(&[("d", 9.0)]);
        cut.cut = true;
        assert_eq!(told(&r.step(&mut s, &cut, 2)), ["firing d"]);
        assert_eq!(s.fires.len(), 3);
        // No data is not a low number.
        let r = rule(json!({"below": 1, "metric": "avg", "field": "load"}));
        assert!(r.step(&mut State::default(), &read(&[("", f64::NAN)]), 0).is_empty());
    }

    #[test]
    fn muted_rules_know_but_do_not_tell() {
        let r = rule(
            json!({"above": 1, "muted_until": 100, "actions": [{"type": "log"}, {"type": "log", "on": ["recovered"]}]}),
        );
        let mut s = State::default();
        let mut left = |v: f64, t: i64| -> Vec<Vec<usize>> {
            r.step(&mut s, &read(&[("", v)]), t).into_iter().map(|n| n.left).collect()
        };
        assert_eq!(left(3.0, 50), [[0; 0]]);
        assert_eq!(left(3.0, 60), [[0; 0]; 0]);
        // Still the case when the silence ends.
        assert_eq!(left(3.0, 150), [[0]]);
        assert_eq!(left(0.0, 160), [[0, 1]]);
        // It came and went in silence.
        let mut s = State::default();
        r.step(&mut s, &read(&[("", 3.0)]), 50);
        assert!(r.step(&mut s, &read(&[("", 0.0)]), 150)[0].left.is_empty());
    }

    #[test]
    fn templates_fill_json_safely() {
        let r = rule(
            json!({"above": 1, "name": "a \"b\"", "message": "{{rule.name}} {{value}} {{status}}{{nope}}"}),
        );
        let n = r.step(&mut State::default(), &read(&[("", 3.0)]), 0).remove(0);
        let text = r.text("x", &n).unwrap();
        assert_eq!(text, "a \"b\" 3 firing");
        let b = render(&json!({"t": ["{{message}}", 1], "k": {"g": "{{limit}}"}}), &r.event("x", &n, &text))
            .unwrap();
        assert_eq!(b, json!({"t": ["a \"b\" 3 firing", 1], "k": {"g": "above 1"}}));
    }

    #[test]
    fn bad_rules_say_why() {
        let bad = |v: Value| parse(&v, None).unwrap_err().to_string();
        assert!(bad(json!({"index": "a"})).contains("needs a limit"));
        assert!(bad(json!({"index": "a", "above": 1, "windw": "5m"})).contains("unknown field `windw`"));
        assert!(bad(json!({"index": "a", "above": 1, "window": "5 min"})).contains("bad duration"));
        assert!(bad(json!({"index": "a", "above": 1, "metric": "avg"})).contains("needs a field"));
        let act = |a: Value| bad(json!({"index": "a", "above": 1, "actions": [a]}));
        assert!(act(json!({"type": "email", "to": "a@b.c"})).contains("[smtp]"));
        assert!(act(json!({"type": "slack", "url": "http://a", "chanel": 1})).contains("chanel"));
        assert!(act(json!({"type": "webhook", "url": "file:///etc/passwd"})).contains("bad url"));
        assert!(act(json!({"type": "pager"})).contains("unknown variant"));
    }

    #[test]
    fn secrets_are_hidden() {
        let v = json!({"actions": [
            {"type": "slack", "url": "https://u:p@hooks.slack.com/services/T0/B0/secret"},
            {"type": "webhook", "url": "http://a", "headers": {"Authorization": "Bearer x"}, "body": {"key": "x"}},
        ]});
        assert_eq!(
            masked(&v)["actions"],
            json!([
                {"type": "slack", "url": "https://hooks.slack.com/…"},
                {"type": "webhook", "url": "http://a/…", "headers": {"Authorization": "…"}, "body": "…"},
            ])
        );
        assert_eq!(id_of("Zu viele Fehler! (web)"), "zu-viele-fehler-web");
    }
}
