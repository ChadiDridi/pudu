//! What is needed of the protocol of Kafka 2.1 and later: metadata, record batches, SASL, and here a
//! producer. The consumer is in `sources/kafka.rs`. That keeps it a few hundred lines instead of a C
//! library.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};

use anyhow::{anyhow, bail, ensure, Context, Result};
use parking_lot::Mutex;

use crate::event::{Event, Template};
use crate::filters::Opts;
use crate::net::{ClientTls, Conn};
use crate::outputs::{tls, Format, Remote};
use crate::scram::{Hash, Scram};

/// Brokers refuse batches over 1 MB unless told otherwise.
const MAX_BATCH: usize = 900 << 10;
const MAX_ANSWER: usize = 16 << 20;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Zip {
    None = 0,
    Gzip = 1,
    Zstd = 4,
}

enum Sasl {
    Plain,
    Scram(Hash),
}

/// How to reach the brokers.
pub struct Link {
    servers: Vec<(String, u16)>,
    tls: Option<ClientTls>,
    sasl: Option<(Sasl, String, String)>,
    client: String,
}

/// What the brokers say about themselves.
#[derive(Default)]
pub struct Meta {
    pub brokers: HashMap<i32, (String, u16)>,
    /// The leader of each partition, or an error code.
    pub topics: BTreeMap<String, std::result::Result<Vec<i32>, i16>>,
}

pub struct Kafka {
    link: Link,
    topic: Template,
    key: Option<Template>,
    format: Format,
    acks: i16,
    zip: Zip,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    conns: HashMap<i32, Conn>,
    brokers: HashMap<i32, (String, u16)>,
    /// Leader of each partition.
    topics: HashMap<String, Vec<i32>>,
    /// Where the next batch without a key goes.
    turn: usize,
    request: i32,
}

#[derive(Default)]
pub struct Out(pub Vec<u8>);

impl Out {
    pub fn i16(&mut self, v: i16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    pub fn str(&mut self, s: &str) -> &mut Self {
        self.i16(s.len() as i16);
        self.0.extend_from_slice(s.as_bytes());
        self
    }
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.i32(b.len() as i32);
        self.0.extend_from_slice(b);
        self
    }
    pub fn varint(&mut self, v: i64) -> &mut Self {
        let mut z = ((v << 1) ^ (v >> 63)) as u64;
        while z >= 0x80 {
            self.0.push(z as u8 | 0x80);
            z >>= 7;
        }
        self.0.push(z as u8);
        self
    }
}

pub struct In<'a>(pub &'a [u8]);

impl<'a> In<'a> {
    pub fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        ensure!(self.0.len() >= N, "answer cut short");
        let (a, b) = self.0.split_at(N);
        self.0 = b;
        Ok(a.try_into().unwrap())
    }
    pub fn i16(&mut self) -> Result<i16> {
        self.take().map(i16::from_be_bytes)
    }
    pub fn i32(&mut self) -> Result<i32> {
        self.take().map(i32::from_be_bytes)
    }
    pub fn i64(&mut self) -> Result<i64> {
        self.take().map(i64::from_be_bytes)
    }
    pub fn skip(&mut self, n: usize) -> Result<()> {
        ensure!(self.0.len() >= n, "answer cut short");
        self.0 = &self.0[n..];
        Ok(())
    }
    pub fn slice(&mut self, n: usize) -> Result<&'a [u8]> {
        ensure!(self.0.len() >= n, "answer cut short");
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    /// With their length before them. Empty for null.
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let n = self.i32()?;
        self.slice(n.max(0) as usize)
    }
    pub fn varint(&mut self) -> Result<i64> {
        let mut z = 0u64;
        for shift in (0..64).step_by(7) {
            let [b] = self.take()?;
            z |= u64::from(b & 127) << shift;
            if b < 128 {
                return Ok((z >> 1) as i64 ^ -((z & 1) as i64));
            }
        }
        bail!("a number that does not end")
    }
    /// `None` for null.
    pub fn str(&mut self) -> Result<Option<String>> {
        let n = self.i16()?;
        if n < 0 {
            return Ok(None);
        }
        ensure!(self.0.len() >= n as usize, "answer cut short");
        let (a, b) = self.0.split_at(n as usize);
        self.0 = b;
        Ok(Some(String::from_utf8_lossy(a).into_owned()))
    }
    pub fn list(&mut self) -> Result<usize> {
        Ok(self.i32()?.clamp(0, 1 << 20) as usize)
    }
}

pub fn crc32c(b: &[u8]) -> u32 {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| {
        std::array::from_fn(|i| {
            (0..8).fold(i as u32, |c, _| if c & 1 == 1 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 })
        })
    });
    !b.iter().fold(!0u32, |c, x| (c >> 8) ^ t[((c ^ u32::from(*x)) & 0xff) as usize])
}

/// The hash the Java client picks partitions with, so that keys end up where others put them.
fn murmur2(b: &[u8]) -> u32 {
    const M: u32 = 0x5bd1_e995;
    let mut h = 0x9747_b28c ^ b.len() as u32;
    let (words, rest) = b.as_chunks::<4>();
    for c in words {
        let mut k = u32::from_le_bytes(*c).wrapping_mul(M);
        k = (k ^ (k >> 24)).wrapping_mul(M);
        h = h.wrapping_mul(M) ^ k;
    }
    if !rest.is_empty() {
        rest.iter().enumerate().for_each(|(i, x)| h ^= u32::from(*x) << (8 * i));
        h = h.wrapping_mul(M);
    }
    h = (h ^ (h >> 13)).wrapping_mul(M);
    h ^ (h >> 15)
}

/// Key, value, time in milliseconds.
type Record = (Option<Vec<u8>>, Vec<u8>, i64);

/// A record batch, version 2 of the message format.
fn batch(records: &[Record], zip: Zip) -> Result<Vec<u8>> {
    let first = records.first().map_or(0, |r| r.2);
    let mut body = Out::default();
    for (i, (key, value, time)) in records.iter().enumerate() {
        let mut r = Out(vec![0]);
        r.varint(time - first).varint(i as i64);
        match key {
            Some(k) => r.varint(k.len() as i64).0.extend_from_slice(k),
            None => {
                r.varint(-1);
            }
        }
        r.varint(value.len() as i64).0.extend_from_slice(value);
        r.varint(0);
        body.varint(r.0.len() as i64).0.extend_from_slice(&r.0);
    }
    let body = match zip {
        Zip::None => body.0,
        Zip::Gzip => {
            let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            z.write_all(&body.0)?;
            z.finish()?
        }
        Zip::Zstd => zstd::encode_all(&body.0[..], 3)?,
    };
    let last = records.iter().map(|r| r.2).max().unwrap_or(first);
    // What the checksum covers.
    let mut tail = Out::default();
    tail.i16(zip as i16).i32(records.len() as i32 - 1).i64(first).i64(last);
    tail.i64(-1).i16(-1).i32(-1).i32(records.len() as i32);
    tail.0.extend_from_slice(&body);
    let mut out = Out::default();
    out.i64(0).i32(tail.0.len() as i32 + 9).i32(-1);
    out.0.push(2);
    out.i32(crc32c(&tail.0) as i32);
    out.0.extend_from_slice(&tail.0);
    Ok(out.0)
}

pub fn error_name(code: i16) -> String {
    let n = match code {
        1 => "offset out of range",
        2 => "corrupt message",
        3 => "unknown topic or partition",
        5 => "leader not available",
        6 => "not the leader of the partition",
        7 => "request timed out",
        14 => "the coordinator is loading",
        15 => "no coordinator",
        16 => "not the coordinator",
        22 => "an old generation",
        23 => "other consumers of the group share topics in other ways",
        24 => "invalid group",
        25 => "unknown member",
        26 => "invalid session timeout",
        27 => "the group is rebalancing",
        30 => "group authorization failed",
        10 => "message too large",
        17 => "invalid topic",
        19 => "not enough replicas",
        20 => "not enough replicas after append",
        29 => "topic authorization failed",
        37 => "the broker makes no more partitions",
        58 => "SASL authentication failed",
        87 => "invalid record",
        _ => "error",
    };
    format!("{n} (Kafka error {code})")
}

/// Trying again will not help.
fn is_final(code: i16) -> bool {
    matches!(code, 10 | 17 | 87)
}

impl Link {
    pub fn servers(&self) -> &[(String, u16)] {
        &self.servers
    }

    pub fn new(o: &mut Opts) -> Result<Link> {
        let servers = o.str("bootstrap_servers").unwrap_or_else(|| "localhost:9092".into());
        let servers = servers
            .split(',')
            .map(|s| {
                let s = s.trim();
                let (h, p) =
                    s.rsplit_once(':').with_context(|| format!("bootstrap_servers: no port in '{s}'"))?;
                Ok((
                    h.to_string(),
                    p.parse().with_context(|| format!("bootstrap_servers: bad port in '{s}'"))?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let protocol = o.str("security_protocol").unwrap_or_else(|| "PLAINTEXT".into());
        let (secure, login) = match protocol.as_str() {
            "PLAINTEXT" => (false, false),
            "SSL" => (true, false),
            "SASL_PLAINTEXT" => (false, true),
            "SASL_SSL" => (true, true),
            p => bail!("security_protocol => {p} is unknown"),
        };
        let jaas = o.str("sasl_jaas_config").unwrap_or_default();
        let from_jaas = |k: &str| -> Result<String> {
            let re = regex::Regex::new(&format!(r#"{k}\s*=\s*["']([^"']*)["']"#))?;
            let c = re.captures(&jaas).with_context(|| format!("sasl_jaas_config has no {k}"))?;
            Ok(c[1].to_string())
        };
        let mechanism = o.str("sasl_mechanism");
        let sasl = if login {
            let m = match mechanism.as_deref() {
                Some("PLAIN") => Sasl::Plain,
                Some("SCRAM-SHA-256") => Sasl::Scram(Hash::Sha256),
                Some("SCRAM-SHA-512") => Sasl::Scram(Hash::Sha512),
                m => bail!(
                    "sasl_mechanism => {} is not supported, only PLAIN, SCRAM-SHA-256 and SCRAM-SHA-512",
                    m.unwrap_or("GSSAPI")
                ),
            };
            Some((m, from_jaas("username")?, from_jaas("password")?))
        } else {
            None
        };
        o.ignore(&[
            "client_dns_lookup",
            "connections_max_idle_ms",
            "metadata_max_age_ms",
            "receive_buffer_bytes",
            "reconnect_backoff_ms",
            "request_timeout_ms",
            "retry_backoff_ms",
            "send_buffer_bytes",
        ]);
        Ok(Link {
            servers,
            tls: tls(o, secure)?,
            sasl,
            client: o.str("client_id").unwrap_or_else(|| "pudu".into()),
        })
    }

    pub fn call(&self, c: &mut Conn, id: i32, api: i16, version: i16, body: &[u8]) -> Result<Vec<u8>> {
        let mut o = Out::default();
        o.i32(0).i16(api).i16(version).i32(id).str(&self.client);
        o.0.extend_from_slice(body);
        let n = (o.0.len() as i32 - 4).to_be_bytes();
        o.0[..4].copy_from_slice(&n);
        c.write_all(&o.0)?;
        c.flush()?;
        let mut head = [0; 4];
        c.read_exact(&mut head)?;
        let n = u32::from_be_bytes(head) as usize;
        ensure!((4..=MAX_ANSWER).contains(&n), "unexpected answer, is this Kafka?");
        let mut b = vec![0; n];
        c.read_exact(&mut b)?;
        ensure!(b[..4] == id.to_be_bytes(), "answers out of order");
        b.drain(..4);
        Ok(b)
    }

    pub fn open(&self, host: &str, port: u16) -> Result<Conn> {
        let mut c = Conn::connect(host, port, self.tls.as_ref())?;
        let Some((m, user, password)) = &self.sasl else {
            return Ok(c);
        };
        let name = match m {
            Sasl::Plain => "PLAIN",
            Sasl::Scram(Hash::Sha256) => "SCRAM-SHA-256",
            Sasl::Scram(Hash::Sha512) => "SCRAM-SHA-512",
        };
        let mut o = Out::default();
        o.str(name);
        let a = self.call(&mut c, 0, 17, 1, &o.0)?;
        let code = In(&a).i16()?;
        ensure!(code == 0, "SASL {name}: {}", error_name(code));
        let mut say = |m: &str| -> Result<String> {
            let mut o = Out::default();
            o.bytes(m.as_bytes());
            let a = self.call(&mut c, 0, 36, 0, &o.0)?;
            let mut i = In(&a);
            let code = i.i16()?;
            let why = i.str()?.unwrap_or_default();
            ensure!(code == 0, "SASL {name}: {} {why}", error_name(code));
            let n = i.list()?;
            ensure!(i.0.len() >= n, "answer cut short");
            Ok(String::from_utf8_lossy(&i.0[..n]).into_owned())
        };
        match m {
            Sasl::Plain => {
                say(&format!("\0{user}\0{password}"))?;
            }
            Sasl::Scram(h) => {
                let (scram, first) = Scram::new(*h, user, password)?;
                let (second, want) = scram.answer(&say(&first)?)?;
                Scram::check(&want, &say(&second)?)?;
            }
        }
        Ok(c)
    }

    /// Asks about topics, or about all there are.
    pub fn describe(&self, topics: Option<&[String]>, create: bool, known: &[(String, u16)]) -> Result<Meta> {
        let mut o = Out::default();
        match topics {
            Some(l) => {
                o.i32(l.len() as i32);
                for t in l {
                    o.str(t);
                }
            }
            None => {
                o.i32(-1);
            }
        }
        // Whether the brokers may make them, if they are set up to.
        o.0.push(u8::from(create));
        let mut last = anyhow!("no servers");
        for (h, p) in self.servers.iter().chain(known) {
            let asked = self.open(h, *p).and_then(|mut c| self.call(&mut c, 1, 3, 4, &o.0));
            match asked.and_then(|a| Meta::read(&a)) {
                Ok(m) => return Ok(m),
                Err(e) => last = e.context(format!("{h}:{p}")),
            }
        }
        Err(last)
    }
}

impl Meta {
    fn read(answer: &[u8]) -> Result<Meta> {
        let mut m = Meta::default();
        let mut i = In(answer);
        i.i32()?;
        for _ in 0..i.list()? {
            let id = i.i32()?;
            let host = i.str()?.unwrap_or_default();
            let port = i.i32()?;
            i.str()?;
            m.brokers.insert(id, (host, port as u16));
        }
        i.str()?;
        i.i32()?;
        for _ in 0..i.list()? {
            let code = i.i16()?;
            let name = i.str()?.unwrap_or_default();
            i.skip(1)?;
            let mut leaders = BTreeMap::new();
            for _ in 0..i.list()? {
                i.i16()?;
                let (n, leader) = (i.i32()?, i.i32()?);
                for _ in 0..2 {
                    let k = i.list()?;
                    i.skip(k * 4)?;
                }
                leaders.insert(n, leader);
            }
            m.topics.insert(name, if code == 0 { Ok(leaders.into_values().collect()) } else { Err(code) });
        }
        Ok(m)
    }
}

impl Kafka {
    pub fn new(o: &mut Opts) -> Result<Kafka> {
        o.ignore(&[
            "batch_size",
            "buffer_memory",
            "key_serializer",
            "linger_ms",
            "max_request_size",
            "metadata_fetch_timeout_ms",
            "partitioner",
            "retries",
            "value_serializer",
        ]);
        Ok(Kafka {
            link: Link::new(o)?,
            topic: Template::new(&o.need("topic_id")?)?,
            key: o.str("message_key").map(|k| Template::new(&k)).transpose()?,
            // Like Logstash, whose plain codec puts the time and host before the message.
            format: Format::new(
                o.take("codec"),
                Format::Line(Template::new("%{@timestamp} %{host} %{message}")?),
            )?,
            acks: match o.str("acks").as_deref() {
                None | Some("1") => 1,
                Some("all" | "-1") => -1,
                Some("0") => bail!("acks => 0 loses events without telling, use 1 or all"),
                Some(a) => bail!("acks => {a}: expected 1 or all"),
            },
            zip: match o.str("compression_type").as_deref() {
                None | Some("none") => Zip::None,
                Some("gzip") => Zip::Gzip,
                Some("zstd") => Zip::Zstd,
                Some(c) => bail!("compression_type => {c} is not supported, only none, gzip and zstd"),
            },
            state: Mutex::default(),
        })
    }

    fn lookup(&self, st: &mut State, topic: &str) -> Result<()> {
        let known: Vec<(String, u16)> = st.brokers.values().cloned().collect();
        let mut m = self.link.describe(Some(&[topic.to_string()]), true, &known)?;
        st.brokers.extend(m.brokers);
        match m.topics.remove(topic) {
            Some(Ok(l)) if !l.is_empty() => drop(st.topics.insert(topic.into(), l)),
            Some(Err(code)) => bail!("topic {topic}: {}", error_name(code)),
            _ => bail!("topic {topic} has no partitions"),
        }
        Ok(())
    }

    /// Sends one batch. The answer is the error code of the partition, 0 when it is stored.
    fn produce(&self, st: &mut State, topic: &str, part: i32, records: &[Record]) -> Result<i16> {
        let leader = st.topics[topic][part as usize];
        ensure!(leader >= 0, "partition {part} of {topic} has no leader");
        let mut o = Out::default();
        o.i16(-1).i16(self.acks).i32(15_000).i32(1).str(topic).i32(1).i32(part);
        o.bytes(&batch(records, self.zip)?);
        st.request = st.request.wrapping_add(1);
        let id = st.request;
        let mut c = match st.conns.remove(&leader) {
            Some(c) => c,
            None => {
                let (h, p) = st.brokers.get(&leader).cloned().context("unknown broker")?;
                self.link.open(&h, p)?
            }
        };
        // Version 7 is the first one that takes zstd.
        let a = self.link.call(&mut c, id, 0, 7, &o.0)?;
        st.conns.insert(leader, c);
        let mut i = In(&a);
        ensure!(i.list()? == 1, "unexpected answer");
        i.str()?;
        ensure!(i.list()? == 1, "unexpected answer");
        i.i32()?;
        let code = i.i16()?;
        i.i64()?;
        Ok(code)
    }
}

impl Remote for Kafka {
    fn send<'a>(&self, left: &mut Vec<&'a Event>, dead: &mut Vec<(String, &'a Event)>) -> Result<()> {
        let mut st = self.state.lock();
        let st = &mut *st;
        let mut groups: BTreeMap<(String, i32), Vec<(&'a Event, Record)>> = BTreeMap::new();
        st.turn = st.turn.wrapping_add(1);
        for e in left.iter() {
            let topic = self.topic.render(e);
            if !st.topics.contains_key(&topic) {
                self.lookup(st, &topic)?;
            }
            let n = st.topics[&topic].len();
            let key = self.key.as_ref().map(|k| k.render(e).into_bytes());
            let part = match &key {
                Some(k) => (murmur2(k) & 0x7fff_ffff) as usize % n,
                None => st.turn % n,
            };
            let r = (key, self.format.text(e).into_bytes(), e.timestamp());
            groups.entry((topic, part as i32)).or_default().push((e, r));
        }
        let mut done: Vec<*const Event> = Vec::new();
        let mut fail = None;
        for ((topic, part), items) in groups {
            let mut at = 0;
            while at < items.len() && fail.is_none() {
                let (mut n, mut size) = (0, 0);
                while at + n < items.len() && (n == 0 || size + items[at + n].1 .1.len() < MAX_BATCH) {
                    size += items[at + n].1 .1.len() + 100;
                    n += 1;
                }
                let part_items = &items[at..at + n];
                let records: Vec<Record> = part_items.iter().map(|i| i.1.clone()).collect();
                match self.produce(st, &topic, part, &records) {
                    Ok(0) => done.extend(part_items.iter().map(|i| std::ptr::from_ref(i.0))),
                    Ok(c) if is_final(c) => {
                        for (e, _) in part_items {
                            dead.push((format!("{topic}: {}", error_name(c)), e));
                            done.push(std::ptr::from_ref(*e));
                        }
                    }
                    Ok(c) => fail = Some(anyhow!("{topic}/{part}: {}", error_name(c))),
                    Err(e) => fail = Some(e),
                }
                at += n;
            }
        }
        done.sort_unstable();
        left.retain(|e| done.binary_search(&std::ptr::from_ref(*e)).is_err());
        match fail {
            None => Ok(()),
            Some(e) => {
                // Leaders may have moved: ask again.
                st.topics.clear();
                st.conns.clear();
                Err(e.context("kafka"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_hashes() {
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        // From the tests of the Java client.
        for (s, h) in
            [("21", -973932308i32), ("foobar", -790332482), ("a-little-bit-long-string", -985981536)]
        {
            assert_eq!(murmur2(s.as_bytes()) as i32, h, "{s}");
        }
    }

    #[test]
    fn varints() {
        let mut o = Out::default();
        o.varint(-1).varint(1).varint(300);
        assert_eq!(o.0, [1, 2, 0xd8, 4]);
    }
}
