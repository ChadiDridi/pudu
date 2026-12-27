//! The processors `fingerprint` and `redact`, after what is documented about them and what Elasticsearch 8.17 makes.

use std::collections::HashMap;

use base64::Engine as _;
use ring::digest;
use serde_json::Value;

use super::doc::{wrong_class, Doc, Field, Path};
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use crate::grok::{Grok, Library};
use crate::mustache::java;

type Made = Result<Does, Fail>;

/// MurmurHash3 of 128 bits for machines of 64, which its author gave away.
fn murmur(b: &[u8], seed: u64) -> [u8; 16] {
    const A: u64 = 0x87c3_7b91_1142_53d5;
    const B: u64 = 0x4cf5_ad43_2745_937f;
    let mix = |mut k: u64| {
        k = (k ^ (k >> 33)).wrapping_mul(0xff51_afd7_ed55_8ccd);
        k = (k ^ (k >> 33)).wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        k ^ (k >> 33)
    };
    let read = |b: &[u8]| {
        let mut x = [0; 8];
        x[..b.len()].copy_from_slice(b);
        u64::from_le_bytes(x)
    };
    let one = |k: u64| k.wrapping_mul(A).rotate_left(31).wrapping_mul(B);
    let two = |k: u64| k.wrapping_mul(B).rotate_left(33).wrapping_mul(A);
    let (mut x, mut y) = (seed, seed);
    let (blocks, rest) = b.as_chunks::<16>();
    for c in blocks {
        x = (x ^ one(read(&c[..8])))
            .rotate_left(27)
            .wrapping_add(y)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);
        y = (y ^ two(read(&c[8..])))
            .rotate_left(31)
            .wrapping_add(x)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }
    if rest.len() > 8 {
        y ^= two(read(&rest[8..]));
    }
    if !rest.is_empty() {
        x ^= one(read(&rest[..rest.len().min(8)]));
    }
    (x, y) = (x ^ b.len() as u64, y ^ b.len() as u64);
    x = x.wrapping_add(y);
    y = y.wrapping_add(x);
    (x, y) = (mix(x), mix(y));
    x = x.wrapping_add(y);
    y = y.wrapping_add(x);
    let mut out = [0; 16];
    out[..8].copy_from_slice(&x.to_be_bytes());
    out[8..].copy_from_slice(&y.to_be_bytes());
    out
}

/// Everything in a value, one after the other.
fn put(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Array(l) => return l.iter().for_each(|v| put(v, out)),
        Value::Object(m) => {
            let mut l: Vec<_> = m.iter().collect();
            l.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in l {
                out.push(0);
                out.extend(k.as_bytes());
                put(v, out);
            }
            return;
        }
        _ => out.push(0),
    }
    match v {
        Value::String(s) => out.extend(s.as_bytes()),
        Value::Bool(b) => out.push(u8::from(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => match i32::try_from(i) {
                Ok(i) => out.extend(i.to_le_bytes()),
                Err(_) => out.extend(i.to_le_bytes()),
            },
            None => out.extend(n.as_f64().unwrap_or(0.0).to_le_bytes()),
        },
        _ => {}
    }
}

pub fn fingerprint(o: &mut Opts) -> Made {
    let mut fields: Vec<String> = o.needed_list("fields")?.iter().map(java).collect();
    if fields.is_empty() {
        return Err(o.wrong("fields", "must specify at least one field"));
    }
    fields.sort();
    let fields = fields.iter().map(|f| Path::new(f)).collect::<Result<Vec<_>, _>>()?;
    let target = Field::fixed(&o.text("target_field")?.unwrap_or_else(|| "fingerprint".into()));
    let salt = o.text("salt")?.unwrap_or_default();
    let method = o.text("method")?.unwrap_or_else(|| "SHA-1".into());
    let hash: fn(&[u8]) -> Vec<u8> = match method.as_str() {
        "MD5" => |b| {
            let s = crate::sources::databases::md5(b);
            (0..16).filter_map(|n| u8::from_str_radix(s.get(n * 2..n * 2 + 2)?, 16).ok()).collect()
        },
        "SHA-1" => |b| digest::digest(&digest::SHA1_FOR_LEGACY_USE_ONLY, b).as_ref().to_vec(),
        "SHA-256" => |b| digest::digest(&digest::SHA256, b).as_ref().to_vec(),
        "SHA-512" => |b| digest::digest(&digest::SHA512, b).as_ref().to_vec(),
        "MurmurHash3" => |b| murmur(b, 0).to_vec(),
        s => {
            let all = "must be one of the supported hash methods [MD5,SHA-1,SHA-256,SHA-512,MurmurHash3]";
            return Err(o.wrong("method", format!("[{s}] {all}")));
        }
    };
    let ignore = o.on("ignore_missing", false)?;
    Ok(Box::new(move |d, _| {
        let missing =
            |p: &Path| Fail::arg(format!("missing field [{}] when calculating fingerprint", p.text));
        for p in fields.iter().rev().filter(|_| !ignore) {
            if d.find(p, true)?.is_null() {
                return Err(missing(p));
            }
        }
        let (mut b, mut some) = (salt.as_bytes().to_vec(), false);
        for p in &fields {
            match d.find(p, true)?.as_ref() {
                Value::Null => {}
                v => {
                    put(v, &mut b);
                    some = true;
                }
            }
        }
        if !some {
            return Ok(Flow::Go);
        }
        let s = base64::engine::general_purpose::STANDARD.encode(hash(&b));
        let to = target.at(d)?;
        d.set(&to, s.into())?;
        Ok(Flow::Go)
    }))
}

/// Puts the names of what was found in its place.
fn redacted(s: &str, all: &[Grok], around: (&str, &str)) -> Option<String> {
    let mut l: Vec<(usize, usize, &str)> = all.iter().flat_map(|g| g.places(s)).collect();
    if l.is_empty() {
        return None;
    }
    l.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let (mut out, mut at, mut i) = (String::with_capacity(s.len()), 0, 0);
    while i < l.len() {
        // What overlaps becomes one, with the name of the longest.
        let (from, mut to, _) = l[i];
        let mut best = l[i];
        while let Some(x) = l.get(i).filter(|x| x.0 < to) {
            to = to.max(x.1);
            if x.1 - x.0 > best.1 - best.0 {
                best = *x;
            }
            i += 1;
        }
        out.push_str(&s[at..from]);
        out.extend([around.0, best.2, around.1]);
        at = to;
    }
    out.push_str(&s[at..]);
    Some(out)
}

pub fn redact(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let list: Vec<String> = o.needed_list("patterns")?.iter().map(java).collect();
    if list.is_empty() {
        return Err(o.wrong("patterns", "List of patterns must not be empty"));
    }
    let ignore = o.on("ignore_missing", true)?;
    // Everything is allowed here.
    o.on("skip_if_unlicensed", false)?;
    let trace = o.on("trace_redact", false)?;
    let (before, after) =
        (o.text("prefix")?.unwrap_or_else(|| "<".into()), o.text("suffix")?.unwrap_or_else(|| ">".into()));
    let own: HashMap<String, String> =
        o.map("pattern_definitions")?.unwrap_or_default().into_iter().map(|(k, v)| (k, java(&v))).collect();
    let mut all = Vec::new();
    for p in &list {
        let g = Grok::ingest(std::slice::from_ref(p), &own, false, Library::Ecs).map_err(|e| {
            o.wrong("patterns", format!("Invalid regex pattern found in: [{}]. {e:#}", list.join(", ")))
        })?;
        all.push(g);
    }
    Ok(Box::new(move |d: &mut Doc, _| {
        let p = field.at(d)?;
        let new = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => {
                return Err(Fail::arg(format!("field [{}] is null or missing, cannot redact it.", p.text)));
            }
            Value::String(s) => redacted(s, &all, (&before, &after)),
            v => return Err(wrong_class(&p, v, "java.lang.String")),
        };
        if let Some(s) = new {
            d.set(&p, s.into())?;
            if trace {
                d.set(&Path::new("_ingest._redact._is_redacted")?, true.into())?;
            }
        }
        Ok(Flow::Go)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes() {
        let show = |b: [u8; 16]| base64::engine::general_purpose::STANDARD.encode(b);
        // As Elasticsearch has it for the text "x".
        assert_eq!(show(murmur(b"\0x", 0)), "mbtCz0HWh7F+J1lV1jfouw==");
        assert_ne!(murmur(b"seventeen letters", 0), murmur(b"seventeen lettert", 0));
    }

    #[test]
    fn names_in_place_of_what_they_are() {
        let g = |p: &str| Grok::ingest(&[p.to_string()], &HashMap::new(), false, Library::Ecs).unwrap();
        let l = [g("%{IP:ip}"), g("%{EMAILADDRESS:mail}")];
        let run = |s: &str| redacted(s, &l, ("<", ">"));
        assert_eq!(run("from 10.0.0.1 to 10.0.0.2 by a@b.org").unwrap(), "from <ip> to <ip> by <mail>");
        assert_eq!(run("nothing"), None);
    }
}
