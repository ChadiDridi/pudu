//! Inputs that fetch their events from other systems. Like all inputs, they only forget something
//! there, or take a step ahead, when it is stored here.

pub mod databases;
mod elastic;
mod every;
mod jdbc;
mod kafka;
mod redis;
mod s3;
mod times;
mod unpack;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{de::DeserializeOwned, Serialize};

use crate::event::Event;
use crate::filters::Opts;
use crate::inputs::{Codec, Extra};
use crate::pipeline::{Ack, Sink};

pub const NAMES: &str = "elasticsearch, exec, heartbeat, http_poller, jdbc, kafka, redis, s3";
/// Events that are handed on together.
const BATCH: usize = 1000;

pub trait Source: Send {
    /// What tells this input apart from others of its kind in the same pipeline.
    fn identity(&self) -> String;

    /// How the codec is called that is used if none is given.
    fn codec(&self) -> &'static str {
        "plain"
    }

    /// Runs until the server stops.
    fn run(self: Box<Self>, ctx: Arc<Ctx>);
}

pub fn new(name: &str, o: &mut Opts) -> Result<Option<Box<dyn Source>>> {
    Ok(Some(match name {
        "elasticsearch" => Box::new(elastic::Elastic::new(o)?),
        "exec" => Box::new(every::Exec::new(o)?),
        "heartbeat" => Box::new(every::Heartbeat::new(o)?),
        "http_poller" => Box::new(every::Poller::new(o)?),
        "jdbc" => Box::new(jdbc::Jdbc::new(o)?),
        "kafka" => Box::new(kafka::Consumer::new(o)?),
        "redis" => Box::new(redis::Redis::new(o)?),
        "s3" => Box::new(s3::Bucket::new(o)?),
        _ => return Ok(None),
    }))
}

/// What a source has to do with.
pub struct Ctx {
    pub name: String,
    pub sink: Sink,
    pub extra: Extra,
    pub codec: Codec,
    /// A file to remember things in.
    pub place: PathBuf,
}

impl Ctx {
    pub fn stopping(&self) -> bool {
        self.sink.stopping()
    }

    /// Waits. False if the server stops.
    pub fn pause(&self, t: Duration) -> bool {
        let end = std::time::Instant::now() + t;
        loop {
            if self.stopping() {
                return false;
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
    }

    /// Waits until it is time. False if the server stops, or if that time never comes.
    pub fn wait_for(&self, t: &times::Times) -> bool {
        let now = crate::dates::now_ms();
        t.after(now).is_some_and(|n| self.pause(Duration::from_millis((n - now).max(0) as u64)))
    }

    /// Hands on events. False if the server stops.
    pub fn send(&self, events: Vec<Event>, ack: Option<Ack>) -> bool {
        self.sink.send(self.extra.apply(events), ack)
    }

    pub fn warn(&self, e: &anyhow::Error) {
        eprintln!("warning: input {}: {e:#}", self.name);
    }

    /// Does something until it works, or the server stops.
    pub fn insist<T>(&self, mut f: impl FnMut() -> Result<T>) -> Option<T> {
        let mut wait = 1;
        loop {
            match f() {
                Ok(v) => return Some(v),
                Err(e) if !self.stopping() => {
                    self.warn(&e.context(format!("trying again in {wait} s")));
                }
                Err(_) => return None,
            }
            if !self.pause(Duration::from_secs(wait)) {
                return None;
            }
            wait = (wait * 2).min(60);
        }
    }

    pub fn load<T: DeserializeOwned>(&self) -> Option<T> {
        let b = std::fs::read(&self.place).ok()?;
        match serde_json::from_slice(&b) {
            Ok(v) => Some(v),
            Err(e) => {
                self.warn(&anyhow::anyhow!("{} cannot be read: {e}", self.place.display()));
                None
            }
        }
    }

    pub fn save(&self, v: &impl Serialize) {
        let r = serde_json::to_vec(v)
            .map_err(anyhow::Error::from)
            .and_then(|b| crate::storage::write_atomic(&self.place, &b));
        if let Err(e) = r {
            self.warn(&e.context(format!("cannot write {}", self.place.display())));
        }
    }
}
