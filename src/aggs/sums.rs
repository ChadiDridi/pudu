//! What the less common aggregations keep of a set of documents. All of it can be merged, so it
//! does not matter which segment or node saw which document.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::run::{merge, Partial};
use super::Mode;

/// Lengths and characters of texts.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Texts {
    pub count: u64,
    pub min: u64,
    pub max: u64,
    pub total: u64,
    chars: BTreeMap<char, u64>,
}

impl Texts {
    pub fn add(&mut self, s: &str, times: u64) {
        let mut len = 0;
        for c in s.chars() {
            len += 1;
            *self.chars.entry(c).or_default() += times;
        }
        // A text without a letter is counted, and does not say how long texts are.
        let min = if len == 0 { u64::MAX } else { len };
        self.merge(Texts { count: times, min, max: len, total: len * times, chars: BTreeMap::new() });
    }

    pub fn merge(&mut self, o: Texts) {
        if o.count == 0 {
            return;
        }
        self.min = if self.count == 0 { o.min } else { self.min.min(o.min) };
        self.max = self.max.max(o.max);
        self.count += o.count;
        self.total += o.total;
        o.chars.into_iter().for_each(|(c, n)| *self.chars.entry(c).or_default() += n);
    }

    /// How large a part of all characters each one is, the most frequent first.
    pub fn spread(&self) -> Vec<(char, f64)> {
        let mut l: Vec<(char, u64)> = self.chars.iter().map(|(c, n)| (*c, *n)).collect();
        l.sort_by_key(|(c, n)| (std::cmp::Reverse(*n), *c));
        l.into_iter().map(|(c, n)| (c, n as f64 / self.total as f64)).collect()
    }

    /// Bits of information per character.
    pub fn entropy(&self) -> f64 {
        // From the smallest one, so that the sum does not depend on who counted what.
        self.spread().iter().rev().map(|(_, p)| -p * p.log2()).sum::<f64>().max(0.0)
    }
}

/// The mean, and sums of the 2nd to 4th powers of the distances from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Moments {
    pub count: u64,
    pub mean: f64,
    pub m2: f64,
    m3: f64,
    m4: f64,
}

impl Moments {
    pub fn add(&mut self, v: f64) {
        self.merge(Moments { count: 1, mean: v, ..Default::default() });
    }

    /// Pébay's formulas for two sets.
    pub fn merge(&mut self, o: Moments) {
        if o.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = o;
            return;
        }
        let (a, b) = (self.count as f64, o.count as f64);
        let n = a + b;
        let d = o.mean - self.mean;
        let d_n = d / n;
        let m4 = self.m4
            + o.m4
            + d * d_n.powi(3) * a * b * (a * a - a * b + b * b)
            + 6.0 * d_n * d_n * (a * a * o.m2 + b * b * self.m2)
            + 4.0 * d_n * (a * o.m3 - b * self.m3);
        let m3 = self.m3 + o.m3 + d * d_n * d_n * a * b * (a - b) + 3.0 * d_n * (a * o.m2 - b * self.m2);
        let m2 = self.m2 + o.m2 + d * d_n * a * b;
        *self = Moments { count: self.count + o.count, mean: self.mean + d_n * b, m2, m3, m4 };
    }

    pub fn variance(&self) -> f64 {
        self.m2 / (self.count as f64 - 1.0)
    }

    pub fn skewness(&self) -> f64 {
        (self.count as f64).sqrt() * self.m3 / self.m2.powf(1.5)
    }

    pub fn kurtosis(&self) -> f64 {
        self.count as f64 * self.m4 / (self.m2 * self.m2)
    }
}

/// How two numbers vary together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Both {
    count: u64,
    x: f64,
    y: f64,
    sum: f64,
}

impl Both {
    fn merge(&mut self, o: Both) {
        if self.count + o.count == 0 {
            return;
        }
        let (a, b) = (self.count as f64, o.count as f64);
        let n = a + b;
        let (dx, dy) = (o.x - self.x, o.y - self.y);
        *self = Both {
            count: self.count + o.count,
            x: self.x + dx * b / n,
            y: self.y + dy * b / n,
            sum: self.sum + o.sum + dx * dy * a * b / n,
        };
    }

    pub fn covariance(&self) -> f64 {
        self.sum / (self.count as f64 - 1.0)
    }
}

/// Of several fields: each for itself, and each two together.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Together {
    pub docs: u64,
    /// By the place of the field in the request. Fields that an index does not have are not here.
    pub each: BTreeMap<usize, Moments>,
    pub pairs: BTreeMap<(usize, usize), Both>,
}

impl Together {
    /// Adds a document that has a value for all of these fields.
    pub fn add(&mut self, l: &[(usize, f64)]) {
        self.docs += 1;
        for (n, (i, x)) in l.iter().enumerate() {
            self.each.entry(*i).or_default().add(*x);
            for (j, y) in &l[n + 1..] {
                let one = Both { count: 1, x: *x, y: *y, sum: 0.0 };
                self.pairs.entry((*i, *j)).or_default().merge(one);
            }
        }
    }

    pub fn merge(&mut self, o: Together) {
        self.docs += o.docs;
        o.each.into_iter().for_each(|(k, v)| self.each.entry(k).or_default().merge(v));
        o.pairs.into_iter().for_each(|(k, v)| self.pairs.entry(k).or_default().merge(v));
    }
}

/// One number for the values of a document.
pub fn one(mode: Mode, l: &mut [f64]) -> Option<f64> {
    if l.is_empty() {
        return None;
    }
    Some(match mode {
        Mode::Sum => l.iter().sum(),
        Mode::Avg => l.iter().sum::<f64>() / l.len() as f64,
        Mode::Min => l.iter().copied().fold(f64::INFINITY, f64::min),
        Mode::Max => l.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        Mode::Median => {
            l.sort_by(f64::total_cmp);
            let half = l.len() / 2;
            if l.len() % 2 == 1 {
                l[half]
            } else {
                (l[half - 1] + l[half]) / 2.0
            }
        }
    })
}

/// How two groups are compared.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Compared {
    /// Two values of each document.
    Paired,
    /// Groups that vary alike.
    Alike,
    /// Groups that may vary differently.
    Welch,
}

/// The chance to see a difference like this between two groups that do not differ.
pub fn t_test(how: Compared, a: &Moments, b: &Moments) -> Option<f64> {
    let (n, m) = (a.count as f64, b.count as f64);
    if a.count < 2 || how != Compared::Paired && b.count < 2 {
        return None;
    }
    let (va, vb) = (a.variance(), b.variance());
    let (t, freedom) = match how {
        Compared::Paired => (a.mean / (va / n).sqrt(), n - 1.0),
        Compared::Alike => {
            let v = ((n - 1.0) * va + (m - 1.0) * vb) / (n + m - 2.0);
            ((a.mean - b.mean) / (v * (1.0 / n + 1.0 / m)).sqrt(), n + m - 2.0)
        }
        Compared::Welch => {
            let (x, y) = (va / n, vb / m);
            let f = (x + y).powi(2) / (x * x / (n - 1.0) + y * y / (m - 1.0));
            ((a.mean - b.mean) / (x + y).sqrt(), f)
        }
    };
    // Both sides of the distribution.
    (!t.is_nan() && !freedom.is_nan()).then(|| beta_part(freedom / (freedom + t * t), freedom / 2.0, 0.5))
}

/// The logarithm of the gamma function, by Lanczos.
fn ln_gamma(x: f64) -> f64 {
    const G: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let t = x + 7.5;
    let sum = G[1..].iter().enumerate().fold(G[0], |s, (i, g)| s + g / (x + i as f64 + 1.0));
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + sum.ln()
}

/// The regularized incomplete beta function, by its continued fraction.
fn beta_part(x: f64, a: f64, b: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    if x > (a + 1.0) / (a + b + 2.0) {
        return 1.0 - beta_part(1.0 - x, b, a);
    }
    let front = (ln_gamma(a + b) - ln_gamma(a) - ln_gamma(b) + a * x.ln() + b * (1.0 - x).ln()).exp() / a;
    let safe = |v: f64| if v.abs() < 1e-300 { 1e-300 } else { v };
    let mut c = 1.0;
    let mut d = 1.0 / safe(1.0 - (a + b) * x / (a + 1.0));
    let mut f = d;
    for m in 1..10_000 {
        let m = f64::from(m);
        let even = m * (b - m) * x / ((a + 2.0 * m - 1.0) * (a + 2.0 * m));
        d = 1.0 / safe(1.0 + even * d);
        c = safe(1.0 + even / c);
        f *= d * c;
        let odd = -(a + m) * (a + b + m) * x / ((a + 2.0 * m) * (a + 2.0 * m + 1.0));
        d = 1.0 / safe(1.0 + odd * d);
        c = safe(1.0 + odd / c);
        f *= d * c;
        if (d * c - 1.0).abs() < 1e-15 {
            break;
        }
    }
    front * f
}

/// Values that are close to each other.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cluster {
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

impl Cluster {
    pub fn of(v: f64) -> Cluster {
        Cluster { count: 1, sum: v, min: v, max: v }
    }

    pub fn center(&self) -> f64 {
        self.sum / self.count as f64
    }

    pub fn add(&mut self, v: f64) {
        self.join(&Cluster::of(v));
    }

    fn join(&mut self, o: &Cluster) {
        self.count += o.count;
        self.sum += o.sum;
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }
}

/// Puts neighbours among some sorted clusters together until there are not more than wanted, always
/// the two that make the values in the clusters differ least from their centers (Ward's method).
/// Only by distance, a few values far away would get all buckets. Returns the clusters with the new
/// number of each old one.
pub fn gather(l: &[Cluster], wanted: usize) -> (Vec<Cluster>, Vec<usize>) {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;

    /// Distances are never negative, and the order of their bits is that of the numbers.
    fn gap(a: &Cluster, b: &Cluster) -> u64 {
        let (n, m) = (a.count as f64, b.count as f64);
        ((b.center() - a.center()).max(0.0).powi(2) * n * m / (n + m)).to_bits()
    }
    const END: usize = usize::MAX;
    let mut all = l.to_vec();
    let mut next: Vec<usize> = (1..=l.len()).map(|n| if n == l.len() { END } else { n }).collect();
    let mut before: Vec<usize> = (0..l.len()).map(|n| n.wrapping_sub(1)).collect();
    let mut into: Vec<usize> = (0..l.len()).collect();
    let mut left = l.len();
    let mut gaps: BinaryHeap<Reverse<(u64, usize, usize, u64)>> = BinaryHeap::new();
    let push = |gaps: &mut BinaryHeap<_>, all: &[Cluster], a: usize, b: usize| {
        gaps.push(Reverse((gap(&all[a], &all[b]), a, b, all[a].count + all[b].count)));
    };
    (1..l.len()).for_each(|n| push(&mut gaps, &all, n - 1, n));
    while let Some(Reverse((width, a, b, count))) = gaps.pop() {
        if left <= wanted.max(1) && width != 0 {
            break;
        }
        // One of them may have been put together with another since.
        if into[a] != a || into[b] != b || next[a] != b || all[a].count + all[b].count != count {
            continue;
        }
        let other = all[b].clone();
        all[a].join(&other);
        into[b] = a;
        next[a] = next[b];
        left -= 1;
        if next[a] != END {
            before[next[a]] = a;
            push(&mut gaps, &all, a, next[a]);
        }
        if before[a] != END {
            push(&mut gaps, &all, before[a], a);
        }
    }
    let mut out = Vec::with_capacity(left);
    let mut number = vec![0; l.len()];
    for n in 0..l.len() {
        // What another one was put into always comes before it.
        if into[n] == n {
            number[n] = out.len();
            out.push(all[n].clone());
        } else {
            number[n] = number[into[n]];
        }
    }
    (out, number)
}

/// A document that a sampler chose.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Chosen {
    pub score: f32,
    /// The part of an index it is in, and its place there.
    pub at: usize,
    pub place: (u32, u32),
    /// Of the documents with the same one, only some are wanted.
    pub key: Option<u64>,
    pub subs: Vec<Partial>,
}

/// The best documents of each part of an index.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Sample {
    pub size: usize,
    pub per: usize,
    pub list: Vec<Chosen>,
}

/// Keeps the first ones in order, and of those with the same key only so many.
pub fn best<T>(
    l: &mut Vec<T>,
    size: usize,
    per: usize,
    order: impl Fn(&T, &T) -> std::cmp::Ordering,
    key: impl Fn(&T) -> Option<u64>,
) {
    l.sort_by(order);
    let mut seen: rustc_hash::FxHashMap<Option<u64>, usize> = Default::default();
    if per < size {
        l.retain(|x| {
            let n = seen.entry(key(x)).or_default();
            *n += 1;
            *n <= per
        });
    }
    l.truncate(size);
}

impl Sample {
    pub fn merge(&mut self, o: Sample) {
        (self.size, self.per) = (self.size.max(o.size), self.per.max(o.per));
        self.list.extend(o.list);
        let mut by: BTreeMap<usize, Vec<Chosen>> = BTreeMap::new();
        std::mem::take(&mut self.list).into_iter().for_each(|c| by.entry(c.at).or_default().push(c));
        for (_, mut l) in by {
            let order =
                |a: &Chosen, b: &Chosen| b.score.total_cmp(&a.score).then_with(|| a.place.cmp(&b.place));
            best(&mut l, self.size, self.per, order, |c| c.key);
            self.list.append(&mut l);
        }
    }

    /// How many there are, and the results of the aggregations in it.
    pub fn whole(self) -> (u64, Vec<Partial>) {
        let n = self.list.len() as u64;
        let mut subs = Vec::new();
        self.list.into_iter().for_each(|c| merge(&mut subs, c.subs));
        (n, subs)
    }
}

/// Points in the order of another value.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Line {
    pub size: usize,
    pub desc: bool,
    /// How many there were.
    pub all: u64,
    pub points: Vec<(f64, i64)>,
}

impl Line {
    pub fn add(&mut self, by: f64, point: i64) {
        self.all += 1;
        self.points.push((by, point));
        if self.points.len() > self.size * 2 + 1024 {
            self.cut();
        }
    }

    pub fn cut(&mut self) {
        let desc = self.desc;
        self.points.sort_by(|a, b| {
            let c = a.0.total_cmp(&b.0);
            (if desc { c.reverse() } else { c }).then(a.1.cmp(&b.1))
        });
        self.points.truncate(self.size);
    }

    pub fn merge(&mut self, o: Line) {
        (self.size, self.desc) = (self.size.max(o.size), self.desc || o.desc);
        self.all += o.all;
        self.points.extend(o.points);
        self.cut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moments(l: &[f64]) -> Moments {
        let mut m = Moments::default();
        l.iter().for_each(|v| m.add(*v));
        m
    }

    #[test]
    fn moments_of_parts() {
        let l: Vec<f64> = (0..500).map(|n| ((n * 7919) % 1000) as f64 / 7.0 + 1e6).collect();
        let n = l.len() as f64;
        let mean = l.iter().sum::<f64>() / n;
        let power = |p: i32| l.iter().map(|v| (v - mean).powi(p)).sum::<f64>();
        let mut parts = moments(&l[..123]);
        parts.merge(moments(&l[123..124]));
        parts.merge(Moments::default());
        parts.merge(moments(&l[124..]));
        for m in [moments(&l), parts] {
            let same = |a: f64, b: f64| assert!((a - b).abs() <= 1e-9 * b.abs().max(1e-3), "{a} and {b}");
            same(m.mean, mean);
            same(m.variance(), power(2) / (n - 1.0));
            same(m.skewness(), power(3) / n / (power(2) / n).powf(1.5));
            same(m.kurtosis(), power(4) / n / (power(2) / n).powi(2));
        }
    }

    #[test]
    fn chances() {
        // From tables of the distribution.
        let p = |t: f64, f: f64| beta_part(f / (f + t * t), f / 2.0, 0.5);
        for (t, f, want) in [(12.706_204_736, 1.0, 0.05), (2.228_138_852, 10.0, 0.05), (0.0, 5.0, 1.0)] {
            assert!((p(t, f) - want).abs() < 1e-9, "{t} {f}: {}", p(t, f));
        }
        let (a, b) = (moments(&[1.0, 2.0, 3.0, 4.0]), moments(&[2.0, 3.0, 4.0, 5.0]));
        assert!((t_test(Compared::Alike, &a, &b).unwrap() - 0.315_333_596_2).abs() < 1e-9);
        assert_eq!(t_test(Compared::Welch, &a, &moments(&[1.0])), None);
        assert_eq!(t_test(Compared::Paired, &moments(&[0.0, 0.0]), &b), None);
    }

    #[test]
    fn clusters() {
        let l: Vec<Cluster> = [1.0, 1.0, 2.0, 10.0, 11.0, 50.0].into_iter().map(Cluster::of).collect();
        let (c, n) = gather(&l, 3);
        assert_eq!(n, [0, 0, 0, 1, 1, 2]);
        assert_eq!(
            c.iter().map(|c| (c.min, c.max, c.count)).collect::<Vec<_>>(),
            [(1.0, 2.0, 3), (10.0, 11.0, 2), (50.0, 50.0, 1)]
        );
        // Equal values are never kept apart.
        assert_eq!(gather(&l, 100).0.len(), 5);
        assert_eq!(gather(&l, 1).0.len(), 1);
        assert_eq!(gather(&[], 3).0.len(), 0);
    }

    #[test]
    fn samples_do_not_depend_on_the_order() {
        let one = |n: u32| Chosen {
            score: ((n * 7) % 13) as f32,
            at: (n % 2) as usize,
            place: (0, n),
            key: Some(u64::from(n % 5)),
            subs: vec![],
        };
        let of = |l: &mut dyn Iterator<Item = u32>| Sample { size: 6, per: 2, list: l.map(one).collect() };
        let shown = |s: &Sample| s.list.iter().map(|c| c.place.1).collect::<Vec<_>>();
        let mut all = of(&mut (0..100));
        all.merge(Sample::default());
        let mut parts = of(&mut (60..100));
        parts.merge(of(&mut (0..30)));
        parts.merge(of(&mut (30..60)));
        assert_eq!(shown(&all), shown(&parts));
        assert_eq!(all.list.len(), 12);
    }

    #[test]
    fn texts() {
        let mut t = Texts::default();
        t.add("aab", 2);
        t.add("", 1);
        assert_eq!((t.count, t.min, t.max, t.total), (3, 3, 3, 6));
        assert_eq!(t.spread()[0], ('a', 4.0 / 6.0));
        assert!((t.entropy() - 0.918_295_834).abs() < 1e-9);
        assert_eq!(Texts::default().entropy(), 0.0);
    }
}
