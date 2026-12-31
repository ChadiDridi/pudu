//! `geo_shape`, and the other geo queries where they meet fields with shapes.

use serde_json::Value;
use tantivy::columnar::column_index::{MultiValueIndex, Set};
use tantivy::columnar::{Column, ColumnIndex};
use tantivy::{DocId, SegmentReader};

use super::*;
use crate::shape::{self, Asked, Drawn, Frame, Relation, Shape};

/// The columns that shapes are in.
pub struct Drawings {
    dots: Col,
    parts: Col,
    frame: Col,
}

impl Drawings {
    pub fn open(r: &SegmentReader, path: &str) -> tantivy::Result<Drawings> {
        let col = |p: String| Col::open(r, &Target::Long(p));
        Ok(Drawings {
            dots: col(path.into())?,
            parts: col(shape::parts(path))?,
            frame: col(shape::frame(path))?,
        })
    }

    fn all(c: &Col, d: DocId) -> Vec<i64> {
        let mut l = Vec::new();
        // Each of them, also if it is there twice.
        c.each_number(&[d], |_, v| l.push(c.as_i64(v)));
        l
    }

    /// The box around all shapes of a document. It is empty if there are none.
    pub fn frame(&self, d: DocId) -> Frame {
        Drawn::corners(&Self::all(&self.frame, d))
    }

    pub fn read(&self, d: DocId) -> Drawn {
        Drawn::load(&Self::all(&self.parts, d), &Self::all(&self.dots, d))
    }
}

/// The boxes around the shapes of documents, read for many of them at once if one is asked for after the other.
struct Boxes {
    col: Option<Column<i64>>,
    max: DocId,
    /// The document that the first of the known boxes is of.
    first: DocId,
    known: Vec<Frame>,
    raw: Vec<i64>,
}

impl Boxes {
    const BLOCK: u32 = 128;

    fn open(r: &SegmentReader, path: &str) -> tantivy::Result<Boxes> {
        let col = match Col::open(r, &Target::Long(shape::frame(path)))? {
            Col::I(c) => Some(c),
            _ => None,
        };
        Ok(Boxes { col, max: r.max_doc(), first: 0, known: vec![], raw: vec![] })
    }

    fn of(&mut self, d: DocId) -> Frame {
        let place = |b: &Boxes| d.checked_sub(b.first).map(|i| i as usize);
        if let Some(f) = place(self).and_then(|i| self.known.get(i)) {
            return *f;
        }
        let next = place(self) == Some(self.known.len());
        self.first = d;
        self.known.clear();
        let Some(c) = &self.col else { return Drawn::corners(&[]) };
        let n = if next { Self::BLOCK.min(self.max - d) } else { 1 };
        let rows = c.index.docid_range_to_rowids(d..d + n);
        self.raw.resize(rows.len(), 0);
        c.values.get_range(rows.start.into(), &mut self.raw);
        // Whoever has a shape has two numbers or more. So if nobody has none, and there are two for each, all have two.
        let all = match &c.index {
            ColumnIndex::Multivalued(MultiValueIndex::MultiValueIndexV2(i)) => {
                i.optional_index.rank(d + n) - i.optional_index.rank(d) == n
            }
            _ => false,
        };
        if all && rows.len() == 2 * n as usize {
            self.known.extend(self.raw.as_chunks::<2>().0.iter().map(|c| Drawn::corners(c)));
        } else {
            // Some have no shape, or several.
            let mut l = &self.raw[..];
            for d in d..d + n {
                let (own, rest) = l.split_at(c.index.docid_range_to_rowids(d..d + 1).len());
                self.known.push(Drawn::corners(own));
                l = rest;
            }
        }
        self.known[0]
    }
}

/// An area of the other geo queries as a shape.
pub fn area(s: &geo::Shape) -> Option<Shape> {
    let bounds = |lo: geo::Point, hi: geo::Point| Shape::Box([lo.1, hi.1, hi.0, lo.0]);
    let place = |p: &geo::Point| [p.1, p.0, f64::NAN];
    Some(match s {
        geo::Shape::Circle(p, r) => Shape::Circle(place(p), *r),
        geo::Shape::Box(lo, hi) => bounds(*lo, *hi),
        geo::Shape::Hash(len, cell) => {
            let (lo, hi) = geo::from_hash(&geo::hash_text(*cell, *len))?;
            bounds(lo, hi)
        }
        geo::Shape::Tile(zoom, (x, y)) => {
            let (lo, hi) = geo::tile_box(*x, *y, *zoom);
            bounds(lo, hi)
        }
        geo::Shape::Hexagon(_, cell) => {
            let mut l: Vec<shape::Place> = geo::hexagon_edge(*cell)?.iter().map(place).collect();
            l.push(l[0]);
            // The shorter way around the world.
            shape::settled(Shape::Area(vec![l])).ok()?
        }
        geo::Shape::Polygon(_) => return None,
    })
}

fn unsupported(f: &str) -> anyhow::Error {
    EsError::bad(
        "query_shard_exception",
        format!("Exception creating query on Field [{f}] found an unsupported shape Line"),
    )
    .into()
}

impl Ctx<'_> {
    pub(super) fn geo_shape(&self, b: &Value) -> Result<Q> {
        let name = "geo_shape";
        let (f, v) = self.geo_field(name, b, &["ignore_unmapped"])?;
        let bad = |m: &str| Err(EsError::bad("illegal_argument_exception", m.to_string()).into());
        let Some(o) = v.as_object() else {
            return perr("[geo_shape] query malformed, no start_object after query name");
        };
        for (k, v) in o {
            match k.as_str() {
                "shape" | "relation" | "strategy" => {}
                "indexed_shape" if v.is_object() => {}
                _ => return perr(format!("query does not support [{k}]")),
            }
        }
        let Some(s) = o.get("shape").filter(|s| !s.is_null()) else {
            return match o.get("indexed_shape").is_some_and(|i| i.get("id").is_some()) {
                true => bad("[geo_shape] with an [indexed_shape] cannot be asked here"),
                false => bad("either shape or indexedShapeId is required"),
            };
        };
        let how = match o.get("relation") {
            None => Relation::Intersects,
            Some(r) => match Relation::read(&text(r)) {
                Some(r) => r,
                None => return perr(format!("Unknown shape operation [{} ]", text(r))),
            },
        };
        let shape = shape::ASKED.read(s).and_then(|s| Asked::new(&s));
        let shape = shape.map_err(|m| EsError::bad("illegal_argument_exception", m))?;
        // Who says nothing about how much it counts gets 0, which is what Elasticsearch does.
        let score = if b.get("boost").is_some() { 1.0 } else { 0.0 };
        let t = self.resolve(f);
        match &t {
            Target::Shape(_) | Target::Geo(_) => {}
            Target::Runtime(b) if b.ty == Type::Geo => {}
            Target::Unmapped
                if !OWN.contains(&f) && !self.mapping.fields.contains_key(self.mapping.real(f)) =>
            {
                if is_true(b.get("ignore_unmapped")) {
                    return Ok(none());
                }
                let m = format!("failed to find type for field [{f}]");
                return Err(EsError::bad("query_shard_exception", m).into());
            }
            _ => {
                let ty = if OWN.contains(&f) { f } else { self.mapping.type_name(self.mapping.real(f)) };
                let m = format!("Field [{f}] is of unsupported type [{ty}] for [geo_shape] query");
                return Err(EsError::bad("query_shard_exception", m).into());
            }
        }
        if how == Relation::Within && shape.has_lines() {
            return Err(unsupported(f));
        }
        self.related(f, t, shape, how, score)
    }

    /// Documents whose shapes or points relate to others in some way.
    pub(super) fn related(&self, f: &str, t: Target, shape: Asked, how: Relation, score: f32) -> Result<Q> {
        self.searchable(f, &t)?;
        let shape = Arc::new(shape);
        Ok(self.scan("geo_shape", move |r| {
            let shape = shape.clone();
            if let Target::Shape(p) = &t {
                let (c, mut boxes) = (Drawings::open(r, p)?, Boxes::open(r, p)?);
                return Ok(Box::new(move |d| {
                    let yes = shape.early(how, &boxes.of(d)).unwrap_or_else(|| shape.answer(how, &c.read(d)));
                    yes.then_some(score)
                }));
            }
            let c = Col::open(r, &t)?;
            Ok(Box::new(move |d| {
                let mut l = Drawn::default();
                c.each(&[d], |_, v| l.points.push(shape::from_number(v as i64)));
                shape.answer(how, &l).then_some(score)
            }))
        }))
    }
}
