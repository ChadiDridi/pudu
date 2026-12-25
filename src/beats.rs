//! The Lumberjack v2 protocol spoken by Filebeat, Metricbeat and friends (`output.logstash`).

use std::io::{BufReader, Read, Write};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::Duration;

use anyhow::{bail, Result};
use flate2::read::ZlibDecoder;
use serde_json::{Map, Value};

use crate::event::Event;
use crate::net::Conn;
use crate::pipeline::Sink;

const MAX_FRAME: u32 = 64 << 20;
const MAX_WINDOW: u32 = 100_000;

fn u32_be(mut r: impl Read) -> std::io::Result<u32> {
    let mut b = [0; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b))
}

fn bytes(mut r: impl Read) -> Result<Vec<u8>> {
    let n = u32_be(&mut r)?;
    if n > MAX_FRAME {
        bail!("frame of {n} bytes is too large");
    }
    let mut v = Vec::new();
    if r.take(u64::from(n)).read_to_end(&mut v)? < n as usize {
        bail!("connection closed in the middle of a frame");
    }
    Ok(v)
}

/// Reads data frames until `want` events are there or the reader ends.
fn frames(r: &mut dyn Read, want: usize, out: &mut Vec<Event>, seq: &mut u32, depth: u8) -> Result<()> {
    while out.len() < want {
        let mut head = [0u8; 2];
        if r.read(&mut head[..1])? == 0 {
            return Ok(());
        }
        r.read_exact(&mut head[1..])?;
        match &head {
            b"2J" => {
                *seq = u32_be(&mut *r)?;
                let v: Value = serde_json::from_slice(&bytes(&mut *r)?)?;
                let Value::Object(m) = v else { bail!("event is not a JSON object") };
                out.push(Event::from_map(m));
            }
            b"2D" | b"1D" => {
                *seq = u32_be(&mut *r)?;
                let n = u32_be(&mut *r)?;
                let mut m = Map::new();
                for _ in 0..n.min(10_000) {
                    let k = String::from_utf8_lossy(&bytes(&mut *r)?).into_owned();
                    m.insert(k, Value::from(String::from_utf8_lossy(&bytes(&mut *r)?).into_owned()));
                }
                out.push(Event::from_map(m));
            }
            b"2C" | b"1C" if depth == 0 => {
                let z = bytes(&mut *r)?;
                // Bounded, so that a small frame cannot unpack to gigabytes.
                let mut d = ZlibDecoder::new(&z[..]).take(256 << 20);
                frames(&mut d, want, out, seq, 1)?;
            }
            h => bail!("unexpected frame {h:?}, is the client using TLS?"),
        }
    }
    Ok(())
}

pub fn serve(s: Conn, sink: &Sink, prepare: impl Fn(Vec<Event>) -> Vec<Event>) -> Result<()> {
    let mut r = BufReader::new(s);
    loop {
        let mut head = [0u8; 2];
        match r.read(&mut head[..1]) {
            Ok(0) | Err(_) => return Ok(()), // closed, or idle for too long
            Ok(_) => r.read_exact(&mut head[1..])?,
        }
        let v = head[0];
        if !matches!(v, b'1' | b'2') || head[1] != b'W' {
            bail!("unexpected frame {head:?}, is the client using TLS?");
        }
        let want = u32_be(&mut r)?;
        if want > MAX_WINDOW {
            bail!("window of {want} events is too large");
        }
        let (mut events, mut seq) = (Vec::new(), 0);
        frames(&mut r, want as usize, &mut events, &mut seq, 0)?;
        if events.len() < want as usize {
            return Ok(());
        }
        let w = r.get_mut();
        let ack = |w: &mut Conn, n: u32| {
            w.write_all(&[&[v, b'A'], &n.to_be_bytes()[..]].concat()).and_then(|()| w.flush())
        };
        if want == 0 {
            ack(w, 0)?;
            continue;
        }
        let (tx, rx) = channel();
        let done = move || {
            let _ = tx.send(());
        };
        if !sink.send(prepare(events), Some(Box::new(done))) {
            return Ok(());
        }
        loop {
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(()) => break ack(w, seq)?,
                // Tells the client that we are alive but slow.
                Err(RecvTimeoutError::Timeout) => ack(w, 0)?,
                Err(RecvTimeoutError::Disconnected) => return Ok(()),
            }
        }
    }
}
