//! Points on a sphere.

/// The earth as Elasticsearch sees it, in metres.
pub const RADIUS: f64 = 6_371_008.771_4;

/// Metres between two points given as latitude and longitude.
pub fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    let (la, lb) = (a.0.to_radians(), b.0.to_radians());
    let (dy, dx) = ((lb - la) / 2.0, (b.1 - a.1).to_radians() / 2.0);
    let h = dy.sin().powi(2) + la.cos() * lb.cos() * dx.sin().powi(2);
    2.0 * RADIUS * h.sqrt().min(1.0).asin()
}
