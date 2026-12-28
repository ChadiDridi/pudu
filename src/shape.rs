//! Shapes on the map: values of `geo_shape` fields, and what `geo_shape` queries ask with.
//!
//! A shape is read from GeoJSON or WKT, put between -180 and 180 degrees, and cut in pieces where it crosses the date
//! line. Then [`Drawn`] is what is stored, and [`Asked`] is what documents are compared with.
//!
//! When a polygon crosses the date line follows Elasticsearch 7.10 (`ShapeBuilder` and `PolygonBuilder`, Apache License
//! 2.0). How shapes relate to each other follows Apache Lucene 9.12 (`Component2D` and the classes behind it), but
//! without cutting them into triangles.

use serde_json::{json, Value};

use crate::asked::java_text;
use crate::geo;

mod cells;
mod cut;
mod plane;
mod relate;
mod wkt;

pub use cells::{cell, Grid, Middle, MOST};
pub use plane::{from as from_number, Drawn, Frame};
pub use relate::{Asked, Relation};

/// Longitude, latitude, and a height that is kept but means nothing. It is NaN if there is none.
pub type Place = [f64; 3];

/// How many shapes may be in each other.
const DEEP: usize = 50;

#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Point(Place),
    Points(Vec<Place>),
    Line(Vec<Place>),
    Lines(Vec<Vec<Place>>),
    /// The outline and the holes.
    Area(Vec<Vec<Place>>),
    Areas(Vec<Vec<Vec<Place>>>),
    /// The left, right, top and bottom one. Left is more than right across the date line.
    Box([f64; 4]),
    /// Its middle and the metres to its edge.
    Circle(Place, f64),
    Many(Vec<Shape>),
    /// `POINT EMPTY`, by the name of the type.
    Nothing(Kind),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Point,
    MultiPoint,
    LineString,
    MultiLineString,
    Polygon,
    MultiPolygon,
    Collection,
    Envelope,
    Circle,
}

impl Kind {
    fn read(name: &str) -> Option<Kind> {
        Some(match name.to_ascii_lowercase().as_str() {
            "point" => Kind::Point,
            "multipoint" => Kind::MultiPoint,
            "linestring" => Kind::LineString,
            "multilinestring" => Kind::MultiLineString,
            "polygon" => Kind::Polygon,
            "multipolygon" => Kind::MultiPolygon,
            "geometrycollection" => Kind::Collection,
            "envelope" => Kind::Envelope,
            "circle" => Kind::Circle,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Point => "Point",
            Kind::MultiPoint => "MultiPoint",
            Kind::LineString => "LineString",
            Kind::MultiLineString => "MultiLineString",
            Kind::Polygon => "Polygon",
            Kind::MultiPolygon => "MultiPolygon",
            Kind::Collection => "GeometryCollection",
            Kind::Envelope => "Envelope",
            Kind::Circle => "Circle",
        }
    }
}

/// The column that says which points belong together.
pub fn parts(path: &str) -> String {
    format!("{path}#parts")
}

/// The column with the corners of a box around all of them.
pub fn frame(path: &str) -> String {
    format!("{path}#frame")
}

/// How shapes are read.
#[derive(Clone, Copy, Debug)]
pub struct Reader {
    /// Rings that are not closed are.
    pub coerce: bool,
    /// Heights are passed over, and not a mistake.
    pub ignore_z: bool,
    /// Outlines go clockwise, unless a shape says something else.
    pub left: bool,
}

/// Puts a shape between -180 and 180 degrees.
pub fn settled(s: Shape) -> Result<Shape, String> {
    cut::settle(s, false)
}

/// Nothing is wrong with a shape in a query that can still be understood.
pub const ASKED: Reader = Reader { coerce: true, ignore_z: true, left: false };

type Read<T> = Result<T, String>;

/// A value of a document in any of the ways to write a place: as points are written, as shapes are, or a list of them.
pub fn given(v: &Value) -> Read<Shape> {
    let point = |(lat, lon): geo::Point| settled(Shape::Point([lon, lat, f64::NAN]));
    match v {
        Value::Array(a) => {
            if let [Some(lon), Some(lat)] = a.iter().map(Value::as_f64).collect::<Vec<_>>()[..] {
                return point((lat, lon));
            }
            if a.is_empty() {
                return Err("the list of shapes cannot be null or empty".into());
            }
            Ok(Shape::Many(a.iter().map(given).collect::<Read<_>>()?))
        }
        Value::Object(o) if o.len() == 2 && o.contains_key("lat") && o.contains_key("lon") => {
            point(geo::read(v, true, false, true)?)
        }
        Value::String(s) if !s.contains('(') => {
            if s.contains(',') {
                return point(geo::read(v, true, false, true)?);
            }
            // The middle of a geohash.
            let odd = || match s.chars().find(|c| geo::from_hash(&c.to_string()).is_none()) {
                Some(c) => format!("unsupported symbol [{c}] in geohash [{s}]"),
                None => format!("[{s}] is not a geohash"),
            };
            let (lo, hi) = geo::from_hash(s).ok_or_else(odd)?;
            point(((lo.0 + hi.0) / 2.0, (lo.1 + hi.1) / 2.0))
        }
        v => ASKED.read(v),
    }
}

impl Reader {
    /// Reads one shape and puts it on the map.
    pub fn read(&self, v: &Value) -> Read<Shape> {
        let s = match v {
            Value::String(s) => wkt::read(s, self)?,
            Value::Object(_) => self.object(v, 0)?,
            _ => return Err("shape must be an object consisting of type and coordinates".into()),
        };
        cut::settle(s, self.left)
    }

    fn object(&self, v: &Value, depth: usize) -> Read<Shape> {
        if depth > DEEP {
            return Err("too many collections of shapes in each other".into());
        }
        let Some(name) = v.get("type").filter(|t| !t.is_null()) else { return Err("Required [type]".into()) };
        let Some(name) = name.as_str() else {
            return Err("[geojson] type doesn't support values of this type".into());
        };
        let Some(kind) = Kind::read(name) else {
            let name = name.to_uppercase();
            return Err(format!("No enum constant org.elasticsearch.geometry.ShapeType.{name}"));
        };
        if kind == Kind::Collection {
            let Some(Value::Array(l)) = v.get("geometries") else {
                return Err("geometries not included".into());
            };
            if l.is_empty() {
                return Err("the list of shapes cannot be null or empty".into());
            }
            return Ok(Shape::Many(l.iter().map(|s| self.object(s, depth + 1)).collect::<Read<_>>()?));
        }
        let c = match v.get("coordinates") {
            None | Some(Value::Null) => return Err("coordinates not included".into()),
            Some(c) => c,
        };
        if !c.is_array() {
            return Err("[geojson] coordinates doesn't support values of this type".into());
        }
        // An outline is turned if it is said to go the other way.
        let turn = match v.get("orientation").filter(|o| !o.is_null()) {
            Some(o) => clockwise(o)?,
            None => self.left,
        };
        let area = |c: &Value| -> Read<Vec<Vec<Place>>> {
            let mut rings =
                self.list(c)?.iter().map(|r| self.ring(self.places(r)?)).collect::<Read<Vec<_>>>()?;
            if turn {
                rings.iter_mut().for_each(|r| r.reverse());
            }
            Ok(rings)
        };
        Ok(match kind {
            Kind::Point => Shape::Point(self.place(c)?),
            Kind::MultiPoint => Shape::Points(self.places(c)?),
            Kind::LineString => Shape::Line(line(self.places(c)?)?),
            Kind::MultiLineString => {
                Shape::Lines(self.list(c)?.iter().map(|l| line(self.places(l)?)).collect::<Read<_>>()?)
            }
            Kind::Polygon => Shape::Area(area(c)?),
            Kind::MultiPolygon => Shape::Areas(self.list(c)?.iter().map(area).collect::<Read<_>>()?),
            Kind::Envelope => match self.places(c)?[..] {
                [a, b] => bounds(a[0], b[0], a[1], b[1])?,
                ref l => {
                    let n = l.len();
                    return Err(format!("invalid number of points [{n}] provided for geo_shape [envelope] when expecting an array of 2 coordinates"));
                }
            },
            Kind::Circle => {
                let at = self.place(c)?;
                match v.get("radius") {
                    None | Some(Value::Null) => return Err("radius is required for a circle".into()),
                    Some(r) => match geo::length(r) {
                        Some(m) if m >= 0.0 => Shape::Circle(at, m),
                        _ => return Err(format!("failed to parse the radius [{r}] of a circle")),
                    },
                }
            }
            Kind::Collection => unreachable!(),
        })
    }

    fn list<'v>(&self, v: &'v Value) -> Read<&'v [Value]> {
        match v.as_array() {
            Some(l) if !l.is_empty() && l.iter().all(Value::is_array) => Ok(l),
            Some(l) if l.iter().any(Value::is_null) => Err("coordinates cannot contain NULL values)".into()),
            Some(l) if l.is_empty() => Err("the list of shapes cannot be null or empty".into()),
            _ => Err("expected a list of coordinates".into()),
        }
    }

    fn places(&self, v: &Value) -> Read<Vec<Place>> {
        self.list(v)?.iter().map(|p| self.place(p)).collect()
    }

    fn place(&self, v: &Value) -> Read<Place> {
        let l = v.as_array().map_or(&[][..], |l| l);
        if l.iter().any(Value::is_null) {
            return Err("coordinates cannot contain NULL values)".into());
        }
        if l.len() > 3 {
            return Err("geo coordinates greater than 3 dimensions are not supported".into());
        }
        if l.iter().any(Value::is_array) {
            return Err("expected a single points but got a list".into());
        }
        if l.iter().any(|n| !n.is_number()) {
            return Err("geo coordinates must be numbers".into());
        }
        let n: Vec<f64> = l.iter().filter_map(Value::as_f64).collect();
        self.point(&n)
    }

    /// Two or three numbers as a place.
    fn point(&self, n: &[f64]) -> Read<Place> {
        if n.iter().any(|n| !n.is_finite()) {
            return Err("coordinates have to be finite numbers".into());
        }
        match n {
            [x, y] => Ok([*x, *y, f64::NAN]),
            [_, _, z] if !self.ignore_z => {
                let z = java_text(*z);
                Err(format!("found Z value [{z}] but [ignore_z_value] parameter is [false]"))
            }
            [x, y, z] => Ok([*x, *y, *z]),
            [] => Err("expected a single points but got a list".into()),
            _ => Err("at least two dimensions are needed for a point".into()),
        }
    }

    /// A ring has to end where it began.
    fn ring(&self, mut r: Vec<Place>) -> Read<Vec<Place>> {
        let same = |a: &Place, b: &Place| a[0] == b[0] && a[1] == b[1];
        if self.coerce && r.len() > 2 && !same(&r[0], &r[r.len() - 1]) {
            r.push(r[0]);
        }
        if r.len() < 4 {
            return Err("at least 4 polygon points required".into());
        }
        let (a, n) = (r[0], r.len() - 1);
        if !same(&a, &r[n]) {
            let [ax, ay, bx, by] = [a[0], r[n][0], a[1], r[n][1]].map(java_text);
            return Err(format!("first and last points of the linear ring must be the same (it must close itself): x[0]={ax} x[{n}]={ay} y[0]={bx} y[{n}]={by}"));
        }
        Ok(r)
    }
}

fn line(l: Vec<Place>) -> Read<Vec<Place>> {
    match l.len() {
        0 | 1 => Err("at least two points in the line is required".into()),
        _ => Ok(l),
    }
}

fn bounds(left: f64, right: f64, top: f64, bottom: f64) -> Read<Shape> {
    for x in [left, right] {
        if !(-180.0..=180.0).contains(&x) {
            let x = java_text(x);
            return Err(format!("invalid longitude {x}; must be between -180.0 and 180.0"));
        }
    }
    for y in [bottom, top] {
        if !(-90.0..=90.0).contains(&y) {
            let y = java_text(y);
            return Err(format!("invalid latitude {y}; must be between -90.0 and 90.0"));
        }
    }
    if top < bottom {
        return Err("max y cannot be less than min y".into());
    }
    Ok(Shape::Box([left, right, top, bottom]))
}

/// Whether outlines go clockwise, by any of the names for that.
pub fn clockwise(v: &Value) -> Read<bool> {
    match v.as_str().unwrap_or_default().to_ascii_lowercase().as_str() {
        "right" | "counterclockwise" | "ccw" => Ok(false),
        "left" | "clockwise" | "cw" => Ok(true),
        _ => Err(format!("Unknown orientation [{}]", v.as_str().unwrap_or(&v.to_string()))),
    }
}

impl Shape {
    /// The name of its type.
    pub fn kind(&self) -> &'static str {
        let kind = match self {
            Shape::Point(_) => Kind::Point,
            Shape::Points(_) => Kind::MultiPoint,
            Shape::Line(_) => Kind::LineString,
            Shape::Lines(_) => Kind::MultiLineString,
            Shape::Area(_) => Kind::Polygon,
            Shape::Areas(_) => Kind::MultiPolygon,
            Shape::Box(_) => Kind::Envelope,
            Shape::Circle(..) => Kind::Circle,
            Shape::Many(_) => Kind::Collection,
            Shape::Nothing(k) => *k,
        };
        kind.name()
    }

    /// The shape as GeoJSON, with a point in every number.
    pub fn json(&self) -> Value {
        let at = |p: &Place| match p[2].is_nan() {
            true => json!([p[0], p[1]]),
            false => json!([p[0], p[1], p[2]]),
        };
        let line = |l: &Vec<Place>| Value::Array(l.iter().map(at).collect());
        let area = |l: &Vec<Vec<Place>>| Value::Array(l.iter().map(line).collect());
        let (kind, c) = match self {
            Shape::Point(p) => (Kind::Point, at(p)),
            Shape::Points(l) => (Kind::MultiPoint, line(l)),
            Shape::Line(l) => (Kind::LineString, line(l)),
            Shape::Lines(l) => (Kind::MultiLineString, area(l)),
            Shape::Area(l) => (Kind::Polygon, area(l)),
            Shape::Areas(l) => (Kind::MultiPolygon, Value::Array(l.iter().map(area).collect())),
            Shape::Box([l, r, t, b]) => (Kind::Envelope, json!([[l, t], [r, b]])),
            Shape::Circle(p, r) => {
                return json!({"type": "Circle", "coordinates": at(p), "radius": format!("{}m", java_text(*r))})
            }
            Shape::Many(l) => {
                let l: Vec<Value> = l.iter().map(Shape::json).collect();
                return json!({"type": "GeometryCollection", "geometries": l});
            }
            Shape::Nothing(k) => (*k, json!([])),
        };
        json!({"type": kind.name(), "coordinates": c})
    }

    /// The shape as WKT.
    pub fn wkt(&self) -> String {
        wkt::write(self)
    }

    /// What is stored of it. With `check`, areas that cross themselves are errors.
    pub fn draw(&self, to: &mut Drawn, check: bool) -> Read<()> {
        match self {
            Shape::Point(p) => to.point(p),
            Shape::Points(l) => l.iter().for_each(|p| to.point(p)),
            Shape::Line(l) => to.line(l),
            Shape::Lines(l) => l.iter().for_each(|l| to.line(l)),
            Shape::Area(a) => to.area(a, check)?,
            Shape::Areas(l) => l.iter().try_for_each(|a| to.area(a, check))?,
            Shape::Box([l, r, t, b]) if l > r => {
                to.block(*l, 180.0, *t, *b);
                to.block(-180.0, *r, *t, *b);
            }
            Shape::Box([l, r, t, b]) => to.block(*l, *r, *t, *b),
            Shape::Circle(..) => return Err("CIRCLE geometry is not supported".into()),
            Shape::Many(l) => l.iter().try_for_each(|s| s.draw(to, check))?,
            Shape::Nothing(_) => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
