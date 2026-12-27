//! Points on a sphere: `geo_point` fields, the shapes to look for them in, and grids.
//!
//! A point is one 64-bit number, with 32 bits for each of latitude and longitude. That is what
//! Lucene does, so that results are the same down to the last centimetre.

use anyhow::Result;
use serde_json::{json, Value};

use crate::error::EsError;

/// Latitude and longitude in degrees.
pub type Point = (f64, f64);

const LAT_STEP: f64 = 180.0 / 4_294_967_296.0;
const LON_STEP: f64 = 360.0 / 4_294_967_296.0;

/// The earth as Elasticsearch sees it, in metres.
pub const RADIUS: f64 = 6_371_008.771_4;

/// Metres between two points given as latitude and longitude.
pub fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la, lb) = (a.0.to_radians(), b.0.to_radians());
    let (dy, dx) = ((lb - la) / 2.0, (b.1 - a.1).to_radians() / 2.0);
    let h = dy.sin().powi(2) + la.cos() * lb.cos() * dx.sin().powi(2);
    2.0 * RADIUS * h.sqrt().min(1.0).asin()
}

/// The column value of a point.
pub fn pack((lat, lon): Point) -> i64 {
    let a = (lat / LAT_STEP).floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let o = (lon / LON_STEP).floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    (i64::from(a) << 32) | i64::from(o as u32)
}

pub fn unpack(v: i64) -> Point {
    (f64::from((v >> 32) as i32) * LAT_STEP, f64::from(v as u32 as i32) * LON_STEP)
}

fn valid((lat, lon): Point) -> Option<Point> {
    // Longitudes beyond 180 go around the world.
    let lon = if (-180.0..=180.0).contains(&lon) { lon } else { (lon + 180.0).rem_euclid(360.0) - 180.0 };
    (lat.abs() <= 90.0 && lon.is_finite()).then_some((lat, lon))
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())
}

/// A point in any of the forms Elasticsearch takes.
pub fn point(v: &Value) -> Option<Point> {
    match v {
        Value::Object(o) if o.contains_key("coordinates") => {
            (o.get("type")?.as_str()?.eq_ignore_ascii_case("point")).then(|| point(&o["coordinates"]))?
        }
        Value::Object(o) => match o.get("geohash") {
            Some(h) => from_hash(h.as_str()?).map(|(lo, _)| lo),
            None => valid((num(o.get("lat")?)?, num(o.get("lon")?)?)),
        },
        Value::Array(a) if (2..=3).contains(&a.len()) => valid((a[1].as_f64()?, a[0].as_f64()?)),
        Value::String(s) => {
            let s = s.trim();
            if s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("point")) {
                let inner = s[5..].trim().strip_prefix('(')?.strip_suffix(')')?;
                let mut n = inner.split_whitespace().map(|x| x.parse::<f64>().ok());
                let lon = n.next()??;
                return valid((n.next()??, lon));
            }
            match s.split_once(',') {
                Some((a, b)) => {
                    let lon = b.split(',').next()?;
                    valid((a.trim().parse().ok()?, lon.trim().parse().ok()?))
                }
                None => from_hash(s).map(|(lo, _)| lo),
            }
        }
        _ => None,
    }
}

/// The point of a document, or why it is none. With `forgive`, one beyond a pole or the date line is
/// moved to where that is on the globe. With `exactly`, what is not known makes it none.
pub fn read(v: &Value, ignore_z: bool, exactly: bool, forgive: bool) -> Result<Point, String> {
    let z = |v: Option<f64>| match v {
        Some(z) if !ignore_z => Err(format!("found Z value [{z}] but [ignore_z_value] parameter is [false]")),
        _ => Ok(()),
    };
    let text = |s: &str| {
        let s = s.trim();
        let mut n = match s.get(..5) {
            Some(p) if p.eq_ignore_ascii_case("point") => {
                let inner = s[5..].trim().strip_prefix('(').and_then(|s| s.strip_suffix(')'));
                let l =
                    inner.map(|s| s.split_whitespace().map(|x| x.parse().ok()).collect::<Option<Vec<f64>>>());
                let mut l = l.flatten().ok_or("expected number in [POINT]")?;
                if l.len() > 1 {
                    l.swap(0, 1);
                }
                l
            }
            _ if s.contains(',') => {
                let l = s.split(',').map(|x| x.trim().parse().ok()).collect::<Option<Vec<f64>>>();
                l.ok_or("latitude and longitude must be numbers")?
            }
            _ if exactly && s.bytes().any(|b| b.is_ascii_uppercase()) => vec![],
            _ => match from_hash(s) {
                Some((lo, _)) => vec![lo.0, lo.1],
                None => vec![],
            },
        };
        match n.len() {
            2 => {}
            3 => z(n.pop())?,
            _ => return Err(format!("[{s}] is not a point")),
        }
        Ok((n[0], n[1]))
    };
    let list = |a: &[Value]| {
        let l = a.iter().map(Value::as_f64).collect::<Option<Vec<f64>>>();
        match l.as_deref() {
            Some([lon, lat]) => Ok((*lat, *lon)),
            Some([lon, lat, h]) => z(Some(*h)).map(|()| (*lat, *lon)),
            _ => Err("a list of longitude and latitude expected".to_string()),
        }
    };
    let (lat, lon) = match v {
        Value::String(s) => text(s)?,
        Value::Array(a) => list(a)?,
        Value::Object(o) if o.contains_key("coordinates") => {
            let ty = o.get("type").and_then(Value::as_str).ok_or("Required [type]")?;
            if !ty.eq_ignore_ascii_case("point") {
                return Err("[type] for geo_point can only be 'Point'".into());
            }
            list(o["coordinates"].as_array().map_or(&[][..], Vec::as_slice))?
        }
        Value::Object(o) if o.contains_key("geohash") && !exactly => {
            text(o["geohash"].as_str().unwrap_or_default())?
        }
        Value::Object(o) => {
            if let Some(k) = o.keys().find(|k| exactly && !matches!(k.as_str(), "lat" | "lon" | "z")) {
                return Err(format!(
                    "field [{k}] not supported - must be one of: lon, lat, z, type, coordinates"
                ));
            }
            z(o.get("z").and_then(num))?;
            let part = |k: &str| o.get(k).ok_or(format!("Required [{k}]"));
            let number = |k: &str| num(part(k)?).ok_or(format!("[{k}] must be a number"));
            (number("lat")?, number("lon")?)
        }
        _ => return Err("geo_point expected".into()),
    };
    if !lat.is_finite() || !lon.is_finite() {
        return Err(format!("invalid latitude or longitude [{lat}, {lon}]"));
    }
    if lat.abs() <= 90.0 && lon.abs() <= 180.0 {
        return Ok((lat, lon));
    }
    if !forgive {
        let (what, v) = if lat.abs() > 90.0 { ("latitude", lat) } else { ("longitude", lon) };
        return Err(format!("illegal {what} value [{v}]"));
    }
    // Over a pole it goes down on the other side.
    let up = (lat + 90.0).rem_euclid(360.0);
    let (lat, lon) = if up > 180.0 { (270.0 - up, lon + 180.0) } else { (up - 90.0, lon) };
    Ok((lat, if lon.abs() <= 180.0 { lon } else { (lon + 180.0).rem_euclid(360.0) - 180.0 }))
}

/// One or several points.
pub fn points(v: &Value) -> Option<Vec<Point>> {
    match v {
        Value::Array(a) if !a.first().is_some_and(Value::is_number) => a.iter().map(point).collect(),
        v => point(v).map(|p| vec![p]),
    }
}

const BASE32: &[u8; 32] = b"0123456789bcdefghjkmnpqrstuvwxyz";

/// The corners of a geohash cell.
pub fn from_hash(h: &str) -> Option<(Point, Point)> {
    let (mut lat, mut lon) = ((-90.0, 90.0), (-180.0, 180.0));
    let mut even = true;
    if h.is_empty() || h.len() > 12 {
        return None;
    }
    for c in h.bytes() {
        let v = BASE32.iter().position(|b| *b == c.to_ascii_lowercase())?;
        for bit in (0..5).rev() {
            let r: &mut (f64, f64) = if even { &mut lon } else { &mut lat };
            let mid = (r.0 + r.1) / 2.0;
            if v >> bit & 1 == 1 {
                r.0 = mid;
            } else {
                r.1 = mid;
            }
            even = !even;
        }
    }
    Some(((lat.0, lon.0), (lat.1, lon.1)))
}

/// The geohash cell of a point: its length and its bits.
pub fn hash_cell(v: i64, len: u32) -> u64 {
    // The first bits of both numbers, moved so that they start at 0, take turns.
    let (lat, lon) = (((v >> 32) as i32 as u32) ^ (1 << 31), (v as u32) ^ (1 << 31));
    let bits = len * 5;
    let mut out = 0u64;
    for i in 0..bits {
        let from = if i % 2 == 0 { lon } else { lat };
        out = out << 1 | u64::from(from >> (31 - i / 2) & 1);
    }
    out
}

pub fn hash_text(cell: u64, len: u32) -> String {
    (0..len).rev().map(|i| BASE32[(cell >> (i * 5) & 31) as usize] as char).collect()
}

/// The geohashes of the same length around one. There are none beyond the poles.
pub fn hashes_around(h: &str) -> Vec<String> {
    let Some((lo, hi)) = from_hash(h) else { return vec![] };
    let (up, right) = (hi.0 - lo.0, hi.1 - lo.1);
    let (lat, lon) = (lo.0 + up / 2.0, lo.1 + right / 2.0);
    let mut out = Vec::with_capacity(8);
    for (y, x) in
        [(-1.0, -1.0), (-1.0, 0.0), (-1.0, 1.0), (0.0, -1.0), (0.0, 1.0), (1.0, -1.0), (1.0, 0.0), (1.0, 1.0)]
    {
        let (lat, lon) = (lat + y * up, lon + x * right);
        if (-90.0..=90.0).contains(&lat) {
            let lon = if lon > 180.0 {
                lon - 360.0
            } else if lon < -180.0 {
                lon + 360.0
            } else {
                lon
            };
            out.push(hash_text(hash_cell(pack((lat, lon)), h.len() as u32), h.len() as u32));
        }
    }
    out
}

/// The corners of a map tile.
pub fn tile_box(x: u32, y: u32, zoom: u32) -> (Point, Point) {
    let n = f64::from(1u32 << zoom);
    let lon = |x: u32| f64::from(x) / n * 360.0 - 180.0;
    let lat = |y: u32| (std::f64::consts::PI * (1.0 - 2.0 * f64::from(y) / n)).sinh().atan().to_degrees();
    ((lat(y + 1), lon(x)), (lat(y), lon(x + 1)))
}

/// The map tile of a point: `x` and `y` at a zoom level.
pub fn tile((lat, lon): Point, zoom: u32) -> (u32, u32) {
    let n = f64::from(1u32 << zoom);
    let max = (1u32 << zoom) - 1;
    let x = ((lon + 180.0) / 360.0 * n).floor().clamp(0.0, f64::from(max)) as u32;
    let s = lat.clamp(-85.051_128_779_806_6, 85.051_128_779_806_6).to_radians().sin();
    let y = (0.5 - ((1.0 + s) / (1.0 - s)).ln() / (4.0 * std::f64::consts::PI)) * n;
    (x, y.floor().clamp(0.0, f64::from(max)) as u32)
}

/// The cell of the hexagonal grid H3 that a point is in.
pub fn hexagon((lat, lon): Point, precision: u32) -> u64 {
    let at = h3o::LatLng::new(lat, lon).ok();
    let size = h3o::Resolution::try_from(precision as u8).ok();
    at.zip(size).map_or(0, |(p, r)| p.to_cell(r).into())
}

pub fn hexagon_text(cell: u64) -> String {
    format!("{cell:x}")
}

/// A box around a cell. `None` for those that go around a pole or over the date line.
pub fn around_hexagon(cell: u64) -> Option<(Point, Point)> {
    let l = h3o::CellIndex::try_from(cell).ok()?.boundary();
    let of = |f: fn(&h3o::LatLng) -> f64| {
        let l = l.iter().map(f);
        l.fold((f64::INFINITY, f64::NEG_INFINITY), |(a, b), v| (a.min(v), b.max(v)))
    };
    let (lat, lon) = (of(|p| p.lat()), of(|p| p.lng()));
    (lon.1 - lon.0 < 180.0).then_some(((lat.0, lon.0), (lat.1, lon.1)))
}

/// The length of the geohashes whose cells are about as wide as so many metres.
pub fn levels(metres: f64) -> u32 {
    if metres <= 0.0 {
        return 12;
    }
    let around = 2.0 * std::f64::consts::PI * 6_378_137.0;
    let shape = std::f64::consts::PI * 6_356_752.314_245 / around;
    let width = (metres * metres / (1.0 + shape * shape)).sqrt();
    let part = (around / width).ceil().min(1e18) as u64;
    let bits = 64 - part.leading_zeros();
    let (full, left) = (bits / 5, bits % 5);
    2 * full + u32::from(left > 0) + u32::from(left > 3)
}

/// `1km`, `200m`, `3 mi`, or a number of metres.
pub fn length(v: &Value) -> Option<f64> {
    if let Some(n) = v.as_f64() {
        return Some(n);
    }
    let s = v.as_str()?.trim();
    let at = s.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(s.len());
    Some(s[..at].trim().parse::<f64>().ok()? * unit(&s[at..])?)
}

/// Metres in a unit.
pub fn unit(s: &str) -> Option<f64> {
    Some(match s.trim() {
        "" | "m" | "meters" => 1.0,
        "km" | "kilometers" => 1000.0,
        "cm" | "centimeters" => 0.01,
        "mm" | "millimeters" => 0.001,
        "mi" | "miles" => 1609.344,
        "yd" | "yards" => 0.9144,
        "ft" | "feet" => 0.3048,
        "in" | "inch" => 0.0254,
        "nmi" | "NM" | "nauticalmiles" => 1852.0,
        _ => return None,
    })
}

/// An area to look for points in.
#[derive(Clone, Debug, PartialEq)]
pub enum Shape {
    Circle(Point, f64),
    /// Two opposite corners: the lower left and the upper right one.
    Box(Point, Point),
    /// A cell of a grid: its length or precision, and its bits.
    Hash(u32, u64),
    Tile(u32, (u32, u32)),
    Hexagon(u32, u64),
    /// Each polygon is its outline and its holes.
    Polygons(Vec<Vec<Vec<Point>>>),
    Any(Vec<Shape>),
}

fn bad<T>(m: impl Into<String>) -> Result<T> {
    Err(EsError::parsing(m).into())
}

impl Shape {
    pub fn contains(&self, p: Point) -> bool {
        match self {
            Shape::Circle(c, r) => distance(*c, p) <= *r,
            Shape::Box(lo, hi) => {
                let lat = p.0 >= lo.0 && p.0 <= hi.0;
                // From 170 to -170 is across the date line.
                let lon = if lo.1 <= hi.1 { p.1 >= lo.1 && p.1 <= hi.1 } else { p.1 >= lo.1 || p.1 <= hi.1 };
                lat && lon
            }
            Shape::Polygons(l) => l.iter().any(|rings| {
                rings.first().is_some_and(|r| inside(r, p)) && !rings[1..].iter().any(|h| inside(h, p))
            }),
            Shape::Hash(len, cell) => hash_cell(pack(p), *len) == *cell,
            Shape::Tile(zoom, at) => tile(p, *zoom) == *at,
            Shape::Hexagon(size, cell) => hexagon(p, *size) == *cell,
            Shape::Any(l) => l.iter().any(|s| s.contains(p)),
        }
    }

    /// Whether a box and this one have more than an edge in common.
    pub fn overlaps(&self, (lo, hi): (Point, Point)) -> bool {
        let Shape::Box(a, b) = self else { return true };
        let lon = if a.1 <= b.1 { a.1 < hi.1 && b.1 > lo.1 } else { a.1 < hi.1 || b.1 > lo.1 };
        b.0 > lo.0 && a.0 < hi.0 && lon
    }

    /// The body of a `geo_bounding_box` query for one field.
    pub fn bounds(b: &Value) -> Result<Shape> {
        if let Some(w) = b.get("wkt").and_then(Value::as_str) {
            return Shape::wkt(w);
        }
        let corner = |k: &'static str| b.get(k).map(|v| point(v).ok_or(k)).transpose();
        let side = |k: &str| b.get(k).and_then(num);
        let c = (|| {
            Ok::<_, &str>((
                corner("top_left")?,
                corner("bottom_right")?,
                corner("top_right")?,
                corner("bottom_left")?,
            ))
        })();
        let c = match c {
            Ok(c) => c,
            Err(k) => return bad(format!("failed to parse [{k}] of a bounding box")),
        };
        let (top, left, bottom, right) = match c {
            (Some(a), Some(b), ..) => (a.0, a.1, b.0, b.1),
            (_, _, Some(a), Some(b)) => (a.0, b.1, b.0, a.1),
            _ => match (side("top"), side("left"), side("bottom"), side("right")) {
                (Some(t), Some(l), Some(b), Some(r)) => (t, l, b, r),
                _ => return bad("failed to parse bounding box: needs two opposite corners"),
            },
        };
        if top < bottom {
            return bad(format!("top is below bottom corner: {top} vs. {bottom}"));
        }
        // Points are rounded down when they are stored, and the box has to be as well.
        let (lo, hi) = (unpack(pack((bottom, left))), unpack(pack((top, right))));
        Ok(Shape::Box(lo, hi))
    }

    /// One cell of a grid, by the key that it has as a bucket.
    pub fn cell(grid: &str, key: &str) -> Result<Shape> {
        let no = |m: String| Err(EsError::new(400, "illegal_argument_exception", m).into());
        match grid {
            "geohash" if key.is_empty() => no("empty geohash".into()),
            "geohash" => match key.bytes().map(|b| BASE32.iter().position(|x| *x == b)).collect::<Option<Vec<_>>>() {
                Some(l) if l.len() <= 12 => {
                    Ok(Shape::Hash(l.len() as u32, l.iter().fold(0, |c, v| c << 5 | *v as u64)))
                }
                Some(_) => no(format!("geohash [{key}] is longer than 12 characters")),
                None => no(format!("unsupported symbol in geohash [{key}]")),
            },
            "geotile" => match key.split('/').map(|s| s.parse().ok()).collect::<Option<Vec<u32>>>().as_deref() {
                Some([zoom, ..]) if *zoom > 29 => {
                    no(format!("Invalid geotile_grid precision of {zoom}. Must be between 0 and 29."))
                }
                Some([zoom, x, y]) if x.max(y) >> zoom == 0 => Ok(Shape::Tile(*zoom, (*x, *y))),
                Some([_, _, _]) => no(format!("Zoom/X/Y combination is not valid: {key}")),
                _ => no(format!(
                    "Invalid geotile_grid hash string of {key}. Must be three integers in a form \"zoom/x/y\"."
                )),
            },
            "geohex" => match u64::from_str_radix(key, 16).ok().and_then(|c| h3o::CellIndex::try_from(c).ok()) {
                Some(c) => Ok(Shape::Hexagon(u32::from(u8::from(c.resolution())), c.into())),
                None => no(format!("Invalid h3 address [{key}]")),
            },
            _ => Err(EsError::parsing(format!("failed to parse [geo_grid] query. Invalid grid name [{grid}]")).into()),
        }
    }

    pub fn polygon(v: &Value) -> Result<Shape> {
        let l: Option<Vec<Point>> = v.as_array().and_then(|a| a.iter().map(point).collect());
        match l {
            Some(l) if l.len() >= 3 => Ok(Shape::Polygons(vec![vec![l]])),
            _ => bad("a polygon needs at least three points"),
        }
    }

    /// A shape in GeoJSON or WKT.
    pub fn parse(v: &Value) -> Result<Shape> {
        if let Some(s) = v.as_str() {
            return Shape::wkt(s);
        }
        let ty = v["type"].as_str().unwrap_or("").to_ascii_lowercase();
        let c = &v["coordinates"];
        let rings = |v: &Value| -> Option<Vec<Vec<Point>>> {
            v.as_array()?.iter().map(|r| r.as_array()?.iter().map(point).collect()).collect()
        };
        let shape = match ty.as_str() {
            "envelope" => c.as_array().and_then(|a| {
                let (tl, br) = (point(a.first()?)?, point(a.get(1)?)?);
                Some(Shape::Box(unpack(pack((br.0, tl.1))), unpack(pack((tl.0, br.1)))))
            }),
            "polygon" => rings(c).map(|r| Shape::Polygons(vec![r])),
            "multipolygon" => {
                c.as_array().and_then(|a| a.iter().map(rings).collect::<Option<_>>()).map(Shape::Polygons)
            }
            "circle" => point(c).zip(length(&v["radius"])).map(|(p, r)| Shape::Circle(p, r)),
            "geometrycollection" => {
                let l = v["geometries"].as_array().cloned().unwrap_or_default();
                return Ok(Shape::Any(l.iter().map(Shape::parse).collect::<Result<_>>()?));
            }
            t => return bad(format!("shape type [{t}] is not supported")),
        };
        shape.map_or_else(|| bad(format!("malformed coordinates of a [{ty}]")), Ok)
    }

    fn wkt(s: &str) -> Result<Shape> {
        let at = s.find('(').unwrap_or(s.len());
        let (name, body) = (s[..at].trim().to_ascii_uppercase(), &s[at..]);
        if name == "BBOX" || name == "ENVELOPE" {
            let n: Vec<f64> =
                body.trim_matches(['(', ')', ' ']).split(',').filter_map(|x| x.trim().parse().ok()).collect();
            // minLon, maxLon, maxLat, minLat
            if let [l, r, t, b] = n[..] {
                return Ok(Shape::Box(unpack(pack((b, l))), unpack(pack((t, r)))));
            }
        } else if name == "POLYGON" || name == "MULTIPOLYGON" {
            // `((1 2, 3 4))` becomes the coordinates of GeoJSON.
            let mut j = String::new();
            for (i, part) in body.split(',').enumerate() {
                let open = part.chars().filter(|c| *c == '(').count();
                let close = part.chars().filter(|c| *c == ')').count();
                let n: Vec<&str> =
                    part.trim_matches(|c: char| "() \n\t".contains(c)).split_whitespace().collect();
                if i > 0 {
                    j.push(',');
                }
                j.push_str(&format!("{}[{}]{}", "[".repeat(open), n.join(","), "]".repeat(close)));
            }
            if let Ok(c) = serde_json::from_str::<Value>(&j) {
                return Shape::parse(&json!({"type": name, "coordinates": c}));
            }
        }
        bad(format!("unknown or malformed shape [{}]", s.chars().take(60).collect::<String>()))
    }
}

/// Whether a point is inside a ring, or on it.
fn inside(ring: &[Point], (lat, lon): Point) -> bool {
    let mut odd = false;
    let mut b = match ring.last() {
        Some(p) => *p,
        None => return false,
    };
    for &a in ring {
        if (a.0 > lat) != (b.0 > lat) {
            let x = (b.1 - a.1) * (lat - a.0) / (b.0 - a.0) + a.1;
            if (x - lon).abs() < 1e-9 {
                return true;
            }
            odd ^= lon < x;
        } else if a.0 == lat && b.0 == lat && lon >= a.1.min(b.1) && lon <= a.1.max(b.1) {
            return true;
        }
        b = a;
    }
    odd
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms_of_points() {
        for v in [
            json!({"lat": 41.12, "lon": -71.34}),
            json!("41.12,-71.34"),
            json!([-71.34, 41.12]),
            json!("POINT (-71.34 41.12)"),
            json!({"type": "Point", "coordinates": [-71.34, 41.12]}),
            json!("drm3btev3e86"),
        ] {
            let (a, o) = point(&v).unwrap_or_else(|| panic!("{v}"));
            assert!((a - 41.12).abs() < 1e-5 && (o + 71.34).abs() < 1e-5, "{v}: {a} {o}");
            let (a, o) = unpack(pack((a, o)));
            assert!((a - 41.12).abs() < 1e-5 && (o + 71.34).abs() < 1e-5);
        }
        assert_eq!(points(&json!([[1, 2], [3, 4]])).unwrap().len(), 2);
        assert_eq!(points(&json!([1, 2])).unwrap(), [(2.0, 1.0)]);
        assert!(point(&json!({"lat": 91, "lon": 0})).is_none() && point(&json!("x y")).is_none());
    }

    #[test]
    fn cells() {
        let p = pack((41.12, -71.34));
        assert_eq!(hash_text(hash_cell(p, 12), 12), "drm3btev3e86");
        assert_eq!(hash_text(hash_cell(p, 3), 3), "drm");
        assert_eq!(tile((52.374081, 4.912350), 8), (131, 84));
        assert_eq!(length(&json!("1.5km")), Some(1500.0));
        assert_eq!(length(&json!("3 parsecs")), None);
    }

    #[test]
    fn shapes() {
        let ring = json!([[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]);
        let hole = json!([[4, 4], [6, 4], [6, 6], [4, 6], [4, 4]]);
        let p = Shape::parse(&json!({"type": "Polygon", "coordinates": [ring, hole]})).unwrap();
        assert!(p.contains((1.0, 2.0)) && !p.contains((5.0, 5.0)) && !p.contains((11.0, 5.0)));
        let w = json!("POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), (4 4, 6 4, 6 6, 4 6, 4 4))");
        assert_eq!(Shape::parse(&w).unwrap(), p);
        let b = Shape::bounds(&json!({"top_left": "10,170", "bottom_right": "-10,-170"})).unwrap();
        assert!(b.contains((0.0, 175.0)) && b.contains((0.0, -175.0)) && !b.contains((0.0, 0.0)));
        assert!(Shape::bounds(&json!({"top_left": "-10,0", "bottom_right": "10,1"})).is_err());
        let c = Shape::Circle((0.0, 0.0), 111_000.0);
        assert!(c.contains((0.0, 0.9)) && !c.contains((0.0, 1.1)));
    }
}
