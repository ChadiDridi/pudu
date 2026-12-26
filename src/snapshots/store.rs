//! Where snapshots are kept: a directory, or S3 and what speaks like it.

use std::collections::BTreeSet;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::auth::hmac;
use crate::config;
use crate::dates;
use crate::net::{Answer, ClientTls, Http};
use crate::outputs::url_encode;

/// A slow line needs a while for one piece.
const PATIENCE: Duration = Duration::from_secs(600);
/// How long to wait before trying again.
const PAUSES: [u64; 3] = [500, 2_000, 5_000];
/// Requests for many small things that are sent at the same time.
const LANES: usize = 8;

/// Something that is kept.
#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    pub name: String,
    pub size: u64,
    /// When it was written, in milliseconds.
    pub time: i64,
}

/// Names are paths of plain letters. What is written under one is there as a whole, or not at all.
pub enum Store {
    Dir(Dir),
    S3(Box<S3>),
}

impl Store {
    pub fn put(&self, name: &str, b: &[u8]) -> Result<()> {
        match self {
            Store::Dir(d) => d.put(name, b),
            Store::S3(s) => s.put(name, b),
        }
        .with_context(|| format!("cannot write {name}"))
    }

    /// `None` if there is no such thing.
    pub fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match self {
            Store::Dir(d) => d.get(name),
            Store::S3(s) => s.get(name),
        }
        .with_context(|| format!("cannot read {name}"))
    }

    /// Everything below a directory, whose name ends with a slash.
    pub fn list(&self, dir: &str) -> Result<Vec<Item>> {
        match self {
            Store::Dir(d) => d.list(dir),
            Store::S3(s) => s.list(dir),
        }
        .with_context(|| format!("cannot list {dir}"))
    }

    /// What is gone already is fine.
    pub fn delete(&self, names: &[String]) -> Result<()> {
        match self {
            Store::Dir(d) => names.iter().try_for_each(|n| d.delete(n)),
            Store::S3(s) => many(names, |n| s.delete(n)).map(|_| ()),
        }
    }

    /// Reads several small things.
    pub fn get_all(&self, names: &[String]) -> Result<Vec<Option<Vec<u8>>>> {
        match self {
            Store::Dir(_) => names.iter().map(|n| self.get(n)).collect(),
            Store::S3(_) => many(names, |n| self.get(n)),
        }
    }

    /// Makes sure that everything written before stays there.
    pub fn settle(&self) {
        if let Store::Dir(d) = self {
            d.settle();
        }
    }
}

fn many<T: Send>(names: &[String], f: impl Fn(&str) -> Result<T> + Sync) -> Result<Vec<T>> {
    let mut out = Vec::with_capacity(names.len());
    for l in names.chunks(LANES) {
        out.extend(
            crate::shards::parallel(l.iter().collect(), |n| f(n)).into_iter().collect::<Result<Vec<_>>>()?,
        );
    }
    Ok(out)
}

pub struct Dir {
    root: PathBuf,
    /// Directories with something new in them.
    fresh: Mutex<BTreeSet<PathBuf>>,
}

impl Dir {
    pub fn new(root: PathBuf) -> Dir {
        Dir { root, fresh: Default::default() }
    }

    fn put(&self, name: &str, b: &[u8]) -> Result<()> {
        use std::io::Write;
        let p = self.root.join(name);
        let dir = p.parent().context("no directory")?;
        std::fs::create_dir_all(dir)?;
        // Nobody lists what begins with a dot.
        let tmp = dir.join(format!(".{}.tmp", p.file_name().unwrap_or_default().to_string_lossy()));
        let write = || -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(b)?;
            f.sync_all()?;
            std::fs::rename(&tmp, &p)
        };
        if let Err(e) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        self.fresh
            .lock()
            .extend(dir.ancestors().take_while(|d| d.starts_with(&self.root)).map(Path::to_path_buf));
        Ok(())
    }

    fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        match std::fs::read(self.root.join(name)) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn list(&self, dir: &str) -> Result<Vec<Item>> {
        fn walk(d: &Path, prefix: &str, out: &mut Vec<Item>) -> std::io::Result<()> {
            let l = match std::fs::read_dir(d) {
                Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
                l => l?,
            };
            for e in l {
                let e = e?;
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') {
                    continue;
                }
                let m = match e.metadata() {
                    // Deleted just now.
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    m => m?,
                };
                if m.is_dir() {
                    walk(&e.path(), &format!("{prefix}{name}/"), out)?;
                } else {
                    let t = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
                    let time = t.map_or(0, |t| t.as_millis() as i64);
                    out.push(Item { name: format!("{prefix}{name}"), size: m.len(), time });
                }
            }
            Ok(())
        }
        let mut out = Vec::new();
        walk(&self.root.join(dir), dir, &mut out)?;
        Ok(out)
    }

    fn delete(&self, name: &str) -> Result<()> {
        match std::fs::remove_file(self.root.join(name)) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                Err(e).with_context(|| format!("cannot delete {name}"))
            }
            _ => Ok(()),
        }
    }

    /// Deletes a directory if nothing is in it.
    pub fn remove(&self, dir: &str) {
        let _ = std::fs::remove_dir(self.root.join(dir));
    }

    fn settle(&self) {
        for d in std::mem::take(&mut *self.fresh.lock()) {
            // Some network file systems do not know this.
            let _ = std::fs::File::open(d).and_then(|f| f.sync_all());
        }
    }
}

pub struct S3 {
    http: Http,
    cfg: config::S3,
    scheme: String,
    host: String,
    /// What comes before every name in the path of a request, and before that in a listing.
    path: String,
    prefix: String,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn digest(b: &[u8]) -> String {
    hex(&Sha256::digest(b))
}

/// The text of the first element with this name, and what comes after it.
fn element<'a>(xml: &'a str, name: &str) -> Option<(&'a str, &'a str)> {
    let from = xml.find(&format!("<{name}>"))? + name.len() + 2;
    let len = xml[from..].find(&format!("</{name}>"))?;
    Some((&xml[from..from + len], &xml[from + len..]))
}

fn text(xml: &str, name: &str) -> Option<String> {
    let t = element(xml, name)?.0;
    let all =
        [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#34;", "\""), ("&apos;", "'"), ("&#39;", "'")];
    let t = all.iter().fold(t.to_string(), |t, (a, b)| t.replace(a, b));
    Some(t.replace("&amp;", "&"))
}

fn encode_path(p: &str) -> String {
    p.split('/').map(url_encode).collect::<Vec<_>>().join("/")
}

impl S3 {
    pub fn new(cfg: &config::S3, bucket: &str, base: &str) -> Result<S3> {
        let tls = ClientTls { ca: cfg.ca.clone(), insecure: cfg.insecure, identity: None };
        let (scheme, host) = cfg.endpoint.split_once("://").context("endpoint")?;
        let host = host.trim_end_matches('/');
        // The port is only a part of the name if it is not the usual one.
        let usual = if scheme == "https" { ":443" } else { ":80" };
        let host = host.strip_suffix(usual).unwrap_or(host);
        let (host, path) = match cfg.path_style {
            true => (host.to_string(), format!("/{bucket}/")),
            false => (format!("{bucket}.{host}"), "/".to_string()),
        };
        let base = base.trim_matches('/');
        let prefix = if base.is_empty() { String::new() } else { format!("{base}/") };
        let http = Http::keeping(LANES, &tls, PATIENCE)?;
        Ok(S3 { http, cfg: cfg.clone(), scheme: scheme.into(), host, path, prefix })
    }

    /// The headers that prove who sends a request (AWS Signature Version 4).
    fn sign(
        &self,
        now: i64,
        method: &str,
        path: &str,
        query: &str,
        body: &str,
        more: &[(&'static str, String)],
    ) -> Vec<(&'static str, String)> {
        let time = dates::to_utc(now).format("%Y%m%dT%H%M%SZ").to_string();
        let day = &time[..8];
        let mut all = vec![("host", self.host.clone()), ("x-amz-content-sha256", body.to_string())];
        all.push(("x-amz-date", time.clone()));
        all.extend(more.iter().cloned());
        all.extend(self.cfg.session_token.iter().map(|t| ("x-amz-security-token", t.clone())));
        all.sort();
        let names = all.iter().map(|h| h.0).collect::<Vec<_>>().join(";");
        let heads: String = all.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let request = format!("{method}\n{path}\n{query}\n{heads}\n{names}\n{body}");
        let scope = format!("{day}/{}/s3/aws4_request", self.cfg.region);
        let what = format!("AWS4-HMAC-SHA256\n{time}\n{scope}\n{}", digest(request.as_bytes()));
        let first = format!("AWS4{}", self.cfg.secret_key).into_bytes();
        let parts = [day, &self.cfg.region, "s3", "aws4_request", &what];
        let signature = parts.iter().fold(first, |k, p| hmac(&k)(p.as_bytes()).to_vec());
        let proof = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, Signature={}",
            self.cfg.access_key,
            hex(&signature)
        );
        // The client says for itself which host it asks.
        all.retain(|h| h.0 != "host");
        all.insert(0, ("authorization", proof));
        all
    }

    /// Sends a request, a few times if need be. The query has to be sorted by name.
    fn call(&self, method: &str, name: &str, query: &[(&str, &str)], body: &[u8]) -> Result<Answer> {
        self.call_with(method, name, query, &[], body)
    }

    fn call_with(
        &self,
        method: &str,
        name: &str,
        query: &[(&str, &str)],
        more: &[(&'static str, String)],
        body: &[u8],
    ) -> Result<Answer> {
        let path = match name {
            // The bucket itself.
            "" => encode_path(if self.path == "/" { "/" } else { self.path.trim_end_matches('/') }),
            n => encode_path(&format!("{}{}{n}", self.path, self.prefix)),
        };
        let query: Vec<String> = query.iter().map(|(k, v)| format!("{k}={}", url_encode(v))).collect();
        let query = query.join("&");
        let mark = if query.is_empty() { "" } else { "?" };
        let url = format!("{}://{}{path}{mark}{query}", self.scheme, self.host);
        let sum = digest(body);
        let mut pauses = PAUSES.iter();
        loop {
            let h = self.sign(dates::now_ms(), method, &path, &query, &sum, more);
            let h: Vec<(&str, &str)> = h.iter().map(|(k, v)| (*k, v.as_str())).collect();
            let r = self.http.send(method, &url, &h, body);
            let again = r.as_ref().map_or(true, |a| a.status >= 500 || matches!(a.status, 408 | 429));
            match pauses.next() {
                Some(ms) if again => std::thread::sleep(Duration::from_millis(*ms)),
                _ => return r,
            }
        }
    }

    fn fail(a: &Answer) -> anyhow::Error {
        let xml = String::from_utf8_lossy(&a.body);
        let get = |n| text(&xml, n).unwrap_or_default();
        anyhow::anyhow!("status {} {} {}", a.status, get("Code"), get("Message"))
    }

    pub fn put(&self, name: &str, b: &[u8]) -> Result<()> {
        let a = self.call("PUT", name, &[], b)?;
        if a.status != 200 {
            return Err(Self::fail(&a));
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Result<Option<Vec<u8>>> {
        let a = self.call("GET", name, &[], b"")?;
        match a.status {
            200 => Ok(Some(a.body)),
            404 if text(&String::from_utf8_lossy(&a.body), "Code").is_none_or(|c| c == "NoSuchKey") => {
                Ok(None)
            }
            _ => Err(Self::fail(&a)),
        }
    }

    /// The bytes from one place to another.
    pub fn range(&self, name: &str, from: u64, to: u64) -> Result<Vec<u8>> {
        let a = self.call_with("GET", name, &[], &[("range", format!("bytes={from}-{}", to - 1))], b"")?;
        let whole = a.status == 200 && from == 0;
        if !whole && a.status != 206 {
            return Err(Self::fail(&a));
        }
        anyhow::ensure!(a.body.len() as u64 == to - from, "{name} has changed while it was read");
        Ok(a.body)
    }

    /// Copies an object of another bucket, without fetching it.
    pub fn copy(&self, bucket: &str, name: &str, to: &str) -> Result<()> {
        let from = encode_path(&format!("/{bucket}/{name}"));
        let a = self.call_with("PUT", to, &[], &[("x-amz-copy-source", from)], b"")?;
        // An error can come after the server has begun to answer.
        if a.status != 200 || String::from_utf8_lossy(&a.body).contains("<Error>") {
            return Err(Self::fail(&a).context(format!("cannot copy {name}")));
        }
        Ok(())
    }

    pub fn list(&self, dir: &str) -> Result<Vec<Item>> {
        let prefix = format!("{}{dir}", self.prefix);
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let mut q = vec![("list-type", "2"), ("prefix", prefix.as_str())];
            if let Some(n) = &next {
                q.insert(0, ("continuation-token", n));
            }
            let a = self.call("GET", "", &q, b"")?;
            if a.status != 200 {
                return Err(Self::fail(&a));
            }
            let xml = String::from_utf8(a.body)?;
            let mut rest = xml.as_str();
            while let Some((c, after)) = element(rest, "Contents") {
                rest = after;
                let key = text(c, "Key").context("a listing without names")?;
                let Some(name) = key.strip_prefix(&self.prefix) else { bail!("a listing with other names") };
                out.push(Item {
                    name: name.to_string(),
                    size: text(c, "Size").and_then(|s| s.parse().ok()).unwrap_or(0),
                    time: text(c, "LastModified").and_then(|t| dates::parse_iso(&t)).unwrap_or(i64::MAX),
                });
            }
            next = text(&xml, "NextContinuationToken")
                .filter(|_| text(&xml, "IsTruncated").as_deref() == Some("true"));
            if next.is_none() {
                return Ok(out);
            }
        }
    }

    pub fn delete(&self, name: &str) -> Result<()> {
        let a = self.call("DELETE", name, &[], b"")?;
        if !matches!(a.status, 200 | 204 | 404) {
            return Err(Self::fail(&a).context(format!("cannot delete {name}")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The example for listing a bucket in the documentation of AWS, with the headers sent here.
    #[test]
    fn signature() {
        let cfg = config::S3 {
            endpoint: "https://s3.amazonaws.com:443/".into(),
            region: "us-east-1".into(),
            access_key: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: None,
            path_style: false,
            ca: None,
            insecure: false,
        };
        let s = S3::new(&cfg, "examplebucket", "").unwrap();
        assert_eq!(s.host, "examplebucket.s3.amazonaws.com");
        let now = dates::parse_iso("2013-05-24T00:00:00Z").unwrap();
        let h = s.sign(now, "GET", "/", "max-keys=2&prefix=J", &digest(b""), &[]);
        assert_eq!(h[2].1, "20130524T000000Z");
        let want = "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7";
        assert!(h[0].1.ends_with(want), "{}", h[0].1);
    }

    #[test]
    fn listing() {
        let x =
            "<R><Contents><Key>a/b&amp;c</Key><Size>5</Size></Contents><Contents><Key>d</Key></Contents></R>";
        let (c, rest) = element(x, "Contents").unwrap();
        assert_eq!((text(c, "Key").unwrap().as_str(), text(c, "Size").unwrap().as_str()), ("a/b&c", "5"));
        assert_eq!(text(element(rest, "Contents").unwrap().0, "Key").unwrap(), "d");
        assert!(element("<Key>cut off", "Key").is_none());
    }

    #[test]
    fn directory() {
        let root = std::env::temp_dir().join(format!("pudu-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let s = Store::Dir(Dir::new(root.clone()));
        assert_eq!(s.list("data/").unwrap(), vec![]);
        s.put("data/ab/abc", b"one").unwrap();
        s.put("data/ab/abc", b"three").unwrap();
        s.settle();
        std::fs::write(root.join("data/ab/.half.tmp"), "x").unwrap();
        let l = s.list("data/").unwrap();
        assert_eq!((l.len(), l[0].name.as_str(), l[0].size), (1, "data/ab/abc", 5));
        assert!(l[0].time > 1_600_000_000_000);
        assert_eq!(s.get("data/ab/abc").unwrap().unwrap(), b"three");
        s.delete(&["data/ab/abc".into(), "data/ab/never".into()]).unwrap();
        assert_eq!(s.get("data/ab/abc").unwrap(), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
