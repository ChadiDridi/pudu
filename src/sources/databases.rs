//! Asks PostgreSQL and MySQL (or MariaDB), in their own protocols.

use std::io::{BufRead, BufReader, Read, Write};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use ring::digest;
use serde_json::{json, Value};

use crate::dates::{self, Zone};
use crate::net::{ClientTls, Conn};
use crate::scram::{Hash, Scram};

/// The largest value of a column, or message of a server.
const LARGEST: usize = 256 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Postgres,
    MySql,
}

/// When to use TLS.
#[derive(Clone, PartialEq, Debug)]
enum Tls {
    Never,
    /// If the server can.
    Prefer,
    /// Without looking at the certificate.
    Always,
    Verify,
}

#[derive(Clone, Debug)]
pub struct Database {
    pub kind: Kind,
    hosts: Vec<(String, u16)>,
    name: String,
    pub user: String,
    pub password: String,
    tls: Tls,
    ca: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Bool,
    Number,
    /// With or without an offset.
    Time,
    Date,
    Json,
    Text,
    Bytes,
    Bits,
    List(Box<Type>),
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub ty: Type,
}

/// What to do with a row. False if there is no need for more.
pub type Row<'a> = &'a mut dyn FnMut(&[Column], &[Option<&[u8]>]) -> Result<bool>;

pub fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Text, or base64 if it is none.
fn blob(b: &[u8]) -> Value {
    use base64::Engine as _;
    match std::str::from_utf8(b) {
        Ok(s) => json!(s),
        Err(_) => json!(base64::engine::general_purpose::STANDARD.encode(b)),
    }
}

/// A date as documents have it. What is more exact than milliseconds is kept.
pub fn time(s: &str, zone: Zone) -> Option<String> {
    let ms = dates::parse_date_in(s, zone)?;
    let more: String =
        s.split_once('.').map_or("", |x| x.1).chars().take_while(char::is_ascii_digit).skip(3).collect();
    let mut out = dates::format_ms(ms);
    if !more.trim_end_matches('0').is_empty() {
        out.insert_str(out.len() - 1, more.trim_end_matches('0'));
    }
    Some(out)
}

pub fn number(s: &str) -> Option<Value> {
    if let Ok(n) = s.parse::<i64>() {
        return Some(json!(n));
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(json!(n));
    }
    s.parse::<f64>().ok().filter(|f| f.is_finite()).map(|f| json!(f))
}

impl Type {
    pub fn value(&self, b: &[u8], zone: Zone) -> Value {
        let s = || String::from_utf8_lossy(b);
        let or_text = |v: Option<Value>| v.unwrap_or_else(|| json!(s()));
        match self {
            Type::Bool => json!(matches!(b, b"t" | b"1" | b"\x01" | b"true")),
            Type::Number => or_text(number(&s())),
            // MySQL has dates that are none.
            Type::Time | Type::Date if b.starts_with(b"0000-00-00") => Value::Null,
            Type::Time => or_text(time(&s(), zone).map(Value::from)),
            Type::Date => or_text(time(&s(), Zone::UTC).map(Value::from)),
            Type::Json => or_text(serde_json::from_slice(b).ok()),
            Type::Text => json!(s()),
            Type::Bytes => match b.strip_prefix(b"\\x") {
                Some(h) if h.len() % 2 == 0 && h.iter().all(u8::is_ascii_hexdigit) => {
                    let d = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
                    blob(&h.chunks(2).map(|c| d(c[0]) << 4 | d(c[1])).collect::<Vec<_>>())
                }
                _ => blob(b),
            },
            Type::Bits if b.len() <= 8 => json!(b.iter().fold(0u64, |n, x| n << 8 | u64::from(*x))),
            Type::Bits => blob(b),
            Type::List(t) => or_text(list(&s(), t, zone)),
        }
    }
}

/// `{1,NULL,"a b",{2}}`
fn list(s: &str, t: &Type, zone: Zone) -> Option<Value> {
    // Those that do not begin with 1 say so: `[0:1]={1,2}`.
    let s = if s.starts_with('[') { s.split_once('=')?.1 } else { s };
    let mut open: Vec<Vec<Value>> = Vec::new();
    let mut c = s.chars().peekable();
    loop {
        match c.next()? {
            '{' => open.push(vec![]),
            '}' => {
                let done = Value::Array(open.pop()?);
                let Some(l) = open.last_mut() else { return c.next().is_none().then_some(done) };
                l.push(done);
            }
            ',' => {}
            '"' => {
                let mut v = String::new();
                loop {
                    match c.next()? {
                        '"' => break,
                        '\\' => v.push(c.next()?),
                        x => v.push(x),
                    }
                }
                open.last_mut()?.push(t.value(v.as_bytes(), zone));
            }
            x => {
                let mut v = String::from(x);
                while let Some(x) = c.next_if(|x| !matches!(x, ',' | '}')) {
                    v.push(x);
                }
                open.last_mut()?.push(if v == "NULL" { Value::Null } else { t.value(v.as_bytes(), zone) });
            }
        }
    }
}

/// A connection on which an answer may take as long as it wants, but not longer than the server runs.
struct Patient<'a> {
    c: Conn,
    stopping: &'a dyn Fn() -> bool,
}

impl Read for Patient<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        use std::io::ErrorKind::{TimedOut, WouldBlock};
        loop {
            match self.c.read(b) {
                Ok(0) => return Err(std::io::Error::other("the server hung up")),
                Err(e) if matches!(e.kind(), TimedOut | WouldBlock) && !(self.stopping)() => {}
                r => return r,
            }
        }
    }
}

struct Wire<'a> {
    r: BufReader<Patient<'a>>,
    buf: Vec<u8>,
    /// Counts the packets of MySQL.
    seq: u8,
}

impl<'a> Wire<'a> {
    fn new(c: Conn, stopping: &'a dyn Fn() -> bool) -> Result<Wire<'a>> {
        c.tcp().set_read_timeout(Some(Duration::from_millis(500)))?;
        // Notices when the other machine is gone while a query takes long.
        let k = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(60))
            .with_interval(Duration::from_secs(20));
        socket2::SockRef::from(c.tcp()).set_tcp_keepalive(&k)?;
        Ok(Wire { r: BufReader::with_capacity(32 << 10, Patient { c, stopping }), buf: vec![], seq: 0 })
    }

    fn say(&mut self, b: &[u8]) -> Result<()> {
        let c = &mut self.r.get_mut().c;
        c.write_all(b)?;
        Ok(c.flush()?)
    }

    fn fill(&mut self, n: usize) -> Result<()> {
        ensure!(self.buf.len() + n <= LARGEST, "a row of more than {} MB", LARGEST >> 20);
        let mut left = n;
        while left > 0 {
            let b = self.r.fill_buf()?;
            let k = b.len().min(left);
            self.buf.extend_from_slice(&b[..k]);
            self.r.consume(k);
            left -= k;
        }
        Ok(())
    }

    /// A message of PostgreSQL. What it says is in the buffer.
    fn message(&mut self) -> Result<u8> {
        self.buf.clear();
        self.fill(5)?;
        let (kind, n) = (self.buf[0], i32::from_be_bytes(self.buf[1..5].try_into()?));
        ensure!(n >= 4, "unexpected answer, is this PostgreSQL?");
        self.buf.clear();
        self.fill(n as usize - 4)?;
        Ok(kind)
    }

    /// A packet of MySQL.
    fn packet(&mut self) -> Result<()> {
        self.buf.clear();
        loop {
            let mut h = [0; 4];
            self.r.read_exact(&mut h)?;
            let n = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
            self.seq = h[3].wrapping_add(1);
            self.fill(n)?;
            if n < 0xff_ffff {
                return Ok(());
            }
        }
    }

    fn put(&mut self, b: &[u8]) -> Result<()> {
        ensure!(b.len() < 0xff_ffff, "the statement is too long");
        let mut p = (b.len() as u32).to_le_bytes()[..3].to_vec();
        p.push(self.seq);
        p.extend(b);
        self.say(&p)
    }
}

/// Reads parts of a message.
struct Parts<'a>(&'a [u8]);

const ODD: &str = "unexpected answer of the server";

impl<'a> Parts<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n).context(ODD)?;
        self.0 = b;
        Ok(a)
    }

    fn big(&mut self, n: usize) -> Result<i64> {
        Ok(self.take(n)?.iter().fold(0, |v, x| v << 8 | i64::from(*x)))
    }

    fn little(&mut self, n: usize) -> Result<u64> {
        Ok(self.take(n)?.iter().rev().fold(0, |v, x| v << 8 | u64::from(*x)))
    }

    fn word(&mut self) -> Result<&'a [u8]> {
        let n = self.0.iter().position(|b| *b == 0).context(ODD)?;
        let w = self.take(n)?;
        self.take(1)?;
        Ok(w)
    }

    /// A length of MySQL. `None` stands for NULL.
    fn length(&mut self) -> Result<Option<usize>> {
        Ok(Some(match self.take(1)?[0] {
            251 => return Ok(None),
            252 => self.little(2)? as usize,
            253 => self.little(3)? as usize,
            254 => self.little(8)? as usize,
            255 => bail!(ODD),
            n => n.into(),
        }))
    }

    fn string(&mut self) -> Result<Option<&'a [u8]>> {
        match self.length()? {
            None => Ok(None),
            Some(n) => self.take(n).map(Some),
        }
    }
}

fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b).map(|(a, b)| a ^ b).collect()
}

/// The proof of a password that a MySQL server wants.
fn mysql_proof(plugin: &str, password: &str, salt: &[u8]) -> Result<Vec<u8>> {
    if password.is_empty() {
        return Ok(vec![]);
    }
    let salt = salt.get(..20).context(ODD)?;
    Ok(match plugin {
        "mysql_native_password" => {
            let sha = |b: &[u8]| digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, b);
            let one = sha(password.as_bytes());
            let two = sha(one.as_ref());
            xor(one.as_ref(), sha(&[salt, two.as_ref()].concat()).as_ref())
        }
        "caching_sha2_password" => {
            let sha = |b: &[u8]| digest::digest(&digest::SHA256, b);
            let one = sha(password.as_bytes());
            let two = sha(one.as_ref());
            xor(one.as_ref(), sha(&[two.as_ref(), salt].concat()).as_ref())
        }
        p => bail!("the server wants the login method {p}, which is not supported"),
    })
}

fn mysql_error(b: &[u8]) -> anyhow::Error {
    let mut p = Parts(b.get(1..).unwrap_or(&[]));
    let code = p.little(2).unwrap_or(0);
    let m = match p.0 {
        [b'#', rest @ ..] => rest.get(5..).unwrap_or(&[]),
        m => m,
    };
    anyhow::anyhow!("error {code}: {}", text(m))
}

fn mysql_type(ty: u8, len: u64, charset: u64) -> Type {
    let binary = charset == 63;
    match ty {
        // How everybody writes a boolean.
        1 if len == 1 => Type::Bool,
        0..=5 | 8 | 9 | 13 | 246 => Type::Number,
        7 | 12 => Type::Time,
        10 => Type::Date,
        16 if len == 1 => Type::Bool,
        16 => Type::Bits,
        245 => Type::Json,
        249..=254 if binary => Type::Bytes,
        _ => Type::Text,
    }
}

fn postgres_type(oid: i64) -> Type {
    let list = |t| Type::List(Box::new(t));
    match oid {
        16 => Type::Bool,
        17 => Type::Bytes,
        20 | 21 | 23 | 26 | 700 | 701 | 1700 => Type::Number,
        114 | 3802 => Type::Json,
        1082 => Type::Date,
        1114 | 1184 => Type::Time,
        1000 => list(Type::Bool),
        1001 => list(Type::Bytes),
        1005 | 1007 | 1016 | 1021 | 1022 | 1028 | 1231 => list(Type::Number),
        199 | 3807 => list(Type::Json),
        1182 => list(Type::Date),
        1115 | 1185 => list(Type::Time),
        1002 | 1003 | 1009 | 1014 | 1015 | 1041 | 2951 => list(Type::Text),
        _ => Type::Text,
    }
}

impl Database {
    /// Reads a `jdbc:` URL.
    pub fn new(url: &str) -> Result<Database> {
        let rest = url.strip_prefix("jdbc:").context("a connection string begins with jdbc:")?;
        let (scheme, rest) =
            rest.split_once(':').context("a connection string looks like jdbc:postgresql://host/name")?;
        let (kind, port) = match scheme {
            "postgresql" => (Kind::Postgres, 5432),
            "mysql" | "mariadb" => (Kind::MySql, 3306),
            s => bail!("databases of the kind {s} are not supported. Available: postgresql, mysql, mariadb"),
        };
        let (place, options) = rest.split_once('?').unwrap_or((rest, ""));
        let (hosts, name) = match place.strip_prefix("//") {
            Some(p) => p.split_once('/').unwrap_or((p, "")),
            None => ("", place),
        };
        let dec = |s: &str| crate::filters::url_decode(s, false).unwrap_or_else(|| s.to_string());
        let mut d = Database {
            kind,
            hosts: hosts
                .split(',')
                .map(|h| {
                    Ok(match h.rsplit_once(':') {
                        // Colons are also a part of addresses.
                        Some((h, p)) if !p.contains(']') => {
                            (h.to_string(), p.parse().with_context(|| format!("bad port {p}"))?)
                        }
                        _ => (if h.is_empty() { "localhost" } else { h }.to_string(), port),
                    })
                })
                .collect::<Result<_>>()?,
            name: dec(name),
            user: String::new(),
            password: String::new(),
            tls: Tls::Prefer,
            ca: None,
        };
        let (mut verify, mut always) = (None, false);
        for (k, v) in
            options.split('&').filter(|o| !o.is_empty()).map(|o| o.split_once('=').unwrap_or((o, "true")))
        {
            let v = dec(v);
            match k.to_ascii_lowercase().as_str() {
                "user" => d.user = v,
                "password" => d.password = v,
                "sslmode" => {
                    d.tls = match v.to_ascii_lowercase().replace('_', "-").as_str() {
                        "disable" | "disabled" => Tls::Never,
                        "allow" | "prefer" | "preferred" => Tls::Prefer,
                        "require" | "required" | "trust" => Tls::Always,
                        "verify-ca" | "verify-full" | "verify-identity" => Tls::Verify,
                        m => bail!("sslmode={m} is not supported"),
                    }
                }
                "ssl" => d.tls = if v == "false" { Tls::Never } else { Tls::Verify },
                "usessl" if v == "false" => d.tls = Tls::Never,
                "requiressl" | "usessl" => always |= v == "true",
                "verifyservercertificate" => verify = Some(v == "true"),
                "sslrootcert" | "serversslcert" => d.ca = Some(v),
                // About how the driver works.
                _ => {}
            }
        }
        if always && d.tls != Tls::Never {
            d.tls = if verify == Some(true) { Tls::Verify } else { Tls::Always };
        }
        Ok(d)
    }

    pub fn place(&self) -> String {
        let h: Vec<String> = self.hosts.iter().map(|(h, p)| format!("{h}:{p}")).collect();
        format!("{}/{}", h.join(","), self.name)
    }

    fn wrap(&self, host: &str, c: Conn) -> Result<Conn> {
        let Conn::Plain(s) = c else { return Ok(c) };
        let t = ClientTls {
            ca: self.ca.clone().map(Into::into),
            insecure: self.tls != Tls::Verify,
            identity: None,
        };
        t.wrap(host.trim_matches(['[', ']']), s)
    }

    /// Asks, and hands on the rows as they come. Dates without an offset are in the time zone.
    pub fn ask(&self, sql: &str, zone: &str, stopping: &dyn Fn() -> bool, row: Row) -> Result<()> {
        let mut last = anyhow::anyhow!("no server");
        for (h, p) in &self.hosts {
            match crate::net::dial(h, *p) {
                Ok(s) => {
                    let r = match self.kind {
                        Kind::Postgres => self.postgres(h, Conn::Plain(s), sql, zone, stopping, row),
                        Kind::MySql => self.mysql(h, Conn::Plain(s), sql, zone, stopping, row),
                    };
                    return r.with_context(|| format!("{h}:{p}/{}", self.name));
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }

    fn postgres(
        &self,
        host: &str,
        mut c: Conn,
        sql: &str,
        zone: &str,
        stopping: &dyn Fn() -> bool,
        row: Row,
    ) -> Result<()> {
        if self.tls != Tls::Never {
            c.write_all(&[0, 0, 0, 8, 4, 210, 22, 47])?;
            let mut a = [0];
            c.read_exact(&mut a).context("no answer, is this PostgreSQL?")?;
            match a[0] {
                b'S' => c = self.wrap(host, c)?,
                b'N' => ensure!(self.tls == Tls::Prefer, "the server cannot do TLS"),
                _ => bail!("unexpected answer, is this PostgreSQL?"),
            }
        }
        let mut w = Wire::new(c, stopping)?;
        let mut b = 196_608i32.to_be_bytes().to_vec();
        for s in [
            "user",
            &self.user,
            "database",
            &self.name,
            "client_encoding",
            "UTF8",
            "DateStyle",
            "ISO",
            "TimeZone",
            zone,
            "application_name",
            "pudu",
            "standard_conforming_strings",
            "on",
        ] {
            ensure!(!s.contains('\0'), "a bad name");
            b.extend(s.as_bytes());
            b.push(0);
        }
        b.push(0);
        w.say(&[&(b.len() as i32 + 4).to_be_bytes()[..], &b].concat())?;
        let mut proof: Option<Scram> = None;
        let mut want = None;
        let say = |w: &mut Wire, kind: u8, b: &[u8]| {
            w.say(&[&[kind][..], &(b.len() as i32 + 4).to_be_bytes(), b].concat())
        };
        loop {
            match w.message()? {
                b'E' => return Err(postgres_error(&w.buf)),
                b'Z' => break,
                b'R' => {
                    let buf = std::mem::take(&mut w.buf);
                    let mut p = Parts(&buf);
                    match p.big(4)? {
                        0 => ensure!(want.is_none(), "the server did not prove that it knows the password"),
                        3 => say(&mut w, b'p', &[self.password.as_bytes(), b"\0"].concat())?,
                        5 => {
                            let one = md5(&[self.password.as_bytes(), self.user.as_bytes()].concat());
                            let two = md5(&[one.as_bytes(), p.take(4)?].concat());
                            say(&mut w, b'p', format!("md5{two}\0").as_bytes())?;
                        }
                        10 => {
                            let known = p.0.split(|b| *b == 0).any(|m| m == b"SCRAM-SHA-256");
                            ensure!(known, "the server wants a login method that is not supported");
                            let (s, first) = Scram::new(Hash::Sha256, &self.user, &self.password)?;
                            proof = Some(s);
                            // Only empty after the server has proved itself.
                            want = Some(String::new());
                            let n = (first.len() as i32).to_be_bytes();
                            say(&mut w, b'p', &[b"SCRAM-SHA-256\0", &n[..], first.as_bytes()].concat())?;
                        }
                        11 => {
                            let (second, end) =
                                proof.as_ref().context(ODD)?.answer(std::str::from_utf8(p.0)?)?;
                            want = Some(end);
                            say(&mut w, b'p', second.as_bytes())?;
                        }
                        12 => {
                            let end = want.take().filter(|w| !w.is_empty()).context(ODD)?;
                            Scram::check(&end, std::str::from_utf8(p.0)?)?;
                        }
                        k => bail!("the server wants login method {k}, which is not supported"),
                    }
                }
                _ => {}
            }
        }
        ensure!(!sql.contains('\0'), "a bad statement");
        say(&mut w, b'Q', &[sql.as_bytes(), b"\0"].concat())?;
        let mut cols: Vec<Column> = Vec::new();
        let mut failed = None;
        loop {
            match w.message()? {
                b'T' => {
                    let mut p = Parts(&w.buf);
                    cols = (0..p.big(2)?)
                        .map(|_| {
                            let name = text(p.word()?);
                            p.take(6)?;
                            let ty = postgres_type(p.big(4)?);
                            p.take(8)?;
                            Ok(Column { name, ty })
                        })
                        .collect::<Result<_>>()?;
                }
                b'D' => {
                    let mut p = Parts(&w.buf);
                    let cells = (0..p.big(2)?)
                        .map(|_| {
                            let n = p.big(4)? as i32;
                            if n < 0 {
                                Ok(None)
                            } else {
                                p.take(n as usize).map(Some)
                            }
                        })
                        .collect::<Result<Vec<_>>>()?;
                    if !row(&cols, &cells)? {
                        return Ok(());
                    }
                }
                b'E' => failed = Some(postgres_error(&w.buf)),
                b'G' => say(&mut w, b'f', b"nothing to copy\0")?,
                b'Z' => return failed.map_or(Ok(()), Err),
                _ => {}
            }
        }
    }

    fn mysql(
        &self,
        host: &str,
        mut c: Conn,
        sql: &str,
        zone: &str,
        stopping: &dyn Fn() -> bool,
        row: Row,
    ) -> Result<()> {
        let mut h = [0; 4];
        c.read_exact(&mut h).context("no answer, is this MySQL?")?;
        let mut hello = vec![0; u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize];
        ensure!(hello.len() < 4096, "unexpected answer, is this MySQL?");
        c.read_exact(&mut hello)?;
        if hello.first() == Some(&255) {
            return Err(mysql_error(&hello));
        }
        ensure!(hello.first() == Some(&10), "unexpected answer, is this MySQL?");
        let mut p = Parts(&hello[1..]);
        p.word()?;
        p.take(4)?;
        let mut salt = p.take(8)?.to_vec();
        p.take(1)?;
        let low = p.little(2)?;
        p.take(3)?;
        let caps = low | p.little(2)? << 16;
        let n = p.take(1)?[0];
        p.take(10)?;
        salt.extend(p.take(usize::from(n).saturating_sub(8).max(13))?);
        salt.truncate(20);
        let mut plugin =
            if caps & 1 << 19 != 0 { text(p.word().unwrap_or(p.0)) } else { "mysql_native_password".into() };
        ensure!(caps & 0x200 != 0 && caps & 0x8000 != 0, "the server is too old");

        // Long password, protocol 4.1, transactions, safe login, several results, login methods.
        let mut mine: u32 = 1 | 0x200 | 0x2000 | 0x8000 | 0x2_0000 | 0x8_0000;
        if !self.name.is_empty() {
            mine |= 8;
        }
        let mut seq = 1;
        let mut safe = false;
        let about =
            |mine: u32| [&mine.to_le_bytes()[..], &(LARGEST as u32).to_le_bytes(), &[45], &[0; 23]].concat();
        if self.tls != Tls::Never {
            if caps & 0x800 != 0 {
                mine |= 0x800;
                c.write_all(&[&[32, 0, 0, seq][..], &about(mine)].concat())?;
                c = self.wrap(host, c)?;
                seq += 1;
                safe = true;
            } else {
                ensure!(self.tls == Tls::Prefer, "the server cannot do TLS");
            }
        }
        let mut w = Wire::new(c, stopping)?;
        w.seq = seq;
        ensure!(!self.user.contains('\0') && !self.name.contains('\0'), "a bad name");
        // If this one is not known here, the server is asked for another.
        if !matches!(plugin.as_str(), "mysql_native_password" | "caching_sha2_password") {
            plugin = "mysql_native_password".into();
        }
        let proof = mysql_proof(&plugin, &self.password, &salt)?;
        let mut b = about(mine);
        b.extend(self.user.as_bytes());
        b.push(0);
        b.push(proof.len() as u8);
        b.extend(proof);
        if !self.name.is_empty() {
            b.extend(self.name.as_bytes());
            b.push(0);
        }
        b.extend(plugin.as_bytes());
        b.push(0);
        w.put(&b)?;
        let clear = [self.password.as_bytes(), b"\0"].concat();
        loop {
            w.packet()?;
            match w.buf.first() {
                Some(0) => break,
                Some(255) => return Err(mysql_error(&w.buf)),
                Some(254) => {
                    let buf = std::mem::take(&mut w.buf);
                    let mut p = Parts(&buf[1..]);
                    plugin = text(p.word().unwrap_or(b"mysql_old_password"));
                    match plugin.as_str() {
                        "mysql_clear_password" | "sha256_password" => {
                            ensure!(
                                safe,
                                "the server wants the password itself, which is only sent with TLS"
                            );
                            w.put(&clear)?;
                        }
                        _ => w.put(&mysql_proof(&plugin, &self.password, p.0)?)?,
                    }
                }
                // It knows the password already.
                Some(1) if w.buf.get(1) == Some(&3) => {}
                Some(1) if w.buf.get(1) == Some(&4) => {
                    ensure!(safe, "the server wants the password itself, which is only sent with TLS");
                    w.put(&clear)?;
                }
                _ => bail!(ODD),
            }
        }
        let mut none = |_: &[Column], _: &[Option<&[u8]>]| Ok(true);
        let offset = if zone == "UTC" { "+00:00" } else { zone };
        // While what was read is stored, the server has to wait.
        let set =
            format!("SET NAMES utf8mb4, time_zone = {}, net_write_timeout = 600", mysql_literal(offset));
        mysql_ask(&mut w, &set, &mut none)
            .with_context(|| format!("time zone {zone}: the server may need its time zone tables"))?;
        mysql_ask(&mut w, sql, row)
    }
}

fn mysql_ask(w: &mut Wire, sql: &str, row: Row) -> Result<()> {
    w.seq = 0;
    w.put(&[b"\x03", sql.as_bytes()].concat())?;
    loop {
        w.packet()?;
        let more = match w.buf.first() {
            Some(255) => return Err(mysql_error(&w.buf)),
            Some(0) => {
                let mut p = Parts(&w.buf[1..]);
                p.length()?;
                p.length()?;
                p.little(2)? & 8 != 0
            }
            // The server may not ask for files of this machine.
            Some(251) => bail!("LOAD DATA LOCAL is not supported"),
            _ => {
                let n = Parts(&w.buf).length()?.context(ODD)?;
                ensure!(n <= 4096, ODD);
                let mut cols = Vec::with_capacity(n);
                for _ in 0..n {
                    w.packet()?;
                    let mut p = Parts(&w.buf);
                    for _ in 0..4 {
                        p.string()?;
                    }
                    let name = text(p.string()?.unwrap_or_default());
                    p.string()?;
                    p.length()?;
                    let (charset, len, ty) = (p.little(2)?, p.little(4)?, p.take(1)?[0]);
                    cols.push(Column { name, ty: mysql_type(ty, len, charset) });
                }
                w.packet()?;
                loop {
                    w.packet()?;
                    match w.buf.first() {
                        Some(255) => return Err(mysql_error(&w.buf)),
                        Some(254) if w.buf.len() < 9 => break Parts(&w.buf[1..]).take(4)?[2] & 8 != 0,
                        _ => {}
                    }
                    let mut p = Parts(&w.buf);
                    let cells = (0..n).map(|_| p.string()).collect::<Result<Vec<_>>>()?;
                    if !row(&cols, &cells)? {
                        return Ok(());
                    }
                }
            }
        };
        if !more {
            return Ok(());
        }
    }
}

/// A text for a statement. How a backslash is meant depends on the server, so there is none.
fn mysql_literal(s: &str) -> String {
    if s.contains('\\') {
        let h: String = s.bytes().map(|b| format!("{b:02x}")).collect();
        return format!("_utf8mb4 0x{h}");
    }
    format!("'{}'", s.replace('\'', "''"))
}

impl Kind {
    pub fn literal(self, s: &str) -> String {
        match self {
            Kind::Postgres => format!("'{}'", s.replace('\'', "''")),
            Kind::MySql => mysql_literal(s),
        }
    }
}

fn postgres_error(b: &[u8]) -> anyhow::Error {
    let (mut m, mut code) = (String::new(), String::new());
    for f in b.split(|b| *b == 0) {
        match f.first() {
            Some(b'M') => m = text(&f[1..]),
            Some(b'C') => code = text(&f[1..]),
            _ => {}
        }
    }
    anyhow::anyhow!("error {code}: {m}")
}

/// Only for servers that still want it. As text.
pub fn md5(b: &[u8]) -> String {
    let mut m = b.to_vec();
    m.push(0x80);
    m.resize(m.len().next_multiple_of(64) + if m.len() % 64 > 56 { 64 } else { 0 }, 0);
    let n = m.len() - 8;
    m[n..].copy_from_slice(&(b.len() as u64 * 8).to_le_bytes());
    let mut s = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    const TURN: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];
    for block in m.chunks(64) {
        let w: Vec<u32> = block.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let [mut a, mut b, mut c, mut d] = s;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => (b & c | !b & d, i),
                1 => (d & b | !d & c, (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), 7 * i % 16),
            };
            let k = (((i + 1) as f64).sin().abs() * 4_294_967_296.0) as u32;
            let x = a.wrapping_add(f).wrapping_add(k).wrapping_add(w[g]);
            (a, d, c) = (d, c, b);
            b = b.wrapping_add(x.rotate_left(TURN[i / 16][i % 4]));
        }
        for (s, x) in s.iter_mut().zip([a, b, c, d]) {
            *s = s.wrapping_add(x);
        }
    }
    s.iter().flat_map(|x| x.to_le_bytes()).map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_for_mysql() {
        // As the driver for Go has it.
        let salt = [10, 47, 74, 111, 75, 73, 34, 48, 88, 76, 114, 74, 37, 13, 3, 80, 82, 2, 23, 21];
        let p = mysql_proof("caching_sha2_password", "secret", &salt).unwrap();
        let hex: String = p.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "f490e76f66d9d86665ce54d98c78d0acfe2fb0b08b423da807144873d30b312c");
    }

    #[test]
    fn hashes() {
        assert_eq!(md5(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        let long = "1234567890".repeat(8);
        assert_eq!(md5(long.as_bytes()), "57edf4a22be3c955ac49da2e2107b67a");
        // Where another block begins.
        for (n, h) in [
            (55, "ef1772b6dff9a122358552954ad0df65"),
            (56, "3b0c8ac703f828b04c6c197006d17218"),
            (64, "014842d480b571495a4a0363793f7367"),
        ] {
            assert_eq!(md5(&vec![b'a'; n]), h, "{n}");
        }
    }

    #[test]
    fn urls() {
        let d = Database::new(
            "jdbc:postgresql://a:1,[::1],b/my%20db?user=u&password=p%26q&sslmode=verify-full&sslrootcert=/ca",
        )
        .unwrap();
        assert_eq!(d.hosts, [("a".to_string(), 1), ("[::1]".into(), 5432), ("b".into(), 5432)]);
        assert_eq!((d.name.as_str(), d.user.as_str(), d.password.as_str()), ("my db", "u", "p&q"));
        assert_eq!((d.tls, d.ca), (Tls::Verify, Some("/ca".into())));
        let d = Database::new("jdbc:postgresql:here").unwrap();
        assert_eq!((d.place().as_str(), d.tls), ("localhost:5432/here", Tls::Prefer));
        let d =
            Database::new("jdbc:mysql://db:3307/x?useSSL=true&verifyServerCertificate=true&useUnicode=yes")
                .unwrap();
        assert_eq!((d.kind, d.place().as_str(), d.tls), (Kind::MySql, "db:3307/x", Tls::Verify));
        assert_eq!(Database::new("jdbc:mysql://db/x?useSSL=false").unwrap().tls, Tls::Never);
        assert!(Database::new("jdbc:oracle:thin:@x").unwrap_err().to_string().contains("oracle"));
        assert!(Database::new("postgresql://x").is_err());
    }

    #[test]
    fn values() {
        let v = |t: Type, s: &str| t.value(s.as_bytes(), Zone::parse("+02:00").unwrap());
        assert_eq!(v(Type::Number, "18446744073709551615"), json!(u64::MAX));
        assert_eq!(v(Type::Number, "1.50"), json!(1.5));
        assert_eq!(v(Type::Number, "NaN"), json!("NaN"));
        assert_eq!(v(Type::Time, "2026-01-02 03:04:05"), json!("2026-01-02T01:04:05.000Z"));
        assert_eq!(v(Type::Time, "2026-01-02 03:04:05.123456+01"), json!("2026-01-02T02:04:05.123456Z"));
        assert_eq!(v(Type::Time, "infinity"), json!("infinity"));
        assert_eq!(v(Type::Time, "0000-00-00 00:00:00"), json!(null));
        assert_eq!(v(Type::Date, "2026-01-02"), json!("2026-01-02T00:00:00.000Z"));
        assert_eq!(v(Type::Bytes, "\\x6869"), json!("hi"));
        assert_eq!(v(Type::Bytes, "\\xff00"), json!("/wA="));
        assert_eq!(v(Type::Bits, "\x01\x02"), json!(258));
        let l = |t| Type::List(Box::new(t));
        assert_eq!(v(l(Type::Number), "{{1,2},{3,NULL}}"), json!([[1, 2], [3, null]]));
        assert_eq!(v(l(Type::Text), r#"{a,"b,\"c\\","NULL",""}"#), json!(["a", "b,\"c\\", "NULL", ""]));
        assert_eq!(v(l(Type::Number), "[0:1]={1,2}"), json!([1, 2]));
        assert_eq!(v(l(Type::Text), "{"), json!("{"));
        assert_eq!(v(l(Type::Text), "{}"), json!([]));
        assert_eq!(Kind::MySql.literal("a'b"), "'a''b'");
        assert_eq!(Kind::MySql.literal("\\'"), "_utf8mb4 0x5c27");
    }
}
