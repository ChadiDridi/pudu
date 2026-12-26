//! Mergeable summaries for the `cardinality` and `percentiles` aggregations.

use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};

/// Distinct count: exact up to `EXACT` values, then HyperLogLog with 2^14 registers (0.8% error).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Distinct {
    Exact(FxHashSet<u64>),
    Hll(Box<[u8]>),
}

const EXACT: usize = 2048;
const P: u32 = 14;

/// Spreads the bits of a value; HyperLogLog needs a good hash. (MurmurHash3 finalizer.)
pub fn mix(mut h: u64) -> u64 {
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

/// FNV-1a, stable across segments and restarts.
pub fn hash_bytes(b: &[u8]) -> u64 {
    mix(b.iter().fold(0xcbf2_9ce4_8422_2325, |h, &x| (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)))
}

fn add_hll(r: &mut [u8], h: u64) {
    let i = (h >> (64 - P)) as usize;
    let rank = ((h << P) | (1 << (P - 1))).leading_zeros() as u8 + 1;
    r[i] = r[i].max(rank);
}

impl Default for Distinct {
    fn default() -> Self {
        Distinct::Exact(FxHashSet::default())
    }
}

impl Distinct {
    pub fn add(&mut self, h: u64) {
        match self {
            Distinct::Exact(s) => {
                s.insert(h);
                if s.len() > EXACT {
                    self.promote();
                }
            }
            Distinct::Hll(r) => add_hll(r, h),
        }
    }

    fn promote(&mut self) {
        if let Distinct::Exact(s) = self {
            let mut r = vec![0u8; 1 << P].into_boxed_slice();
            s.iter().for_each(|&h| add_hll(&mut r, h));
            *self = Distinct::Hll(r);
        }
    }

    pub fn merge(&mut self, o: Distinct) {
        match o {
            Distinct::Exact(s) => s.into_iter().for_each(|h| self.add(h)),
            Distinct::Hll(b) => {
                self.promote();
                if let Distinct::Hll(a) = self {
                    a.iter_mut().zip(b.iter()).for_each(|(x, y)| *x = (*x).max(*y));
                }
            }
        }
    }

    pub fn estimate(&self) -> u64 {
        match self {
            Distinct::Exact(s) => s.len() as u64,
            Distinct::Hll(r) => {
                let m = r.len() as f64;
                let sum: f64 = r.iter().map(|&x| (-f64::from(x)).exp2()).sum();
                let e = 0.7213 / (1.0 + 1.079 / m) * m * m / sum;
                let zeros = r.iter().filter(|&&x| x == 0).count() as f64;
                if e <= 2.5 * m && zeros > 0.0 {
                    (m * (m / zeros).ln()) as u64
                } else {
                    e as u64
                }
            }
        }
    }
}

/// Quantiles of numbers: exact as long as there are few different ones, and otherwise from logarithmic
/// bins (DDSketch) with at most 1% relative error on the value, and usually far less.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Quantiles {
    /// Values that are not counted yet.
    few: Vec<f64>,
    /// Every value with how often it was there, in order. Empty as soon as there are bins.
    known: Vec<(f64, u64)>,
    /// Bin number to count, for the positive and the negative values.
    bins: [FxHashMap<i32, u64>; 2],
    zero: u64,
    count: u64,
    min: f64,
    max: f64,
}

const GAMMA: f64 = 1.01;
const FEW: usize = 2048;

/// In order, and each value once.
fn counted(mut l: Vec<(f64, u64)>) -> Vec<(f64, u64)> {
    l.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    l.dedup_by(|b, a| {
        let same = a.0 == b.0;
        a.1 += if same { b.1 } else { 0 };
        same
    });
    l
}

impl Quantiles {
    pub fn add(&mut self, v: f64) {
        if self.count == 0 {
            (self.min, self.max) = (v, v);
        }
        self.count += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        if !self.exact() {
            return self.bin(v, 1);
        }
        self.few.push(v);
        if self.few.len() >= FEW {
            self.settle();
        }
    }

    fn bin(&mut self, v: f64, times: u64) {
        if v.abs() < 1e-9 {
            self.zero += times;
        } else {
            let bin = (v.abs().ln() / GAMMA.ln()).ceil() as i32;
            *self.bins[usize::from(v < 0.0)].entry(bin).or_default() += times;
        }
    }

    /// Counts the values, and puts them into bins if too many of them are different.
    fn settle(&mut self) {
        self.known = self.list();
        self.few.clear();
        if self.known.len() > FEW / 2 {
            self.sort_out();
        }
    }

    /// Puts the values that are known into bins.
    fn sort_out(&mut self) {
        std::mem::take(&mut self.few).into_iter().for_each(|v| self.bin(v, 1));
        std::mem::take(&mut self.known).into_iter().for_each(|(v, n)| self.bin(v, n));
    }

    /// Whether all values are known.
    fn exact(&self) -> bool {
        self.zero == 0 && self.bins.iter().all(FxHashMap::is_empty)
    }

    pub fn merge(&mut self, mut o: Quantiles) {
        if o.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = o;
            return;
        }
        if self.exact() && o.exact() {
            self.few.append(&mut o.few);
            self.known.append(&mut o.known);
            if self.few.len() + self.known.len() >= FEW {
                self.settle();
            }
        } else {
            self.sort_out();
            o.sort_out();
        }
        for (a, b) in self.bins.iter_mut().zip(o.bins) {
            for (k, n) in b {
                *a.entry(k).or_default() += n;
            }
        }
        self.zero += o.zero;
        self.count += o.count;
        self.min = self.min.min(o.min);
        self.max = self.max.max(o.max);
    }

    /// Every value seen with how often, in order.
    fn list(&self) -> Vec<(f64, u64)> {
        if self.exact() {
            return counted(self.few.iter().map(|v| (*v, 1)).chain(self.known.iter().copied()).collect());
        }
        let value = |bin: i32| {
            (2.0 * GAMMA.powi(bin) / (GAMMA + 1.0))
                .clamp(-self.min.abs().max(self.max.abs()), self.min.abs().max(self.max.abs()))
        };
        let mut all: Vec<(f64, u64)> = self.bins[0].iter().map(|(&b, &n)| (value(b), n)).collect();
        all.extend(self.bins[1].iter().map(|(&b, &n)| (-value(b), n)));
        all.push((0.0, self.zero));
        all.retain(|x| x.1 > 0);
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        all
    }

    /// How many percent of the values are not larger.
    pub fn rank(&self, v: f64) -> Option<f64> {
        if self.count == 0 {
            return None;
        }
        if v >= self.max {
            return Some(100.0);
        }
        if v < self.min {
            return Some(0.0);
        }
        // Values in the bin of `v` cannot be told apart from it.
        let near = if self.exact() { 0.0 } else { v.abs() * (GAMMA - 1.0) / 2.0 };
        let below: u64 = self.list().iter().filter(|x| x.0 <= v + near).map(|x| x.1).sum();
        Some(100.0 * below as f64 / self.count as f64)
    }

    /// The median of the distances from the median.
    pub fn deviation(&self) -> Option<f64> {
        let m = self.at(&[50.0])[0]?;
        let mut d = Quantiles::default();
        if self.exact() {
            d.known = counted(self.list().into_iter().map(|(v, n)| ((v - m).abs(), n)).collect());
            d.count = self.count;
            return d.at(&[50.0])[0];
        }
        d.min = f64::INFINITY;
        for (v, n) in self.list() {
            let one = (v - m).abs();
            d.count += n;
            (d.min, d.max) = (d.min.min(one), d.max.max(one));
            d.bin(one, n);
        }
        d.at(&[50.0])[0]
    }

    /// What a box plot shows: the ends, the quartiles, and the last values that are not further than one
    /// and a half times the box away from it.
    pub fn boxes(&self) -> Option<[f64; 7]> {
        let l: Option<Vec<f64>> = self.at(&[25.0, 50.0, 75.0]).into_iter().collect();
        let l = l?;
        let far = (l[2] - l[0]) * 1.5;
        let (low, high) = (l[0] - far, l[2] + far);
        let all = self.list();
        let lower = all.iter().map(|x| x.0).find(|v| *v >= low).unwrap_or(self.min);
        let upper = all.iter().rev().map(|x| x.0).find(|v| *v <= high).unwrap_or(self.max);
        let lower = if self.min >= low { self.min } else { lower };
        let upper = if self.max <= high { self.max } else { upper };
        Some([self.min, self.max, l[0], l[1], l[2], lower, upper])
    }

    /// Values at the given percents, `None` without data.
    pub fn at(&self, percents: &[f64]) -> Vec<Option<f64>> {
        if self.count == 0 {
            return vec![None; percents.len()];
        }
        if self.exact() {
            let l = self.list();
            let ends: Vec<u64> = l
                .iter()
                .scan(0, |n, x| {
                    *n += x.1;
                    Some(*n)
                })
                .collect();
            let nth = |i: f64| l[ends.partition_point(|n| *n <= i as u64).min(l.len() - 1)].0;
            let pick = |p: f64| {
                let rank = p.clamp(0.0, 100.0) / 100.0 * (self.count - 1) as f64;
                let (a, b) = (nth(rank.floor()), nth(rank.ceil()));
                a + (b - a) * rank.fract()
            };
            return percents.iter().map(|p| Some(pick(*p))).collect();
        }
        // Where each bin begins and ends.
        let ends = |bin: i32| (GAMMA.powi(bin - 1), GAMMA.powi(bin));
        let mut all: Vec<(f64, f64, u64)> =
            self.bins[0].iter().map(|(&b, &n)| (ends(b).0, ends(b).1, n)).collect();
        all.extend(self.bins[1].iter().map(|(&b, &n)| (-ends(b).1, -ends(b).0, n)));
        all.push((0.0, 0.0, self.zero));
        all.retain(|x| x.2 > 0);
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let pick = |p: f64| {
            let rank = p / 100.0 * (self.count - 1) as f64;
            let mut seen = 0.0;
            for &(lo, hi, n) in &all {
                let n = n as f64;
                if seen + n > rank {
                    // As if the values were spread evenly in the bin.
                    let v = lo + (hi - lo) * (rank - seen + 0.5).min(n) / n;
                    return v.clamp(self.min, self.max);
                }
                seen += n;
            }
            self.max
        };
        percents
            .iter()
            .map(|&p| {
                Some(if p <= 0.0 {
                    self.min
                } else if p >= 100.0 {
                    self.max
                } else {
                    pick(p)
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct() {
        let (mut a, mut b) = (Distinct::default(), Distinct::default());
        (0..60_000u64).for_each(|i| a.add(mix(i)));
        (50_000..100_000u64).for_each(|i| b.add(mix(i)));
        a.merge(b);
        let e = a.estimate() as f64;
        assert!((e - 100_000.0).abs() < 3_000.0, "{e}");
        let mut c = Distinct::default();
        (0..100u64).for_each(|i| c.add(mix(i % 10)));
        assert_eq!(c.estimate(), 10);
    }

    #[test]
    fn quantiles() {
        let (mut a, mut b) = (Quantiles::default(), Quantiles::default());
        (1..=500).for_each(|i| a.add(f64::from(i)));
        (501..=1000).for_each(|i| b.add(f64::from(i)));
        a.merge(b);
        let v = a.at(&[0.0, 50.0, 99.0, 100.0]);
        assert_eq!(v, [Some(1.0), Some(500.5), Some(990.01), Some(1000.0)]);
        assert_eq!((a.deviation(), a.rank(250.0)), (Some(250.0), Some(25.0)));
        assert_eq!(a.boxes(), Some([1.0, 1000.0, 250.75, 500.5, 750.25, 1.0, 1000.0]));
        assert_eq!(Quantiles::default().at(&[50.0]), vec![None]);
        assert_eq!(Quantiles::default().boxes(), None);
        // More than are kept one by one, whether they come alone or together.
        let mut b = a.clone();
        (1001..=5000).for_each(|i| a.add(f64::from(i)));
        let mut c = Quantiles::default();
        (1001..=2500).for_each(|i| c.add(f64::from(i)));
        b.merge(c);
        (2501..=5000).for_each(|i| b.add(f64::from(i)));
        for q in [a, b] {
            assert_eq!(q.count, 5000);
            assert_eq!(q.list().iter().map(|x| x.1).sum::<u64>(), 5000);
            let v = q.at(&[0.0, 50.0, 99.0, 100.0]);
            assert_eq!((v[0], v[3]), (Some(1.0), Some(5000.0)));
            assert!((v[1].unwrap() - 2500.5).abs() < 2.0, "{v:?}");
            assert!((v[2].unwrap() - 4950.0).abs() < 2.0, "{v:?}");
            assert!((q.deviation().unwrap() - 1250.0).abs() < 25.0);
        }
        // Few different ones are exact however many there are.
        let mut parts = vec![Quantiles::default(); 3];
        (0..90_000).for_each(|i| parts[i % 3].add([200.0, 404.0, 200.0, 200.0, 500.0][i % 5]));
        let mut q = parts.pop().unwrap();
        parts.into_iter().for_each(|p| q.merge(p));
        assert_eq!((q.count, q.exact()), (90_000, true));
        assert_eq!(q.at(&[1.0, 50.0, 70.0, 99.0]), [200.0, 200.0, 404.0, 500.0].map(Some));
        assert_eq!((q.deviation(), q.rank(404.0)), (Some(0.0), Some(80.0)));
        // Those that come later can be too many.
        (0..3000).for_each(|i| q.add(f64::from(i)));
        assert_eq!((q.count, q.exact()), (93_000, false));
        assert_eq!(q.list().iter().map(|x| x.1).sum::<u64>(), 93_000);
        assert!((q.at(&[50.0])[0].unwrap() - 200.0).abs() < 2.0);
    }
}
