//! `pudu.toml`. Every setting has a default, so running without a file works.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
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
    pub analysis: Words,
    pub cluster: Option<Cluster>,
    /// Other servers and clusters whose indices can be searched from here, by the name that is put in front of
    /// those of their indices.
    pub remote: BTreeMap<String, Remote>,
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
            analysis: Words::default(),
            cluster: None,
            remote: BTreeMap::new(),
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
    /// How many threads may work on a search, all but one of them shared by all searches. 0 means one per CPU, at most 4.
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
    /// What the documents of all answers may take that are put together at the same time. 0 means a quarter of the
    /// memory of the machine or container.
    pub search_memory_mb: usize,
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
            search_memory_mb: 0,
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

/// Lists of words for analyzers.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Words {
    /// The folder with the files that settings such as `synonyms_path` may name. Without it, none are read.
    pub files: Option<PathBuf>,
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
    /// Belongs to keys that are only good for some time.
    pub session_token: Option<String>,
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

/// How to reach another server or cluster, and who this one is there.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    /// The address of one of its nodes, such as `https://logs.example.com:9200`, or a list of several.
    pub url: Several,
    /// An API key of that cluster, as it is given in `encoded` when it is made.
    pub api_key: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
    /// A search leaves it out if it does not answer, and says so. Without this, the search fails.
    #[serde(default = "yes")]
    pub skip_unavailable: bool,
    /// How long one answer may take.
    #[serde(default = "five_minutes")]
    pub timeout_secs: u64,
}

fn five_minutes() -> u64 {
    300
}

/// One of something, or a list.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Several {
    One(String),
    All(Vec<String>),
}

impl Several {
    pub fn list(&self) -> &[String] {
        match self {
            Several::One(s) => std::slice::from_ref(s),
            Several::All(l) => l,
        }
    }
}

impl Remote {
    fn check(&self, name: &str) -> Result<()> {
        let good = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        anyhow::ensure!(
            !name.is_empty() && name.len() <= 100 && name.chars().all(good) && !name.starts_with('-'),
            "remote.{name}: the name can only have letters, digits, - and _"
        );
        let l = self.url.list();
        anyhow::ensure!(!l.is_empty(), "remote.{name}.url is missing");
        for u in l {
            let host = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"));
            anyhow::ensure!(
                host.is_some_and(|h| !h.is_empty() && !h.starts_with('/') && !h.contains('@')),
                "remote.{name}.url: {u:?} is not like https://host:9200"
            );
        }
        anyhow::ensure!(
            self.user.is_some() == self.password.is_some(),
            "remote.{name}: user and password belong together"
        );
        anyhow::ensure!(
            self.api_key.is_none() || self.user.is_none(),
            "remote.{name}: either an api_key or a user is needed, not both"
        );
        anyhow::ensure!(self.timeout_secs > 0, "remote.{name}.timeout_secs must be at least 1");
        Ok(())
    }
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

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    pub users: Vec<User>,
    /// Allows listening on a public address with no users configured.
    pub allow_anonymous: bool,
    /// Without users, names under which this server may be called, besides addresses,
    /// `localhost` and names without a dot. Keeps web pages from reaching it through a
    /// domain of their own that points here.
    pub allowed_hosts: Vec<String>,
    /// How long a login in the web UI lasts.
    pub session_hours: u32,
    pub ldap: Option<Ldap>,
    pub oidc: Option<Oidc>,
    pub audit: Option<Audit>,
}

impl Default for Auth {
    fn default() -> Auth {
        Auth {
            users: vec![],
            allow_anonymous: false,
            allowed_hosts: vec![],
            session_hours: 12,
            ldap: None,
            oidc: None,
            audit: None,
        }
    }
}

impl Auth {
    /// Whether anybody has to say who they are.
    pub fn is_on(&self) -> bool {
        !self.users.is_empty() || self.ldap.is_some() || self.oidc.is_some()
    }

    /// All roles that are named here.
    pub fn role_names(&self) -> Vec<String> {
        let mut l: Vec<String> = self.users.iter().flat_map(User::all_roles).collect();
        if let Some(x) = &self.ldap {
            l.extend(x.roles.values().flatten().chain(&x.default_roles).cloned());
        }
        if let Some(x) = &self.oidc {
            l.extend(x.roles.values().flatten().chain(&x.default_roles).cloned());
        }
        l
    }

    fn check(&self) -> Result<()> {
        for (n, u) in self.users.iter().enumerate() {
            if u.name.is_empty() || u.name.contains(':') {
                bail!("auth.users: the name [{}] cannot be used", u.name);
            }
            if self.users[..n].iter().any(|x| x.name == u.name) {
                bail!("auth.users: [{}] is there twice", u.name);
            }
            if !crate::auth::is_hash(&u.password_hash) {
                bail!("auth.users: password_hash of [{}] is not from `pudu hash-password`", u.name);
            }
        }
        if self.session_hours == 0 || self.session_hours > 24 * 365 {
            bail!("auth.session_hours must be between 1 and {}", 24 * 365);
        }
        if self.audit.as_ref().is_some_and(|a| a.max_mb == 0 || a.path.as_os_str().is_empty()) {
            bail!("auth.audit needs a path, and max_mb of at least 1");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct User {
    pub name: String,
    /// Output of `pudu hash-password`.
    pub password_hash: String,
    /// `read` if nothing is said.
    pub role: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

impl User {
    pub fn new(name: &str, password_hash: String, role: &str) -> User {
        User { name: name.into(), password_hash, role: Some(role.into()), roles: vec![] }
    }

    pub fn all_roles(&self) -> Vec<String> {
        let l: Vec<String> = self.role.iter().chain(&self.roles).cloned().collect();
        if l.is_empty() {
            return vec!["read".into()];
        }
        l
    }
}

/// A directory server that knows users and their groups.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ldap {
    /// `ldaps://host:636`, or `ldap://host:389` with `starttls`.
    pub url: String,
    #[serde(default)]
    pub starttls: bool,
    /// Send passwords without encryption.
    #[serde(default)]
    pub allow_plain: bool,
    /// The entry of a user, such as `uid={0},ou=people,dc=example,dc=org`.
    pub user_dn: Option<String>,
    /// Or where to look for it, as `bind_dn`.
    pub user_base: Option<String>,
    #[serde(default = "uid")]
    pub user_filter: String,
    pub bind_dn: Option<String>,
    pub bind_password: Option<String>,
    /// The groups of a user in their own entry.
    #[serde(default = "member_of")]
    pub group_attribute: String,
    /// Where to look for groups. `{0}` in the filter is the entry of the user, `{1}` their name.
    pub group_base: Option<String>,
    #[serde(default = "member")]
    pub group_filter: String,
    /// The roles of each group.
    #[serde(default)]
    pub roles: BTreeMap<String, Vec<String>>,
    /// Roles that everybody has.
    #[serde(default)]
    pub default_roles: Vec<String>,
    /// How long an accepted password is not asked about again.
    #[serde(default = "five")]
    pub cache_minutes: u64,
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
}

fn uid() -> String {
    "(uid={0})".into()
}

fn member_of() -> String {
    "memberOf".into()
}

fn member() -> String {
    "(|(member={0})(uniqueMember={0})(memberUid={1}))".into()
}

fn five() -> u64 {
    5
}

/// A server where people log in with their browser, and that signs tokens.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: Option<String>,
    /// The address of this server as browsers see it, with `/_security/oidc/callback`. Without it,
    /// only tokens are accepted.
    pub redirect_url: Option<String>,
    /// What the button says.
    #[serde(default = "sso")]
    pub title: String,
    #[serde(default = "scopes")]
    pub scopes: Vec<String>,
    #[serde(default = "preferred_username")]
    pub name_claim: String,
    #[serde(default = "groups")]
    pub groups_claim: String,
    /// For whom tokens in requests have to be made: `client_id` by default.
    #[serde(default)]
    pub audiences: Vec<String>,
    /// The roles of each group.
    #[serde(default)]
    pub roles: BTreeMap<String, Vec<String>>,
    /// Roles that everybody has.
    #[serde(default)]
    pub default_roles: Vec<String>,
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    #[serde(default)]
    pub insecure: bool,
}

fn sso() -> String {
    "single sign-on".into()
}

fn scopes() -> Vec<String> {
    ["openid", "profile", "email"].map(Into::into).to_vec()
}

fn preferred_username() -> String {
    "preferred_username".into()
}

fn groups() -> String {
    "groups".into()
}

/// A file about who did what.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Audit {
    /// Within the data directory if it is not absolute.
    pub path: PathBuf,
    /// Then another file is begun.
    pub max_mb: u64,
    /// How many of the old ones are kept.
    pub files: u32,
    pub events: Vec<Watch>,
}

impl Default for Audit {
    fn default() -> Audit {
        let events = vec![Watch::Failed, Watch::Denied, Watch::Login, Watch::Security];
        Audit { path: "audit.log".into(), max_mb: 100, files: 5, events }
    }
}

/// What an audit log is about.
#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Watch {
    /// Somebody could not prove who they are.
    Failed,
    /// Somebody may not do what they asked for.
    Denied,
    /// Somebody began a session in the web UI.
    Login,
    /// Users, roles or API keys were changed.
    Security,
    /// Every request that changed something.
    Changes,
    /// Every request.
    All,
}

impl Watch {
    pub fn name(self) -> &'static str {
        match self {
            Watch::Failed => "authentication_failed",
            Watch::Denied => "access_denied",
            Watch::Login => "authentication_success",
            Watch::Security => "security_config_change",
            Watch::Changes | Watch::All => "access_granted",
        }
    }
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

    /// In bytes.
    pub fn search_memory(&self) -> u64 {
        match self.search_memory_mb {
            0 => (available_memory() / 4).max(32 << 20),
            mb => (mb as u64) << 20,
        }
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
        // Whoever may make an index can read what is in there.
        cfg.keeps_out(path, "the configuration")?;
        Ok(cfg)
    }

    /// Fails if something that is not for everybody is in the folder with lists of words.
    fn keeps_out(&self, path: &Path, what: &str) -> Result<()> {
        let Some(files) = &self.analysis.files else { return Ok(()) };
        let real = |p: &Path| p.canonicalize().or_else(|_| std::path::absolute(p));
        anyhow::ensure!(
            !real(path)?.starts_with(real(files)?),
            "analysis.files: {} is in {}, which has to be a folder only for lists of words",
            what,
            files.display()
        );
        Ok(())
    }

    pub fn check(&self) -> Result<()> {
        if let Some(d) = &self.analysis.files {
            anyhow::ensure!(d.is_dir(), "analysis.files: {} is not a folder", d.display());
            self.keeps_out(&self.data, "the data")?;
            self.tls.key.iter().try_for_each(|k| self.keeps_out(k, "the key for HTTPS"))?;
        }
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
        self.auth.check()?;
        self.remote.iter().try_for_each(|(n, r)| r.check(n))?;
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
