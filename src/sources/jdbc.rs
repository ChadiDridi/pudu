//! Reads tables of databases, again and again if there is a schedule.

use std::sync::Arc;

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::databases::{number, text, Database, Kind};
use super::times::Times;
use super::{Ctx, Source, BATCH};
use crate::dates::{self, Zone};
use crate::event::{display, Event, Path};
use crate::filters::Opts;

pub struct Jdbc {
    db: Database,
    schedule: Option<Times>,
    statement: String,
    /// Their names with what stands for them.
    parameters: Vec<(String, String)>,
    /// The column whose last value is remembered. Otherwise it is the time.
    column: Option<String>,
    numeric: bool,
    record: bool,
    clean: bool,
    lowercase: bool,
    zone_name: String,
    zone: Zone,
    /// How many rows to ask for at once, if the statement says how.
    page: Option<i64>,
    target: Option<Path>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Last {
    value: String,
}

/// Puts values where a statement has their names, such as `:sql_last_value`.
fn fill(sql: &str, get: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(sql.len() + 32);
    let mut quote = None;
    let mut c = sql.char_indices().peekable();
    let mut before = ' ';
    while let Some((i, x)) = c.next() {
        match quote {
            Some(q) if q == x => quote = None,
            Some(_) => {}
            None if matches!(x, '\'' | '"' | '`') => quote = Some(x),
            None if x == ':' && before != ':' => {
                let rest = &sql[i + 1..];
                let n = rest.find(|x: char| !x.is_alphanumeric() && x != '_').unwrap_or(rest.len());
                if let Some(v) = get(&rest[..n]) {
                    out += &v;
                    while c.next_if(|(j, _)| *j <= i + n).is_some() {}
                    before = ' ';
                    continue;
                }
            }
            None => {}
        }
        out.push(x);
        before = x;
    }
    out
}

fn literal(kind: Kind, v: &Value) -> String {
    match v {
        Value::Null => "NULL".into(),
        Value::Number(_) | Value::Bool(_) => v.to_string(),
        Value::Array(a) => format!("({})", a.iter().map(|v| literal(kind, v)).collect::<Vec<_>>().join(", ")),
        v => kind.literal(&display(v)),
    }
}

impl Jdbc {
    pub fn new(o: &mut Opts) -> Result<Jdbc> {
        // Nothing has to be loaded, and rows come one after another anyway.
        o.ignore(&[
            "jdbc_driver_class",
            "jdbc_driver_library",
            "jdbc_fetch_size",
            "jdbc_pool_timeout",
            "jdbc_validate_connection",
            "jdbc_validation_timeout",
            "connection_retry_attempts",
            "connection_retry_attempts_wait_time",
            "sequel_opts",
            "sql_log_level",
            "last_run_metadata_path",
            "columns_charset",
            "charset",
        ]);
        for k in ["use_prepared_statements", "statement_retry_attempts_forever"] {
            ensure!(!o.bool(k, false)?, "{k} is not supported");
        }
        o.ignore(&["statement_retry_attempts", "statement_retry_attempts_wait_time"]);
        let mut db = Database::new(&o.need("jdbc_connection_string")?)?;
        if let Some(u) = o.str("jdbc_user") {
            db.user = u;
        }
        if let Some(p) = o.str("jdbc_password") {
            db.password = p;
        }
        if let Some(f) = o.str("jdbc_password_filepath") {
            db.password = std::fs::read_to_string(&f).with_context(|| f.clone())?.trim_end().into();
        }
        ensure!(!db.user.is_empty(), "missing required option 'jdbc_user'");
        let statement = match (o.str("statement"), o.str("statement_filepath")) {
            (Some(s), None) => s,
            (None, Some(f)) => std::fs::read_to_string(&f).with_context(|| f.clone())?,
            _ => bail!("one of statement and statement_filepath is needed"),
        };
        let column = o.str("tracking_column");
        let by_column = o.bool("use_column_value", false)?;
        ensure!(!by_column || column.is_some(), "use_column_value needs tracking_column");
        let zone = o.str("jdbc_default_timezone").unwrap_or_else(|| "UTC".into());
        o.ignore(&["plugin_timezone"]);
        let paging = o.bool("jdbc_paging_enabled", false)?;
        let explicit = o.str("jdbc_paging_mode").is_some_and(|m| m == "explicit");
        let size = o.num("jdbc_page_size")?.unwrap_or(100_000).max(1);
        Ok(Jdbc {
            schedule: o.str("schedule").map(|s| Times::parse(&s)).transpose()?,
            parameters: o.pairs("parameters")?.into_iter().map(|(k, v)| (k, literal(db.kind, &v))).collect(),
            column: column.filter(|_| by_column),
            numeric: match o.str("tracking_column_type").as_deref() {
                None | Some("numeric") => by_column,
                Some("timestamp") => false,
                Some(t) => bail!("tracking_column_type => {t}: expected numeric or timestamp"),
            },
            record: o.bool("record_last_run", true)?,
            clean: o.bool("clean_run", false)?,
            lowercase: o.bool("lowercase_column_names", true)?,
            zone: Zone::parse(&zone).with_context(|| format!("unknown time zone {zone}"))?,
            zone_name: zone,
            page: (paging && explicit).then_some(size),
            target: o.str("target").map(|t| Path::new(&t)),
            statement: statement.trim().trim_end_matches(';').into(),
            db,
        })
    }

    /// Asks once, and remembers how far it got when everything is stored. False if the server stops.
    fn once(&self, ctx: &Arc<Ctx>, last: &mut Last) -> Result<bool> {
        let begin = dates::now_ms();
        let known = if self.numeric { last.value.clone() } else { self.db.kind.literal(&last.value) };
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let mut new = None;
        let mut offset = 0;
        loop {
            let sql = fill(&self.statement, |n| match (n, self.page) {
                ("sql_last_value", _) => Some(known.clone()),
                ("size", Some(s)) => Some(s.to_string()),
                ("offset", Some(_)) => Some(offset.to_string()),
                _ => self.parameters.iter().find(|p| p.0 == n).map(|p| p.1.clone()),
            });
            let mut events = Vec::new();
            let mut rows = 0;
            let mut tracked = false;
            let mut go = true;
            self.db.ask(&sql, &self.zone_name, &|| ctx.stopping(), &mut |cols, cells| {
                rows += 1;
                let mut m = Map::new();
                for (c, v) in cols.iter().zip(cells) {
                    let name = if self.lowercase { c.name.to_lowercase() } else { c.name.clone() };
                    if let (Some(v), true) =
                        (v, self.column.as_ref().is_some_and(|t| t.eq_ignore_ascii_case(&c.name)))
                    {
                        tracked = true;
                        new = Some(text(v));
                    }
                    m.insert(name, v.map_or(Value::Null, |v| c.ty.value(v, self.zone)));
                }
                events.push(match &self.target {
                    None => Event::from_map(m),
                    Some(t) => {
                        let mut e = Event::from_map(Map::new());
                        e.set(t, m.into());
                        e
                    }
                });
                if events.len() >= BATCH {
                    go = ctx.send(std::mem::take(&mut events), None);
                }
                Ok(go)
            })?;
            if !go || !ctx.send(events, None) {
                return Ok(false);
            }
            if let (Some(c), true, false) = (&self.column, rows > 0, tracked) {
                bail!("there is no column {c}, or all its values are NULL");
            }
            offset += rows;
            if self.page.is_none_or(|p| rows < p) {
                break;
            }
        }
        // Whoever waits here hears of it when everything before is stored, or that it never will be.
        let ack = move || {
            let _ = tx.send(());
        };
        if !ctx.send(vec![], Some(Box::new(ack))) || rx.recv().is_err() {
            return Ok(false);
        }
        let value = match (&self.column, new) {
            (None, _) => self.local(begin),
            (Some(_), None) => return Ok(true),
            (Some(c), Some(v)) => {
                ensure!(
                    !self.numeric || number(&v).is_some(),
                    "{c} is no number ({v}), so tracking_column_type must be timestamp"
                );
                v
            }
        };
        *last = Last { value };
        if self.record {
            ctx.save(last);
        }
        Ok(true)
    }

    /// A time as the database writes it.
    fn local(&self, t: i64) -> String {
        dates::to_utc(self.zone.to_local(t)).format("%Y-%m-%d %H:%M:%S%.3f").to_string()
    }
}

impl Source for Jdbc {
    fn identity(&self) -> String {
        format!("{}\n{}", self.db.place(), self.statement)
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        let first = Last { value: if self.numeric { "0".into() } else { "1970-01-01 00:00:00".into() } };
        let mut last = ctx.load().filter(|_| !self.clean).unwrap_or_else(|| first.clone());
        if self.numeric && number(&last.value).is_none() {
            last = first;
        }
        let Some(schedule) = &self.schedule else {
            ctx.insist(|| self.once(&ctx, &mut last));
            return;
        };
        while ctx.wait_for(schedule) {
            if let Err(e) = self.once(&ctx, &mut last) {
                if ctx.stopping() {
                    return;
                }
                ctx.warn(&e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements() {
        let get = |n: &str| match n {
            "sql_last_value" => Some("'x:id'".to_string()),
            "id" => Some("5".into()),
            _ => None,
        };
        for (s, want) in [
            (
                "SELECT * FROM t WHERE a > :sql_last_value AND b = :id",
                "SELECT * FROM t WHERE a > 'x:id' AND b = 5",
            ),
            (
                "SELECT a::id, ':id', \":id\", :other, :ids FROM é",
                "SELECT a::id, ':id', \":id\", :other, :ids FROM é",
            ),
            (":id:id", "55"),
            ("a :", "a :"),
        ] {
            assert_eq!(fill(s, get), want);
        }
        let v = serde_json::json!([1, "a'b", null, true]);
        assert_eq!(literal(Kind::Postgres, &v), "(1, 'a''b', NULL, true)");
    }
}
