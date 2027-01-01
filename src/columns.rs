//! Reading the columnar side of a segment in blocks.

use std::sync::Arc;

use tantivy::columnar::{Cardinality, Column, ColumnIndex, ColumnValues, DynamicColumn, StrColumn};
use tantivy::postings::TermInfo;
use tantivy::schema::IndexRecordOption;
use tantivy::{BitSet, DocId, DocSet, SegmentReader, TantivyError, Term, TERMINATED};

use crate::asked::Key;
use crate::dates::{Fine, NANOS};
use crate::docs::{Calc, Late, Type};
use crate::fields::Often;
use crate::mapping::{nanos, Span, Target, VERSION};
use crate::query::{ip_num, ip_text};
use crate::sketch::{hash_bytes, mix};
use crate::storage::Fields;
use crate::version::Version;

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
    /// Another column as decimal numbers.
    Real(Box<Col>),
    /// Another column as the whole numbers that a function makes of its values.
    Whole(Box<Col>, fn(&Col, u64) -> i64),
    /// Addresses in their own order, which is not that of their texts: the place in the list for
    /// each value of a column.
    Ips(Column<u64>, Vec<u32>, Vec<u128>),
    /// The same for versions.
    Versions(Column<u64>, Vec<u32>, Vec<Version>),
    /// Where ranges begin and where they end. All those of a document are one value.
    Pairs(Box<Col>, Box<Col>),
    /// Computed texts in alphabetical order: the position in the list for each document.
    Sorted(Vec<u32>, Vec<String>, Option<Box<Late>>),
    /// The words of a text.
    Words(Box<Words>),
}

/// How often documents were changed, which is only written down for those that were changed at all.
struct Changes(Option<Column<i64>>, DocId);

impl ColumnValues<i64> for Changes {
    fn get_val(&self, d: DocId) -> i64 {
        self.0.as_ref().and_then(|c| c.first(d)).unwrap_or(1)
    }

    fn min_value(&self) -> i64 {
        self.0.as_ref().map_or(1, |c| c.min_value().min(1))
    }

    fn max_value(&self) -> i64 {
        self.0.as_ref().map_or(1, |c| c.max_value().max(1))
    }

    fn num_vals(&self) -> u32 {
        self.1
    }
}

/// What a sort can ask to take the numbers of a field as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Numeric {
    Long,
    Double,
    Date,
    Nanos,
}

/// Dates down to the nanosecond, in two columns that have their values in the same places.
pub struct Exact {
    pub ms: Column<i64>,
    /// An index from before version 0.27 has none.
    pub rest: Option<Column<i64>>,
}

impl Exact {
    pub fn open(r: &SegmentReader, path: &str) -> tantivy::Result<Option<Exact>> {
        let open = |p: String| {
            Ok::<_, TantivyError>(match Col::open(r, &Target::Long(p))? {
                Col::I(c) => Some(c),
                _ => None,
            })
        };
        let Some(ms) = open(path.into())? else { return Ok(None) };
        let same = |c: &Column<i64>| c.values.num_vals() == ms.values.num_vals();
        let rest = open(nanos(path))?.filter(same);
        Ok(Some(Exact { ms, rest }))
    }

    fn column(self) -> Col {
        let index = self.ms.index.clone();
        Col::I(Column { index, values: Arc::new(Joined(self.ms.values, self.rest.map(|c| c.values))) })
    }

    /// Whether one of the times of a document is as wanted. Its nanoseconds are only read if somebody asks for them.
    pub fn any(&self, d: DocId, f: impl Fn(i64, &dyn Fn() -> u32) -> bool) -> bool {
        let look = |n: u32| {
            let rest = || self.rest.as_ref().map_or(0, |c| c.values.get_val(n) as u32);
            f(self.ms.values.get_val(n), &rest)
        };
        match self.ms.index {
            ColumnIndex::Full => look(d),
            _ => self.ms.index.value_row_ids(d).any(look),
        }
    }

    /// The times of a document.
    pub fn of(&self, d: DocId) -> impl Iterator<Item = Fine> + '_ {
        self.ms.index.value_row_ids(d).map(|n| Fine {
            ms: self.ms.values.get_val(n),
            rest: self.rest.as_ref().map_or(0, |c| c.values.get_val(n) as u32),
        })
    }
}

/// Both as numbers of nanoseconds.
struct Joined(Arc<dyn ColumnValues<i64>>, Option<Arc<dyn ColumnValues<i64>>>);

impl Joined {
    fn of(ms: i64, rest: i64) -> i64 {
        ms.saturating_mul(NANOS).saturating_add(rest)
    }
}

impl ColumnValues<i64> for Joined {
    fn get_val(&self, n: u32) -> i64 {
        Joined::of(self.0.get_val(n), self.1.as_ref().map_or(0, |c| c.get_val(n)))
    }

    /// Many at once take less time.
    fn get_vals_opt(&self, at: &[u32], out: &mut [Option<i64>]) {
        let (mut ms, mut rest) = ([0; BLOCK], [0; BLOCK]);
        for (at, out) in at.chunks(BLOCK).zip(out.chunks_mut(BLOCK)) {
            let (ms, rest) = (&mut ms[..at.len()], &mut rest[..at.len()]);
            self.0.get_vals(at, ms);
            if let Some(c) = &self.1 {
                c.get_vals(at, rest);
            }
            for (out, (ms, rest)) in out.iter_mut().zip(ms.iter().zip(rest)) {
                *out = Some(Joined::of(*ms, *rest));
            }
        }
    }

    fn min_value(&self) -> i64 {
        Joined::of(self.0.min_value(), 0)
    }

    fn max_value(&self) -> i64 {
        Joined::of(self.0.max_value(), Fine::LAST.into())
    }

    fn num_vals(&self) -> u32 {
        self.0.num_vals()
    }
}

/// The words of a field in a segment, put together from where the index says that they are.
pub struct Words {
    /// Where those of each document end.
    ends: Vec<u32>,
    /// Places in the list.
    all: Vec<u32>,
    list: Vec<String>,
}

/// How many words of documents of a segment are held at most, with four bytes for each.
const MOST: u64 = 100_000_000;

impl Words {
    fn open(r: &SegmentReader, path: &str, often: Often) -> tantivy::Result<Words> {
        let field = r.schema().get_field("t")?;
        let mut start = Term::from_field_json_path(field, path, true);
        start.append_type_and_str("");
        let start = start.serialized_value_bytes().to_vec();
        let index = r.inverted_index(field)?;
        let mut found = Vec::new();
        let mut terms = index.terms().range().ge(&start).into_stream()?;
        while terms.advance() && terms.key().starts_with(&start) {
            let word = String::from_utf8_lossy(&terms.key()[start.len()..]).into_owned();
            found.push((word, terms.value().clone()));
        }
        drop(terms);
        if often != Often::ANY {
            let mut some = BitSet::with_max_value(r.max_doc());
            for (_, t) in &found {
                let mut p = index.read_postings_from_terminfo(t, IndexRecordOption::Basic)?;
                while p.doc() != TERMINATED {
                    some.insert(p.doc());
                    p.advance();
                }
            }
            let (min, max) = often.range(some.len() as u64);
            found.retain(|(_, t)| (min..=max).contains(&t.doc_freq.into()));
        }
        if found.iter().map(|(_, t)| u64::from(t.doc_freq)).sum::<u64>() > MOST {
            let m = format!("[{path}] has too many words to sort or aggregate on them, use a keyword field");
            return Err(TantivyError::InvalidArgument(m));
        }
        // First how many each document has, then which ones.
        let mut ends = vec![0u32; r.max_doc() as usize + 1];
        let mut block = [0; 64];
        let mut each = |t: &TermInfo, f: &mut dyn FnMut(usize)| -> tantivy::Result<()> {
            let mut p = index.read_postings_from_terminfo(t, IndexRecordOption::Basic)?;
            loop {
                let n = p.fill_buffer(&mut block);
                block[..n].iter().for_each(|d| f(*d as usize));
                if n < block.len() {
                    return Ok(());
                }
            }
        };
        for (_, t) in &found {
            each(t, &mut |d| ends[d + 1] += 1)?;
        }
        for d in 1..ends.len() {
            ends[d] += ends[d - 1];
        }
        // Each number is where the next word of the document before goes, and in the end where they end.
        let mut all = vec![0; ends[ends.len() - 1] as usize];
        for (n, (_, t)) in found.iter().enumerate() {
            each(t, &mut |d| {
                all[ends[d] as usize] = n as u32;
                ends[d] += 1;
            })?;
        }
        Ok(Words { ends, all, list: found.into_iter().map(|(w, _)| w).collect() })
    }

    pub fn list(&self) -> &[String] {
        &self.list
    }

    fn of(&self, d: DocId) -> &[u32] {
        let d = d as usize;
        let from = d.checked_sub(1).map_or(0, |d| self.ends[d]);
        &self.all[from as usize..self.ends[d] as usize]
    }
}

const BLOCK: usize = 64;

/// The list in its order, and the place that each entry has there.
fn in_order<T: Ord>(l: Vec<T>) -> (Vec<u32>, Vec<T>) {
    let mut places = vec![0; l.len()];
    let mut l: Vec<_> = l.into_iter().enumerate().collect();
    l.sort_unstable_by(|a, b| a.1.cmp(&b.1));
    l.iter().enumerate().for_each(|(place, (i, _))| places[*i] = place as u32);
    (places, l.into_iter().map(|x| x.1).collect())
}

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
            Target::Keyword(p) | Target::Version(p) | Target::Bool(p) | Target::Ip(p) => format!("k.{p}"),
            Target::Long(p) | Target::Double(p) | Target::Date(p) | Target::Geo(p) | Target::Vector(p, _) => {
                format!("n.{p}")
            }
            Target::Nanos(p) => return Ok(Exact::open(r, p)?.map_or(Col::Empty, Exact::column)),
            Target::Runtime(b) => return Ok(Col::Calc(Box::new(Calc::open(b, r)?))),
            Target::Words(p, often) => return Ok(Col::Words(Box::new(Words::open(r, p, *often)?))),
            Target::Index(name) => {
                return Ok(Col::Sorted(vec![0; r.max_doc() as usize], vec![name.clone()], None))
            }
            Target::Range(p, span) => {
                let of = if *span == Span::Ip { Target::Keyword } else { Target::Double };
                let end = |e| Col::open(r, &of(format!("{p}.{e}"))).map(Box::new);
                return Ok(Col::Pairs(end("gte")?, end("lte")?));
            }
            Target::Text(_)
            | Target::Completion(_)
            | Target::Weights(..)
            | Target::Queries(_)
            | Target::Shape(_)
            | Target::Unmapped => return Ok(Col::Empty),
        };
        if matches!(t, Target::Long(p) if p == VERSION) {
            let said = r.fast_fields().column_opt::<i64>(&name)?;
            return Ok(Col::I(Column {
                index: ColumnIndex::Full,
                values: Arc::new(Changes(said, r.max_doc())),
            }));
        }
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

    /// The addresses in a column, in the order of its values.
    pub fn addresses(&self) -> tantivy::Result<Vec<u128>> {
        let mut ips = Vec::new();
        if let Col::S(_, s) = self {
            ips.reserve_exact(s.num_terms());
            let mut st = s.dictionary().stream()?;
            while st.advance() {
                let ip = std::str::from_utf8(st.key()).ok().and_then(|s| s.parse().ok());
                ips.push(ip.map_or(u128::MAX, ip_num));
            }
        }
        Ok(ips)
    }

    /// The column with its values in the order of the addresses that they are.
    pub fn by_address(self) -> tantivy::Result<Col> {
        let ips = self.addresses()?;
        let Col::S(c, _) = self else { return Ok(self) };
        let (places, ips) = in_order(ips);
        Ok(Col::Ips(c, places, ips))
    }

    /// The same for versions.
    pub fn by_version(self) -> tantivy::Result<Col> {
        let Col::S(c, s) = self else { return Ok(self) };
        let mut all = Vec::with_capacity(s.num_terms());
        let mut st = s.dictionary().stream()?;
        while st.advance() {
            all.push(Version(String::from_utf8_lossy(st.key()).into_owned()));
        }
        let (places, all) = in_order(all);
        Ok(Col::Versions(c, places, all))
    }

    /// The column in which there is room for a value: of decimal numbers if it is one.
    pub fn with(self, k: &Key) -> Col {
        match self {
            Col::Empty => Col::Empty,
            c if matches!(k, Key::F(_)) && !c.is_float() && !c.is_text() => Col::Real(Box::new(c)),
            c => c,
        }
    }

    /// The column as the numbers that a sort asks for. Large ones without a sign stay what they are.
    pub fn cast(self, to: Numeric) -> Col {
        match (to, self) {
            (_, Col::Empty) => Col::Empty,
            (Numeric::Double, c) if c.is_float() => c,
            (Numeric::Double, c) => Col::Real(Box::new(c)),
            (Numeric::Long | Numeric::Date, c) if c.is_float() => Col::Whole(Box::new(c), Col::as_i64),
            (Numeric::Long | Numeric::Date, c) if c.is_bool() => Col::Whole(Box::new(c), Col::as_i64),
            (Numeric::Long | Numeric::Date, c) => c,
            (Numeric::Nanos, c) => Col::Whole(Box::new(c), |c, raw| c.as_i64(raw).saturating_mul(NANOS)),
        }
    }

    /// The column with a value for documents without one.
    pub fn or(self, k: &Key, t: &Target) -> Col {
        let c = self.with(k);
        let raw = match k {
            // A place on earth.
            Key::I(i) if matches!(t, Target::Geo(_)) => *i as u64,
            k if c.is_float() || matches!(c, Col::Empty) => k.number().unwrap_or(0.0).to_bits(),
            Key::I(i) => *i as u64,
            Key::U(u) => *u,
            Key::Bool(b) => u64::from(*b),
            k => k.number().unwrap_or(0.0) as i64 as u64,
        };
        Col::Or(Box::new(c), raw)
    }

    /// Whether a document can have several values.
    pub fn is_multi(&self) -> bool {
        let c = match self {
            Col::Empty | Col::Sorted(..) | Col::Pairs(..) => return false,
            Col::Calc(_) | Col::Words(_) => return true,
            Col::Or(c, _) | Col::Real(c) | Col::Whole(c, _) => return c.is_multi(),
            Col::I(c) => c.get_cardinality(),
            Col::U(c) | Col::S(c, _) | Col::Ips(c, ..) | Col::Versions(c, ..) => c.get_cardinality(),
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
            Col::Real(c) => {
                let mut real = |i, v| f(i, c.as_f64(v).to_bits());
                c.values(docs, distinct, &mut real as &mut dyn FnMut(usize, u64));
            }
            Col::Whole(c, of) => {
                let mut whole = |i, v| f(i, of(c, v) as u64);
                c.values(docs, distinct, &mut whole as &mut dyn FnMut(usize, u64));
            }
            Col::Pairs(from, to) => {
                let mut all: Vec<(usize, u64)> = Vec::new();
                let text = from.is_text();
                for c in [from, to] {
                    let mut add = |i, v| {
                        let v = if text { hash_bytes(c.string(v).as_bytes()) } else { v };
                        match all.binary_search_by_key(&i, |x| x.0) {
                            Ok(at) => all[at].1 = mix(all[at].1 ^ v),
                            Err(at) => all.insert(at, (i, mix(v))),
                        }
                    };
                    c.values(docs, false, &mut add as &mut dyn FnMut(usize, u64));
                }
                all.into_iter().for_each(|(i, v)| f(i, v));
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
            Col::Words(w) => {
                for (i, d) in docs.iter().enumerate() {
                    w.of(*d).iter().for_each(|n| f(i, (*n).into()));
                }
            }
            Col::I(c) => each(c, docs, distinct, |v| v as u64, &mut f),
            Col::U(c) => each(c, docs, distinct, |v| v, &mut f),
            Col::F(c) => each(c, docs, distinct, f64::to_bits, &mut f),
            Col::B(c) => each(c, docs, distinct, u64::from, &mut f),
            Col::S(c, _) => each(c, docs, distinct, |v| v, &mut f),
            Col::Ips(c, places, _) | Col::Versions(c, places, _) => {
                each(c, docs, distinct, |v| places[v as usize].into(), &mut f)
            }
        }
    }

    /// Whether the raw values are positions in a list of texts.
    pub fn is_text(&self) -> bool {
        match self {
            Col::S(..) | Col::Sorted(..) | Col::Ips(..) | Col::Versions(..) | Col::Words(_) => true,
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

    /// Whether whole numbers became decimal ones, to have room for one that is not.
    pub fn is_real(&self) -> bool {
        match self {
            Col::Real(_) => true,
            Col::Or(c, _) => c.is_real(),
            _ => false,
        }
    }

    /// Whether what looks like a negative number is a large one.
    pub fn is_unsigned(&self) -> bool {
        match self {
            Col::U(_) => true,
            Col::Or(c, _) => c.is_unsigned(),
            _ => false,
        }
    }

    pub fn is_int(&self) -> bool {
        match self {
            Col::I(_) | Col::Whole(..) => true,
            Col::Calc(c) => matches!(c.ty(), Type::Long | Type::Date | Type::Geo),
            Col::Or(c, _) => c.is_int(),
            _ => false,
        }
    }

    pub fn is_float(&self) -> bool {
        match self {
            Col::F(_) | Col::Real(_) => true,
            Col::Calc(c) => c.ty() == Type::Double,
            Col::Or(c, _) => c.is_float() || matches!(**c, Col::Empty),
            _ => false,
        }
    }

    pub fn as_f64(&self, raw: u64) -> f64 {
        match self {
            Col::Calc(_) | Col::Or(..) | Col::Real(_) if self.is_float() => f64::from_bits(raw),
            Col::Calc(_) => raw as i64 as f64,
            Col::Or(c, _) => c.as_f64(raw),
            Col::I(_) | Col::Whole(..) => raw as i64 as f64,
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
            Col::Ips(_, _, l) => s = l.get(ord as usize).map_or(s, |n| ip_text(*n)),
            Col::Versions(_, _, l) => s = l.get(ord as usize).map_or(s, |v| v.0.clone()),
            Col::Or(c, _) => return c.string(ord),
            Col::Sorted(_, l, _) => s = l.get(ord as usize).cloned().unwrap_or_default(),
            Col::Words(w) => s = w.list.get(ord as usize).cloned().unwrap_or_default(),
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
