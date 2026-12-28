use serde_json::json;

use super::*;

fn read(s: &str) -> Shape {
    ASKED.read(&json!(s)).unwrap()
}

fn drawn(s: &str) -> Drawn {
    let mut d = Drawn::default();
    read(s).draw(&mut d, false).unwrap();
    d
}

/// Whether what is stored of the first relates to the second like this.
fn is(doc: &str, how: &str, asked: &str) -> bool {
    let d = drawn(doc);
    // The way through the columns.
    let s = d.store();
    let d = Drawn::load(&s.parts, &s.dots);
    let (q, how) = (Asked::new(&read(asked)).unwrap(), Relation::read(how).unwrap());
    let real = q.answer(how, &d);
    if let Some(early) = q.early(how, &Drawn::corners(&s.frame)) {
        assert_eq!(early, real, "{doc} {how:?} {asked}: the box around it says something else");
    }
    real
}

const SQUARE: &str = "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0))";
const HOLE: &str = "POLYGON ((0 0, 10 0, 10 10, 0 10, 0 0), (4 4, 6 4, 6 6, 4 6, 4 4))";

/// All of these are answers of Elasticsearch 8.17.
#[test]
fn relations() {
    for (doc, asked, all) in [
        // Which of intersects, disjoint, within and contains are true.
        ("POINT (1 1)", SQUARE, "i-w-"),
        ("POINT (0 5)", SQUARE, "i-w-"),
        ("POINT (5 5)", HOLE, "-d--"),
        ("LINESTRING (0 0, 5 5)", SQUARE, "i-w-"),
        ("LINESTRING (-5 5, 15 5)", SQUARE, "i---"),
        ("LINESTRING (1 2, 3 2)", HOLE, "i-w-"),
        (SQUARE, "POINT (1 1)", "i--c"),
        (HOLE, "POINT (5 5)", "-d--"),
        (HOLE, "POLYGON ((1 1, 2 1, 2 2, 1 2, 1 1))", "i--c"),
        (HOLE, "POLYGON ((4.5 4.5, 5.5 4.5, 5.5 5.5, 4.5 5.5, 4.5 4.5))", "-d--"),
        // What touches the edge of a shape is not contained in it.
        (SQUARE, HOLE, "i---"),
        (SQUARE, "POLYGON ((10 0, 20 0, 20 10, 10 10, 10 0))", "i---"),
        (SQUARE, "BBOX (11, 12, 12, 11)", "-d--"),
        (SQUARE, "MULTIPOINT (1 1, 30 30)", "i---"),
        ("MULTIPOINT (1 1, 30 30)", SQUARE, "i---"),
        ("MULTIPOINT (1 1, 30 30)", "MULTIPOINT (1 1, 30 30, 4 4)", "i-w-"),
        ("POINT (40 40)", SQUARE, "-d--"),
    ] {
        let got: String = [("intersects", 'i'), ("disjoint", 'd'), ("within", 'w'), ("contains", 'c')]
            .iter()
            .map(|(how, c)| if is(doc, how, asked) { *c } else { '-' })
            .collect();
        assert_eq!(got, all, "{doc} and {asked}");
    }
}

/// Edges on the same line that do not meet have nothing to do with each other.
#[test]
fn far_apart_on_one_line() {
    let low = "POLYGON ((3 0, 4 0, 4 3, 3 3, 3 0))";
    assert!(!is("POLYGON ((4 5, 5 0, 4 6, 1 5.5, 4 3.5, 4 5))", "intersects", low));
    assert!(!is("LINESTRING (0 0, 1 0)", "intersects", "LINESTRING (2 0, 3 0)"));
    assert!(is("LINESTRING (0 0, 1 0)", "intersects", "LINESTRING (1 0, 3 0)"));
}

#[test]
fn over_the_date_line() {
    assert_eq!(
        read("LINESTRING (170 0, 190 10)").wkt(),
        "MULTILINESTRING ((170.0 0.0, 180.0 5.0),(-180.0 5.0, -170.0 10.0))"
    );
    assert_eq!(read("POINT (181 5)").wkt(), "POINT (-179.0 5.0)");
    assert_eq!(read("POINT (10 91)").wkt(), "POINT (-170.0 89.0)");
    let over = "POLYGON ((170 0, 190 0, 190 10, 170 10, 170 0))";
    for (p, yes) in [("POINT (175 5)", true), ("POINT (-175 5)", true), ("POINT (0 5)", false)] {
        assert_eq!(is(over, "intersects", p), yes, "{p}");
        assert_eq!(is(p, "within", over), yes, "{p}");
    }
    let middle = drawn(over).middle().unwrap();
    assert!((middle.lon.abs() - 180.0).abs() < 1e-6 && (middle.lat - 5.0).abs() < 1e-6, "{middle:?}");
}

/// A wide outline goes the short way if it is drawn the other way around than its field expects.
#[test]
fn directions() {
    let ring = json!([[[-100, 0], [100, 0], [100, 10], [-100, 10], [-100, 0]]]);
    let back = json!([[[-100, 0], [-100, 10], [100, 10], [100, 0], [-100, 0]]]);
    let wide = |r: &Value, left: bool, own: Option<&str>| {
        let mut v = json!({"type": "Polygon", "coordinates": r});
        if let Some(o) = own {
            v["orientation"] = json!(o);
        }
        let s = Reader { coerce: false, ignore_z: true, left }.read(&v).unwrap();
        matches!(s, Shape::Area(_))
    };
    assert!(wide(&ring, false, None) && !wide(&back, false, None));
    assert!(wide(&ring, true, None) && !wide(&back, true, None));
    assert!(!wide(&ring, false, Some("left")) && wide(&back, false, Some("cw")));
}

#[test]
fn refused() {
    let r = Reader { coerce: false, ignore_z: true, left: false };
    for (v, why) in [
        (
            json!({"type": "circle", "coordinates": [1, 1], "radius": "1km"}),
            "CIRCLE geometry is not supported",
        ),
        (json!({"type": "Point"}), "coordinates not included"),
        (json!({"coordinates": [1, 2]}), "Required [type]"),
        (json!({"type": "nope", "coordinates": [1, 2]}), "NOPE"),
        (json!({"type": "GeometryCollection", "geometries": []}), "cannot be null or empty"),
        (json!({"type": "Polygon", "coordinates": [[[0, 0], [5, 0], [10, 0], [0, 0]]]}), "non-collinear"),
        (json!("POLYGON ((0 0, 10 10, 10 0, 0 10, 0 0))"), "Polygon self-intersection at lat=5.0 lon=5.0"),
        (json!("POINT (1"), ""),
        (json!("POLYGON ((0 0, 1 0, 1 1, 0 0"), ""),
        (json!(5), "shape must be an object consisting of type and coordinates"),
    ] {
        let mut d = Drawn::default();
        let e = r.read(&v).and_then(|s| s.draw(&mut d, true)).unwrap_err();
        assert!(e.contains(why), "{v}: {e}");
    }
    // Deep, and far away.
    let deep = format!("{}POINT (1 1){}", "GEOMETRYCOLLECTION (".repeat(5000), ")".repeat(5000));
    assert!(r.read(&json!(deep)).is_err());
    assert!(r.read(&json!({"type": "LineString", "coordinates": [[0, 0], [1e300, 0]]})).is_err());
}

fn cells(s: &str, grid: Grid, precision: u32) -> Vec<u64> {
    let mut l = drawn(s).cells(grid, precision, &|_| true).unwrap();
    l.sort_unstable();
    l
}

/// The cells of a shape are those in which a point of it is.
#[test]
fn grids() {
    let of = |x: f64, y: f64, grid: Grid, precision: u32| match grid {
        Grid::Hash => geo::hash_cell(geo::pack((y, x)), precision),
        Grid::Tile => {
            let (x, y) = geo::tile(geo::unpack(geo::pack((y, x))), precision);
            u64::from(x) << 32 | u64::from(y)
        }
        Grid::Hex => geo::hexagon((y, x), precision),
    };
    for (grid, sizes) in [(Grid::Hash, [1, 3, 5]), (Grid::Tile, [0, 6, 12]), (Grid::Hex, [0, 2, 4])] {
        for n in sizes {
            for (x, y) in [(0.0, 0.0), (2.35, 48.85), (-179.9, -60.0), (180.0, 5.0), (22.5, 0.0)] {
                let own = cells(&format!("POINT ({x} {y})"), grid, n);
                assert!(own.contains(&of(x, y, grid, n)), "{grid:?} {n} at {x} {y}: {own:?}");
                assert!(own.len() == 1 || grid == Grid::Hex, "{grid:?} {n} at {x} {y}: {own:?}");
            }
            let own = cells("POLYGON ((1 1, 9 2, 5 8, 1 1))", grid, n);
            let mut seen: Vec<u64> = Vec::new();
            for i in 0..200 {
                for j in 0..200 {
                    let (x, y) = (1.0 + 8.0 * f64::from(i) / 200.0, 1.0 + 7.0 * f64::from(j) / 200.0);
                    if is(&format!("POINT ({x} {y})"), "within", "POLYGON ((1 1, 9 2, 5 8, 1 1))") {
                        seen.push(of(x, y, grid, n));
                    }
                }
            }
            seen.sort_unstable();
            seen.dedup();
            assert!(seen.iter().all(|c| own.contains(c)), "{grid:?} {n}: some are missing");
            assert!(
                own.len() <= seen.len() + seen.len() / 2 + 6,
                "{grid:?} {n}: {} and {}",
                own.len(),
                seen.len()
            );
        }
    }
    assert!(drawn(SQUARE).cells(Grid::Tile, 29, &|_| true).is_none());
    assert_eq!(drawn(SQUARE).cells(Grid::Tile, 29, &|_| false), Some(vec![]));
}

#[test]
fn middles() {
    for (s, dimensions, lon, lat) in [
        ("MULTIPOINT (0 0, 4 2)", 0, 2.0, 1.0),
        ("LINESTRING (0 0, 4 0, 4 4)", 1, 3.0, 1.0),
        (HOLE, 2, 5.0, 5.0),
        ("GEOMETRYCOLLECTION (POINT (50 50), LINESTRING (0 0, 2 0), POINT (9 9))", 1, 1.0, 0.0),
        ("GEOMETRYCOLLECTION (LINESTRING (0 0, 2 0), POLYGON ((0 0, 3 0, 0 3, 0 0)))", 2, 1.0, 1.0),
    ] {
        let m = drawn(s).middle().unwrap();
        assert_eq!(m.dimensions, dimensions, "{s}");
        assert!((m.lon - lon).abs() < 1e-6 && (m.lat - lat).abs() < 1e-6, "{s}: {m:?}");
    }
    assert_eq!(Drawn::default().middle(), None);
}
