//! Which shapes meet, and which are in others.

use super::plane::{around, degrees, dot, Dot, Drawn, Edges, Frame, Where};
use super::{Read, Shape};
use crate::geo;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Relation {
    Intersects,
    Disjoint,
    Within,
    Contains,
}

impl Relation {
    pub fn read(s: &str) -> Option<Relation> {
        Some(match s.to_ascii_lowercase().as_str() {
            "intersects" => Relation::Intersects,
            "disjoint" => Relation::Disjoint,
            "within" => Relation::Within,
            "contains" => Relation::Contains,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Relation::Intersects => "intersects",
            Relation::Disjoint => "disjoint",
            Relation::Within => "within",
            Relation::Contains => "contains",
        }
    }
}

/// One shape of a question.
#[derive(Clone, Debug)]
enum Part {
    Dot(Dot),
    Line(Edges),
    /// The outline and the holes.
    Area(Edges, Vec<Edges>),
    /// Its middle as latitude and longitude, the metres to its edge, and its middle on the grid.
    Circle(geo::Point, f64, Dot),
}

/// The shapes that documents are compared with.
#[derive(Clone, Debug)]
pub struct Asked {
    parts: Vec<Part>,
    /// Shapes outside of this have nothing in common with it.
    frame: Frame,
    round: bool,
}

impl Asked {
    pub fn new(s: &Shape) -> Read<Asked> {
        fn gather(s: &Shape, to: &mut Drawn, circles: &mut Vec<(geo::Point, f64)>) -> Read<()> {
            match s {
                Shape::Circle(p, r) => circles.push(((p[1], p[0]), *r)),
                Shape::Many(l) => l.iter().try_for_each(|s| gather(s, to, circles))?,
                s => s.draw(to, false)?,
            }
            Ok(())
        }
        let (mut drawn, mut circles) = (Drawn::default(), Vec::new());
        gather(s, &mut drawn, &mut circles)?;
        let mut out = Asked::drawn(&drawn);
        out.round = !circles.is_empty();
        for (at, r) in circles {
            let (a, b) = far(at, r);
            out.frame.add(dot(a.1, a.0));
            out.frame.add(dot(b.1, b.0));
            out.parts.push(Part::Circle(at, r, dot(at.1, at.0)));
        }
        Ok(out)
    }

    pub fn drawn(d: &Drawn) -> Asked {
        let mut parts: Vec<Part> = d.points.iter().map(|p| Part::Dot(*p)).collect();
        for l in &d.lines {
            parts.push(Part::Line(Edges::new(l.windows(2).map(|w| (w[0], w[1])))));
        }
        for a in &d.areas {
            parts.push(Part::Area(Edges::ring(&a[0]), a[1..].iter().map(|h| Edges::ring(h)).collect()));
        }
        Asked { parts, frame: Frame::of(d.dots()), round: false }
    }

    /// Nothing can be in a line.
    pub fn has_lines(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, Part::Line(_)))
    }

    /// The answer, if the box around the shapes of a document says enough.
    pub fn early(&self, how: Relation, f: &Frame) -> Option<bool> {
        match how {
            _ if self.parts.is_empty() || f.is_empty() => Some(false),
            Relation::Intersects if !self.frame.touches(f) => Some(false),
            Relation::Disjoint if !self.frame.touches(f) => Some(true),
            Relation::Within if !self.frame.holds(f) => Some(false),
            Relation::Contains if !self.round && !f.holds(&self.frame) => Some(false),
            _ => None,
        }
    }

    pub fn answer(&self, how: Relation, d: &Drawn) -> bool {
        match how {
            _ if self.parts.is_empty() || d.is_empty() => false,
            Relation::Intersects => self.meets(d),
            Relation::Disjoint => !self.meets(d),
            Relation::Within => {
                d.points.iter().all(|p| self.parts.iter().any(|q| q.has(*p)))
                    && d.lines
                        .iter()
                        .all(|l| l.windows(2).all(|w| self.parts.iter().any(|q| q.holds(w[0], w[1]))))
                    && d.areas.iter().all(|a| self.parts.iter().any(|q| q.holds_area(a)))
            }
            Relation::Contains => self.parts.iter().all(|q| q.is_in(d)),
        }
    }

    fn meets(&self, d: &Drawn) -> bool {
        self.parts.iter().any(|q| {
            d.points.iter().any(|p| q.has(*p))
                || d.lines.iter().any(|l| l.windows(2).any(|w| q.touches(w[0], w[1])))
                || d.areas.iter().any(|a| q.meets_area(a))
        })
    }
}

/// Two opposite corners of a box that a circle is in, as latitude and longitude.
fn far((lat, lon): geo::Point, r: f64) -> (geo::Point, geo::Point) {
    // A bit more, because the box is rounded.
    let angle = r / geo::RADIUS + 1e-7;
    let up = angle.to_degrees();
    let (low, high) = (lat - up, lat + up);
    let wide = (angle.sin() / lat.to_radians().cos()).asin().to_degrees();
    if low <= -90.0 || high >= 90.0 || angle >= 1.5 || !(lon - wide >= -180.0 && lon + wide <= 180.0) {
        return ((low.max(-90.0), -180.0), (high.min(90.0), 180.0));
    }
    ((low, lon - wide), (high, lon + wide))
}

/// Where a point is, seen from a ring.
fn find(r: &[Dot], p: Dot) -> Where {
    let mut odd = false;
    for (a, b) in around(r) {
        if a[1].min(b[1]) > p[1] || a[1].max(b[1]) < p[1] || a[0].max(b[0]) < p[0] {
            continue;
        }
        let s = super::plane::side(a, b, p);
        if s == 0 && a[0].min(b[0]) <= p[0] {
            return Where::On;
        }
        odd ^= (a[1] > p[1]) != (b[1] > p[1]) && (s > 0) == (b[1] > a[1]);
    }
    if odd {
        Where::In
    } else {
        Where::Out
    }
}

/// Whether a point is in an area or on its edge.
fn inside(rings: &[Vec<Dot>], p: Dot) -> bool {
    find(&rings[0], p) != Where::Out && rings[1..].iter().all(|h| find(h, p) != Where::In)
}

fn edges(rings: &[Vec<Dot>]) -> impl Iterator<Item = (Dot, Dot)> + '_ {
    rings.iter().flat_map(|r| around(r))
}

/// Whether a line is within an outline, edges included.
fn holds(outline: &Edges, a: Dot, b: Dot) -> bool {
    let (p, q) = (outline.find(a), outline.find(b));
    if p == Where::Out || q == Where::Out || outline.crosses(a, b) {
        return false;
    }
    if p == Where::On && q == Where::On && !outline.runs_along(a, b) {
        // From edge to edge, it can be outside all the way.
        let mid = |i: usize| ((i64::from(a[i]) + i64::from(b[i])) / 2) as i32;
        return outline.find([mid(0), mid(1)]) != Where::Out;
    }
    true
}

/// Whether an area without holes and one with holes have something in common.
fn meets(outline: &Edges, rings: &[Vec<Dot>]) -> bool {
    edges(rings).any(|(a, b)| outline.touches(a, b))
        || outline.find(rings[0][0]) != Where::Out
        || inside(rings, outline.one)
}

impl Part {
    fn has(&self, p: Dot) -> bool {
        match self {
            Part::Dot(q) => p == *q,
            Part::Line(l) => l.passes(p),
            Part::Area(o, h) => o.find(p) != Where::Out && h.iter().all(|h| h.find(p) == Where::Out),
            Part::Circle(at, r, _) => geo::distance(*at, degrees(p)) <= *r,
        }
    }

    /// Whether a line has a point in common with this.
    fn touches(&self, a: Dot, b: Dot) -> bool {
        match self {
            Part::Dot(q) => super::plane::touch(a, b, *q, *q),
            Part::Line(l) => l.touches(a, b),
            Part::Area(o, h) => {
                (o.find(a) != Where::Out || o.touches(a, b)) && !h.iter().any(|h| holds(h, a, b))
            }
            Part::Circle(at, r, _) => {
                if self.has(a) || self.has(b) {
                    return true;
                }
                // The point of the line that is nearest on a flat map.
                let (a, b) = (degrees(a), degrees(b));
                let (dy, dx) = (b.0 - a.0, b.1 - a.1);
                let t = ((at.0 - a.0) * dy + (at.1 - a.1) * dx) / (dy * dy + dx * dx);
                (0.0..=1.0).contains(&t) && geo::distance(*at, (a.0 + t * dy, a.1 + t * dx)) <= *r
            }
        }
    }

    fn meets_area(&self, rings: &[Vec<Dot>]) -> bool {
        match self {
            Part::Dot(q) => inside(rings, *q),
            Part::Line(l) => edges(rings).any(|(a, b)| l.touches(a, b)) || inside(rings, l.one),
            Part::Area(o, h) => {
                if edges(rings).any(|(a, b)| o.touches(a, b)) {
                    return true;
                }
                match o.find(rings[0][0]) {
                    Where::Out => inside(rings, o.one),
                    _ => !h.iter().any(|h| around(&rings[0]).all(|(a, b)| holds(h, a, b))),
                }
            }
            Part::Circle(_, _, q) => edges(rings).any(|(a, b)| self.touches(a, b)) || inside(rings, *q),
        }
    }

    /// Whether a line is in this.
    fn holds(&self, a: Dot, b: Dot) -> bool {
        match self {
            Part::Dot(_) | Part::Line(_) => false,
            Part::Area(o, h) => {
                holds(o, a, b) && !h.iter().any(|h| h.find(a) != Where::Out || h.touches(a, b))
            }
            Part::Circle(..) => self.has(a) && self.has(b),
        }
    }

    fn holds_area(&self, rings: &[Vec<Dot>]) -> bool {
        match self {
            Part::Dot(_) | Part::Line(_) => false,
            Part::Area(o, h) => {
                around(&rings[0]).all(|(a, b)| holds(o, a, b)) && !h.iter().any(|h| meets(h, rings))
            }
            Part::Circle(..) => rings[0].iter().all(|p| self.has(*p)),
        }
    }

    /// Whether this is in one of the shapes of a document, and does not touch the edge of any.
    fn is_in(&self, d: &Drawn) -> bool {
        let one = match self {
            Part::Dot(q) => {
                return d.points.contains(q)
                    || d.lines.iter().any(|l| l.windows(2).any(|w| self.touches(w[0], w[1])))
                    || d.areas.iter().any(|a| inside(a, *q));
            }
            Part::Line(l) => l.one,
            Part::Area(o, _) => o.one,
            Part::Circle(_, _, q) => *q,
        };
        let meets = |a: Dot, b: Dot| match self {
            Part::Area(o, _) => self.has(a) || o.touches(a, b),
            _ => self.touches(a, b),
        };
        !d.points.iter().any(|p| self.has(*p))
            && !d.lines.iter().any(|l| l.windows(2).any(|w| meets(w[0], w[1]) || self.has(w[1])))
            && !d.areas.iter().any(|a| edges(a).any(|(a, b)| meets(a, b)))
            && d.areas.iter().any(|a| inside(a, one))
    }
}
