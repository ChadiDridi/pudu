//! Asks a directory server, such as OpenLDAP or Active Directory, whether a password is right and
//! which groups somebody is in.
//!
//! LDAP is a small protocol: each message is a tree of values that say their type and length.

use std::io::{Read, Write};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};

use super::roles_for;
use crate::config;
use crate::net::{self, ClientTls, Conn};

/// An answer larger than this is not one to a question asked here.
const LARGEST: usize = 16 << 20;

const SEQUENCE: u8 = 0x30;
const SET: u8 = 0x31;
const BOOLEAN: u8 = 1;
const INTEGER: u8 = 2;
const TEXT: u8 = 4;
const ENUM: u8 = 10;
const BIND: u8 = 0x60;
const BOUND: u8 = 0x61;
const UNBIND: u8 = 0x42;
const SEARCH: u8 = 0x63;
const ENTRY: u8 = 0x64;
const DONE: u8 = 0x65;
const REFERENCE: u8 = 0x73;
const EXTENDED: u8 = 0x77;
const EXTENDED_ANSWER: u8 = 0x78;
const START_TLS: &str = "1.3.6.1.4.1.1466.20037";

const NO_SUCH_OBJECT: u8 = 32;
const INVALID_DN: u8 = 34;
const INVALID_CREDENTIALS: u8 = 49;

fn value(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    let n = content.len();
    if n < 128 {
        out.push(n as u8);
    } else {
        let b = n.to_be_bytes();
        let b = &b[b.iter().take_while(|b| **b == 0).count()..];
        out.push(0x80 | b.len() as u8);
        out.extend(b);
    }
    out.extend(content);
    out
}

fn text(s: &str) -> Vec<u8> {
    value(TEXT, s.as_bytes())
}

fn number(n: i32) -> Vec<u8> {
    let b = n.to_be_bytes();
    let skip = b.windows(2).take_while(|w| w[0] == 0 && w[1] < 128).count();
    value(INTEGER, &b[skip..])
}

/// Splits off the first value: its type, its content, and what follows.
fn split(b: &[u8]) -> Result<(u8, &[u8], &[u8])> {
    let short = "the answer of the directory server is broken";
    let (&[tag, len], rest) = b.split_first_chunk::<2>().context(short)?;
    let (n, rest) = if len < 128 {
        (len as usize, rest)
    } else {
        let k = (len & 127) as usize;
        ensure!((1..=4).contains(&k) && rest.len() >= k, short);
        (rest[..k].iter().fold(0, |n, b| n << 8 | *b as usize), &rest[k..])
    };
    ensure!(rest.len() >= n, short);
    Ok((tag, &rest[..n], &rest[n..]))
}

fn all(mut b: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    let mut out = Vec::new();
    while !b.is_empty() {
        let (tag, content, rest) = split(b)?;
        out.push((tag, content));
        b = rest;
    }
    Ok(out)
}

/// Puts a name into a filter without letting it change what the filter means.
fn for_filter(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '*' | '(' | ')' | '\\' | '\0' => out.push_str(&format!("\\{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The same for the name of an entry.
fn for_dn(s: &str) -> String {
    let mut out = String::new();
    let last = s.chars().count().saturating_sub(1);
    for (i, c) in s.chars().enumerate() {
        match c {
            ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=' | '/' => out.extend(['\\', c]),
            '#' | ' ' if i == 0 || i == last => out.extend(['\\', c]),
            c if c.is_control() => {
                c.to_string().bytes().for_each(|b| out.push_str(&format!("\\{b:02x}")));
            }
            c => out.push(c),
        }
    }
    out
}

/// Compiles a filter such as `(&(objectClass=person)(uid=ada))`.
fn filter(s: &str) -> Result<Vec<u8>> {
    let (out, rest) = one(s.trim(), 0).with_context(|| format!("the LDAP filter [{s}] is wrong"))?;
    ensure!(rest.is_empty(), "the LDAP filter [{s}] has something after its end");
    Ok(out)
}

fn one(s: &str, depth: usize) -> Result<(Vec<u8>, &str)> {
    ensure!(depth < 20, "too deep");
    let s = s.strip_prefix('(').context("missing (")?;
    let close = |s: &str| -> Result<usize> { s.find(')').context("missing )") };
    let tag = match s.as_bytes().first() {
        Some(b'&') => 0xa0,
        Some(b'|') => 0xa1,
        Some(b'!') => 0xa2,
        _ => {
            let end = close(s)?;
            return Ok((simple(&s[..end])?, &s[end + 1..]));
        }
    };
    let (mut rest, mut parts, mut n) = (&s[1..], Vec::new(), 0);
    while rest.starts_with('(') {
        let (part, next) = one(rest, depth + 1)?;
        parts.extend(part);
        rest = next;
        n += 1;
    }
    ensure!(tag != 0xa2 || n == 1, "(! needs one filter");
    Ok((value(tag, &parts), rest.strip_prefix(')').context("missing )")?))
}

/// `\2a` and the like.
fn unescape(s: &str) -> Result<Vec<u8>> {
    let (mut out, mut b) = (Vec::new(), s.bytes());
    while let Some(c) = b.next() {
        if c != b'\\' {
            out.push(c);
            continue;
        }
        let hex = [b.next().context("bad escape")?, b.next().context("bad escape")?];
        out.push(u8::from_str_radix(std::str::from_utf8(&hex)?, 16)?);
    }
    Ok(out)
}

fn simple(s: &str) -> Result<Vec<u8>> {
    let (name, wanted) = s.split_once('=').context("missing =")?;
    let pair = |tag: u8, name: &str| -> Result<Vec<u8>> {
        Ok(value(tag, &[text(name), value(TEXT, &unescape(wanted)?)].concat()))
    };
    if let Some(name) = name.strip_suffix('>') {
        return pair(0xa5, name);
    }
    if let Some(name) = name.strip_suffix('<') {
        return pair(0xa6, name);
    }
    if let Some(name) = name.strip_suffix('~') {
        return pair(0xa8, name);
    }
    if let Some(l) = name.strip_suffix(':') {
        // `member:1.2.840.113556.1.4.1941:=` is how Active Directory looks into groups of groups.
        let mut l = l.split(':');
        let mut parts = Vec::new();
        let (attribute, mut dn, mut rule) = (l.next().unwrap_or(""), false, "");
        l.for_each(|x| if x.eq_ignore_ascii_case("dn") { dn = true } else { rule = x });
        if !rule.is_empty() {
            parts.extend(value(0x81, rule.as_bytes()));
        }
        if !attribute.is_empty() {
            parts.extend(value(0x82, attribute.as_bytes()));
        }
        parts.extend(value(0x83, &unescape(wanted)?));
        if dn {
            parts.extend(value(0x84, &[0xff]));
        }
        return Ok(value(0xa9, &parts));
    }
    ensure!(!name.is_empty(), "missing name");
    if wanted == "*" {
        return Ok(value(0x87, name.as_bytes()));
    }
    if !wanted.contains('*') {
        return pair(0xa3, name);
    }
    let l: Vec<&str> = wanted.split('*').collect();
    let mut parts = Vec::new();
    for (i, x) in l.iter().enumerate().filter(|(_, x)| !x.is_empty()) {
        let tag = if i == 0 { 0x80 } else { 0x81 + u8::from(i == l.len() - 1) };
        parts.extend(value(tag, &unescape(x)?));
    }
    Ok(value(0xa4, &[text(name), value(SEQUENCE, &parts)].concat()))
}

struct Client {
    conn: Conn,
    id: i32,
}

/// What was found: the name of an entry, and the values that were asked for.
struct Found {
    dn: String,
    values: Vec<String>,
}

impl Client {
    fn send(&mut self, op: &[u8]) -> Result<()> {
        self.id += 1;
        self.conn.write_all(&value(SEQUENCE, &[number(self.id), op.to_vec()].concat()))?;
        Ok(self.conn.flush()?)
    }

    /// The next answer: its type and content.
    fn receive(&mut self) -> Result<(u8, Vec<u8>)> {
        loop {
            let mut head = [0; 2];
            self.conn.read_exact(&mut head)?;
            let mut n = head[1] as usize;
            if n > 127 {
                let mut b = [0; 8];
                let k = n & 127;
                ensure!((1..=4).contains(&k), "the answer of the directory server is broken");
                self.conn.read_exact(&mut b[8 - k..])?;
                n = u64::from_be_bytes(b) as usize;
            }
            ensure!(head[0] == SEQUENCE && n <= LARGEST, "this is not a directory server");
            let mut b = vec![0; n];
            self.conn.read_exact(&mut b)?;
            let (_, id, rest) = split(&b)?;
            let (tag, content, _) = split(rest)?;
            let id = id.iter().fold(0, |n: i64, b| n << 8 | i64::from(*b));
            if id == 0 {
                bail!("the directory server closes the connection: {}", Self::result(content)?.1);
            }
            if id == i64::from(self.id) {
                return Ok((tag, content.to_vec()));
            }
        }
    }

    /// Code and text of a result.
    fn result(b: &[u8]) -> Result<(u8, String)> {
        let l = all(b)?;
        let code = l.first().filter(|x| x.0 == ENUM).and_then(|x| x.1.last()).context("no result")?;
        let text = l.get(2).map(|x| String::from_utf8_lossy(x.1).into_owned()).unwrap_or_default();
        Ok((*code, text))
    }

    /// Says who is asking. `false` if the password is wrong.
    fn bind(&mut self, dn: &str, password: &str) -> Result<bool> {
        self.send(&value(BIND, &[number(3), text(dn), value(0x80, password.as_bytes())].concat()))?;
        let (tag, b) = self.receive()?;
        ensure!(tag == BOUND, "unexpected answer to a bind");
        match Self::result(&b)? {
            (0, _) => Ok(true),
            (INVALID_CREDENTIALS | NO_SUCH_OBJECT | INVALID_DN, _) => Ok(false),
            (code, m) => bail!("cannot bind as [{dn}]: error {code} {m}"),
        }
    }

    /// Entries below `base`, or only that itself.
    fn search(&mut self, base: &str, whole: bool, filter: &[u8], attribute: &str) -> Result<Vec<Found>> {
        let op = [
            text(base),
            value(ENUM, &[if whole { 2 } else { 0 }]),
            value(ENUM, &[0]),
            number(1000),
            number(10),
            value(BOOLEAN, &[0]),
            filter.to_vec(),
            value(SEQUENCE, &text(attribute)),
        ];
        self.send(&value(SEARCH, &op.concat()))?;
        let mut out = Vec::new();
        loop {
            let (tag, b) = self.receive()?;
            match tag {
                ENTRY => {
                    let (_, dn, rest) = split(&b)?;
                    let (_, list, _) = split(rest)?;
                    let mut values = Vec::new();
                    for (_, a) in all(list)? {
                        for (tag, l) in all(a)? {
                            if tag == SET {
                                values.extend(
                                    all(l)?.into_iter().map(|v| String::from_utf8_lossy(v.1).into_owned()),
                                );
                            }
                        }
                    }
                    out.push(Found { dn: String::from_utf8_lossy(dn).into_owned(), values });
                }
                REFERENCE => {}
                DONE => {
                    return match Self::result(&b)? {
                        (0, _) => Ok(out),
                        (NO_SUCH_OBJECT, _) => Ok(vec![]),
                        (code, m) => bail!("cannot search [{base}]: error {code} {m}"),
                    }
                }
                _ => bail!("unexpected answer to a search"),
            }
        }
    }
}

pub struct Ldap {
    cfg: config::Ldap,
    host: String,
    port: u16,
    /// Encrypted from the start.
    tls: bool,
    /// How long an accepted password need not be asked about again.
    pub keep: Duration,
}

impl Ldap {
    pub fn new(cfg: config::Ldap) -> Result<Ldap> {
        let (tls, rest) = match cfg.url.split_once("://") {
            Some(("ldaps", r)) => (true, r),
            Some(("ldap", r)) => (false, r),
            _ => bail!("auth.ldap.url must begin with ldaps:// or ldap://"),
        };
        let rest = rest.trim_end_matches('/');
        let port = if tls { 636 } else { 389 };
        let (host, port) = match rest.rsplit_once(':') {
            Some((h, p)) if !p.ends_with(']') => (h, p.parse().context("auth.ldap.url: bad port")?),
            _ => (rest, port),
        };
        ensure!(!host.is_empty(), "auth.ldap.url has no host");
        ensure!(
            tls || cfg.starttls || cfg.allow_plain,
            "auth.ldap: passwords would be sent unencrypted. Use ldaps://, or starttls = true, or \
             allow_plain = true if nobody can listen"
        );
        ensure!(
            cfg.user_dn.is_some() != cfg.user_base.is_some(),
            "auth.ldap needs either user_dn or user_base"
        );
        if let Some(t) = &cfg.user_dn {
            ensure!(t.contains("{0}"), "auth.ldap.user_dn needs a {{0}} where the name of the user goes");
        }
        ensure!(cfg.user_filter.contains("{0}"), "auth.ldap.user_filter needs a {{0}}");
        filter(&cfg.user_filter.replace("{0}", "x"))?;
        filter(&cfg.group_filter.replace("{0}", "x").replace("{1}", "x"))?;
        ClientTls { ca: cfg.ca.clone(), insecure: cfg.insecure, identity: None }.check()?;
        let keep = Duration::from_secs(cfg.cache_minutes * 60);
        Ok(Ldap { host: host.into(), port, tls, keep, cfg })
    }

    fn connect(&self) -> Result<Client> {
        let tls = ClientTls { ca: self.cfg.ca.clone(), insecure: self.cfg.insecure, identity: None };
        if self.tls || !self.cfg.starttls {
            let conn = Conn::connect(&self.host, self.port, self.tls.then_some(&tls))?;
            return Ok(Client { conn, id: 0 });
        }
        let s = net::dial(&self.host, self.port)?;
        let mut c = Client { conn: Conn::Plain(s.try_clone()?), id: 0 };
        c.send(&value(EXTENDED, &value(0x80, START_TLS.as_bytes())))?;
        let (tag, b) = c.receive()?;
        let r = Client::result(&b)?;
        ensure!(tag == EXTENDED_ANSWER && r.0 == 0, "the directory server refuses STARTTLS: {}", r.1);
        Ok(Client { conn: tls.wrap(self.host.trim_matches(['[', ']']), s)?, id: c.id })
    }

    /// The roles of somebody, `None` if the name or the password is wrong.
    pub fn login(&self, name: &str, password: &str) -> Result<Option<Vec<String>>> {
        // A bind without a password always works: it means that nobody in particular asks.
        if name.is_empty() || password.is_empty() || name.contains('\0') || password.contains('\0') {
            return Ok(None);
        }
        let mut c = self.connect()?;
        let r = self.ask(&mut c, name, password);
        let _ = c.send(&[UNBIND, 0]);
        r
    }

    fn ask(&self, c: &mut Client, name: &str, password: &str) -> Result<Option<Vec<String>>> {
        let cfg = &self.cfg;
        let anything = filter("(objectClass=*)")?;
        let own = |c: &mut Client| -> Result<()> {
            let (dn, pw) = (cfg.bind_dn.as_deref().unwrap_or(""), cfg.bind_password.as_deref().unwrap_or(""));
            ensure!(dn.is_empty() != !pw.is_empty(), "auth.ldap: bind_dn and bind_password belong together");
            ensure!(c.bind(dn, pw)?, "auth.ldap.bind_dn or bind_password is wrong");
            Ok(())
        };
        let (dn, mut groups) = if let Some(t) = &cfg.user_dn {
            let dn = t.replace("{0}", &for_dn(name));
            if !c.bind(&dn, password)? {
                return Ok(None);
            }
            let l = c.search(&dn, false, &anything, &cfg.group_attribute)?;
            (dn, l.into_iter().flat_map(|f| f.values).collect::<Vec<_>>())
        } else {
            own(c)?;
            let f = filter(&cfg.user_filter.replace("{0}", &for_filter(name)))?;
            let mut l = c.search(cfg.user_base.as_deref().unwrap_or(""), true, &f, &cfg.group_attribute)?;
            ensure!(l.len() < 2, "auth.ldap.user_filter finds {} entries for [{name}]", l.len());
            let Some(u) = l.pop() else { return Ok(None) };
            if u.dn.is_empty() || !c.bind(&u.dn, password)? {
                return Ok(None);
            }
            (u.dn, u.values)
        };
        if let Some(base) = &cfg.group_base {
            if cfg.bind_dn.is_some() {
                own(c)?;
            }
            let f = cfg.group_filter.replace("{0}", &for_filter(&dn)).replace("{1}", &for_filter(name));
            groups.extend(c.search(base, true, &filter(&f)?, "1.1")?.into_iter().map(|g| g.dn));
        }
        Ok(Some(roles_for(&groups, &cfg.roles, &cfg.default_roles)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        assert_eq!(number(3), [2, 1, 3]);
        assert_eq!(number(127), [2, 1, 127]);
        assert_eq!(number(128), [2, 2, 0, 128]);
        assert_eq!(number(1000), [2, 2, 3, 232]);
        let long = value(TEXT, &[7; 300]);
        assert_eq!(long[..4], [4, 0x82, 1, 44]);
        assert_eq!(split(&long).unwrap(), (4, &[7; 300][..], &[][..]));
        for bad in
            [&[][..], &[4], &[4, 5, 1], &[4, 0x80], &[4, 0x85, 0, 0, 0, 0, 0], &[4, 0x84, 255, 255, 255, 255]]
        {
            assert!(split(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn names_stay_names() {
        assert_eq!(for_filter("a*)(uid=\\"), "a\\2a\\29\\28uid=\\5c");
        assert_eq!(for_dn("ada,ou=x"), "ada\\,ou\\=x");
        assert_eq!(for_dn(" #a "), "\\ #a\\ ");
        // What is escaped arrives as it was.
        assert_eq!(unescape(&for_filter("ä*(\\")).unwrap(), "ä*(\\".as_bytes());
    }

    #[test]
    fn filters() {
        let eq = |a: &str, b: &str| value(0xa3, &[text(a), text(b)].concat());
        assert_eq!(filter("(uid=ada)").unwrap(), eq("uid", "ada"));
        assert_eq!(filter("(a=\\28x)").unwrap(), eq("a", "(x"));
        assert_eq!(
            filter("(&(a=1)(!(b=2)))").unwrap(),
            value(0xa0, &[eq("a", "1"), value(0xa2, &eq("b", "2"))].concat())
        );
        assert_eq!(filter("(objectClass=*)").unwrap(), value(0x87, b"objectClass"));
        let parts = [value(0x80, b"a"), value(0x81, b"b"), value(0x82, b"c")].concat();
        assert_eq!(filter("(x=a*b*c)").unwrap(), value(0xa4, &[text("x"), value(SEQUENCE, &parts)].concat()));
        let ext = [value(0x81, b"1.2"), value(0x82, b"member"), value(0x83, b"x")].concat();
        assert_eq!(filter("(member:1.2:=x)").unwrap(), value(0xa9, &ext));
        for bad in ["", "a=b", "(a=b", "(a)", "(&(a=b)", "(a=b)x", "(!(a=b)(c=d))", "(a=\\4)", "(=x)"] {
            assert!(filter(bad).is_err(), "{bad}");
        }
    }
}
