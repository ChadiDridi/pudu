//! Puts shapes between -180 and 180 degrees, and cuts them where they cross the date line.

use super::{Place, Read, Shape};

type Ring = Vec<Place>;

/// More turns around the world than this are not a shape any more.
const TURNS: f64 = 100.0;

/// `left` says that outlines go clockwise.
pub fn settle(s: Shape, left: bool) -> Read<Shape> {
    Ok(match s {
        Shape::Point(p) => Shape::Point(around(p)),
        Shape::Points(l) => Shape::Points(l.into_iter().map(around).collect()),
        Shape::Line(l) => {
            let mut l = lines(l)?;
            if l.len() == 1 {
                Shape::Line(l.remove(0))
            } else {
                Shape::Lines(l)
            }
        }
        Shape::Lines(l) => Shape::Lines(l.into_iter().map(lines).collect::<Read<Vec<_>>>()?.concat()),
        Shape::Area(a) => {
            let mut l = areas(a, left)?;
            if l.len() == 1 {
                Shape::Area(l.remove(0))
            } else {
                Shape::Areas(l)
            }
        }
        Shape::Areas(l) => {
            Shape::Areas(l.into_iter().map(|a| areas(a, left)).collect::<Read<Vec<_>>>()?.concat())
        }
        Shape::Many(l) => Shape::Many(l.into_iter().map(|s| settle(s, left)).collect::<Read<_>>()?),
        s => s,
    })
}

fn within(x: f64) -> bool {
    (-180.0..=180.0).contains(&x)
}

/// A latitude beyond a pole is one on the other side of the world.
fn pole(y: f64) -> (f64, bool) {
    if (-90.0..=90.0).contains(&y) {
        return (y, false);
    }
    let y = (y + 180.0).rem_euclid(360.0) - 180.0;
    match y {
        y if y > 90.0 => (180.0 - y, true),
        y if y < -90.0 => (-180.0 - y, true),
        y => (y, false),
    }
}

fn over(p: Place) -> Place {
    let (y, turned) = pole(p[1]);
    [if turned { p[0] + 180.0 } else { p[0] }, y, p[2]]
}

fn around(p: Place) -> Place {
    let p = over(p);
    [if within(p[0]) { p[0] } else { (p[0] + 180.0).rem_euclid(360.0) - 180.0 }, p[1], p[2]]
}

fn near(l: &[Place]) -> Read<()> {
    match l.iter().any(|p| p[0].abs() > TURNS * 360.0) {
        true => Err("a longitude is too far away".into()),
        false => Ok(()),
    }
}

/// Where the line between two places is at a longitude.
fn at(a: &Place, b: &Place, x: f64) -> f64 {
    a[1] + (b[1] - a[1]) * ((x - a[0]) / (b[0] - a[0]))
}

fn lines(l: Ring) -> Read<Vec<Ring>> {
    let l: Ring = l.into_iter().map(over).collect();
    if l.iter().all(|p| within(p[0])) {
        return Ok(vec![l]);
    }
    near(&l)?;
    // How many times around the world the line is.
    let turn = |x: f64| match x {
        x if x > 180.0 => ((x - 180.0) / 360.0).ceil(),
        x if x < -180.0 => ((x + 180.0) / 360.0).floor(),
        _ => 0.0,
    };
    let mut k = turn(l[0][0]);
    let mut done = Vec::new();
    let mut now = vec![[l[0][0] - k * 360.0, l[0][1], l[0][2]]];
    for w in l.windows(2) {
        let (a, b) = (w[0], w[1]);
        while (b[0] - k * 360.0).abs() > 180.0 {
            let side = if b[0] > k * 360.0 { 1.0 } else { -1.0 };
            let y = if a[0] == b[0] { a[1] } else { at(&a, &b, k * 360.0 + side * 180.0) };
            now.push([side * 180.0, y, f64::NAN]);
            done.push(std::mem::replace(&mut now, vec![[-side * 180.0, y, f64::NAN]]));
            k += side;
        }
        now.push([b[0] - k * 360.0, b[1], b[2]]);
    }
    done.push(now);
    // A line that begins on the date line leaves a piece without length on the other side.
    let long = |l: &Ring| l.iter().any(|p| p[..2] != l[0][..2]);
    if done.iter().any(long) {
        done.retain(long);
    } else {
        done.truncate(1);
    }
    Ok(done)
}

/// Twice the area of a ring, below 0 if it goes clockwise.
fn size(r: &[Place]) -> f64 {
    let o = r[0];
    let part = |a: &Place, b: &Place| (a[0] - o[0]) * (b[1] - o[1]) - (b[0] - o[0]) * (a[1] - o[1]);
    r.windows(2).map(|w| part(&w[0], &w[1])).sum()
}

fn areas(mut a: Vec<Ring>, left: bool) -> Read<Vec<Vec<Ring>>> {
    let mut outside = false;
    for r in &mut a {
        near(r)?;
        for p in r.iter_mut() {
            let y = pole(p[1]).0;
            outside |= y != p[1] || !within(p[0]);
            p[1] = y;
        }
    }
    let ends = |r: &Ring| {
        r.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), p| (lo.min(p[0]), hi.max(p[0])))
    };
    let (lo, hi) = ends(&a[0]);
    let wide = hi - lo > 180.0 && hi - lo != 360.0;
    if !outside && !wide {
        return Ok(vec![a]);
    }
    // An outline that goes the wrong way is the shorter way around the world.
    if wide && (size(&a[0]) > 0.0) == left {
        a.iter_mut().flatten().filter(|p| p[0] < 0.0).for_each(|p| p[0] += 360.0);
    }
    for r in &mut a {
        r.pop();
        r.rotate_left(1);
        r.push(r[0]);
    }
    let (lo, hi) = ends(&a[0]);
    let mut todo = vec![a];
    let mut done = Vec::new();
    let mut k = ((lo + 180.0) / 360.0).floor();
    loop {
        let end = k * 360.0 + 180.0;
        let (mut here, mut rest) = (Vec::new(), Vec::new());
        for a in todo {
            if hi <= end {
                here.push(a);
            } else {
                here.extend(half(&a, end, false));
                rest.extend(half(&a, end, true));
            }
        }
        for mut a in here {
            a.iter_mut().flatten().for_each(|p| p[0] -= k * 360.0);
            done.push(a);
        }
        if rest.is_empty() {
            break;
        }
        todo = rest;
        k += 1.0;
    }
    match done.is_empty() {
        true => Err("at least three non-collinear points required".into()),
        false => Ok(done),
    }
}

/// The part of an area on one side of a longitude. It may fall into several.
fn half(a: &[Ring], x: f64, right: bool) -> Vec<Vec<Ring>> {
    let inside = |p: &Place| if right { p[0] >= x } else { p[0] <= x };
    let mut whole = Vec::new();
    // Lines from the cut through this side and back to the cut.
    let mut paths: Vec<Ring> = Vec::new();
    for (i, r) in a.iter().enumerate() {
        let r = &r[..r.len() - 1];
        let Some(first) = r.iter().position(|p| !inside(p)) else {
            whole.push((i == 0, a[i].clone()));
            continue;
        };
        let mut path: Ring = Vec::new();
        for n in 0..r.len() {
            let (p, q) = (&r[(first + n) % r.len()], &r[(first + n + 1) % r.len()]);
            if inside(p) != inside(q) {
                path.push([x, at(p, q, x), f64::NAN]);
            }
            if inside(q) {
                path.push(*q);
            } else if !path.is_empty() {
                paths.push(std::mem::take(&mut path));
            }
        }
    }
    // Along the cut, inside and outside take turns. So the ends of paths belong together two by two.
    let mut ends: Vec<(f64, usize)> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        ends.push((p[0][1], 2 * i));
        ends.push((p[p.len() - 1][1], 2 * i + 1));
    }
    ends.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut next = vec![0; ends.len()];
    for two in ends.chunks_exact(2) {
        next[two[0].1] = two[1].1;
        next[two[1].1] = two[0].1;
    }
    let mut used = vec![false; paths.len()];
    let mut out: Vec<Vec<Ring>> = Vec::new();
    for i in 0..paths.len() {
        let mut ring: Ring = Vec::new();
        let mut end = 2 * i;
        while !used[end / 2] {
            used[end / 2] = true;
            let path = &paths[end / 2];
            if end % 2 == 0 {
                ring.extend(path);
            } else {
                ring.extend(path.iter().rev());
            }
            end = next[end ^ 1];
        }
        ring.dedup_by(|a, b| a[..2] == b[..2]);
        if let Some(p) = ring.first().copied() {
            if ring[ring.len() - 1][..2] != p[..2] {
                ring.push(p);
            }
            if ring.len() >= 4 && size(&ring) != 0.0 {
                out.push(vec![ring]);
            }
        }
    }
    let (outlines, holes): (Vec<_>, Vec<_>) = whole.into_iter().partition(|(outline, _)| *outline);
    out.extend(outlines.into_iter().map(|(_, r)| vec![r]));
    for (_, h) in holes {
        // A hole belongs to the piece that is around it.
        let n = out.iter().position(|a| h.iter().any(|p| holds(&a[0], p))).unwrap_or(0);
        if let Some(a) = out.get_mut(n) {
            a.push(h);
        }
    }
    out
}

fn holds(r: &[Place], p: &Place) -> bool {
    let mut odd = false;
    for w in r.windows(2) {
        if (w[0][1] > p[1]) != (w[1][1] > p[1]) {
            let x = w[0][0] + (w[1][0] - w[0][0]) * (p[1] - w[0][1]) / (w[1][1] - w[0][1]);
            odd ^= p[0] < x;
        }
    }
    odd
}
