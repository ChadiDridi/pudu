//! Reading the columnar side of a segment in blocks.

use tantivy::columnar::{Cardinality, Column, DynamicColumn, StrColumn};
use tantivy::{DocId, SegmentReader};

use crate::mapping::Target;
use crate::storage::Fields;

/// The values of one field in one segment.
pub enum Col {
    Empty,
    I(Column<i64>),
    U(Column<u64>),
    F(Column<f64>),
    B(Column<bool>),
    S(Column<u64>, StrColumn),
}

const BLOCK: usize = 64;

fn each<T: PartialOrd + Copy + std::fmt::Debug + Send + Sync + Default + 'static>(
    c: &Column<T>,
    docs: &[DocId],
    distinct: bool,
    raw: impl Fn(T) -> u64,
    f: &mut impl FnMut(usize, u64),
) {
    if c.get_cardinality() == Cardinality::Multivalued {
        let mut vals: Vec<u64> = Vec::new();
        for (i, &d) in docs.iter().enumerate() {
            vals.clear();
            vals.extend(c.values_for_doc(d).map(&raw));
            if distinct && vals.len() > 1 {
                vals.sort_unstable();
                vals.dedup();
            }
            vals.iter().for_each(|&v| f(i, v));
        }
        return;
    }
    let mut buf = [None; BLOCK];
    for (n, chunk) in docs.chunks(BLOCK).enumerate() {
        let out = &mut buf[..chunk.len()];
        out.fill(None);
        c.first_vals(chunk, out);
        for (i, v) in out.iter().enumerate() {
            if let Some(v) = v {
                f(n * BLOCK + i, raw(*v));
            }
        }
    }
}

impl Col {
    pub fn open(r: &SegmentReader, t: &Target) -> tantivy::Result<Col> {
        let name = match t {
            Target::Keyword(p) | Target::Bool(p) | Target::Ip(p) => format!("k.{p}"),
            Target::Long(p) | Target::Double(p) | Target::Date(p) => format!("n.{p}"),
            Target::Text(_) | Target::Unmapped => return Ok(Col::Empty),
        };
        let want_bool = matches!(t, Target::Bool(_));
        for h in r.fast_fields().dynamic_column_handles(&name)? {
            match h.open()? {
                DynamicColumn::I64(c) => return Ok(Col::I(c)),
                DynamicColumn::U64(c) => return Ok(Col::U(c)),
                DynamicColumn::F64(c) => return Ok(Col::F(c)),
                DynamicColumn::Bool(c) if want_bool => return Ok(Col::B(c)),
                DynamicColumn::Str(c) if !want_bool => return Ok(Col::S(c.ords().clone(), c)),
                _ => {}
            }
        }
        Ok(Col::Empty)
    }

    /// Whether a document can have several values.
    pub fn is_multi(&self) -> bool {
        let c = match self {
            Col::Empty => return false,
            Col::I(c) => c.get_cardinality(),
            Col::U(c) | Col::S(c, _) => c.get_cardinality(),
            Col::F(c) => c.get_cardinality(),
            Col::B(c) => c.get_cardinality(),
        };
        c == Cardinality::Multivalued
    }

    /// Calls `f(position in docs, raw value)` for every distinct value of every document.
    pub fn each(&self, docs: &[DocId], f: impl FnMut(usize, u64)) {
        self.values(docs, true, f);
    }

    /// Like `each`, but a number that is twice in a document comes twice.
    pub fn each_number(&self, docs: &[DocId], f: impl FnMut(usize, u64)) {
        self.values(docs, matches!(self, Col::S(..)), f);
    }

    fn values(&self, docs: &[DocId], distinct: bool, mut f: impl FnMut(usize, u64)) {
        match self {
            Col::Empty => {}
            Col::I(c) => each(c, docs, distinct, |v| v as u64, &mut f),
            Col::U(c) => each(c, docs, distinct, |v| v, &mut f),
            Col::F(c) => each(c, docs, distinct, f64::to_bits, &mut f),
            Col::B(c) => each(c, docs, distinct, u64::from, &mut f),
            Col::S(c, _) => each(c, docs, distinct, |v| v, &mut f),
        }
    }

    pub fn as_f64(&self, raw: u64) -> f64 {
        match self {
            Col::I(_) => raw as i64 as f64,
            Col::F(_) => f64::from_bits(raw),
            _ => raw as f64,
        }
    }

    pub fn as_i64(&self, raw: u64) -> i64 {
        match self {
            Col::F(_) => f64::from_bits(raw) as i64,
            _ => raw as i64,
        }
    }

    /// The strings behind many values at once. The dictionary is compressed in blocks, so
    /// reading it in order is far cheaper than looking up one after the other.
    pub fn strings(&self, ords: &[u64]) -> std::io::Result<Vec<String>> {
        let Col::S(_, c) = self else {
            return Ok(vec![]);
        };
        let mut sorted = ords.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        let mut names = Vec::with_capacity(sorted.len());
        c.dictionary()
            .sorted_ords_to_term_cb(&sorted, |b| names.push(String::from_utf8_lossy(b).into_owned()))?;
        let at = |o: &u64| sorted.binary_search(o).ok().and_then(|i| names.get(i).cloned());
        Ok(ords.iter().map(|o| at(o).unwrap_or_default()).collect())
    }

    pub fn string(&self, ord: u64) -> String {
        let mut s = String::new();
        if let Col::S(_, c) = self {
            let _ = c.ord_to_str(ord, &mut s);
        }
        s
    }
}

/// Smallest and largest `@timestamp` of a segment.
pub fn time_range(r: &SegmentReader, _f: &Fields) -> Option<(i64, i64)> {
    match Col::open(r, &Target::Date("@timestamp".into())).ok()? {
        Col::I(c) if c.values.num_vals() > 0 => Some((c.min_value(), c.max_value())),
        _ => None,
    }
}
