//! Reads the objects of a bucket, line by line, each of them once.

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{Ctx, Source, BATCH};
use crate::config;
use crate::filters::Opts;
use crate::sketch::hash_bytes;
use crate::snapshots::store::{Item, S3};

/// How much of an object is fetched at once.
const PIECE: u64 = 4 << 20;
/// Longer lines are cut.
const MAX_LINE: u64 = 4 << 20;

pub struct Bucket {
    s3: S3,
    bucket: String,
    prefix: String,
    exclude: Option<regex::Regex>,
    gzip: regex::Regex,
    delete: bool,
    backup: Option<(S3, String)>,
    backup_dir: Option<PathBuf>,
    interval: Duration,
    watch: bool,
}

/// What was read.
#[derive(Serialize, Deserialize, Default, Clone)]
struct Place {
    /// Objects, by a hash of what tells them apart.
    done: HashSet<u64>,
    /// How many events of one that was not read to its end.
    part: Option<(u64, u64)>,
}

fn id(i: &Item) -> u64 {
    hash_bytes(format!("{}\n{}\n{}", i.name, i.time, i.size).as_bytes())
}

/// An object, a piece at a time.
struct Object<'a> {
    s3: &'a S3,
    name: &'a str,
    size: u64,
    at: u64,
    piece: std::io::Cursor<Vec<u8>>,
}

impl Read for Object<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.piece.read(b)?;
        if n > 0 || b.is_empty() || self.at >= self.size {
            return Ok(n);
        }
        let end = (self.at + PIECE).min(self.size);
        let v = self.s3.range(self.name, self.at, end).map_err(std::io::Error::other)?;
        self.at = end;
        self.piece = std::io::Cursor::new(v);
        self.piece.read(b)
    }
}

impl Bucket {
    pub fn new(o: &mut Opts) -> Result<Bucket> {
        o.ignore(&["sincedb_path", "temporary_directory", "include_object_properties", "use_aws_bundled_ca"]);
        for k in ["role_arn", "aws_credentials_file", "proxy_uri"] {
            ensure!(o.str(k).is_none(), "{k} is not supported");
        }
        let bucket = o.need("bucket")?;
        let region = o.str("region").unwrap_or_else(|| "us-east-1".into());
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        let more = o.pairs("additional_settings")?;
        let mut path_style = o.bool("force_path_style", false)?;
        for (k, v) in more {
            match k.as_str() {
                "force_path_style" => path_style = v == true || v == "true",
                "follow_redirects" => {}
                k => bail!("additional_settings: {k} is not supported"),
            }
        }
        let endpoint = o.str("endpoint");
        let key = o.str("access_key_id").or_else(|| env("AWS_ACCESS_KEY_ID"));
        let secret = o.str("secret_access_key").or_else(|| env("AWS_SECRET_ACCESS_KEY"));
        let (Some(access_key), Some(secret_key)) = (key, secret) else {
            bail!("access_key_id and secret_access_key are needed, here or as AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY in the environment");
        };
        let cfg = config::S3 {
            endpoint: endpoint.unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com")),
            region,
            access_key,
            secret_key,
            session_token: o.str("session_token").or_else(|| env("AWS_SESSION_TOKEN")),
            path_style,
            ca: None,
            insecure: false,
        };
        ensure!(cfg.endpoint.contains("://"), "endpoint must be a URL");
        let before = o.str("backup_add_prefix").unwrap_or_default();
        let backup = match o.str("backup_to_bucket") {
            Some(b) => {
                ensure!(
                    b != bucket || !before.is_empty(),
                    "backup_to_bucket => {b} needs backup_add_prefix, or the copies would be read again"
                );
                Some((S3::new(&cfg, &b, "")?, before))
            }
            None => None,
        };
        Ok(Bucket {
            s3: S3::new(&cfg, &bucket, "")?,
            bucket,
            prefix: o.str("prefix").unwrap_or_default(),
            exclude: match o.str("exclude_pattern") {
                Some(p) => Some(regex::Regex::new(&p).context("exclude_pattern")?),
                None => None,
            },
            gzip: {
                let p = o.str("gzip_pattern").unwrap_or_else(|| r"\.gz(ip)?$".into());
                regex::Regex::new(&p.replace("\\Z", "$")).context("gzip_pattern")?
            },
            delete: o.bool("delete", false)?,
            backup,
            backup_dir: o.str("backup_to_dir").map(Into::into),
            interval: Duration::from_secs(o.num("interval")?.unwrap_or(60).max(1) as u64),
            watch: o.bool("watch_for_new_files", true)?,
        })
    }

    /// Reads what is new. False if the server stops.
    fn look(&self, ctx: &Arc<Ctx>, place: &Arc<Mutex<Place>>) -> Result<bool> {
        let mut l = self.s3.list(&self.prefix)?;
        l.sort_by(|a, b| (a.time, &a.name).cmp(&(b.time, &b.name)));
        {
            // What is not there any more need not be remembered.
            let there: HashSet<u64> = l.iter().map(id).collect();
            let mut p = place.lock();
            let n = p.done.len();
            p.done.retain(|d| there.contains(d));
            if p.done.len() != n {
                ctx.save(&*p);
            }
        }
        for i in &l {
            let skip = i.name.ends_with('/')
                || self.exclude.as_ref().is_some_and(|x| x.is_match(&i.name))
                // Their contents cannot be read before somebody asks for them.
                || self.backup.as_ref().is_some_and(|(_, p)| !p.is_empty() && i.name.starts_with(p.as_str()));
            if skip || place.lock().done.contains(&id(i)) {
                continue;
            }
            if ctx.stopping() {
                return Ok(false);
            }
            match self.object(ctx, i, place) {
                Ok(true) => {}
                Ok(false) => return Ok(false),
                Err(e) => {
                    let e = e.context(format!("s3 {}/{}", self.bucket, i.name));
                    // It may have been deleted or replaced since. All others can still be read.
                    ctx.warn(&e);
                }
            }
        }
        Ok(true)
    }

    fn object(&self, ctx: &Arc<Ctx>, i: &Item, place: &Arc<Mutex<Place>>) -> Result<bool> {
        let id = id(i);
        let skip = place.lock().part.filter(|p| p.0 == id).map_or(0, |p| p.1);
        let raw = Object { s3: &self.s3, name: &i.name, size: i.size, at: 0, piece: Default::default() };
        let mut r: Box<dyn BufRead> = if self.gzip.is_match(&i.name) {
            Box::new(BufReader::new(flate2::read::MultiGzDecoder::new(raw)))
        } else {
            Box::new(BufReader::with_capacity(64 << 10, raw))
        };
        let mut dec = ctx.codec.clone().decoder();
        let about = json!({"key": i.name, "bucket": self.bucket, "last_modified": crate::dates::format_ms(i.time), "size": i.size});
        let (mut n, mut events) = (0u64, Vec::new());
        let mut line = Vec::new();
        loop {
            line.clear();
            let end = (&mut r).take(MAX_LINE).read_until(b'\n', &mut line)? == 0;
            let new = if end {
                dec.flush()
            } else {
                line.pop_if(|b| *b == b'\n');
                dec.line(String::from_utf8_lossy(&line).into_owned())
            };
            for mut e in new {
                n += 1;
                if n > skip {
                    e.meta.insert("s3".into(), about.clone());
                    events.push(e);
                }
            }
            if !end && events.len() < BATCH {
                continue;
            }
            let (place, c) = (place.clone(), ctx.clone());
            let ack = move || {
                let mut p = place.lock();
                if end {
                    p.done.insert(id);
                    p.part = None;
                } else {
                    p.part = Some((id, n));
                }
                c.save(&*p);
            };
            if !end {
                if !ctx.send(std::mem::take(&mut events), Some(Box::new(ack))) {
                    return Ok(false);
                }
                continue;
            }
            if self.backup.is_none() && self.backup_dir.is_none() && !self.delete {
                return Ok(ctx.send(events, Some(Box::new(ack))));
            }
            // Only what is stored may be moved or deleted.
            let (tx, rx) = std::sync::mpsc::channel();
            let then = move || {
                ack();
                let _ = tx.send(());
            };
            if !ctx.send(events, Some(Box::new(then))) || rx.recv().is_err() {
                return Ok(false);
            }
            self.put_away(i)?;
            return Ok(true);
        }
    }

    fn put_away(&self, i: &Item) -> Result<()> {
        if let Some((to, before)) = &self.backup {
            to.copy(&self.bucket, &i.name, &format!("{before}{}", i.name))?;
        }
        if let Some(d) = &self.backup_dir {
            let name = i.name.trim_start_matches('/');
            ensure!(!name.split('/').any(|p| p == ".."), "a name that leads elsewhere");
            let p = d.join(name);
            std::fs::create_dir_all(p.parent().unwrap_or(d))?;
            let mut f = std::fs::File::create(&p).with_context(|| p.display().to_string())?;
            let mut raw =
                Object { s3: &self.s3, name: &i.name, size: i.size, at: 0, piece: Default::default() };
            std::io::copy(&mut raw, &mut f)?;
            f.flush()?;
            f.sync_all()?;
        }
        if self.delete {
            self.s3.delete(&i.name)?;
        }
        Ok(())
    }
}

impl Source for Bucket {
    fn identity(&self) -> String {
        format!("{}/{}", self.bucket, self.prefix)
    }

    fn run(self: Box<Self>, ctx: Arc<Ctx>) {
        let place = Arc::new(Mutex::new(ctx.load::<Place>().unwrap_or_default()));
        loop {
            // Nothing may be under way when the next look begins, or it would be read twice.
            if ctx.insist(|| self.look(&ctx, &place)) != Some(true) {
                return;
            }
            let (tx, rx) = std::sync::mpsc::channel::<()>();
            if !ctx.send(vec![], Some(Box::new(move || drop(tx)))) {
                return;
            }
            let _ = rx.recv();
            if !self.watch || !ctx.pause(self.interval) {
                return;
            }
        }
    }
}
