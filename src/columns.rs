//! Reading the columnar side of a segment in blocks.

use tantivy::columnar::{Cardinality, Column, DynamicColumn, StrColumn};
use tantivy::{DocId, SegmentReader};

use crate::docs::{Calc, Late, Type};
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
    /// Computed when it is looked at.
    Calc(Box<Calc>),
    /// Another column, with a value for the documents that have none in it.
    Or(Box<Col>, u64),
    /// Computed texts in alphabetical order: the position in the list for each document.
    Sorted(Vec<u32>, Vec<String>, Option<Box<Late>>),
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
            Target::Long(p) | Target::Double(p) | Target::Date(p) | Target::Geo(p) | Target::Vector(p, _) => {
                format!("n.{p}")
            }
            Target::Runtime(b) => return Ok(Col::Calc(Box::new(Calc::open(b, r)?))),
            Target::Index(name) => {
                return Ok(Col::Sorted(vec![0; r.max_doc() as usize], vec![name.clone()], None))
            }
            Target::Text(_) | Target::Range(..) | Target::Unmapped => return Ok(Col::Empty),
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

    /// The column with a value for documents without one. `None` if it is not of the right type.
    pub fn or(self, v: &serde_json::Value, t: &Target) -> Option<Col> {
        let date = matches!(t, Target::Date(_));
        let raw = if matches!(t, Target::Geo(_)) {
            crate::geo::pack(crate::geo::point(v)?) as u64
        } else {
            let n = match v {
                v if date && v.is_string() => crate::dates::parse_date(v.as_str()?)? as f64,
                v => v
                    .as_f64()
                    .or_else(|| v.as_str()?.parse().ok())
                    .or_else(|| v.as_bool().map(|b| b.into()))?,
            };
            match &self {
                Col::Empty => n.to_bits(),
                c if c.is_float() => n.to_bits(),
                _ if n.fract() != 0.0 => return None,
                _ => n as i64 as u64,
            }
        };
        Some(Col::Or(Box::new(self), raw))
    }

    /// Whether a document can have several values.
    pub fn is_multi(&self) -> bool {
        let c = match self {
            Col::Empty | Col::Sorted(..) => return false,
            Col::Calc(_) => return true,
            Col::Or(c, _) => return c.is_multi(),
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
        self.values(docs, self.is_text(), f);
    }

    fn values(&self, docs: &[DocId], distinct: bool, mut f: impl FnMut(usize, u64)) {
        match self {
            Col::Empty => {}
            Col::Or(c, or) => {
                let mut seen = vec![false; docs.len()];
                let mut at = 0;
                // In the order of the documents, which some callers rely on.
                let mut all = Vec::new();
                let mut keep = |i, v| all.push((i, v));
                c.values(docs, distinct, &mut keep as &mut dyn FnMut(usize, u64));
                all.iter().for_each(|(i, _)| seen[*i] = true);
                for (i, seen) in seen.into_iter().enumerate() {
                    if !seen {
                        f(i, *or);
                    }
                    while all.get(at).is_some_and(|x| x.0 == i) {
                        f(i, all[at].1);
                        at += 1;
                    }
                }
            }
            Col::Calc(c) => {
                let mut seen = Vec::new();
                for (i, d) in docs.iter().enumerate() {
                    seen.clear();
                    c.each(*d, &mut |v| {
                        if !distinct || !seen.contains(&v) {
                            seen.push(v);
                        }
                    });
                    seen.iter().for_each(|v| f(i, *v));
                }
            }
            Col::Sorted(ords, _, late) => {
                for (i, d) in docs.iter().enumerate() {
                    if ords[*d as usize] != u32::MAX {
                        f(i, ords[*d as usize].into());
                    } else if let Some(l) = late {
                        l.check(*d);
                    }
                }
            }
            Col::I(c) => each(c, docs, distinct, |v| v as u64, &mut f),
            Col::U(c) => each(c, docs, distinct, |v| v, &mut f),
            Col::F(c) => each(c, docs, distinct, f64::to_bits, &mut f),
            Col::B(c) => each(c, docs, distinct, u64::from, &mut f),
            Col::S(c, _) => each(c, docs, distinct, |v| v, &mut f),
        }
    }

    /// Whether the raw values are positions in a list of texts.
    pub fn is_text(&self) -> bool {
        match self {
            Col::S(..) | Col::Sorted(..) => true,
            Col::Calc(c) => c.ty() == Type::Text,
            Col::Or(c, _) => c.is_text(),
            _ => false,
        }
    }

    pub fn is_bool(&self) -> bool {
        match self {
            Col::B(_) => true,
            Col::Calc(c) => c.ty() == Type::Bool,
            Col::Or(c, _) => c.is_bool(),
            _ => false,
        }
    }

    pub fn is_int(&self) -> bool {
        match self {
            Col::I(_) => true,
            Col::Calc(c) => matches!(c.ty(), Type::Long | Type::Date | Type::Geo),
            Col::Or(c, _) => c.is_int(),
            _ => false,
        }
    }

    pub fn is_float(&self) -> bool {
        match self {
            Col::F(_) => true,
            Col::Calc(c) => c.ty() == Type::Double,
            Col::Or(c, _) => c.is_float() || matches!(**c, Col::Empty),
            _ => false,
        }
    }

    pub fn as_f64(&self, raw: u64) -> f64 {
        match self {
            Col::Calc(_) | Col::Or(..) if self.is_float() => f64::from_bits(raw),
            Col::Calc(_) => raw as i64 as f64,
            Col::Or(c, _) => c.as_f64(raw),
            Col::I(_) => raw as i64 as f64,
            Col::F(_) => f64::from_bits(raw),
            _ => raw as f64,
        }
    }

    pub fn as_i64(&self, raw: u64) -> i64 {
        match self {
            _ if self.is_float() => f64::from_bits(raw) as i64,
            _ => raw as i64,
        }
    }

    /// The strings behind many values at once. The dictionary is compressed in blocks, so
    /// reading it in order is far cheaper than looking up one after the other.
    pub fn strings(&self, ords: &[u64]) -> std::io::Result<Vec<String>> {
        let Col::S(_, c) = self else {
            return Ok(if self.is_text() { ords.iter().map(|o| self.string(*o)).collect() } else { vec![] });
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
        match self {
            Col::S(_, c) => {
                let _ = c.ord_to_str(ord, &mut s);
            }
            Col::Calc(c) => s = c.text(ord),
            Col::Or(c, _) => return c.string(ord),
            Col::Sorted(_, l, _) => s = l.get(ord as usize).cloned().unwrap_or_default(),
            _ => {}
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
