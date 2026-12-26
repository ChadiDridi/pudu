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

/// Quantiles from logarithmic bins (DDSketch): at most 1% relative error on the value.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Quantiles {
    /// Bin number to count, for the positive and the negative values.
    bins: [FxHashMap<i32, u64>; 2],
    zero: u64,
    count: u64,
    min: f64,
    max: f64,
}

const GAMMA: f64 = 1.02;

impl Quantiles {
    pub fn add(&mut self, v: f64) {
        if self.count == 0 {
            (self.min, self.max) = (v, v);
        }
        self.count += 1;
        self.min = self.min.min(v);
        self.max = self.max.max(v);
        if v.abs() < 1e-9 {
            self.zero += 1;
        } else {
            let bin = (v.abs().ln() / GAMMA.ln()).ceil() as i32;
            *self.bins[usize::from(v < 0.0)].entry(bin).or_default() += 1;
        }
    }

    pub fn merge(&mut self, o: Quantiles) {
        if o.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = o;
            return;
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
        let below: u64 =
            self.list().iter().filter(|x| x.0 <= v + v.abs() * (GAMMA - 1.0) / 2.0).map(|x| x.1).sum();
        Some(100.0 * below as f64 / self.count as f64)
    }

    /// The median of the distances from the median.
    pub fn deviation(&self) -> Option<f64> {
        let m = self.at(&[50.0])[0]?;
        let mut d = Quantiles::default();
        for (v, n) in self.list() {
            let one = (v - m).abs();
            d.add(one);
            // The rest of the values in the same bin.
            let more = n - 1;
            d.count += more;
            match one {
                x if x < 1e-9 => d.zero += more,
                x => *d.bins[0].entry((x.ln() / GAMMA.ln()).ceil() as i32).or_default() += more,
            }
        }
        d.at(&[50.0])[0]
    }

    /// Values at the given percents, `None` without data.
    pub fn at(&self, percents: &[f64]) -> Vec<Option<f64>> {
        if self.count == 0 {
            return vec![None; percents.len()];
        }
        let value = |bin: i32| 2.0 * GAMMA.powi(bin) / (GAMMA + 1.0);
        let mut all: Vec<(f64, u64)> = self.bins[0].iter().map(|(&b, &n)| (value(b), n)).collect();
        all.extend(self.bins[1].iter().map(|(&b, &n)| (-value(b), n)));
        all.push((0.0, self.zero));
        all.sort_by(|a, b| a.0.total_cmp(&b.0));
        let pick = |p: f64| {
            let rank = p / 100.0 * (self.count - 1) as f64;
            let mut seen = 0;
            for &(v, n) in &all {
                seen += n;
                if n > 0 && seen as f64 > rank {
                    return v.clamp(self.min, self.max);
                }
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
        assert_eq!((v[0], v[3]), (Some(1.0), Some(1000.0)));
        assert!((v[1].unwrap() - 500.0).abs() < 6.0);
        assert!((v[2].unwrap() - 990.0).abs() < 11.0);
        assert_eq!(Quantiles::default().at(&[50.0]), vec![None]);
    }
}
