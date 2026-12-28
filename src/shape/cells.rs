//! What a drawing says about itself: its middle, and the cells of a grid it is in.

use serde::{Deserialize, Serialize};

use super::plane::{degrees, dot, Dot, Drawn, Frame};
use super::relate::{Asked, Relation};
use super::Shape;
use crate::geo;

/// The middle of shapes. Only those with the most dimensions count: next to an area, a line says nothing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Middle {
    /// 0 for points, 1 for lines, 2 for areas.
    pub dimensions: u8,
    /// How many points, or how long or large all of it is, in degrees.
    pub weight: f64,
    pub lat: f64,
    pub lon: f64,
}

/// The grids that maps are divided by.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Grid {
    Hash,
    Tile,
    Hex,
}

/// How many cells one document may be in.
pub const MOST: usize = 65_536;

const HALF: i64 = 1 << 31;

impl Drawn {
    /// `None` if there is nothing.
    pub fn middle(&self) -> Option<Middle> {
        // What was cut at the date line is put together again.
        let (mut left, mut right) = (false, false);
        self.dots().for_each(|p| (left, right) = (left || p[0] == i32::MIN, right || p[0] == i32::MAX));
        let place = |l: &[Dot]| -> Vec<[f64; 2]> {
            let moved = left && right && l.iter().all(|p| p[0] <= 0);
            let by = if moved { 360.0 } else { 0.0 };
            l.iter().map(|p| degrees(*p)).map(|(lat, lon)| [lon + by, lat]).collect()
        };
        // The weight, and the middle times it.
        let mut sum = [0.0; 3];
        let mut add = |w: f64, x: f64, y: f64| sum = [sum[0] + w, sum[1] + w * x, sum[2] + w * y];
        let mut dimensions = 2;
        for a in &self.areas {
            for (i, r) in a.iter().enumerate() {
                let l = place(r);
                let (o, mut own) = (l[0], [0.0; 3]);
                for w in l[1..].windows(2) {
                    let (a, b) = (w[0], w[1]);
                    let size = ((a[0] - o[0]) * (b[1] - o[1]) - (b[0] - o[0]) * (a[1] - o[1])) / 2.0;
                    let mid = |i: usize| (o[i] + a[i] + b[i]) / 3.0;
                    own = [own[0] + size, own[1] + size * mid(0), own[2] + size * mid(1)];
                }
                // Holes take away from it, no matter which way around they were drawn.
                let sign = if (own[0] < 0.0) == (i == 0) { -1.0 } else { 1.0 };
                if own[0] != 0.0 {
                    add(sign * own[0], own[1] / own[0], own[2] / own[0]);
                }
            }
        }
        if sum[0] <= 0.0 {
            (sum, dimensions) = ([0.0; 3], 1);
            let mut add = |w: f64, x: f64, y: f64| sum = [sum[0] + w, sum[1] + w * x, sum[2] + w * y];
            for l in &self.lines {
                for w in place(l).windows(2) {
                    let (a, b) = (w[0], w[1]);
                    add((b[0] - a[0]).hypot(b[1] - a[1]), (a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0);
                }
            }
        }
        if sum[0] <= 0.0 {
            dimensions = 0;
            let l: Vec<Dot> = self.dots().collect();
            sum = place(&l).iter().fold([0.0; 3], |s, p| [s[0] + 1.0, s[1] + p[0], s[2] + p[1]]);
        }
        let lon = sum[1] / sum[0];
        let lon = if lon > 180.0 { lon - 360.0 } else { lon };
        (sum[0] > 0.0).then(|| Middle { dimensions, weight: sum[0], lat: sum[2] / sum[0], lon })
    }

    /// The left and right ends of all lines and areas, and all points. One that goes over the middle of the map is
    /// there on both sides of it.
    pub fn sides(&self, add: &mut dyn FnMut(geo::Point)) {
        self.points.iter().for_each(|p| add(degrees(*p)));
        for l in self.lines.iter().chain(self.areas.iter().map(|a| &a[0])) {
            let f = Frame::of(l.iter().copied());
            let (low, high) = f.corners();
            add(low);
            add(high);
            if low.1 < 0.0 && high.1 >= 0.0 {
                add((low.0, -0.0));
                add((low.0, 0.0));
            }
        }
    }

    /// The cells of a grid that these shapes are in. `near` says if a box is worth a look. `None` if there are more
    /// than [`MOST`].
    pub fn cells(
        &self,
        grid: Grid,
        precision: u32,
        near: &dyn Fn((geo::Point, geo::Point)) -> bool,
    ) -> Option<Vec<u64>> {
        let mut out = Vec::new();
        if self.is_empty() {
            return Some(out);
        }
        let look = Look { shapes: Asked::drawn(self), frame: Frame::of(self.dots()), near };
        let done = match grid {
            Grid::Hash => look.split(&|n, c| hash_frame(c, n), 1, precision * 5, (0, 0), false, &mut out),
            Grid::Tile => look.split(&|n, c| tile_frame(c, n), 2, precision, (0, 0), false, &mut out),
            Grid::Hex => {
                let all = h3o::Resolution::try_from(precision as u8).ok()?;
                h3o::CellIndex::base_cells().all(|c| look.hexagons(c, all, &mut out))
            }
        };
        if grid == Grid::Tile {
            // One number after the other makes a path through the tiles. They are told by column and row.
            out.iter_mut().for_each(|c| {
                let (x, y) = tile_at(*c);
                *c = u64::from(x) << 32 | u64::from(y);
            });
        }
        done.then_some(out)
    }
}

struct Look<'a> {
    shapes: Asked,
    frame: Frame,
    near: &'a dyn Fn((geo::Point, geo::Point)) -> bool,
}

impl Look<'_> {
    /// Looks into a cell, which is a number of `bits` for each level. `all` says that everything in it counts. False
    /// if there are too many.
    fn split(
        &self,
        of: &dyn Fn(u32, u64) -> Option<Frame>,
        bits: u32,
        depth: u32,
        (level, cell): (u32, u64),
        mut all: bool,
        out: &mut Vec<u64>,
    ) -> bool {
        // A cell that is too small for the grid has nothing.
        let Some(f) = of(level, cell) else { return true };
        if !self.frame.touches(&f) || !(self.near)((degrees(f.0), degrees(f.1))) {
            return true;
        }
        if !all {
            let mut d = Drawn::default();
            d.frame(&f);
            if !self.shapes.answer(Relation::Intersects, &d) {
                return true;
            }
            all = level < depth && self.shapes.answer(Relation::Within, &d);
        }
        if level == depth {
            out.push(cell);
            return out.len() <= MOST;
        }
        (0..1u64 << bits).all(|n| self.split(of, bits, depth, (level + 1, cell << bits | n), all, out))
    }

    fn hexagons(&self, c: h3o::CellIndex, size: h3o::Resolution, out: &mut Vec<u64>) -> bool {
        let id = u64::from(c);
        if c.resolution() == size {
            let edge = crate::query::shapes::area(&geo::Shape::Hexagon(u32::from(u8::from(size)), id));
            let of = |s: Shape| {
                let mut d = Drawn::default();
                s.draw(&mut d, false).ok().map(|()| d)
            };
            let near = geo::around_hexagon(id).is_none_or(self.near);
            if near && edge.and_then(of).is_some_and(|d| self.shapes.answer(Relation::Intersects, &d)) {
                out.push(id);
            }
            return out.len() <= MOST;
        }
        if let Some((lo, hi)) = geo::around_hexagon(id) {
            // Smaller hexagons stand out over the edges of the larger one.
            let (up, wide) = ((hi.0 - lo.0) * 0.4, (hi.1 - lo.1) * 0.4);
            let (lo, hi) = ((lo.0 - up, lo.1 - wide), (hi.0 + up, hi.1 + wide));
            let around = Frame(dot(lo.1.max(-180.0), lo.0.max(-90.0)), dot(hi.1.min(180.0), hi.0.min(90.0)));
            let over = lo.1 < -180.0 || hi.1 > 180.0;
            if !over && (!self.frame.touches(&around) || !(self.near)((lo, hi))) {
                return true;
            }
        }
        let Some(next) = c.resolution().succ() else { return true };
        c.children(next).all(|c| self.hexagons(c, size, out))
    }
}

/// The area of a geohash or of a map tile, as documents are compared with it: a point on an edge between two cells is in
/// only one of them.
pub fn cell(grid: Grid, precision: u32, cell: u64) -> Option<Drawn> {
    let f = match grid {
        Grid::Hash => hash_frame(cell, precision * 5)?,
        Grid::Tile => {
            let (x, y) = ((cell >> 32) as u32, cell as u32);
            let bits = |v: u32| (0..32).fold(0u64, |c, i| c | u64::from(v >> i & 1) << (2 * i));
            tile_frame(bits(x) | bits(y) << 1, precision)?
        }
        Grid::Hex => return None,
    };
    let mut d = Drawn::default();
    d.frame(&f);
    Some(d)
}

/// The points of the grid that are in a geohash of so many bits.
fn hash_frame(cell: u64, bits: u32) -> Option<Frame> {
    let mut at = [0i64; 2];
    for i in 0..bits {
        let own = &mut at[(i % 2) as usize];
        *own = *own << 1 | (cell >> (bits - 1 - i) & 1) as i64;
    }
    let of = |v: i64, bits: u32| {
        let low = (v << (32 - bits)) - HALF;
        (low as i32, (low + (1 << (32 - bits)) - 1) as i32)
    };
    let (x, y) = (of(at[0], bits.div_ceil(2)), of(at[1], bits / 2));
    Some(Frame([x.0, y.0], [x.1, y.1]))
}

/// The column and the row of a tile, whose bits take turns in the number.
fn tile_at(cell: u64) -> (u32, u32) {
    let of = |from: u32| (0..32).fold(0, |v, i| v | ((cell >> (2 * i + from) & 1) as u32) << i);
    (of(0), of(1))
}

/// The points of the grid that are in a map tile. Those on its upper edge belong to it, those on the lower one do not.
fn tile_frame(cell: u64, zoom: u32) -> Option<Frame> {
    let (x, y) = tile_at(cell);
    let ((low, _), (high, _)) = geo::tile_box(x, y, zoom);
    let left = (i64::from(x) << (32 - zoom)) - HALF;
    let right = left + (1i64 << (32 - zoom)) - 1;
    let (low, high) = (dot(0.0, low)[1] + 1, dot(0.0, high)[1]);
    (low <= high).then_some(Frame([left as i32, low], [right as i32, high]))
}
