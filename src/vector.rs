//! Vectors of numbers, to find what is similar.
//!
//! There is no graph to search in, every vector is compared. To make that fast they are kept in
//! a column with 8 bits for each number, and the best candidates are compared again with the
//! exact values from the document.

use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use tantivy::columnar::Column;
use tantivy::DocId;

pub const MAX_DIMS: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Similarity {
    #[default]
    Cosine,
    Dot,
    L2,
    MaxInner,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct Kind {
    /// 0 until the first vector arrives.
    pub dims: usize,
    pub similarity: Similarity,
    /// Kept as 32-bit floats instead of 8 bits: four times the size, for exact scores in scripts.
    pub exact: bool,
}

impl Kind {
    pub fn from_json(v: &Map<String, Value>) -> Result<Kind> {
        let dims = v.get("dims").and_then(Value::as_u64).unwrap_or(0) as usize;
        if dims > MAX_DIMS || v.contains_key("dims") && dims == 0 {
            bail!("The number of dimensions should be in the range [1, {MAX_DIMS}] but was [{}]", v["dims"]);
        }
        let similarity = match v.get("similarity").and_then(Value::as_str) {
            None | Some("cosine") => Similarity::Cosine,
            Some("dot_product") => Similarity::Dot,
            Some("l2_norm") => Similarity::L2,
            Some("max_inner_product") => Similarity::MaxInner,
            Some(s) => bail!("Unknown value [{s}] for field [similarity]"),
        };
        match v.get("element_type").and_then(Value::as_str) {
            None | Some("float" | "byte") => {}
            Some(t) => bail!("[element_type] {t} is not supported, only float and byte"),
        }
        let ty = v.get("index_options").and_then(|o| o["type"].as_str());
        // Short ones are cheap to keep as they are.
        let exact = match ty {
            _ if v.get("index") == Some(&json!(false)) => true,
            Some(t) => matches!(t, "flat" | "hnsw"),
            None => dims < 384,
        };
        Ok(Kind { dims, similarity, exact })
    }

    pub fn to_json(&self) -> Value {
        let s = match self.similarity {
            Similarity::Cosine => "cosine",
            Similarity::Dot => "dot_product",
            Similarity::L2 => "l2_norm",
            Similarity::MaxInner => "max_inner_product",
        };
        let ty = if self.exact { "flat" } else { "int8_flat" };
        json!({"type": "dense_vector", "dims": self.dims, "index": true, "similarity": s, "index_options": {"type": ty}})
    }

    /// The column values of a vector: a head with the scale and the length, then the numbers.
    pub fn encode(&self, path: &str, v: &[f32]) -> Result<Vec<i64>> {
        if v.len() != self.dims {
            bail!(
                "The [dense_vector] field [{path}] has a different number of dimensions [{}] than defined in the mapping [{}]",
                v.len(),
                self.dims
            );
        }
        let norm = length(v);
        if norm == 0.0 && self.similarity == Similarity::Cosine {
            bail!("The [cosine] similarity does not support vectors with zero magnitude, in field [{path}]");
        }
        if self.similarity == Similarity::Dot && (norm - 1.0).abs() > 1e-2 {
            bail!(
                "The [dot_product] similarity can only be used with unit-length vectors, in field [{path}]"
            );
        }
        let largest = v.iter().fold(0f32, |m, x| m.max(x.abs()));
        let scale = if largest > 0.0 { largest / 127.0 } else { 1.0 };
        let mut out = vec![((u64::from(norm.to_bits()) << 32) | u64::from(scale.to_bits())) as i64];
        if self.exact {
            out.extend(v.chunks(2).map(|c| {
                let b = |i: usize| u64::from(c.get(i).copied().unwrap_or(0.0).to_bits());
                (b(0) | b(1) << 32) as i64
            }));
        } else {
            out.extend(v.chunks(8).map(|c| {
                let mut b = [0u8; 8];
                b.iter_mut().zip(c).for_each(|(b, x)| *b = (x / scale).round() as i8 as u8);
                i64::from_le_bytes(b)
            }));
        }
        Ok(out)
    }

    /// The score Elasticsearch gives.
    pub fn score(&self, q: &Query, v: &[f32], norm: f32) -> f32 {
        let dot = dot(&q.v, v);
        match self.similarity {
            Similarity::Cosine => (1.0 + (dot / (q.norm * norm)).clamp(-1.0, 1.0)) / 2.0,
            Similarity::Dot => ((1.0 + dot) / 2.0).max(0.0),
            Similarity::L2 => 1.0 / (1.0 + (q.norm * q.norm + norm * norm - 2.0 * dot).max(0.0)),
            Similarity::MaxInner if dot < 0.0 => 1.0 / (1.0 - dot),
            Similarity::MaxInner => dot + 1.0,
        }
    }

    /// The score that belongs to a similarity as a user would give it as a limit.
    pub fn limit(&self, s: f32) -> f32 {
        match self.similarity {
            Similarity::Cosine | Similarity::Dot => (1.0 + s) / 2.0,
            Similarity::L2 => 1.0 / (1.0 + s * s),
            Similarity::MaxInner if s < 0.0 => 1.0 / (1.0 - s),
            Similarity::MaxInner => s + 1.0,
        }
    }
}

/// Numbers from JSON, or from the hexadecimal form of bytes.
pub fn parse(v: &Value) -> Result<Vec<f32>> {
    let list = match v {
        Value::Array(a) => a.iter().map(|x| x.as_f64().map(|f| f as f32)).collect::<Option<Vec<_>>>(),
        Value::String(s) if s.len() % 2 == 0 => (0..s.len() / 2)
            .map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok().map(|b| f32::from(b as i8)))
            .collect(),
        _ => None,
    };
    match list {
        Some(l) if l.is_empty() || l.len() > MAX_DIMS => bail!("a vector has 1 to {MAX_DIMS} numbers"),
        Some(l) if l.iter().all(|x| x.is_finite()) => Ok(l),
        _ => bail!("a vector is a list of numbers"),
    }
}

pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    // Eight sums side by side, which the compiler turns into vector instructions.
    let mut s = [0f32; 8];
    let (x, xr) = a.as_chunks::<8>();
    let (y, yr) = b.as_chunks::<8>();
    for (x, y) in x.iter().zip(y) {
        for i in 0..8 {
            s[i] += x[i] * y[i];
        }
    }
    s.iter().sum::<f32>() + xr.iter().zip(yr).map(|(a, b)| a * b).sum::<f32>()
}

pub fn length(v: &[f32]) -> f32 {
    dot(v, v).sqrt()
}

pub struct Query {
    pub v: Vec<f32>,
    pub norm: f32,
}

impl Query {
    pub fn new(v: Vec<f32>) -> Query {
        Query { norm: length(&v), v }
    }
}

/// Reads the vectors of one segment.
pub struct Reader {
    col: Column<i64>,
    exact: bool,
    raw: Vec<i64>,
    v: Vec<f32>,
}

impl Reader {
    pub fn new(col: Column<i64>, k: &Kind) -> Reader {
        let words = if k.exact { k.dims.div_ceil(2) } else { k.dims.div_ceil(8) };
        Reader { col, exact: k.exact, raw: vec![0; words + 1], v: vec![0.0; k.dims] }
    }

    /// The numbers and the length of the vector of a document.
    pub fn get(&mut self, d: DocId) -> Option<(&[f32], f32)> {
        let rows = self.col.index.value_row_ids(d);
        if rows.len() != self.raw.len() {
            return None;
        }
        self.col.values.get_range(u64::from(rows.start), &mut self.raw);
        let head = self.raw[0] as u64;
        let (norm, scale) = (f32::from_bits((head >> 32) as u32), f32::from_bits(head as u32));
        if self.exact {
            for (o, w) in self.v.chunks_mut(2).zip(&self.raw[1..]) {
                let w = *w as u64;
                o.iter_mut().zip([w as u32, (w >> 32) as u32]).for_each(|(o, b)| *o = f32::from_bits(b));
            }
        } else {
            for (o, w) in self.v.chunks_mut(8).zip(&self.raw[1..]) {
                o.iter_mut().zip(w.to_le_bytes()).for_each(|(o, b)| *o = f32::from(b as i8) * scale);
            }
        }
        Some((&self.v, norm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores() {
        let k = |s: &str| Kind::from_json(json!({"dims": 2, "similarity": s}).as_object().unwrap()).unwrap();
        let q = Query::new(vec![3.0, 4.0]);
        let v = [4.0, 3.0];
        let near = |a: f32, b: f32| assert!((a - b).abs() < 1e-6, "{a} {b}");
        near(k("cosine").score(&q, &v, 5.0), (1.0 + 24.0 / 25.0) / 2.0);
        near(k("l2_norm").score(&q, &v, 5.0), 1.0 / 3.0);
        near(k("max_inner_product").score(&q, &v, 5.0), 25.0);
        assert!(k("cosine").encode("f", &[1.0]).is_err() && k("cosine").encode("f", &[0.0, 0.0]).is_err());
        assert!(parse(&json!([1, "x"])).is_err() && parse(&json!([])).is_err());
        assert_eq!(parse(&json!("01ff")).unwrap(), [1.0, -1.0]);
    }
}
