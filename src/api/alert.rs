//! Runs the alert rules, and `/_pudu/alert`.

use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::{json, Value};

use super::{acknowledged, lookup, not_found, ok, with, App, Call, Reply};
use crate::alerts::{self, Last, Notice, Readings, Rule, State, Status, HISTORY};
use crate::dates::{format_ms, now_ms, parse_duration};
use crate::error::EsError;
use crate::outputs::url_encode;
use crate::security::rights::cluster;

const RULES: &str = "alert";
const STATES: &str = "alert_state";

/// What is kept about a rule. Belongs to one version of it.
fn state_of(v: Option<&Value>, updated: i64) -> State {
    v.filter(|v| v["updated"] == updated)
        .and_then(|v| serde_json::from_value(v["state"].clone()).ok())
        .unwrap_or_default()
}

impl App {
    fn alert_state(&self, id: &str, rule: &Rule) -> State {
        state_of(self.engine.state_get(STATES, id).as_ref(), rule.updated)
    }

    fn keep_alert_state(&self, id: &str, rule: &Rule, s: &State) -> Result<()> {
        let b = json!({"updated": rule.updated, "state": s});
        self.call("PUT", &format!("/_pudu/alert/{}/_state", url_encode(id)), &b)?;
        Ok(())
    }

    fn ask_alert(&self, r: &Rule, body: &Value) -> Result<Value> {
        // A rule about everything must not count its own messages.
        let but = if r.index.contains(HISTORY) { String::new() } else { format!(",-{HISTORY}") };
        // An index that is not there (yet) has no documents, which is worth an alert to some rules.
        let uri = format!("/{}/_search?ignore_unavailable=true", url_encode(&format!("{}{but}", r.index)));
        self.call("POST", &uri, body)
    }

    fn read_alert(&self, r: &Rule, now: i64) -> Result<Readings> {
        Ok(r.readings(&self.ask_alert(r, &r.request(now))?))
    }

    /// Adds the documents that a message quotes.
    fn quote_alert(&self, r: &Rule, n: &mut Notice) -> Result<()> {
        if let Some(q) = r.quote(n) {
            n.documents = Rule::quoted(&self.ask_alert(r, &q)?);
        }
        Ok(())
    }

    /// Runs the rules that are due.
    pub fn run_alerts(&self) {
        if !self.leads() {
            return;
        }
        let rules = self.engine.state_list(RULES);
        self.lasts.lock().retain(|id, _| rules.contains_key(id));
        for (id, v) in &rules {
            let updated = v["updated"].as_i64().unwrap_or(0);
            let last = self.lasts.lock().get(id).cloned().filter(|l| l.updated == updated);
            if v["enabled"] == false || last.as_ref().is_some_and(|l| l.next > Instant::now()) {
                continue;
            }
            let start = Instant::now();
            let now = now_ms();
            let every = v["every"].as_str().and_then(parse_duration).unwrap_or(60_000) as u64;
            let mut l = Last {
                updated,
                time: now,
                took: 0,
                value: None,
                groups: 0,
                error: None,
                next: start + Duration::from_millis(every),
            };
            if let Err(e) = self.run_alert(id, v, now, &mut l) {
                let e = format!("{e:#}");
                // Once is enough for the log, until it changes.
                if last.and_then(|l| l.error).as_ref() != Some(&e) {
                    eprintln!("error: alert {id}: {e}");
                    let doc = json!({"@timestamp": format_ms(now), "status": "error", "error": e,
                                     "rule": {"id": id, "name": v["name"], "index": v["index"]}});
                    self.record_alert(&doc);
                }
                l.error = Some(e);
            }
            l.took = start.elapsed().as_millis() as i64;
            self.lasts.lock().insert(id.clone(), l);
        }
    }

    fn run_alert(&self, id: &str, v: &Value, now: i64, l: &mut Last) -> Result<()> {
        let rule = alerts::parse(v, self.engine.cfg.smtp.as_ref())?;
        // Nothing could arrive while the server was down.
        let up = self.engine.started.elapsed().as_millis() as i64;
        if rule.below.is_some() && up < rule.window.min(3_600_000) {
            l.next = Instant::now() + Duration::from_secs(1);
            return Ok(());
        }
        let r = self.read_alert(&rule, now)?;
        l.value = alerts::worst(&rule, &r.list);
        l.groups = r.list.len();
        let _one = self.alerting.lock();
        let old = self.alert_state(id, &rule);
        let mut new = old.clone();
        let mut notices = rule.step(&mut new, &r, now);
        for n in &mut notices {
            self.quote_alert(&rule, n)?;
        }
        new.notices.extend(notices);
        if new != old {
            self.keep_alert_state(id, &rule, &new)?;
        }
        Ok(())
    }

    /// Sends the messages that are due, and records how it went.
    pub fn send_alerts(&self) {
        if !self.leads() {
            return;
        }
        let now = now_ms();
        let mut due: Vec<(String, Value, Notice)> = Vec::new();
        for (id, s) in self.engine.state_list(STATES) {
            let Some(rule) = self.engine.state_get(RULES, &id) else { continue };
            let s = state_of(Some(&s), rule["updated"].as_i64().unwrap_or(0));
            due.extend(
                s.notices.into_iter().filter(|n| n.next <= now).map(|n| (id.clone(), rule.clone(), n)),
            );
        }
        for part in due.chunks(8) {
            std::thread::scope(|s| {
                for (id, rule, n) in part {
                    s.spawn(move || {
                        if let Err(e) = self.send_alert(id, rule, n) {
                            eprintln!("error: alert {id}: {e:#}");
                        }
                    });
                }
            });
        }
    }

    fn send_alert(&self, id: &str, v: &Value, old: &Notice) -> Result<()> {
        let smtp = self.engine.cfg.smtp.as_ref();
        let rule = alerts::parse(v, smtp)?;
        let mut n = old.clone();
        let results = rule.deliver(id, &mut n, smtp, now_ms());
        {
            let _one = self.alerting.lock();
            let mut s = self.alert_state(id, &rule);
            let Some(i) = s.notices.iter().position(|x| x == old) else { return Ok(()) };
            if n.left.is_empty() {
                s.notices.remove(i);
            } else {
                s.notices[i] = n.clone();
            }
            self.keep_alert_state(id, &rule, &s)?;
        }
        // Tries that change nothing are not worth a record.
        if n.tries > 1 && n.left == old.left {
            return Ok(());
        }
        let text = rule.text(id, &n)?;
        let mut doc = rule.details(id, &n, &text);
        let o = doc.as_object_mut().unwrap();
        for k in ["limit", "what", "reminder"] {
            o.remove(k);
        }
        o.remove("time");
        o.insert("@timestamp".into(), json!(format_ms(n.time)));
        o.insert(
            "group".into(),
            n.fires.iter().map(|f| f.group.join(", ")).filter(|g| !g.is_empty()).collect(),
        );
        o.insert("actions".into(), json!(results));
        if n.time < rule.muted_until {
            o.insert("muted".into(), json!(true));
        }
        self.record_alert(&doc);
        Ok(())
    }

    fn record_alert(&self, doc: &Value) {
        let write = || -> Result<()> {
            if self.engine.state_get("index_template", HISTORY).is_none() {
                self.call("PUT", &format!("/_index_template/{HISTORY}"), &alerts::template())?;
            }
            self.call("POST", &format!("/{HISTORY}/_doc"), doc)?;
            Ok(())
        };
        if let Err(e) = write() {
            eprintln!("error: cannot write to {HISTORY}: {e:#}");
        }
    }

    /// A rule and how it is doing.
    fn show_alert(&self, id: &str, v: &Value, whole: bool) -> Value {
        let updated = v["updated"].as_i64().unwrap_or(0);
        let s = state_of(self.engine.state_get(STATES, id).as_ref(), updated);
        let last = self.lasts.lock().get(id).cloned().filter(|l| l.updated == updated);
        let firing: Vec<Value> = s
            .fires
            .iter()
            .filter(|f| f.told.is_some())
            .map(|f| json!({"group": f.group, "since": format_ms(f.since), "value": f.value}))
            .collect();
        let status = match &last {
            _ if v["enabled"] == false => "disabled",
            Some(l) if l.error.is_some() => "error",
            _ if !firing.is_empty() => "firing",
            _ if !s.fires.is_empty() => "pending",
            None => "waiting",
            Some(_) => "ok",
        };
        let muted = v["muted_until"].as_i64().filter(|t| *t > now_ms()).map(format_ms);
        json!({
            "id": id, "status": status, "firing": firing, "undelivered": s.notices.len(), "muted_until": muted,
            "last": last.map(|l| json!({
                "time": format_ms(l.time), "took": l.took, "value": l.value, "groups": l.groups, "error": l.error,
            })),
            "rule": if whole { v.clone() } else { alerts::masked(v) },
        })
    }
}

impl Call<'_> {
    pub(super) fn alert(&self, app: &App, m: &str, p: &[&str]) -> Result<Reply> {
        let e = &app.engine;
        let smtp = e.cfg.smtp.as_ref();
        // Passwords and the like are only for those who could change them.
        let whole = self.who.cluster(cluster::WATCH);
        match (m, p) {
            ("GET", []) => {
                let l = e.state_list(RULES);
                ok(json!({
                    "alerts": l.iter().map(|(id, v)| app.show_alert(id, v, whole)).collect::<Vec<_>>(),
                    "email": smtp.is_some(),
                }))
            }
            ("GET", [id]) => match e.state_get(RULES, id) {
                Some(v) => ok(app.show_alert(id, &v, whole)),
                None => Err(not_found().into()),
            },
            ("POST", ["_test"]) => self.test_alert(app),
            ("PUT", [id]) => self.put_alert(app, id),
            ("POST", []) => {
                let v = self.json()?;
                let base = alerts::id_of(v["name"].as_str().unwrap_or_default());
                let all = e.state_list(RULES);
                let free = |n: &u32| {
                    let id = if *n == 1 { base.clone() } else { format!("{base}-{n}") };
                    (!all.contains_key(&id)).then_some(id)
                };
                let id = (1..).find_map(|n| free(&n)).unwrap_or_default();
                self.put_alert(app, &id)
            }
            ("DELETE", [id]) => {
                if !e.state_put(RULES, id, None)? {
                    return Err(not_found().into());
                }
                e.state_put(STATES, id, None)?;
                acknowledged()
            }
            ("PUT", [id, "_state"]) => {
                let v = self.json()?;
                // The rule may have changed or gone since the state was read.
                let rule = e.state_get(RULES, id).filter(|r| r["updated"] == v["updated"]);
                rule.ok_or_else(not_found)?;
                e.state_put(STATES, id, Some(v))?;
                acknowledged()
            }
            ("POST" | "DELETE", [id, "_mute"]) => {
                let mut v = e.state_get(RULES, id).ok_or_else(not_found)?;
                let bad = |f: &str| EsError::bad("illegal_argument_exception", format!("bad duration [{f}]"));
                let until = if m == "DELETE" {
                    0
                } else {
                    let f = self.param("for").unwrap_or("1h");
                    now_ms() + parse_duration(f).ok_or_else(|| bad(f))?
                };
                v["muted_until"] = json!(until);
                e.state_put(RULES, id, Some(v))?;
                acknowledged()
            }
            _ => Err(not_found().into()),
        }
    }

    fn put_alert(&self, app: &App, id: &str) -> Result<Reply> {
        let e = &app.engine;
        if id.starts_with('_') || id.len() > 200 {
            let m = format!("invalid alert id [{id}]");
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let mut v = self.json()?;
        alerts::parse(&v, e.cfg.smtp.as_ref())?;
        if app.users.is_on() && lookup::is_needed(&v) {
            let m = "the query of an alert cannot look up values or documents, because it is asked without \
                     the rights of anybody";
            return Err(EsError::bad("illegal_argument_exception", m).into());
        }
        let old = e.state_get(RULES, id).and_then(|o| o["updated"].as_i64()).unwrap_or(0);
        v["updated"] = json!(now_ms().max(old + 1));
        let existed = e.state_put(RULES, id, Some(v))?;
        // Starts afresh: what the old rule found says nothing about the new one.
        e.state_put(STATES, id, None)?;
        with(
            if existed { 200 } else { 201 },
            json!({"id": id, "result": if existed { "updated" } else { "created" }}),
        )
    }

    /// Runs a rule that need not be stored. With `send=true` the messages go out as well.
    fn test_alert(&self, app: &App) -> Result<Reply> {
        let smtp = app.engine.cfg.smtp.as_ref();
        let v = self.json()?;
        let mut rule = alerts::parse(&v, smtp)?;
        (rule.lasting, rule.muted_until) = (0, 0);
        let now = now_ms();
        let r = app.read_alert(&rule, now)?;
        let id = alerts::id_of(&rule.name);
        let mut notices = rule.step(&mut State::default(), &r, now);
        let crossed = !notices.is_empty();
        if notices.is_empty() {
            // So that there is something to look at.
            let mut all = rule.clone();
            (all.above, all.below) = (Some(f64::MIN), Some(f64::MAX));
            notices = all.step(&mut State::default(), &r, now);
        }
        let mut message = None;
        let mut sent = vec![];
        if let Some(n) = notices.iter_mut().find(|n| n.status == Status::Firing) {
            n.fires.truncate(20);
            app.quote_alert(&rule, n)?;
            message = Some(rule.text(&id, n)?);
            if self.flag("send") {
                sent = rule.deliver(&id, n, smtp, now);
            }
        }
        let list = r
            .list
            .iter()
            .take(1000)
            .map(|x| json!({"group": x.group, "value": x.value, "crossed": rule.crossed(x.value)}));
        ok(json!({
            "crossed": crossed, "value": alerts::worst(&rule, &r.list), "groups": r.list.len(),
            "results": list.collect::<Vec<_>>(), "message": message, "actions": sent,
        }))
    }
}
