//! `slice`: one of several parts of what a search finds, so that several workers can read it at the same time.
//!
//! Which part a document is in depends on its `_id`, because the parts of a scroll are begun one after the other, and
//! until the last of them is, documents may be written again. A point in time does not change, so it can be cut
//! into runs of documents, which costs nothing.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use tantivy::index::SegmentId;
use tantivy::query::{BooleanQuery, ConstScorer, EnableScoring, Explanation, Occur, Query, Scorer, Weight};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, TERMINATED};

use super::{text, Ctx};
use crate::columns::Col;
use crate::error::{token, EsError};
use crate::halt;
use crate::mapping::Target;
use crate::scan::Scan;
use crate::score::Q;

/// The query for it. It is only for Pudu itself.
pub const SLICE: &str = "pudu_slice";
/// Same default as `index.max_slices_per_scroll`.
pub const MOST: usize = 1024;

/// Which part is asked for: its number, and of how many.
#[derive(Clone, Debug, PartialEq)]
pub struct Slice {
    id: u16,
    pub max: u16,
    field: Option<String>,
}

impl Slice {
    pub fn parse(v: &Value) -> Result<Slice> {
        let bad = |m: String| EsError::bad("x_content_parse_exception", m);
        let Some(o) = v.as_object() else {
            return Err(EsError::parsing(format!("Unknown key for a {} in [slice].", token(v))).into());
        };
        let (mut id, mut max, mut field) = (None, None, None);
        for (k, v) in o {
            let whole = || v.as_i64().or_else(|| v.as_str()?.trim().parse().ok());
            match (k.as_str(), whole()) {
                ("id", Some(n)) => id = Some(n),
                ("max", Some(n)) => max = Some(n),
                ("field", _) if v.is_string() => field = Some(text(v)),
                ("id" | "max" | "field", _) => {
                    return Err(
                        bad(format!("[slice] {k} doesn't support values of type: {}", token(v))).into()
                    )
                }
                _ => return Err(bad(format!("[slice] unknown field [{k}]")).into()),
            }
        }
        let (Some(id), Some(max)) = (id, max) else {
            return Err(bad("[slice] needs an [id] and how many there are in [max]".into()).into());
        };
        let wrong = match (id, max) {
            (..0, _) => Some(("id", "id must be greater than or equal to 0")),
            (_, ..=1) => Some(("max", "max must be greater than 1")),
            _ if id >= max => Some(("max", "max must be greater than id")),
            _ => None,
        };
        if let Some((k, m)) = wrong {
            return Err(bad(format!("[slice] failed to parse field [{k}]: {m}")).into());
        }
        if max > i64::from(u16::MAX) {
            return Err(too_many(max as usize, u16::MAX.into()).into());
        }
        Ok(Slice { id: id as u16, max: max as u16, field: field.filter(|f| f != "_id") })
    }

    /// The query for the part. `still` if all parts are of the same point in time.
    pub fn query(&self, still: bool) -> Value {
        let mut o = Map::new();
        o.insert("id".into(), json!(self.id));
        o.insert("max".into(), json!(self.max));
        o.insert("still".into(), json!(still));
        o.extend(self.field.iter().map(|f| ("field".to_string(), json!(f))));
        json!({ SLICE: o })
    }

    /// What a query finds in the part.
    pub fn within(&self, query: &Value) -> Value {
        json!({"bool": {"must": [query], "filter": [self.query(false)]}})
    }
}

pub fn too_many(n: usize, most: usize) -> EsError {
    let m = format!("The number of slices [{n}] is too large. It must be less than [{most}]. This limit can be set by changing the [index.max_slices_per_scroll] index level setting.");
    EsError::bad("illegal_argument_exception", m)
}

impl Ctx<'_> {
    /// The part of `q` that a slice is about.
    pub fn only_slice(&self, q: Q, s: &Slice, still: bool) -> Result<Q> {
        let part = self.slice(&s.query(still)[SLICE])?;
        Ok(Box::new(BooleanQuery::new(vec![(Occur::Must, q), (Occur::Must, part)])))
    }

    pub fn slice(&self, b: &Value) -> Result<Q> {
        let mut o = b.as_object().cloned().unwrap_or_default();
        let still = o.shift_remove("still") == Some(json!(true));
        let s = Slice::parse(&Value::Object(o))?;
        let Some(f) = &s.field else {
            return Ok(Box::new(Run { id: self.fields.id, slice: s, still }));
        };
        let bad = |m: String| EsError::bad("illegal_argument_exception", m);
        let target = match self.resolve(f) {
            t @ (Target::Long(_) | Target::Double(_) | Target::Date(_)) => t,
            Target::Unmapped => return Err(bad(format!("field {f} not found")).into()),
            _ => return Err(bad(format!("cannot load numeric doc values on {f}")).into()),
        };
        let (id, max) = (i64::from(s.id), i64::from(s.max));
        let open = move |r: &SegmentReader| {
            let c = Col::open(r, &target)?;
            Ok(Box::new(move |d| {
                let mut first = None;
                c.each_number(&[d], |_, raw| first = first.or(Some(raw)));
                let of = first.map_or(0, |v| i64::from(mix(v) as i32).rem_euclid(max));
                (of == id).then_some(0.0f32)
            }) as crate::scan::Check)
        };
        Ok(Box::new(Scan { name: "slice", open: Arc::new(open) }))
    }
}

/// Spreads numbers that are close to each other: `mix64` of the HPPC library (Apache License 2.0), which is the last
/// step of MurmurHash3.
fn mix(mut n: u64) -> u64 {
    n = (n ^ (n >> 32)).wrapping_mul(0x4cd6_944c_5cc2_0b6d);
    n = (n ^ (n >> 29)).wrapping_mul(0xfc12_c5b1_9d32_59e9);
    n ^ (n >> 32)
}

/// Every document of an index that is in a slice.
#[derive(Clone, Debug)]
struct Run {
    id: Field,
    slice: Slice,
    still: bool,
}

impl Query for Run {
    fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(self.clone()))
    }
}

impl Weight for Run {
    fn scorer(&self, r: &SegmentReader, _: Score) -> tantivy::Result<Box<dyn Scorer>> {
        let (id, max, all) = (u64::from(self.slice.id), u64::from(self.slice.max), u64::from(r.max_doc()));
        let (first, of) = match self.still {
            true => ((id * all / max) as DocId, Of::Until(((id + 1) * all / max) as DocId)),
            false => (0, Of::Slots(slots(r, self.id, self.slice.max)?, self.slice.id)),
        };
        let mut m = Members { of, doc: 0, about: (all / max) as u32 + 1 };
        m.find(first);
        Ok(Box::new(ConstScorer::new(m, 0.0)))
    }

    fn explain(&self, _: &SegmentReader, _: DocId) -> tantivy::Result<Explanation> {
        Ok(Explanation::new("slice", 0.0))
    }
}

struct Members {
    of: Of,
    doc: DocId,
    about: u32,
}

enum Of {
    Until(DocId),
    Slots(Arc<Vec<u16>>, u16),
}

impl Members {
    fn find(&mut self, from: DocId) -> DocId {
        self.doc = match &self.of {
            Of::Until(end) if from < *end => from,
            Of::Until(_) => TERMINATED,
            Of::Slots(l, id) => {
                let left = l.get(from as usize..).unwrap_or_default();
                left.iter().position(|x| x == id).map_or(TERMINATED, |n| from + n as DocId)
            }
        };
        self.doc
    }
}

impl DocSet for Members {
    fn advance(&mut self) -> DocId {
        self.find(self.doc.saturating_add(1))
    }

    fn seek(&mut self, d: DocId) -> DocId {
        if d <= self.doc {
            return self.doc;
        }
        self.find(d)
    }

    fn doc(&self) -> DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.about
    }
}

/// The slots of a segment, for a number of them.
struct Kept {
    of: (SegmentId, u16),
    slots: Arc<Vec<u16>>,
    used: Instant,
}

static KEPT: LazyLock<Mutex<Vec<Kept>>> = LazyLock::new(Mutex::default);

/// How many slots are kept for the next page, or for the other slices.
fn room() -> usize {
    (crate::config::available_memory() / 64).min(32 << 20) as usize / 2
}

/// Forgets what was not used for a while.
pub fn tidy() {
    KEPT.lock().retain(|k| k.used.elapsed() < Duration::from_secs(60));
}

/// In which of so many slices each document of a segment is.
fn slots(r: &SegmentReader, id: Field, max: u16) -> tantivy::Result<Arc<Vec<u16>>> {
    let of = (r.segment_id(), max);
    if let Some(k) = KEPT.lock().iter_mut().find(|k| k.of == of) {
        k.used = Instant::now();
        return Ok(k.slots.clone());
    }
    let mut l = vec![0; r.max_doc() as usize];
    let index = r.inverted_index(id)?;
    let mut words = index.terms().stream()?;
    let halt = halt::own();
    let mut n = 0u32;
    while let Some((word, info)) = words.next() {
        n += 1;
        if n % 65_536 == 0 && halt.is_over() {
            // Whoever asked does not take what is found any more.
            return Ok(Arc::new(l));
        }
        let slot = ((crate::sketch::hash_bytes(word) >> 20) as u32 % u32::from(max)) as u16;
        let mut p = index.read_postings_from_terminfo(info, IndexRecordOption::Basic)?;
        while p.doc() != TERMINATED {
            l[p.doc() as usize] = slot;
            p.advance();
        }
    }
    let slots = Arc::new(l);
    let mut kept = KEPT.lock();
    kept.push(Kept { of, slots: slots.clone(), used: Instant::now() });
    let mut left = kept.iter().map(|k| k.slots.len()).sum::<usize>();
    // The last one stays, however large it is.
    while left > room() && kept.len() > 1 {
        let oldest = (0..kept.len() - 1).min_by_key(|i| kept[*i].used).unwrap_or(0);
        left -= kept.remove(oldest).slots.len();
    }
    Ok(slots)
}

/// Checks the parameter `slices` of requests that change many documents. They do this on their own, so it changes
/// nothing.
pub fn slices(v: Option<&str>) -> Result<()> {
    match v {
        None | Some("auto") => Ok(()),
        Some(v) if v.parse::<u32>().is_ok_and(|n| n > 0) => Ok(()),
        Some(v) => {
            let m = format!("[slices] must be a positive integer or the string \"auto\", but was [{v}]");
            Err(EsError::bad("illegal_argument_exception", m).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_mixed() {
        // What Elasticsearch does with the documents that have 0 to 7 in a field, for two and three slices.
        let of = |n: u64, max: i64| i64::from(mix(n) as i32).rem_euclid(max);
        assert_eq!((0..8).filter(|n| of(*n, 2) == 1).collect::<Vec<_>>(), [1, 2]);
        let days = (0..8).filter(|n| of(1_767_225_600_000 + n * 86_400_000, 3) == 0);
        assert_eq!(days.collect::<Vec<_>>(), [0, 5, 7]);
    }

    #[test]
    fn what_is_wrong() {
        for (v, m) in [
            (json!({"id": 2, "max": 2}), "max must be greater than id"),
            (json!({"id": 0, "max": 1}), "max must be greater than 1"),
            (json!({"id": -1, "max": 2}), "id must be greater than or equal to 0"),
            (json!({"id": 0, "max": 2, "nope": 1}), "[slice] unknown field [nope]"),
            (json!({"id": 0}), "[slice] needs an [id]"),
            (json!(5), "Unknown key for a VALUE_NUMBER in [slice]."),
        ] {
            let e = Slice::parse(&v).unwrap_err().to_string();
            assert!(e.contains(m), "{v}: {e}");
        }
        assert_eq!(
            Slice::parse(&json!({"id": "1", "max": "3", "field": "_id"})).unwrap(),
            Slice { id: 1, max: 3, field: None }
        );
    }
}
