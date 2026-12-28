//! Shapes as texts, such as `POINT (30 10)`.

use super::{bounds, line, Kind, Place, Read, Reader, Shape, DEEP};
use crate::asked::java_text;

struct Words<'t> {
    /// Names, numbers, brackets and commas.
    left: Vec<&'t str>,
    how: &'t Reader,
}

pub fn read(s: &str, how: &Reader) -> Read<Shape> {
    let mut left = Vec::new();
    let mut rest = s.trim_start();
    while let Some(c) = rest.chars().next() {
        let n = match c {
            '(' | ')' | ',' => 1,
            _ => rest.find(|c: char| c.is_whitespace() || "(),".contains(c)).unwrap_or(rest.len()),
        };
        left.push(&rest[..n]);
        rest = rest[n..].trim_start();
    }
    left.reverse();
    let mut words = Words { left, how };
    let shape = words.shape(0)?;
    match words.left.last() {
        Some(w) => Err(format!("expected end of WKT string but found additional text: {}", shown(Some(w)))),
        None => Ok(shape),
    }
}

fn shown(w: Option<&str>) -> String {
    match w {
        None => "end of stream".into(),
        Some(w @ ("(" | ")" | ",")) => format!("'{w}'"),
        Some(w) => w.chars().take(60).collect(),
    }
}

impl Words<'_> {
    fn next(&mut self, wanted: &str) -> Read<()> {
        match self.left.pop() {
            Some(w) if w == wanted => Ok(()),
            w => Err(format!("expected {wanted} but found: {}", shown(w))),
        }
    }

    /// Whether something follows that is not `EMPTY`.
    fn filled(&mut self) -> Read<bool> {
        match self.left.pop() {
            Some("(") => Ok(true),
            Some(w) if w.eq_ignore_ascii_case("empty") => Ok(false),
            w => Err(format!("expected EMPTY or ( but found: {}", shown(w))),
        }
    }

    /// Whether another one follows, or the list ends.
    fn more(&mut self) -> Read<bool> {
        match self.left.pop() {
            Some(",") => Ok(true),
            Some(")") => Ok(false),
            w => Err(format!("expected , or ) but found: {}", shown(w))),
        }
    }

    fn number(&mut self) -> Read<f64> {
        match self.left.pop() {
            Some(w) if w.starts_with(|c: char| c.is_ascii_digit() || "+-.".contains(c)) => {
                w.parse().map_err(|_| format!("invalid number found: {}", shown(Some(w))))
            }
            w => Err(format!("expected number but found: {}", shown(w))),
        }
    }

    fn place(&mut self) -> Read<Place> {
        let mut n = vec![self.number()?, self.number()?];
        if self.left.last().is_some_and(|w| !["(", ")", ","].contains(w)) {
            n.push(self.number()?);
        }
        self.how.point(&n)
    }

    /// The places up to the next bracket.
    fn places(&mut self) -> Read<Vec<Place>> {
        let mut l = vec![self.place()?];
        while self.more()? {
            l.push(self.place()?);
        }
        Ok(l)
    }

    fn list<T>(&mut self, one: impl Fn(&mut Self) -> Read<T>) -> Read<Vec<T>> {
        let mut l = Vec::new();
        loop {
            self.next("(")?;
            l.push(one(self)?);
            if !self.more()? {
                return Ok(l);
            }
        }
    }

    fn area(&mut self) -> Read<Vec<Vec<Place>>> {
        let how = self.how;
        self.list(|w| how.ring(w.places()?))
    }

    fn shape(&mut self, depth: usize) -> Read<Shape> {
        if depth > DEEP {
            return Err("too many collections of shapes in each other".into());
        }
        let name = match self.left.pop() {
            Some(w) if !["(", ")", ","].contains(&w) => w,
            w => return Err(format!("expected word but found: {}", shown(w))),
        };
        let kind = match name.to_ascii_lowercase().as_str() {
            "bbox" => Kind::Envelope,
            "envelope" => return Err(format!("Unknown geometry type: {name}")),
            n => Kind::read(n).ok_or_else(|| format!("Unknown geometry type: {}", shown(Some(name))))?,
        };
        if !self.filled()? {
            return match kind {
                Kind::Polygon | Kind::MultiPolygon => Err("at least 4 polygon points required".into()),
                k => Ok(Shape::Nothing(k)),
            };
        }
        Ok(match kind {
            Kind::Point => {
                let p = self.place()?;
                self.next(")")?;
                Shape::Point(p)
            }
            Kind::MultiPoint => Shape::Points(self.places()?),
            Kind::LineString => Shape::Line(line(self.places()?)?),
            Kind::MultiLineString => Shape::Lines(self.list(|w| line(w.places()?))?),
            Kind::Polygon => Shape::Area(self.area()?),
            Kind::MultiPolygon => Shape::Areas(self.list(Words::area)?),
            Kind::Envelope => {
                let l = self.number()?;
                self.next(",")?;
                let r = self.number()?;
                self.next(",")?;
                let t = self.number()?;
                self.next(",")?;
                let b = self.number()?;
                self.next(")")?;
                bounds(l, r, t, b)?
            }
            Kind::Circle => {
                let (x, y, r) = (self.number()?, self.number()?, self.number()?);
                self.next(")")?;
                if r.is_nan() || r < 0.0 {
                    return Err(format!("Circle radius [{}] cannot be negative", java_text(r)));
                }
                Shape::Circle([x, y, f64::NAN], r)
            }
            Kind::Collection => {
                let mut l = vec![self.shape(depth + 1)?];
                while self.more()? {
                    l.push(self.shape(depth + 1)?);
                }
                Shape::Many(l)
            }
        })
    }
}

pub fn write(s: &Shape) -> String {
    let at = |p: &Place| {
        let n = if p[2].is_nan() { 2 } else { 3 };
        p[..n].iter().map(|n| java_text(*n)).collect::<Vec<_>>().join(" ")
    };
    let line = |l: &Vec<Place>| format!("({})", l.iter().map(at).collect::<Vec<_>>().join(", "));
    let area = |l: &Vec<Vec<Place>>| format!("({})", l.iter().map(line).collect::<Vec<_>>().join(", "));
    match s {
        Shape::Point(p) => format!("POINT ({})", at(p)),
        Shape::Points(l) => format!("MULTIPOINT {}", line(l)),
        Shape::Line(l) => format!("LINESTRING {}", line(l)),
        Shape::Lines(l) => format!("MULTILINESTRING ({})", l.iter().map(line).collect::<Vec<_>>().join(",")),
        Shape::Area(l) => format!("POLYGON {}", area(l)),
        Shape::Areas(l) => format!("MULTIPOLYGON ({})", l.iter().map(area).collect::<Vec<_>>().join(",")),
        Shape::Box(b) => format!("BBOX ({})", b.map(java_text).join(", ")),
        Shape::Circle(p, r) => format!("CIRCLE ({} {})", at(p), java_text(*r)),
        Shape::Many(l) => {
            format!("GEOMETRYCOLLECTION ({})", l.iter().map(write).collect::<Vec<_>>().join(","))
        }
        Shape::Nothing(k) => format!("{} EMPTY", k.name().to_uppercase()),
    }
}
