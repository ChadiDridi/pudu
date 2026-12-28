//! Shapes on a grid of 2^32 by 2^32 points, and what is stored of them.

use super::{Place, Read};
use crate::asked::java_text;
use crate::geo;

/// A point of the grid: how far to the right, and how far up. The numbers are those in [`geo::pack`].
pub type Dot = [i32; 2];

pub fn dot(x: f64, y: f64) -> Dot {
    let v = geo::pack((y, x));
    from(v)
}

pub fn from(v: i64) -> Dot {
    [v as u32 as i32, (v >> 32) as i32]
}

fn number(d: Dot) -> i64 {
    (i64::from(d[1]) << 32) | i64::from(d[0] as u32)
}

pub fn degrees(d: Dot) -> geo::Point {
    geo::unpack(number(d))
}

/// On which side of the line from `a` to `b` a point is: 1 left of it, -1 right of it, 0 on it.
pub fn side(a: Dot, b: Dot, c: Dot) -> i32 {
    let d = |p: Dot, i: usize| i128::from(i64::from(p[i]) - i64::from(a[i]));
    (d(b, 0) * d(c, 1) - d(c, 0) * d(b, 1)).signum() as i32
}

/// Whether a point that is on the line through `a` and `b` is between them.
fn between(a: Dot, b: Dot, c: Dot) -> bool {
    (0..2).all(|i| c[i] >= a[i].min(b[i]) && c[i] <= a[i].max(b[i]))
}

/// Whether two lines have a point in common.
pub fn touch(a: Dot, b: Dot, c: Dot, d: Dot) -> bool {
    if (0..2).any(|i| a[i].max(b[i]) < c[i].min(d[i]) || c[i].max(d[i]) < a[i].min(b[i])) {
        return false;
    }
    let (s, t) = (side(a, b, c), side(a, b, d));
    let (u, v) = (side(c, d, a), side(c, d, b));
    s * t < 0 && u * v < 0
        || s == 0 && between(a, b, c)
        || t == 0 && between(a, b, d)
        || u == 0 && between(c, d, a)
        || v == 0 && between(c, d, b)
}

/// Whether two lines cross each other in the middle.
pub fn cross(a: Dot, b: Dot, c: Dot, d: Dot) -> bool {
    side(a, b, c) * side(a, b, d) < 0 && side(c, d, a) * side(c, d, b) < 0
}

/// Where a point is, seen from an area.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Where {
    In,
    On,
    Out,
}

/// The smallest box around something: left, bottom, right, top.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame(pub Dot, pub Dot);

impl Frame {
    pub const NONE: Frame = Frame([i32::MAX; 2], [i32::MIN; 2]);

    pub fn add(&mut self, p: Dot) {
        for i in 0..2 {
            self.0[i] = self.0[i].min(p[i]);
            self.1[i] = self.1[i].max(p[i]);
        }
    }

    pub fn of(l: impl IntoIterator<Item = Dot>) -> Frame {
        let mut f = Frame::NONE;
        l.into_iter().for_each(|p| f.add(p));
        f
    }

    pub fn touches(&self, o: &Frame) -> bool {
        (0..2).all(|i| self.0[i] <= o.1[i] && o.0[i] <= self.1[i])
    }

    /// Whether another one is in this one.
    pub fn holds(&self, o: &Frame) -> bool {
        (0..2).all(|i| self.0[i] <= o.0[i] && o.1[i] <= self.1[i])
    }

    pub fn has(&self, p: Dot) -> bool {
        (0..2).all(|i| self.0[i] <= p[i] && p[i] <= self.1[i])
    }

    pub fn is_empty(&self) -> bool {
        self.0[0] > self.1[0]
    }

    /// The lower left and the upper right corner in degrees.
    pub fn corners(&self) -> (geo::Point, geo::Point) {
        (degrees(self.0), degrees(self.1))
    }
}

/// Many lines, in an order in which those near a height are found without looking at all of them.
#[derive(Clone, Debug)]
pub struct Edges {
    /// By their lower end.
    list: Vec<(Dot, Dot)>,
    /// How high up lines get in the part of the list that each one is in the middle of.
    top: Vec<i32>,
    pub frame: Frame,
    /// Any point of them.
    pub one: Dot,
}

impl Edges {
    pub fn new(list: impl IntoIterator<Item = (Dot, Dot)>) -> Edges {
        let mut list: Vec<(Dot, Dot)> = list.into_iter().collect();
        list.sort_unstable_by_key(|(a, b)| a[1].min(b[1]));
        fn fill(l: &[(Dot, Dot)], top: &mut [i32]) -> i32 {
            if l.is_empty() {
                return i32::MIN;
            }
            let m = l.len() / 2;
            let (low, high) = top.split_at_mut(m);
            let own = l[m].0[1].max(l[m].1[1]);
            high[0] = own.max(fill(&l[..m], low)).max(fill(&l[m + 1..], &mut high[1..]));
            high[0]
        }
        let mut top = vec![0; list.len()];
        fill(&list, &mut top);
        let frame = Frame::of(list.iter().flat_map(|(a, b)| [*a, *b]));
        let one = list.first().map_or([0; 2], |l| l.0);
        Edges { list, top, frame, one }
    }

    /// The edges of a ring that is stored without its last point.
    pub fn ring(r: &[Dot]) -> Edges {
        Edges::new(around(r))
    }

    /// Asks about lines between two heights until the answer is yes.
    fn any(&self, low: i32, high: i32, f: &mut impl FnMut(Dot, Dot) -> bool) -> bool {
        fn go(
            l: &[(Dot, Dot)],
            top: &[i32],
            (low, high): (i32, i32),
            f: &mut impl FnMut(Dot, Dot) -> bool,
        ) -> bool {
            if l.is_empty() {
                return false;
            }
            let m = l.len() / 2;
            if top[m] < low {
                return false;
            }
            if go(&l[..m], &top[..m], (low, high), f) {
                return true;
            }
            let (a, b) = l[m];
            if a[1].min(b[1]) > high {
                return false;
            }
            a[1].max(b[1]) >= low && f(a, b) || go(&l[m + 1..], &top[m + 1..], (low, high), f)
        }
        go(&self.list, &self.top, (low, high), f)
    }

    /// Where a point is if the lines are the edge of an area.
    pub fn find(&self, p: Dot) -> Where {
        if !self.frame.has(p) {
            return Where::Out;
        }
        let mut odd = false;
        let on = self.any(p[1], p[1], &mut |a, b| {
            let s = side(a, b, p);
            if s == 0 && between(a, b, p) {
                return true;
            }
            if (a[1] > p[1]) != (b[1] > p[1]) {
                // Whether the line is to the right of the point.
                odd ^= (s > 0) == (b[1] > a[1]);
            }
            false
        });
        match (on, odd) {
            (true, _) => Where::On,
            (_, true) => Where::In,
            _ => Where::Out,
        }
    }

    pub fn passes(&self, p: Dot) -> bool {
        self.frame.has(p) && self.any(p[1], p[1], &mut |a, b| side(a, b, p) == 0 && between(a, b, p))
    }

    pub fn touches(&self, a: Dot, b: Dot) -> bool {
        self.frame.touches(&Frame::of([a, b]))
            && self.any(a[1].min(b[1]), a[1].max(b[1]), &mut |c, d| touch(a, b, c, d))
    }

    /// Whether one of them crosses this line in the middle.
    pub fn crosses(&self, a: Dot, b: Dot) -> bool {
        self.frame.touches(&Frame::of([a, b]))
            && self.any(a[1].min(b[1]), a[1].max(b[1]), &mut |c, d| cross(a, b, c, d))
    }

    /// Whether one of them goes along this line for a bit.
    pub fn runs_along(&self, a: Dot, b: Dot) -> bool {
        self.any(a[1].min(b[1]), a[1].max(b[1]), &mut |c, d| {
            side(a, b, c) == 0 && side(a, b, d) == 0 && touch(a, b, c, d)
        })
    }
}

/// The edges of a ring that is stored without its last point.
pub fn around(r: &[Dot]) -> impl Iterator<Item = (Dot, Dot)> + '_ {
    (0..r.len()).map(move |i| (r[i], r[(i + 1) % r.len()]))
}

/// Where two edges of an area cross each other.
fn crossing(rings: &[Vec<Dot>]) -> Option<geo::Point> {
    let mut l: Vec<(Dot, Dot)> = rings.iter().flat_map(|r| around(r)).collect();
    l.sort_unstable_by_key(|(a, b)| a[1].min(b[1]));
    // Nobody waits longer for an area whose edges are all beside each other. It is taken as it is.
    let mut left = 200_000_000u32;
    for (i, &(a, b)) in l.iter().enumerate() {
        let (lo, hi, top) = (a[0].min(b[0]), a[0].max(b[0]), a[1].max(b[1]));
        for &(c, d) in l[i + 1..].iter().take_while(|(c, d)| c[1].min(d[1]) <= top) {
            left = left.checked_sub(1)?;
            if c[0].max(d[0]) >= lo && c[0].min(d[0]) <= hi && cross(a, b, c, d) {
                let (a, b, c, d) = (degrees(a), degrees(b), degrees(c), degrees(d));
                let (u, v) = ((b.0 - a.0, b.1 - a.1), (d.0 - c.0, d.1 - c.1));
                let t = ((c.0 - a.0) * v.1 - (c.1 - a.1) * v.0) / (u.0 * v.1 - u.1 * v.0);
                return Some((a.0 + t * u.0, a.1 + t * u.1));
            }
        }
    }
    None
}

/// All shapes of a field in one document.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Drawn {
    pub points: Vec<Dot>,
    pub lines: Vec<Vec<Dot>>,
    /// The outline and the holes, each without its last point.
    pub areas: Vec<Vec<Vec<Dot>>>,
}

const POINTS: i64 = 0;
const LINE: i64 = 1;
const OUTLINE: i64 = 2;
const HOLE: i64 = 3;

/// The numbers that are stored of the shapes in a document.
pub struct Stored {
    /// The points of all shapes, one after the other.
    pub dots: Vec<i64>,
    /// How many of them belong to each point, line or ring, and which of these it is.
    pub parts: Vec<i64>,
    /// The lower left and the upper right corner of all.
    pub frame: [i64; 2],
}

impl Drawn {
    pub fn is_empty(&self) -> bool {
        self.points.is_empty() && self.lines.is_empty() && self.areas.is_empty()
    }

    pub fn point(&mut self, p: &Place) {
        self.points.push(dot(p[0], p[1]));
    }

    pub fn line(&mut self, l: &[Place]) {
        self.path(l.iter().map(|p| dot(p[0], p[1])).collect());
    }

    /// A line without length is a point.
    fn path(&mut self, mut l: Vec<Dot>) {
        l.dedup();
        match l[..] {
            [] => {}
            [p] => self.points.push(p),
            _ => self.lines.push(l),
        }
    }

    pub fn block(&mut self, left: f64, right: f64, top: f64, bottom: f64) {
        let ([l, b], [r, t]) = (dot(left, bottom), dot(right, top));
        self.frame(&Frame([l, b], [r, t]));
    }

    /// Adds all of a box.
    pub fn frame(&mut self, f: &Frame) {
        let ([l, b], [r, t]) = (f.0, f.1);
        if l >= r || b >= t {
            return self.path(vec![[l, b], [r, t]]);
        }
        self.areas.push(vec![vec![[l, b], [r, b], [r, t], [l, t]]]);
    }

    /// Adds an area. An error says where it crosses itself, if that is asked for.
    pub fn area(&mut self, rings: &[Vec<Place>], check: bool) -> Read<()> {
        let mut out: Vec<Vec<Dot>> = Vec::new();
        for (i, r) in rings.iter().enumerate() {
            let flat = match r.iter().find(|p| p[..2] != r[0][..2]) {
                Some(b) => {
                    let (a, b) = (r[0], *b);
                    r.iter().all(|p| (b[0] - a[0]) * (p[1] - a[1]) == (p[0] - a[0]) * (b[1] - a[1]))
                }
                None => true,
            };
            if flat && check {
                return Err("at least three non-collinear points required".into());
            }
            let mut l: Vec<Dot> = r.iter().map(|p| dot(p[0], p[1])).collect();
            l.dedup();
            if l.len() > 1 && l[0] == l[l.len() - 1] {
                l.pop();
            }
            if l.len() > 2 {
                out.push(l);
            } else if i == 0 {
                // Too small to be an area on the grid.
                self.path(l);
                return Ok(());
            }
        }
        if let Some((lat, lon)) = check.then(|| crossing(&out)).flatten() {
            let [lat, lon] = [lat, lon].map(|x| java_text((x * 1e6).round() / 1e6));
            return Err(format!("Polygon self-intersection at lat={lat} lon={lon}"));
        }
        self.areas.push(out);
        Ok(())
    }

    pub fn dots(&self) -> impl Iterator<Item = Dot> + '_ {
        let lines = self.lines.iter().chain(self.areas.iter().flatten()).flatten();
        self.points.iter().chain(lines).copied()
    }

    pub fn store(&self) -> Stored {
        let mut parts = Vec::new();
        let mut add = |n: usize, kind: i64| parts.push((n as i64) << 2 | kind);
        if !self.points.is_empty() {
            add(self.points.len(), POINTS);
        }
        self.lines.iter().for_each(|l| add(l.len(), LINE));
        for a in &self.areas {
            a.iter().enumerate().for_each(|(i, r)| add(r.len(), if i == 0 { OUTLINE } else { HOLE }));
        }
        let f = Frame::of(self.dots());
        Stored { dots: self.dots().map(number).collect(), parts, frame: [number(f.0), number(f.1)] }
    }

    pub fn load(parts: &[i64], dots: &[i64]) -> Drawn {
        let mut out = Drawn::default();
        let mut at = 0;
        for p in parts {
            let n = (*p >> 2) as usize;
            let l = dots.get(at..at + n).unwrap_or_default().iter().map(|v| from(*v)).collect();
            at += n;
            match p & 3 {
                POINTS => out.points.extend::<Vec<Dot>>(l),
                LINE => out.lines.push(l),
                OUTLINE => out.areas.push(vec![l]),
                _ => {
                    if let Some(a) = out.areas.last_mut() {
                        a.push(l);
                    }
                }
            }
        }
        out
    }

    /// The box around what is stored, from the corners.
    pub fn corners(l: &[i64]) -> Frame {
        Frame::of(l.iter().map(|v| from(*v)))
    }
}
