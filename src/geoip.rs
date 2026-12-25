//! Places and networks of IP addresses, from the `.mmdb` files of MaxMind and others.
//!
//! The files are mapped into memory instead of being read: only the pages looked at take memory,
//! and the system can take them back.

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use maxminddb::Reader;
use memmap2::Mmap;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};

struct Loaded {
    checked: Instant,
    changed: Option<SystemTime>,
    db: Arc<Reader<Mmap>>,
}

/// A database that is opened when needed, and again when the file changes.
#[derive(Clone, Debug)]
pub struct Db {
    path: PathBuf,
}

fn open(p: &Path) -> Result<Arc<Reader<Mmap>>> {
    static OPEN: OnceLock<Mutex<HashMap<PathBuf, Loaded>>> = OnceLock::new();
    let mut all = OPEN.get_or_init(Mutex::default).lock();
    let changed = || p.metadata().and_then(|m| m.modified()).ok();
    if let Some(l) = all.get_mut(p) {
        if l.checked.elapsed() < Duration::from_secs(30) || changed() == l.changed {
            if l.checked.elapsed() >= Duration::from_secs(30) {
                l.checked = Instant::now();
            }
            return Ok(l.db.clone());
        }
    }
    let f = std::fs::File::open(p).with_context(|| format!("cannot open {}", p.display()))?;
    // SAFETY: undefined if somebody writes into the file while it is mapped. The tools that
    // update these databases replace the file, which leaves the old one intact.
    #[allow(unsafe_code)]
    let map = unsafe { Mmap::map(&f) }.with_context(|| p.display().to_string())?;
    let db = Reader::from_source(map).with_context(|| format!("{} is not a database", p.display()))?;
    let db = Arc::new(db);
    all.insert(p.to_path_buf(), Loaded { checked: Instant::now(), changed: changed(), db: db.clone() });
    Ok(db)
}

impl Db {
    /// `name` in the directory for databases, or anywhere if it is a full path.
    pub fn new(dir: &Path, name: &str) -> Db {
        Db { path: if name.starts_with('/') { name.into() } else { dir.join(name) } }
    }

    pub fn exists(&self) -> bool {
        self.path.is_file()
    }

    /// Fails with an explanation when the file is not there.
    pub fn check(&self) -> Result<()> {
        if !self.exists() {
            bail!(
                "{} not found. Pudu comes without a database; get one (such as GeoLite2 from MaxMind, or DB-IP Lite) and put it there",
                self.path.display()
            );
        }
        open(&self.path).map(|_| ())
    }

    /// Everything known about an address, `None` if nothing is.
    fn raw(&self, ip: IpAddr) -> Result<Option<(Value, String, String)>> {
        let db = open(&self.path)?;
        let r = db.lookup(ip).with_context(|| self.path.display().to_string())?;
        let v = r.decode::<Value>().with_context(|| self.path.display().to_string())?;
        let net = r.network().map(|n| n.to_string()).unwrap_or_default();
        Ok(v.map(|v| (v, db.metadata().database_type.clone(), net)))
    }

    /// All fields with the names of the ingest processor. Empty if the address is unknown.
    pub fn lookup(&self, ip: IpAddr) -> Result<Map<String, Value>> {
        let mut m = Map::new();
        let Some((v, kind, net)) = self.raw(ip)? else { return Ok(m) };
        let mut put = |k: &str, v: &Value| {
            if !v.is_null() {
                m.insert(k.into(), v.clone());
            }
        };
        put("ip", &json!(ip.to_string()));
        put("network", &json!(net));
        if kind.contains("ASN") || v.get("autonomous_system_number").is_some() {
            put("asn", &v["autonomous_system_number"]);
            put("organization_name", &v["autonomous_system_organization"]);
        }
        put("continent_code", &v["continent"]["code"]);
        put("continent_name", &v["continent"]["names"]["en"]);
        put("country_iso_code", &v["country"]["iso_code"]);
        put("country_name", &v["country"]["names"]["en"]);
        put("country_in_european_union", &v["country"]["is_in_european_union"]);
        let region = &v["subdivisions"][0];
        if let (Some(c), Some(r)) = (v["country"]["iso_code"].as_str(), region["iso_code"].as_str()) {
            put("region_iso_code", &json!(format!("{c}-{r}")));
        }
        put("region_name", &region["names"]["en"]);
        put("city_name", &v["city"]["names"]["en"]);
        put("postal_code", &v["postal"]["code"]);
        put("timezone", &v["location"]["time_zone"]);
        put("accuracy_radius", &v["location"]["accuracy_radius"]);
        put("dma_code", &v["location"]["metro_code"]);
        if let (Some(lat), Some(lon)) =
            (v["location"]["latitude"].as_f64(), v["location"]["longitude"].as_f64())
        {
            put("location", &json!({"lat": lat, "lon": lon}));
        }
        Ok(m)
    }

    /// The same with the classic names of the Logstash filter.
    pub fn logstash(&self, ip: IpAddr) -> Result<Map<String, Value>> {
        let f = self.lookup(ip)?;
        let mut m = Map::new();
        for (k, v) in f {
            let k = match k.as_str() {
                "network" | "continent_name" | "accuracy_radius" | "country_in_european_union" => continue,
                "country_iso_code" => {
                    m.insert("country_code2".into(), v.clone());
                    "country_code3"
                }
                "region_iso_code" => {
                    let short = v.as_str().and_then(|s| s.split_once('-')).map_or(v.clone(), |p| json!(p.1));
                    m.insert("region_code".into(), short);
                    continue;
                }
                "organization_name" => "as_org",
                "location" => {
                    m.insert("latitude".into(), v["lat"].clone());
                    m.insert("longitude".into(), v["lon"].clone());
                    "location"
                }
                k => k,
            };
            m.insert(k.into(), v);
        }
        Ok(m)
    }

    /// The properties the ingest processor returns when none are named.
    pub fn default_properties(&self) -> &'static [&'static str] {
        let name = self.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.contains("ASN") {
            &["ip", "asn", "organization_name", "network"]
        } else {
            &[
                "continent_name",
                "country_iso_code",
                "country_name",
                "region_iso_code",
                "region_name",
                "city_name",
                "location",
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data");
        let db = Db::new(&dir, "GeoLite2-City.mmdb");
        db.check().unwrap();
        let m = db.lookup("89.160.20.112".parse().unwrap()).unwrap();
        assert_eq!((&m["country_iso_code"], &m["city_name"]), (&json!("SE"), &json!("Linköping")));
        assert_eq!(m["region_iso_code"], "SE-E");
        let l = db.logstash("89.160.20.112".parse().unwrap()).unwrap();
        assert_eq!((&l["country_code2"], &l["region_code"]), (&json!("SE"), &json!("E")));
        assert_eq!(l["location"]["lat"], l["latitude"]);
        assert!(db.lookup("10.0.0.1".parse().unwrap()).unwrap().is_empty());
        let asn = Db::new(&dir, "GeoLite2-ASN.mmdb").lookup("89.160.20.112".parse().unwrap()).unwrap();
        assert_eq!(asn["asn"], 29518);
        let none = Db::new(&dir, "nope.mmdb");
        assert!(none.check().unwrap_err().to_string().contains("not found"));
    }
}
