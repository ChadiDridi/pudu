//! Processors about addresses, names and browsers of the internet. `geoip` and `user_agent` after the modules of
//! Elasticsearch 7.10 (Apache License 2.0, see NOTICE), `community_id` after its open specification, the others
//! after what Elasticsearch 8.17 does.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::LazyLock;

use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::doc::{wrong_class, Doc, Field, Path};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use super::texts::{address, Filled};
use crate::filters::Env;
use crate::geoip::Db;
use crate::mustache::{java, Escape};

type Made = Result<Does, Fail>;

fn no_address(s: &str) -> Fail {
    Fail::arg(format!("'{s}' is not an IP string literal."))
}

pub fn agent(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = Field::fixed(&o.text("target_field")?.unwrap_or_else(|| "user_agent".into()));
    if let Some(f) = o.text("regex_file")?.filter(|f| f != "_default_") {
        let m = format!("regex file [{f}] doesn't exist (has to exist at node startup)");
        return Err(o.wrong("regex_file", m));
    }
    const ALL: [&str; 5] = ["name", "os", "device", "original", "version"];
    let only = match o.texts("properties")? {
        None => None,
        Some(l) => {
            let l: Vec<String> = l.iter().map(|s| s.to_lowercase()).collect();
            if let Some(s) = l.iter().find(|s| o.strict && !ALL.contains(&s.as_str())) {
                let m = "valid values are [NAME, OS, DEVICE, ORIGINAL, VERSION]";
                return Err(o.wrong("properties", format!("illegal property value [{s}]. {m}")));
            }
            Some(l)
        }
    };
    let kind = o.on("extract_device_type", false)?;
    let ignore = o.on("ignore_missing", false)?;
    o.take("ecs");
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let m = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => {
                return Err(Fail::arg(format!("field [{}] is null, cannot parse user-agent.", p.text)));
            }
            Value::String(s) => {
                let a = crate::agent::parse(s);
                let mut m = a.ecs(s);
                if kind {
                    m["device"]["type"] = a.kind(s).into();
                }
                if let Some(l) = &only {
                    m.retain(|k, _| l.contains(k));
                }
                m
            }
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        let to = target.at(d)?;
        d.set(&to, m.into())?;
        Ok(Flow::Go)
    }))
}

pub fn place(o: &mut Opts, env: &Env) -> Made {
    let field = o.field("field")?;
    let target = Field::fixed(&o.text("target_field")?.unwrap_or_else(|| o.kind.clone()));
    let file = o.text("database_file")?.unwrap_or_else(|| "GeoLite2-City.mmdb".into());
    let db = Db::new(&env.geoip, &file);
    let only = o.texts("properties")?.map(|l| l.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>());
    let ignore = o.on("ignore_missing", false)?;
    let first = o.on("first_only", true)?;
    o.on("download_database_on_pipeline_creation", true)?;
    if o.strict && !file.ends_with(".mmdb") {
        return Err(o.wrong("database_file", format!("[{file}] is not the name of a database")));
    }
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = d.find(&p, ignore)?.into_owned();
        if v.is_null() {
            let m = format!("field [{}] is null, cannot extract geoip information.", p.text);
            return if ignore { Ok(Flow::Go) } else { Err(Fail::arg(m)) };
        }
        if !db.exists() {
            // Documents should not get lost because a database is not there yet.
            d.append(&Path::new("tags")?, format!("_{}_database_unavailable_{file}", "geoip").into(), true)?;
            return Ok(Flow::Go);
        }
        let look = |v: &Value| -> Result<Map<String, Value>, Fail> {
            let Value::String(s) = v else { return Err(wrong_class(&p, v, "java.lang.String")) };
            let ip = address(s).ok_or_else(|| no_address(s))?;
            let mut m = db.lookup(ip).map_err(|e| Fail::new("exception", format!("{e:#}")))?;
            match &only {
                Some(l) => m.retain(|k, _| l.contains(k)),
                None => m.retain(|k, _| db.default_properties().contains(&k.as_str())),
            }
            Ok(m)
        };
        let to = target.at(d)?;
        let found = match &v {
            Value::Array(l) => {
                let mut all = Vec::new();
                for v in l {
                    if !v.is_string() {
                        let m = format!("array in field [{}] should only contain strings", p.text);
                        return Err(Fail::arg(m));
                    }
                    let m = look(v)?;
                    if first && !m.is_empty() {
                        d.set(&to, m.into())?;
                        return Ok(Flow::Go);
                    }
                    all.push(if m.is_empty() { Value::Null } else { m.into() });
                }
                let some = all.iter().any(|v| !v.is_null());
                (some && !first).then_some(Value::Array(all))
            }
            v => Some(look(v)?).filter(|m| !m.is_empty()).map(Value::Object),
        };
        if let Some(v) = found {
            d.set(&to, v)?;
        }
        Ok(Flow::Go)
    }))
}

/// The options of a processor that name fields, with what they are usually.
fn ways(o: &mut Opts, l: &[(&str, &str)]) -> Result<Vec<Path>, Fail> {
    l.iter().map(|(k, usual)| Path::new(&o.text(k)?.unwrap_or_else(|| (*usual).into()))).collect()
}

fn whole(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str()?.parse().ok())
}

fn protocol(s: &str) -> Option<u8> {
    Some(match s.to_lowercase().as_str() {
        "icmp" => 1,
        "igmp" => 2,
        "tcp" => 6,
        "udp" => 17,
        "gre" => 47,
        "icmp6" | "icmpv6" | "ipv6-icmp" => 58,
        "eigrp" => 88,
        "ospf" => 89,
        "pim" => 103,
        "sctp" => 132,
        _ => return None,
    })
}

/// What the answer to a message of ICMP has as its type. Others go one way.
fn answer(v6: bool, kind: i64) -> Option<i64> {
    let l: &[(i64, i64)] = match v6 {
        true => &[(128, 129), (133, 134), (135, 136), (130, 131), (144, 145)],
        false => &[(8, 0), (13, 14), (15, 16), (17, 18), (10, 9)],
    };
    l.iter().find_map(|(a, b)| (*a == kind).then_some(*b).or((*b == kind).then_some(*a)))
}

fn bytes_of(ip: IpAddr) -> Vec<u8> {
    match ip {
        IpAddr::V4(a) => a.octets().into(),
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or_else(|| a.octets().to_vec(), |a| a.octets().into()),
    }
}

/// See <https://github.com/corelight/community-id-spec>.
pub fn community_of(
    from: (IpAddr, u16),
    to: (IpAddr, u16),
    kind: u8,
    seed: u16,
    ports: bool,
    one_way: bool,
) -> String {
    let (mut a, mut b) = ((bytes_of(from.0), from.1), (bytes_of(to.0), to.1));
    if a > b && !one_way {
        std::mem::swap(&mut a, &mut b);
    }
    let mut l = seed.to_be_bytes().to_vec();
    l.extend(a.0.iter().chain(&b.0));
    l.extend([kind, 0]);
    if ports {
        l.extend(a.1.to_be_bytes().iter().chain(&b.1.to_be_bytes()));
    }
    let hash = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &l);
    format!("1:{}", base64::engine::general_purpose::STANDARD.encode(hash))
}

pub fn community(o: &mut Opts) -> Made {
    let f = ways(
        o,
        &[
            ("source_ip", "source.ip"),
            ("source_port", "source.port"),
            ("destination_ip", "destination.ip"),
            ("destination_port", "destination.port"),
            ("iana_number", "network.iana_number"),
            ("icmp_type", "icmp.type"),
            ("icmp_code", "icmp.code"),
            ("transport", "network.transport"),
        ],
    )?;
    let target = o.text("target_field")?.unwrap_or_else(|| "network.community_id".into());
    let target = Field::fixed(&target);
    let seed = o.whole("seed")?.unwrap_or(0);
    let Ok(seed) = u16::try_from(seed) else {
        return Err(o.wrong("seed", "must be a value between 0 and 65535"));
    };
    let ignore = o.on("ignore_missing", true)?;
    Ok(Box::new(move |d, _| {
        match flow(d, &f, seed, ignore)? {
            Some(s) => {
                let to = target.at(d)?;
                d.set(&to, s.into())?;
            }
            None if ignore => {}
            None => return Err(Fail::arg("unable to construct flow from document")),
        }
        Ok(Flow::Go)
    }))
}

fn flow(d: &Doc, f: &[Path], seed: u16, ignore: bool) -> Result<Option<String>, Fail> {
    let text = |p: &Path| -> Result<Option<String>, Fail> {
        match &*d.find(p, ignore)? {
            Value::Null => Ok(None),
            Value::String(s) => Ok(Some(s.clone())),
            v => Err(wrong_class(p, v, "java.lang.String")),
        }
    };
    let ip = |s: &str| address(s).ok_or_else(|| no_address(s));
    let Some(from) = text(&f[0])? else { return Ok(None) };
    let from = ip(&from)?;
    let Some(to) = text(&f[2])? else { return Ok(None) };
    let to = ip(&to)?;
    let has = |p: &Path| d.find(p, true).ok().filter(|v| !v.is_null()).map(|v| v.into_owned());
    let kind = match (has(&f[4]), d.find(&f[7], ignore)) {
        (Some(v), _) => whole(&v).and_then(|n| u8::try_from(n).ok()).ok_or_else(|| {
            Fail::arg(format!("could not convert value [{}] to transport protocol", java(&v)))
        })?,
        (_, v) => match &*v? {
            Value::Null => return Ok(None),
            v => {
                let s = java(v);
                let n = protocol(&s).or_else(|| s.parse().ok());
                n.ok_or_else(|| Fail::arg(format!("could not convert string [{s}] to transport protocol")))?
            }
        },
    };
    let (mut a, mut b, mut one_way, mut ports) = (0, 0, false, false);
    match kind {
        6 | 17 | 132 => {
            let port = |p: &Path, what: &str| {
                let v = d.find(p, ignore)?;
                let n = whole(&v).and_then(|n| u16::try_from(n).ok()).filter(|n| *n > 0);
                n.ok_or_else(|| Fail::arg(format!("invalid {what} port [{}]", java(&v))))
            };
            (a, b, ports) = (port(&f[1], "source")?, port(&f[3], "destination")?, true);
        }
        1 | 58 => {
            let number = |p: &Path, what: &str| {
                let v = d.find(p, ignore)?;
                if v.is_null() {
                    return Ok(None);
                }
                let n = whole(&v).filter(|n| (0..256).contains(n));
                n.map(Some).ok_or_else(|| Fail::arg(format!("invalid ICMP {what} [{}]", java(&v))))
            };
            let ty = number(&f[5], "type")?.unwrap_or(0);
            let code = number(&f[6], "code")?.unwrap_or(0);
            let other = answer(kind == 58, ty);
            one_way = other.is_none();
            (a, b, ports) = (ty as u16, other.unwrap_or(code) as u16, true);
        }
        _ => {}
    }
    Ok(Some(community_of((from, a), (to, b), kind, seed, ports, one_way)))
}

/// Whether an address belongs to one of the networks, some of which have names.
fn is_in(ip: IpAddr, net: &str) -> Result<bool, Fail> {
    let ip = match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        ip => ip,
    };
    let near = match ip {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => a.segments()[0] & 0xffc0 == 0xfe80,
    };
    let to_many = |scope: u16| match ip {
        IpAddr::V4(a) => scope == 2 && a.octets()[..3] == [224, 0, 0],
        IpAddr::V6(a) => a.segments()[0] & 0xff0f == 0xff00 | scope,
    };
    let everywhere = !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_multicast()
        || near
        || ip == IpAddr::V4(Ipv4Addr::BROADCAST));
    let private = match ip {
        IpAddr::V4(a) => a.is_private(),
        IpAddr::V6(a) => a.segments()[0] & 0xfe00 == 0xfc00,
    };
    Ok(match net {
        "loopback" => ip.is_loopback(),
        "global_unicast" | "unicast" => everywhere,
        "link_local_unicast" => near,
        "interface_local_multicast" => to_many(1),
        "link_local_multicast" => to_many(2),
        "multicast" => ip.is_multicast(),
        "unspecified" => ip.is_unspecified(),
        "private" => private,
        "public" => everywhere && !private,
        net => {
            let (a, bits) = net.split_once('/').map_or((net, None), |(a, b)| (a, Some(b)));
            let a = address(a).ok_or_else(|| no_address(a))?;
            let (a, ip) = (bytes_of(a), bytes_of(ip));
            let most = a.len() * 8;
            let bits = match bits {
                None => most,
                Some(b) => b.parse().ok().filter(|b| *b <= most).ok_or_else(|| no_address(net))?,
            };
            let bit = |l: &[u8], n: usize| l[n / 8] >> (7 - n % 8) & 1;
            a.len() == ip.len() && (0..bits).all(|n| bit(&a, n) == bit(&ip, n))
        }
    })
}

pub fn direction(o: &mut Opts) -> Made {
    let f = ways(o, &[("source_ip", "source.ip"), ("destination_ip", "destination.ip")])?;
    let target = Field::fixed(&o.text("target_field")?.unwrap_or_else(|| "network.direction".into()));
    let ignore = o.on("ignore_missing", true)?;
    let named = o.text("internal_networks_field")?;
    let nets = match (o.list("internal_networks")?, &named) {
        (Some(_), Some(_)) => {
            let m = "and [internal_networks_field] cannot both be used in the same processor";
            return Err(o.wrong("internal_networks", m));
        }
        (None, None) => {
            return Err(o.wrong("internal_networks", "or [internal_networks_field] must be specified"));
        }
        (l, _) => l.unwrap_or_default(),
    };
    let nets = nets.into_iter().map(|v| Filled::new(o, v, Escape::Json));
    let nets = nets.collect::<Result<Vec<_>, _>>()?;
    let named = named.map(|n| Path::new(&n)).transpose()?;
    Ok(Box::new(move |d, _| {
        let nets: Vec<String> = match &named {
            None => nets.iter().map(|n| n.value(d).map(|v| java(&v))).collect::<Result<_, _>>()?,
            Some(p) => match &*d.find(p, ignore)? {
                Value::Null => return Ok(Flow::Go),
                Value::Array(l) => l.iter().map(java).collect(),
                v => return Err(wrong_class(p, v, "java.util.List")),
            },
        };
        let mut l = Vec::new();
        for p in &f {
            match &*d.find(p, ignore)? {
                Value::Null if ignore => return Ok(Flow::Go),
                Value::Null => return Err(Fail::arg("unable to calculate network direction from document")),
                Value::String(s) => l.push(address(s).ok_or_else(|| no_address(s))),
                v => return Err(wrong_class(p, v, "java.lang.String")),
            }
        }
        let inside = |ip: Result<IpAddr, Fail>| -> Result<bool, Fail> {
            for n in &nets {
                if is_in(ip.clone()?, n)? {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let to = l.pop().unwrap();
        let word = match (inside(l.pop().unwrap())?, inside(to)?) {
            (true, true) => "internal",
            (true, false) => "outbound",
            (false, true) => "inbound",
            (false, false) => "external",
        };
        let p = target.at(d)?;
        d.set(&p, word.into())?;
        Ok(Flow::Go)
    }))
}

/// `%41` as the letter it stands for. What is no UTF-8 is replaced.
fn decoded(s: &str) -> String {
    let b = s.as_bytes();
    let hex = |n: usize| u8::from_str_radix(s.get(n..n + 2)?, 16).ok();
    let (mut out, mut i) = (Vec::with_capacity(b.len()), 0);
    while i < b.len() {
        match (b[i] == b'%').then(|| hex(i + 1)).flatten() {
            Some(c) => {
                out.push(c);
                i += 3;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether Java takes a text as the address of something.
fn is_uri(s: &str) -> bool {
    let b = s.as_bytes();
    let hex = |n: usize| b.get(n).is_some_and(u8::is_ascii_hexdigit);
    s.char_indices().all(|(i, c)| match c {
        '%' => hex(i + 1) && hex(i + 2),
        // Only around addresses of version 6.
        '[' | ']' => true,
        c if c.is_ascii() => c.is_ascii_alphanumeric() || "-_.!~*'();/?:@&=+$,#".contains(c),
        c => !c.is_control() && !c.is_whitespace(),
    }) && s.matches('#').count() < 2
}

/// A name that Java takes for one of a computer.
fn is_host(s: &str) -> bool {
    if s.starts_with('[') {
        return s.ends_with(']') && address(&s[1..s.len() - 1]).is_some_and(|a| a.is_ipv6());
    }
    if s.parse::<Ipv4Addr>().is_ok() {
        return true;
    }
    let fine = |l: &str| {
        !l.is_empty()
            && !l.starts_with('-')
            && !l.ends_with('-')
            && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    let l: Vec<&str> = s.strip_suffix('.').unwrap_or(s).split('.').collect();
    l.iter().all(|l| fine(l)) && l.last().is_some_and(|l| l.starts_with(|c: char| c.is_ascii_alphabetic()))
}

/// The parts of the address of something.
fn parts_of(s: &str) -> Option<Map<String, Value>> {
    let scheme = s.find([':', '/', '?', '#']).filter(|n| *n > 0 && s[*n..].starts_with(':'));
    let scheme = scheme.map(|n| &s[..n]).filter(|t| {
        t.starts_with(|c: char| c.is_ascii_alphabetic())
            && t.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    });
    // There has to be something after `http:` and `http://`.
    let said = s[scheme.map_or(0, |t| t.len() + 1)..].split('#').next().unwrap_or_default();
    let nothing = said.is_empty() && scheme.is_some() || said == "//" && !s.contains('#');
    let strict = is_uri(s) && !nothing;
    if strict && scheme.is_none() && s.split(['/', '?', '#']).next().is_some_and(|t| t.contains(':')) {
        return None;
    }
    if !strict {
        // Java's older reader takes more, but only what it knows.
        let known = scheme.map(str::to_lowercase);
        known.filter(|t| match t.as_str() {
            "http" | "https" | "ftp" | "file" => true,
            "jar" => s.contains("!/"),
            "mailto" => s.len() > "mailto:".len(),
            _ => false,
        })?;
    }
    let read = |s: &str| if strict { decoded(s) } else { s.to_string() };
    let mut m = Map::new();
    m.insert("scheme".into(), json!(scheme));
    m.insert("domain".into(), Value::Null);
    let rest = scheme.map_or(s, |t| &s[t.len() + 1..]);
    let (rest, fragment) = rest.split_once('#').map_or((rest, None), |(a, b)| (a, Some(b)));
    if let Some(f) = fragment {
        m.insert("fragment".into(), read(f).into());
    }
    if strict && scheme.is_some() && !rest.starts_with('/') {
        // There are no parts in it.
        return Some(m);
    }
    let (rest, query) = rest.split_once('?').map_or((rest, None), |(a, b)| (a, Some(b)));
    if let Some(q) = query {
        m.insert("query".into(), read(q).into());
    }
    let path = match rest.strip_prefix("//") {
        None => {
            if !strict {
                m.insert("domain".into(), "".into());
            }
            rest
        }
        Some(r) => {
            let n = r.find('/').unwrap_or(r.len());
            let (name, path) = r.split_at(n);
            let (user, host) = name.rsplit_once('@').map_or((None, name), |(a, b)| (Some(a), b));
            let end = host.rfind(']').map_or(0, |n| n + 1);
            let (host, port) = match host[end..].split_once(':') {
                Some((h, p)) => (&host[..end + h.len()], Some(p)),
                None => (host, None),
            };
            let number = port
                .filter(|p| !p.is_empty())
                .map(|p| p.parse::<i32>().ok().filter(|_| !p.starts_with(['+', '-'])));
            if (!strict || is_host(host)) && number != Some(None) {
                if !(strict && host.is_empty()) {
                    m.insert("domain".into(), host.into());
                }
                if let Some(Some(p)) = number {
                    m.insert("port".into(), p.into());
                }
                if let Some(u) = user {
                    let u = read(u);
                    if let Some((name, word)) = u.split_once(':') {
                        m.insert("username".into(), name.into());
                        m.insert("password".into(), word.into());
                    }
                    m.insert("user_info".into(), u.into());
                }
            } else if !strict || host.contains(['[', ']']) {
                return None;
            }
            path
        }
    };
    let path = read(path);
    if let Some((_, end)) = path.rsplit_once('/').and_then(|(_, last)| last.rsplit_once('.')) {
        m.insert("extension".into(), end.into());
    }
    m.insert("path".into(), path.into());
    Some(m)
}

pub fn uri(o: &mut Opts) -> Made {
    let field = o.need("field")?;
    let target = o.text("target_field")?.unwrap_or_else(|| "url".into());
    let gone = o.on("remove_if_successful", false)? && field != target;
    let keep = o.on("keep_original", true)?;
    let ignore = o.on("ignore_missing", false)?;
    let (field, target) = (Field::fixed(&field), Field::fixed(&target));
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let m = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => {
                return Err(Fail::null("Cannot invoke \"String.length()\" because \"this.input\" is null"));
            }
            Value::String(s) => {
                let m = parts_of(s).ok_or_else(|| Fail::arg(format!("unable to parse URI [{s}]")))?;
                let mut m = m;
                if keep {
                    m.insert("original".into(), s.as_str().into());
                }
                m
            }
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        if gone {
            d.remove(&p)?;
        }
        let to = target.at(d)?;
        d.set(&to, m.into())?;
        Ok(Flow::Go)
    }))
}

/// The list without the notes at its beginning.
static SUFFIXES: LazyLock<&str> = LazyLock::new(|| {
    let all = include_str!("../../assets/suffixes.txt");
    &all[all.find("\n!").map_or(0, |n| n + 1)..]
});

/// Whether a line is in the list, which is sorted.
fn is_suffix(line: &str) -> bool {
    let b = SUFFIXES.as_bytes();
    let start = |mut n: usize| {
        while n > 0 && b[n - 1] != b'\n' {
            n -= 1;
        }
        n
    };
    let (mut low, mut high) = (0, b.len());
    while low < high {
        let at = start((low + high) / 2);
        let end = b[at..].iter().position(|c| *c == b'\n').map_or(b.len(), |n| at + n);
        match b[at..end].cmp(line.as_bytes()) {
            std::cmp::Ordering::Equal => return true,
            std::cmp::Ordering::Less => low = end + 1,
            std::cmp::Ordering::Greater => high = at,
        }
    }
    false
}

/// How many of the last parts of a name nobody can have, which is 0 for one of no known kind.
fn suffix(l: &[&str]) -> usize {
    // No rule has more than four parts.
    (l.len().saturating_sub(5)..l.len())
        .find_map(|n| {
            let name = l[n..].join(".");
            if is_suffix(&format!("!{name}")) {
                return Some(l.len() - n - 1);
            }
            let above = l.get(n + 1..).filter(|l| !l.is_empty()).map(|l| format!("*.{}", l.join(".")));
            (is_suffix(&name) || above.is_some_and(|a| is_suffix(&a))).then_some(l.len() - n)
        })
        .unwrap_or(0)
}

pub fn domain(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = o.text("target_field")?.unwrap_or_default();
    let ignore = o.on("ignore_missing", true)?;
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let s = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => {
                return Err(Fail::arg("unable to set domain information for document"));
            }
            Value::String(s) => s.clone(),
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        let small = s.to_lowercase();
        let l: Vec<&str> = small.split('.').collect();
        let n = if l.iter().any(|p| p.is_empty()) { 0 } else { suffix(&l) };
        if n == 0 {
            return if ignore {
                Ok(Flow::Go)
            } else {
                Err(Fail::arg("unable to set domain information for document"))
            };
        }
        let mut put = |k: &str, v: String| {
            let name = if target.is_empty() { k.to_string() } else { format!("{target}.{k}") };
            d.set(&Path::new(&name)?, v.into())
        };
        let own = l.len() - n;
        put("domain", s.clone())?;
        put("top_level_domain", l[own..].join("."))?;
        if own > 0 {
            put("registered_domain", l[own - 1..].join("."))?;
        }
        // Only what is written the same way counts as something in front.
        if own > 1 && s.ends_with(&l[own - 1..].join(".")) {
            put("subdomain", l[..own - 1].join("."))?;
        }
        Ok(Flow::Go)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suffixes() {
        let n = |s: &str| suffix(&s.split('.').collect::<Vec<_>>());
        for (s, want) in [
            ("www.example.ac.uk", 2),
            ("example.org", 1),
            ("com", 1),
            ("localhost", 0),
            ("city.kobe.jp", 2),
            ("a.b.kobe.jp", 3),
            ("x.github.io", 1),
            ("foo.ck", 2),
            ("www.ck", 1),
            ("zw", 1),
            ("a.unknowntld", 0),
            (&("a.".repeat(100_000) + "b.kobe.jp"), 3),
        ] {
            assert_eq!(n(s), want, "{s}");
        }
    }

    #[test]
    fn flows() {
        // The first two are from the test data of the specification.
        let ip = |s: &str| s.parse().unwrap();
        let (a, b) = ((ip("128.232.110.120"), 34855), (ip("66.35.250.204"), 80));
        assert_eq!(community_of(a, b, 6, 0, true, false), "1:LQU9qZlK+B5F3KDmev6m5PMibrg=");
        assert_eq!(community_of(b, a, 6, 0, true, false), "1:LQU9qZlK+B5F3KDmev6m5PMibrg=");
        assert_eq!(community_of(a, b, 6, 1, true, false), "1:3V71V58M3Ksw/yuFALMcW0LAHvc=");
    }

    #[test]
    fn uris() {
        let run = |s: &str| parts_of(s).map(Value::Object).unwrap_or_default();
        let m = run("https://user:pw@www.example.org:8080/a/b.txt?q=1&r=%20#frag");
        assert_eq!(
            m,
            json!({"scheme": "https", "domain": "www.example.org", "port": 8080, "path": "/a/b.txt",
            "extension": "txt", "query": "q=1&r= ", "fragment": "frag", "user_info": "user:pw", "username": "user", "password": "pw"})
        );
        assert_eq!(run("mailto:a@b"), json!({"scheme": "mailto", "domain": null}));
        assert_eq!(run("http://h/a b"), json!({"scheme": "http", "domain": "h", "path": "/a b"}));
        assert_eq!(run("http://[::1]:5/x")["domain"], "[::1]");
        assert_eq!((run("%zz"), run("%{b}"), run("no url")), Default::default());
    }
}
