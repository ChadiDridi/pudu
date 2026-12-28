//! Processors about shapes on the map, after what Elasticsearch 8.17 does.

use h3o::{CellIndex, Resolution};
use serde_json::{json, Value};

use super::doc::Field;
use super::fail::Fail;
use super::opts::Opts;
use super::run::{Does, Flow};
use crate::error::EsError;
use crate::geo;
use crate::mustache::java;
use crate::shape::{self, Place, Shape};

type Made = Result<Does, Fail>;

/// A shape in one of the two ways to write it.
fn written(s: &Shape, text: bool) -> Value {
    match text {
        true => s.wkt().into(),
        false => s.json(),
    }
}

/// Makes polygons of circles.
pub fn circle(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let target = o.text("target_field")?.map(|t| Field::fixed(&t));
    let ignore = o.on("ignore_missing", false)?;
    let flat = match o.need("shape_type")?.to_lowercase().as_str() {
        "shape" => true,
        "geo_shape" => false,
        s => {
            let m = format!("illegal [shape_type] value [{s}]. valid values are [SHAPE, GEO_SHAPE]");
            return Err(o.wrong("shape_type", m));
        }
    };
    let error = java(&o.needed("error_distance")?);
    let Ok(error) = error.parse::<f64>() else {
        let m = format!("property cannot be converted to a double [{error}]");
        return Err(o.wrong("error_distance", m));
    };
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let v = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot process it.", p.text))),
            v @ (Value::String(_) | Value::Object(_)) => {
                let s = polygon(v, error.abs(), flat);
                let s = s.map_err(|m| {
                    Fail::arg("invalid circle definition").by("illegal_argument_exception", m)
                })?;
                written(&s, v.is_string())
            }
            _ => {
                let m = format!("field [{}] must be a WKT Circle or a GeoJSON Circle value", p.text);
                return Err(Fail::arg(m));
            }
        };
        let to = target.as_ref().unwrap_or(&field).at(d)?;
        d.set(&to, v)?;
        Ok(Flow::Go)
    }))
}

/// A polygon whose corners are on a circle, and whose sides are not farther from it than `error`.
fn polygon(v: &Value, error: f64, flat: bool) -> Result<Shape, String> {
    let s = shape::ASKED.read(v)?;
    let Shape::Circle([lon, lat, _], radius) = s else {
        return Err(format!("found [{}] instead of circle", s.kind().to_uppercase()));
    };
    if !flat {
        if !(-90.0..=90.0).contains(&lat) {
            return Err(format!("invalid latitude {}; must be between -90.0 and 90.0", lat));
        }
        for (pole, name) in [(90.0, "north"), (-90.0, "south")] {
            if geo::distance((lat, lon), (pole, lon)) < radius {
                return Err(format!(
                    "circle [{}] contains the {name} pole. It cannot be translated to a polygon",
                    s.wkt()
                ));
            }
        }
    }
    let sides = (std::f64::consts::TAU / (1.0 - error / radius).acos()).ceil();
    let sides = if sides.is_nan() { 4.0 } else { sides.clamp(4.0, 1000.0) };
    let mut ring: Vec<Place> = Vec::with_capacity(sides as usize + 1);
    for i in 0..sides as usize {
        let (y, x) = (i as f64 * 360.0 / sides).to_radians().sin_cos();
        let far = if flat { radius } else { reach((lat, lon), (y, x), radius) };
        ring.push([lon + x * far, lat + y * far, f64::NAN]);
    }
    ring.push(ring[0]);
    Ok(Shape::Area(vec![ring]))
}

/// How many degrees one has to go in a direction until one is so many metres away. There is no pole on the way.
fn reach(from: geo::Point, (y, x): (f64, f64), metres: f64) -> f64 {
    let to_pole = if y > 0.0 { 90.0 - from.0 } else { 90.0 + from.0 };
    let (mut low, mut high) = (0.0, (to_pole / y.abs()).min(180.0 / x.abs()));
    for _ in 0..50 {
        let mid = (low + high) / 2.0;
        match geo::distance(from, (from.0 + y * mid, from.1 + x * mid)) < metres {
            true => low = mid,
            false => high = mid,
        }
    }
    (low + high) / 2.0
}

/// Makes shapes of the cells of maps.
pub fn grid(o: &mut Opts) -> Made {
    let field = o.field("field")?;
    let mut other = |k: &str| Ok::<_, Fail>(o.text(k)?.map(|t| Field::fixed(&t)));
    let target = other("target_field")?;
    let parent = other("parent_field")?;
    let children = other("children_field")?;
    let around = other("non_children_field")?;
    let precision = other("precision_field")?;
    let ignore = o.on("ignore_missing", false)?;
    let kind = o.need("tile_type")?.to_lowercase();
    if !["geohash", "geotile", "geohex"].contains(&kind.as_str()) {
        let m = format!("illegal value [{kind}], valid values are [GEOHASH, GEOTILE, GEOHEX]");
        return Err(o.wrong("tile_type", m));
    }
    let text = match o.text("target_format")?.map(|s| s.to_lowercase()).as_deref() {
        None | Some("geojson") => false,
        Some("wkt") => true,
        Some(s) => {
            let m = format!("illegal value [{s}], valid values are [WKT, GEOJSON]");
            return Err(o.wrong("target_format", m));
        }
    };
    Ok(Box::new(move |d, _| {
        let p = field.at(d)?;
        let c = match &*d.find(&p, ignore)? {
            Value::Null if ignore => return Ok(Flow::Go),
            Value::Null => return Err(Fail::arg(format!("field [{}] is null, cannot process it.", p.text))),
            Value::String(s) => cell(&kind, s)
                .map_err(|m| Fail::arg("invalid tile definition").by("illegal_argument_exception", m))?,
            _ => return Err(Fail::arg(format!("field [{}] must be a String tile address", p.text))),
        };
        let some = |l: Vec<String>| (!l.is_empty()).then(|| json!(l));
        let all = [
            (Some(target.as_ref().unwrap_or(&field)), Some(written(&c.shape, text))),
            (parent.as_ref(), c.parent.map(Value::from)),
            (children.as_ref(), some(c.children)),
            (around.as_ref(), some(c.around)),
            (precision.as_ref(), Some(json!(c.precision))),
        ];
        for (f, v) in all {
            if let (Some(f), Some(v)) = (f, v) {
                let to = f.at(d)?;
                d.set(&to, v)?;
            }
        }
        Ok(Flow::Go)
    }))
}

struct Cell {
    shape: Shape,
    precision: u32,
    parent: Option<String>,
    children: Vec<String>,
    /// Those of the size of the children that are in this one only in part.
    around: Vec<String>,
}

fn cell(kind: &str, key: &str) -> Result<Cell, String> {
    let square = |(lo, hi): (geo::Point, geo::Point)| Shape::Box([lo.1, hi.1, hi.0, lo.0]);
    Ok(match geo::Shape::cell(kind, key).map_err(|e| EsError::of(&e).reason)? {
        geo::Shape::Tile(zoom, (x, y)) => {
            let name = |zoom: u32, x: u32, y: u32| format!("{zoom}/{x}/{y}");
            let smaller = [(0, 0), (1, 0), (0, 1), (1, 1)];
            let smaller = smaller.iter().filter(|_| zoom < 29);
            Cell {
                shape: square(geo::tile_box(x, y, zoom)),
                precision: zoom,
                parent: (zoom > 0).then(|| name(zoom - 1, x / 2, y / 2)),
                children: smaller.map(|(a, b)| name(zoom + 1, 2 * x + a, 2 * y + b)).collect(),
                around: vec![],
            }
        }
        geo::Shape::Hexagon(precision, id) => {
            let c = CellIndex::try_from(id).map_err(|e| e.to_string())?;
            let size = |n: u32| u8::try_from(n).ok().and_then(|n| Resolution::try_from(n).ok());
            let smaller = size(precision + 1);
            let name = |c: CellIndex| geo::hexagon_text(c.into());
            Cell {
                shape: hexagon(id)?,
                precision,
                parent: precision.checked_sub(1).and_then(size).and_then(|s| c.parent(s)).map(name),
                children: smaller.map(|s| c.children(s).map(name).collect()).unwrap_or_default(),
                around: smaller.map(|s| beside(c, s)).unwrap_or_default().into_iter().map(name).collect(),
            }
        }
        _ => {
            let shape = square(geo::from_hash(key).ok_or("not a geohash")?);
            let short = &key[..key.len() - 1];
            let children = match key.len() {
                12 => vec![],
                _ => (0..32).map(|c| format!("{key}{}", geo::hash_text(c, 1))).collect(),
            };
            Cell {
                shape,
                precision: key.len() as u32,
                parent: (!short.is_empty()).then(|| short.to_string()),
                children,
                around: vec![],
            }
        }
    })
}

/// The smaller hexagons that lie on the edges of a larger one. Each of them touches two of its children.
fn beside(c: CellIndex, size: Resolution) -> Vec<CellIndex> {
    let mut l: Vec<CellIndex> = Vec::new();
    for child in c.children(size) {
        let near: Vec<CellIndex> = child.grid_disk(1);
        l.extend(near.into_iter().filter(|n| n.parent(c.resolution()) != Some(c)));
    }
    l.sort_unstable();
    let twice = l.windows(2).filter(|w| w[0] == w[1]).map(|w| w[0]);
    let mut out: Vec<CellIndex> = twice.collect();
    out.dedup();
    out
}

fn hexagon(id: u64) -> Result<Shape, String> {
    let l = geo::hexagon_edge(id).ok_or("not a hexagon")?;
    let near = |lon: f64, to: f64| lon + ((to - lon) / 360.0).round() * 360.0;
    let mut ring: Vec<Place> = Vec::with_capacity(l.len() + 4);
    for (lat, lon) in &l {
        let lon = ring.last().map_or(*lon, |p| near(*lon, p[0]));
        ring.push([lon, *lat, f64::NAN]);
    }
    let first = ring[0];
    if near(first[0], ring[ring.len() - 1][0]) == first[0] {
        ring.push(first);
        return shape::settled(Shape::Area(vec![ring]));
    }
    // It goes all around a pole, which is a line on the map.
    let mut ring: Vec<Place> = l.iter().map(|(lat, lon)| [*lon, *lat, f64::NAN]).collect();
    ring.sort_by(|a, b| a[0].total_cmp(&b[0]));
    let (a, b) = (ring[ring.len() - 1], ring[0]);
    let side = a[1] + (b[1] - a[1]) * (180.0 - a[0]) / (b[0] + 360.0 - a[0]);
    let pole = 90f64.copysign(b[1]);
    ring.insert(0, [-180.0, side, f64::NAN]);
    ring.extend([[180.0, side, f64::NAN], [180.0, pole, f64::NAN], [-180.0, pole, f64::NAN]]);
    ring.push(ring[0]);
    if pole < 0.0 {
        ring.reverse();
    }
    Ok(Shape::Area(vec![ring]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circles() {
        let sides = |s: &str, error: f64, flat: bool| match polygon(&s.into(), error, flat).unwrap() {
            Shape::Area(l) => l[0].clone(),
            s => panic!("{s:?}"),
        };
        for (lon, lat, radius) in
            [(30.0, 10.0, 1000.0), (179.9, -60.0, 5e4), (0.0, 80.0, 1.1e6), (5.0, 0.0, 1e7)]
        {
            for error in [0.0, 0.5, 100.0, 1e8] {
                let l = sides(&format!("CIRCLE ({lon} {lat} {radius})"), error, false);
                assert!((5..=1001).contains(&l.len()) && l[0][..2] == l[l.len() - 1][..2]);
                for p in l {
                    let far = geo::distance((lat, lon), (p[1], p[0]));
                    assert!((far - radius).abs() < 0.001, "{far} {radius} {p:?}");
                }
            }
        }
        assert_eq!(sides("CIRCLE (30 10 1000)", 100.0, false).len(), 15);
        // The middle of a side is not farther from the circle.
        let l = sides("CIRCLE (30 10 1000)", 1.0, true);
        let middle = [(l[0][0] + l[1][0]) / 2.0 - 30.0, (l[0][1] + l[1][1]) / 2.0 - 10.0];
        let far = middle[0].hypot(middle[1]);
        assert!((999.0..1000.0).contains(&far), "{far}");
        for s in [
            "CIRCLE (30 89.999 1000)",
            "CIRCLE (30 -89.999 1000)",
            "CIRCLE (3 95 1)",
            "POINT (1 1)",
            "CIRCLE EMPTY",
        ] {
            assert!(polygon(&s.into(), 1.0, false).is_err(), "{s}");
        }
    }

    #[test]
    fn cells() {
        // All of them, as far as there are few, with the poles and the date line.
        for size in [Resolution::Zero, Resolution::One] {
            for c in CellIndex::base_cells().flat_map(|c| c.children(size)) {
                let cell = cell("geohex", &geo::hexagon_text(c.into())).unwrap();
                let n = if c.is_pentagon() { 5 } else { 6 };
                assert_eq!((cell.children.len(), cell.around.len()), (n + 1, n), "{c}");
                let mut d = shape::Drawn::default();
                cell.shape.draw(&mut d, true).unwrap();
                let at = h3o::LatLng::from(c);
                let p = shape::Asked::new(&Shape::Point([at.lng(), at.lat(), f64::NAN])).unwrap();
                assert!(p.answer(shape::Relation::Intersects, &d), "{c} {}", cell.shape.wkt());
            }
        }
        let c = cell("geotile", "4/8/5").unwrap();
        assert_eq!(c.parent.as_deref(), Some("3/4/2"));
        assert_eq!(c.children, ["5/16/10", "5/17/10", "5/16/11", "5/17/11"]);
        let c = cell("geohash", "u").unwrap();
        assert_eq!((c.parent, c.children.len(), &*c.children[31]), (None, 32, "uz"));
    }
}
