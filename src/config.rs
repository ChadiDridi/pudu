//! `pudu.toml`. Every setting has a default, so running without a file works.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub listen: String,
    pub data: PathBuf,
    /// Logstash-syntax files to run inside the server.
    pub pipelines: Vec<PathBuf>,
    pub storage: Storage,
    pub auth: Auth,
    pub tls: Tls,
    pub retention: Vec<Retention>,
    /// Lets alerts send mail.
    pub smtp: Option<Smtp>,
    pub snapshots: Snapshots,
    pub cluster: Option<Cluster>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            listen: "127.0.0.1:9200".into(),
            data: "data".into(),
            pipelines: vec![],
            storage: Storage::default(),
            auth: Auth::default(),
            tls: Tls::default(),
            retention: vec![],
            smtp: None,
            snapshots: Snapshots::default(),
            cluster: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Storage {
    /// Indexing buffer of each index being written to, at least 15. More makes ingestion
    /// cheaper. 0 means a share of the memory of the machine or container, 20 to 32.
    pub writer_memory_mb: usize,
    /// How many indices may keep a writer open at once. Others reopen on demand.
    pub max_open_writers: usize,
    /// Threads shared by all searches. 0 means one per CPU, at most 4.
    pub search_threads: usize,
    /// "request": a write is on disk before it is acknowledged.
    /// "async": synced every 5 seconds, a power cut can lose the last ones.
    pub durability: Durability,
    /// A search sees every write older than this.
    pub refresh_interval_ms: u64,
    /// Without any search, writes are committed to the index after this long.
    pub idle_commit_secs: u64,
    pub zstd_level: i32,
    /// "text_keyword" (like Elasticsearch) or "keyword" (smaller).
    pub dynamic_strings: String,
    /// Largest accepted HTTP request body.
    pub max_body_mb: usize,
}

impl Default for Storage {
    fn default() -> Self {
        Storage {
            writer_memory_mb: 0,
            max_open_writers: 4,
            search_threads: 0,
            durability: Durability::Request,
            refresh_interval_ms: 1000,
            idle_commit_secs: 30,
            zstd_level: 3,
            dynamic_strings: "text_keyword".into(),
            max_body_mb: 100,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Durability {
    Request,
    Async,
}

/// HTTPS instead of HTTP. The files are in PEM format, and read again when they change.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tls {
    /// The certificate of this server, followed by the ones that lead to a known authority.
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    /// Refuse clients without a certificate signed by this authority.
    pub client_ca: Option<PathBuf>,
}

/// Where snapshots may be kept.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Snapshots {
    /// Repositories of the type `fs` have to be in one of these directories.
    pub paths: Vec<PathBuf>,
    /// Access to S3 and what speaks like it, by the name that a repository calls it.
    pub s3: BTreeMap<String, S3>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct S3 {
    /// Such as `https://s3.eu-central-1.amazonaws.com`.
    pub endpoint: String,
    #[serde(default = "first_region")]
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
    /// The bucket is a part of the path, and not of the host name.
    #[serde(default = "yes")]
    pub path_style: bool,
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
}

fn first_region() -> String {
    "us-east-1".into()
}

/// Several servers that hold the same data.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cluster {
    /// Which of the nodes this one is.
    pub name: String,
    /// What the nodes show each other, at least 16 characters.
    pub secret: String,
    /// The address of every node, this one included, such as `https://10.0.0.1:9200`.
    pub nodes: BTreeMap<String, String>,
    /// Trust only this authority when connecting to other nodes, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
    /// How long nobody may hear from the leader before there is an election.
    #[serde(default = "two_seconds")]
    pub timeout_ms: u64,
    /// How much of the log is kept for nodes that were away. Those that missed more copy
    /// everything.
    #[serde(default = "log_size")]
    pub log_mb: u64,
    /// How many nodes have each document. New indices are then divided over the nodes. Without
    /// this, every node has everything.
    pub copies: Option<usize>,
    /// Into how many parts an index is divided at most, as many as there are nodes by default.
    pub shards: Option<usize>,
}

impl Cluster {
    /// The most parts an index can have.
    pub fn parts(&self) -> usize {
        self.shards.unwrap_or(self.nodes.len())
    }
}

fn two_seconds() -> u64 {
    2000
}

fn log_size() -> u64 {
    256
}

/// A server that takes mail from alerts.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Smtp {
    pub host: String,
    /// 465 is encrypted from the start, the others with `starttls`.
    #[serde(default = "submission")]
    pub port: u16,
    pub from: String,
    pub user: Option<String>,
    pub password: Option<String>,
    #[serde(default = "yes")]
    pub starttls: bool,
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
    /// The name this server introduces itself with.
    #[serde(default)]
    pub domain: String,
}

fn submission() -> u16 {
    587
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    pub users: Vec<User>,
    /// Allows listening on a public address with no users configured.
    pub allow_anonymous: bool,
    /// Without users, names under which this server may be called, besides addresses,
    /// `localhost` and names without a dot. Keeps web pages from reaching it through a
    /// domain of their own that points here.
    pub allowed_hosts: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// Output of `pudu hash-password`.
    pub password_hash: String,
    #[serde(default)]
    pub role: Role,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    /// Index documents only: for shippers.
    Write,
    #[default]
    Read,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retention {
    /// Index name pattern, such as `logs-*`.
    pub pattern: String,
    /// Deletes an index when its newest document is older than this, such as `30d`.
    pub max_age: Option<String>,
    /// Deletes the oldest matching indices while together they are larger than this.
    pub max_size_mb: Option<u64>,
}

/// What the machine has or the container may use, in bytes.
pub fn available_memory() -> u64 {
    static M: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *M.get_or_init(|| {
        let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
        let number = |p: &Path| read(p).trim().parse::<u64>().ok();
        let total = read(Path::new("/proc/meminfo"))
            .lines()
            .find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse::<u64>().ok())
            .map_or(1 << 30, |kb| kb << 10);
        let v1 = number(Path::new("/sys/fs/cgroup/memory/memory.limit_in_bytes"));
        // A limit can be set on any level above this process.
        let own = read(Path::new("/proc/self/cgroup"));
        let own = own.lines().find_map(|l| l.strip_prefix("0::/")).unwrap_or("").to_string();
        let root = Path::new("/sys/fs/cgroup");
        let v2 = root
            .join(own)
            .ancestors()
            .take_while(|p| p.starts_with(root))
            .filter_map(|p| number(&p.join("memory.max")))
            .min();
        [Some(total), v1, v2].into_iter().flatten().min().unwrap_or(total)
    })
}

impl Storage {
    /// The most documents to merge into one segment. Merging takes about 30 bytes of memory
    /// for each, and may use a quarter of what there is.
    pub fn merge_docs(&self) -> usize {
        (available_memory() / 4 / 30).clamp(500_000, 50_000_000) as usize
    }

    pub fn writer_memory(&self) -> usize {
        match self.writer_memory_mb {
            // Below 20 MB ever smaller segments are written and merged, at three times the cost.
            0 => (available_memory() as usize / 16).clamp(20 << 20, 32 << 20),
            mb => mb << 20,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Config> {
        let s = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
        let cfg: Config = toml::from_str(&s).with_context(|| format!("in {}", path.display()))?;
        cfg.check()?;
        Ok(cfg)
    }

    pub fn check(&self) -> Result<()> {
        anyhow::ensure!(
            !(1..15).contains(&self.storage.writer_memory_mb),
            "storage.writer_memory_mb must be at least 15, or 0 to choose automatically"
        );
        anyhow::ensure!(
            matches!(self.storage.dynamic_strings.as_str(), "text_keyword" | "keyword"),
            "storage.dynamic_strings must be \"text_keyword\" or \"keyword\""
        );
        anyhow::ensure!(
            self.tls.cert.is_some() == self.tls.key.is_some()
                && (self.tls.cert.is_some() || self.tls.client_ca.is_none()),
            "tls.cert and tls.key belong together, and tls.client_ca needs both"
        );
        if let Some(c) = &self.cluster {
            anyhow::ensure!(c.secret.len() >= 16, "cluster.secret must be at least 16 characters long");
            anyhow::ensure!(
                c.nodes.contains_key(&c.name),
                "cluster.nodes must contain this node, {:?}",
                c.name
            );
            anyhow::ensure!(c.timeout_ms >= 100, "cluster.timeout_ms must be at least 100");
            anyhow::ensure!(
                c.copies.is_none_or(|n| (1..=c.nodes.len()).contains(&n)),
                "cluster.copies must be between 1 and the number of nodes"
            );
            anyhow::ensure!(
                c.shards.is_none_or(|n| (1..=256).contains(&n)),
                "cluster.shards must be between 1 and 256"
            );
            for (n, a) in &c.nodes {
                let good = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
                anyhow::ensure!(
                    !n.is_empty() && n.len() <= 40 && n.chars().all(good),
                    "cluster.nodes: {n:?} is not a good name, use a-z, 0-9 and -"
                );
                anyhow::ensure!(
                    a.starts_with("http://") || a.starts_with("https://"),
                    "cluster.nodes: the address of {n} must begin with http:// or https://"
                );
            }
        }
        for (n, s) in &self.snapshots.s3 {
            anyhow::ensure!(
                s.endpoint.starts_with("http://") || s.endpoint.starts_with("https://"),
                "snapshots.s3.{n}.endpoint must begin with http:// or https://"
            );
        }
        for p in &self.snapshots.paths {
            anyhow::ensure!(p.is_absolute(), "snapshots.paths: {} must begin with /", p.display());
        }
        if let Some(s) = &self.smtp {
            anyhow::ensure!(s.from.contains('@'), "smtp.from must be a mail address");
            anyhow::ensure!(
                s.user.is_some() == s.password.is_some(),
                "smtp.user and smtp.password belong together"
            );
        }
        for r in &self.retention {
            if let Some(a) = &r.max_age {
                anyhow::ensure!(
                    crate::dates::parse_duration(a).is_some(),
                    "retention.max_age: bad duration {a:?}"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn example_file_shows_the_defaults() {
        let example: Config = toml::from_str(include_str!("../pudu.example.toml")).unwrap();
        assert_eq!(format!("{example:?}"), format!("{:?}", Config::default()));
    }

    #[test]
    fn finds_memory() {
        assert!(available_memory() > 16 << 20);
        assert!((20 << 20..=32 << 20).contains(&Storage::default().writer_memory()));
    }
}
