//! A file that says who was let in, who was not, and what they changed about who is.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

use super::Who;
use crate::config::{self, Watch};
use crate::dates::{format_ms, now_ms};

/// Something that happened.
#[derive(Default)]
pub struct Event<'a> {
    pub who: Option<&'a Who>,
    /// The name that was given, if it was not proved.
    pub name: &'a str,
    pub from: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub status: u16,
    pub why: &'a str,
}

pub struct Audit {
    cfg: config::Audit,
    path: PathBuf,
    node: String,
    /// The file and its length.
    file: Mutex<(File, u64)>,
}

fn open(p: &PathBuf) -> Result<(File, u64)> {
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let f = o.open(p).with_context(|| p.display().to_string())?;
    let n = f.metadata()?.len();
    Ok((f, n))
}

impl Audit {
    pub fn new(cfg: config::Audit, data: &std::path::Path, node: String) -> Result<Audit> {
        let path = data.join(&cfg.path);
        Ok(Audit { file: Mutex::new(open(&path)?), path, cfg, node })
    }

    pub fn wants(&self, w: Watch) -> bool {
        self.cfg.events.contains(&w)
    }

    pub fn write(&self, kind: Watch, e: &Event) {
        if !self.wants(kind) {
            return;
        }
        let mut o = Map::new();
        let mut put = |k: &str, v: Value| {
            if !matches!(&v, Value::Null) && v != "" && v != 0 {
                o.insert(k.into(), v);
            }
        };
        put("@timestamp", json!(format_ms(now_ms())));
        put("event.action", json!(kind.name()));
        put("user.name", json!(e.who.map_or(e.name, |w| &w.login.name)));
        if let Some(w) = e.who {
            put("user.realm", json!(w.login.realm));
            if !w.login.roles.is_empty() {
                put("user.roles", json!(w.login.roles));
            }
            if let Some((id, name)) = &w.key {
                put("apikey.id", json!(id));
                put("apikey.name", json!(name));
            }
        }
        put("origin.address", json!(e.from));
        put("request.method", json!(e.method));
        put("url.path", json!(e.path));
        put("response.status", json!(e.status));
        put("reason", json!(e.why));
        put("node.name", json!(self.node));
        let line = Value::Object(o).to_string() + "\n";
        if let Err(e) = self.append(line.as_bytes()) {
            eprintln!("error: {}: {e:#}", self.path.display());
        }
    }

    fn append(&self, line: &[u8]) -> Result<()> {
        let mut f = self.file.lock();
        if f.1 > 0 && f.1 + line.len() as u64 > self.cfg.max_mb << 20 {
            let old = |n: u32| {
                let mut p = self.path.clone().into_os_string();
                p.push(format!(".{n}"));
                PathBuf::from(p)
            };
            let _ = std::fs::remove_file(old(self.cfg.files));
            for n in (1..self.cfg.files).rev() {
                let _ = std::fs::rename(old(n), old(n + 1));
            }
            match self.cfg.files {
                0 => std::fs::remove_file(&self.path)?,
                _ => std::fs::rename(&self.path, old(1))?,
            }
            *f = open(&self.path)?;
        }
        f.0.write_all(line)?;
        f.1 += line.len() as u64;
        Ok(())
    }
}
