//! A limit for the memory that documents take while answers are put together, for all requests at the same time.
//! What needs more is refused, which is better than a server that the system ends because the memory is used up.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::Result;
use serde_json::Value;

use crate::error::EsError;

pub struct Room {
    most: u64,
    used: AtomicU64,
}

impl Room {
    pub fn new(most: u64) -> Arc<Room> {
        Arc::new(Room { most, used: AtomicU64::new(0) })
    }

    /// For one answer.
    pub fn start(self: &Arc<Room>) -> Taken {
        Taken { room: self.clone(), bytes: 0 }
    }
}

impl Default for Room {
    /// Without a limit.
    fn default() -> Room {
        Room { most: u64::MAX, used: AtomicU64::new(0) }
    }
}

/// What an answer needs. It is given back at the end.
#[derive(Default)]
pub struct Taken {
    room: Arc<Room>,
    bytes: u64,
}

impl Taken {
    pub fn add(&mut self, bytes: usize) -> Result<()> {
        let n = bytes as u64;
        let used = self.room.used.fetch_add(n, Ordering::Relaxed) + n;
        self.bytes += n;
        if used <= self.room.most {
            return Ok(());
        }
        let (most, own) = (self.room.most >> 20, self.bytes >> 20);
        let m = format!("Data too large: the documents of all answers at this moment need more than [{most}mb], those of this one at least [{own}mb]. Ask for fewer at once with [size], or for less of each with [_source]. The limit can be changed with [storage.search_memory_mb].");
        Err(EsError::new(429, "circuit_breaking_exception", m).into())
    }

    /// The same for a value, which takes more than its text.
    pub fn add_value(&mut self, v: &Value) -> Result<()> {
        self.add(size(v))
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.room.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// About how much memory a value takes.
fn size(v: &Value) -> usize {
    const ONE: usize = size_of::<Value>();
    ONE + match v {
        Value::String(s) => s.capacity(),
        Value::Array(l) => l.iter().map(size).sum(),
        // Each key is a text, and has a hash and a place in a table.
        Value::Object(o) => o.iter().map(|(k, v)| k.capacity() + size_of::<String>() + 16 + size(v)).sum(),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_share_it() {
        let room = Room::new(1000);
        let mut a = room.start();
        a.add(600).unwrap();
        let mut b = room.start();
        b.add(400).unwrap();
        let e = a.add(1).unwrap_err();
        assert_eq!(e.downcast_ref::<EsError>().unwrap().status, 429);
        drop(a);
        b.add(600).unwrap();
        assert!(b.add_value(&json!({"a": [1, 2, 3], "b": "text"})).is_err());
        drop(b);
        assert_eq!(room.used.load(Ordering::Relaxed), 0);
    }
}
