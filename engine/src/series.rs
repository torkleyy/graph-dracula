//! Values of one channel plus a min/max pyramid, so that both drawing and
//! auto-ranging cost O(pixels) instead of O(rows).

use std::{ops::Range, sync::Arc};

const BLOCK: usize = 32;
const FANOUT: usize = 16;

type MinMax = (f64, f64);
const EMPTY: MinMax = (f64::INFINITY, f64::NEG_INFINITY);

pub struct Series {
    pub values: Arc<Vec<f64>>,
    levels: Vec<Vec<MinMax>>,
    pub range: MinMax,
    /// How many values there are, and how many of them stand between empty cells.
    valid: usize,
    alone: usize,
    /// Most samples stand alone between empty cells, as in logs that write each
    /// channel at its own rate. Lines then bridge the empty cells.
    pub sparse: bool,
}

fn fold(values: &[f64]) -> MinMax {
    // f64::min/max ignore NaN. An infinite value has no place on an axis and would hide the others.
    let finite = |v: f64| if v.is_finite() { v } else { f64::NAN };
    values.iter().map(|v| finite(*v)).fold(EMPTY, |(lo, hi), v| (lo.min(v), hi.max(v)))
}

fn join(blocks: &[MinMax]) -> MinMax {
    blocks.iter().fold(EMPTY, |a, b| (a.0.min(b.0), a.1.max(b.1)))
}

impl Series {
    pub fn new(values: Arc<Vec<f64>>) -> Self {
        let mut levels = vec![values.chunks(BLOCK).map(fold).collect::<Vec<_>>()];
        while levels.last().is_some_and(|l| l.len() > FANOUT) {
            let next = levels.last().unwrap().chunks(FANOUT).map(join).collect();
            levels.push(next);
        }
        let range = join(levels.last().unwrap());
        let valid = values.iter().filter(|v| !v.is_nan()).count();
        let mut alone = (valid == 1) as usize;
        if valid < values.len() {
            let empty = |i: usize| values.get(i).is_none_or(|v| v.is_nan());
            let edges =
                [0, values.len() - 1].into_iter().filter(|i| !empty(*i) && empty(i.wrapping_sub(1)) && empty(i + 1));
            let inner = values.windows(3).filter(|w| !w[1].is_nan() & w[0].is_nan() & w[2].is_nan());
            alone = inner.count() + edges.count();
        }
        Self { sparse: valid > 1 && alone * 2 > valid, values, levels, range, valid, alone }
    }

    /// Goes on with `values`, of which the first `from` are those from before.
    pub fn grow(&mut self, values: Arc<Vec<f64>>, from: usize) {
        let empty = |i: usize| values.get(i).is_none_or(|v| v.is_nan());
        let alone = |i: usize| !empty(i) && empty(i.wrapping_sub(1)) && empty(i + 1);
        // What was the last value may have a neighbour now.
        if from > 0 && !empty(from - 1) && empty((from - 1).wrapping_sub(1)) {
            self.alone -= 1;
        }
        self.alone += (from.saturating_sub(1)..values.len()).filter(|i| alone(*i)).count();
        self.valid += values[from..].iter().filter(|v| !v.is_nan()).count();
        self.sparse = self.valid > 1 && self.alone * 2 > self.valid;

        let mut keep = from / BLOCK;
        self.levels[0].truncate(keep);
        self.levels[0].extend(values[keep * BLOCK..].chunks(BLOCK).map(fold));
        for i in 1.. {
            let (below, above) = self.levels.split_at_mut(i);
            let below = &below[i - 1];
            keep /= FANOUT;
            match above.first_mut() {
                Some(level) => {
                    level.truncate(keep);
                    level.extend(below[keep * FANOUT..].chunks(FANOUT).map(join));
                }
                None if below.len() > FANOUT => {
                    let next = below.chunks(FANOUT).map(join).collect();
                    self.levels.push(next);
                }
                None => break,
            }
        }
        self.range = join(self.levels.last().unwrap());
        self.values = values;
    }

    /// Min and max of the finite values in `lo..hi`, or `(inf, -inf)`.
    pub fn min_max(&self, lo: usize, hi: usize) -> MinMax {
        let hi = hi.min(self.values.len());
        if lo >= hi {
            return EMPTY;
        }
        let (mut a, mut b) = (lo.div_ceil(BLOCK), hi / BLOCK);
        if a >= b {
            return fold(&self.values[lo..hi]);
        }
        let mut out = join(&[fold(&self.values[lo..a * BLOCK]), fold(&self.values[b * BLOCK..hi])]);
        for (i, level) in self.levels.iter().enumerate() {
            let (up_a, up_b) = (a.div_ceil(FANOUT), b / FANOUT);
            if up_a >= up_b || i + 1 == self.levels.len() {
                return join(&[out, join(&level[a..b])]);
            }
            out = join(&[out, join(&level[a..up_a * FANOUT]), join(&level[up_b * FANOUT..b])]);
            (a, b) = (up_a, up_b);
        }
        out
    }

    /// Short stretches of rows, each with its lowest and highest finite value, or `(inf, -inf)`.
    pub fn blocks(&self) -> impl Iterator<Item = (Range<usize>, MinMax)> {
        let rows = |b: usize| b * BLOCK..((b + 1) * BLOCK).min(self.values.len());
        self.levels[0].iter().enumerate().map(move |(b, range)| (rows(b), *range))
    }

    /// The first row in `rows` with a finite value. Blocks without one are skipped at once.
    pub fn first_finite(&self, rows: Range<usize>) -> Option<usize> {
        let mut i = rows.start;
        while i < rows.end {
            if i.is_multiple_of(BLOCK) && self.levels[0][i / BLOCK] == EMPTY {
                i += BLOCK;
            } else if self.values[i].is_finite() {
                return Some(i);
            } else {
                i += 1;
            }
        }
        None
    }

    /// The last row in `rows` with a finite value.
    pub fn last_finite(&self, rows: Range<usize>) -> Option<usize> {
        let mut end = rows.end;
        while end > rows.start {
            if end.is_multiple_of(BLOCK) && self.levels[0][end / BLOCK - 1] == EMPTY {
                end -= BLOCK;
            } else if self.values[end - 1].is_finite() {
                return Some(end - 1);
            } else {
                end -= 1;
            }
        }
        None
    }

    /// Like `min_max`, but without values that are far away from nearly all others.
    pub fn usual(&self, lo: usize, hi: usize) -> MinMax {
        const SAMPLES: usize = 4096;
        let all = self.min_max(lo, hi);
        let part = &self.values[lo.min(self.values.len())..hi.min(self.values.len())];
        let mut some: Vec<f64> = part.iter().step_by(part.len() / SAMPLES + 1).copied().collect();
        some.retain(|v| v.is_finite());
        some.sort_unstable_by(f64::total_cmp);
        let at = |q: f64| some.get(((some.len() as f64 - 1.0) * q).round() as usize).copied();
        let (Some(low), Some(high)) = (at(0.05), at(0.95)) else { return all };
        let wide = (high - low) * 2.0;
        if wide == 0.0 || (all.0 >= low - wide && all.1 <= high + wide) {
            return all;
        }
        let usual = |v: f64| if (low - wide..=high + wide).contains(&v) { v } else { f64::NAN };
        // The blocks have the extremes that the samples missed, as long as no outlier covers them.
        let blocks = lo.div_ceil(BLOCK)..(hi.min(self.values.len()) / BLOCK).max(lo.div_ceil(BLOCK));
        let blocks = self.levels[0][blocks].iter().flat_map(|b| [b.0, b.1]);
        some.iter().copied().chain(blocks).map(usual).fold(EMPTY, |(lo, hi), v| (lo.min(v), hi.max(v)))
    }

    /// The value in force at row `i`: the last non-empty one for sparse channels.
    pub fn at(&self, i: usize) -> f64 {
        self.held(i).map_or(f64::NAN, |i| self.values[i])
    }

    /// The row that the value at row `i` comes from.
    pub fn held(&self, i: usize) -> Option<usize> {
        let first = if self.sparse { i.saturating_sub(99_999) } else { i };
        (first..(i + 1).min(self.values.len())).rev().find(|i| !self.values[*i].is_nan())
    }
}

#[cfg(test)]
impl Series {
    /// Makes every block look as if it could have any value.
    pub fn forget_blocks(&mut self) {
        self.levels[0].fill((-1e9, 1e9));
    }
}

/// Fills empty cells with the last value.
pub fn hold(values: &[f64]) -> Vec<f64> {
    let mut last = f64::NAN;
    let next = |v: &f64| {
        last = if v.is_nan() { last } else { *v };
        last
    };
    values.iter().map(next).collect()
}

/// The bits of a register that was read as a number.
pub fn register(v: f64) -> u64 {
    if v < 0.0 { v as i64 as u64 } else { v as u64 }
}

/// Run-length encoding for lanes (bits and states).
#[derive(Default)]
pub struct Runs {
    pub start: Vec<u32>,
    pub value: Vec<f64>,
}

impl Runs {
    /// `map` turns a row and its value into what the lane shows.
    pub fn new(values: &[f64], sparse: bool, map: impl Fn(usize, f64) -> f64) -> Self {
        let mut runs = Self::default();
        runs.grow(values, 0, sparse, map);
        runs
    }

    /// Goes on with the values from row `from` on.
    pub fn grow(&mut self, values: &[f64], from: usize, sparse: bool, map: impl Fn(usize, f64) -> f64) {
        let mut last = self.value.last().copied().unwrap_or(f64::INFINITY);
        for (i, &raw) in values.iter().enumerate().skip(from) {
            let v = if raw.is_nan() { raw } else { map(i, raw) };
            if v == last || (v.is_nan() && (last.is_nan() || sparse)) {
                continue;
            }
            self.start.push(i as u32);
            self.value.push(v);
            last = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_max_matches_a_scan() {
        let mut seed = 7u64;
        let mut next = || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize
        };
        let values: Vec<f64> = (0..20_011)
            .map(|_| match next() % 90 {
                0..10 => f64::NAN,
                10 => f64::INFINITY,
                11 => f64::NEG_INFINITY,
                _ => (next() % 100_000) as f64 - 5e4,
            })
            .collect();
        let s = Series::new(Arc::new(values.clone()));
        assert_eq!(s.range, fold(&values));
        assert!(s.range.0 >= -5e4 && s.range.1 < 5e4);
        for _ in 0..5000 {
            let (a, b) = (next() % 20_050, next() % 20_050);
            let (lo, hi) = (a.min(b), a.max(b));
            let want = fold(&values[lo.min(20_011)..hi.min(20_011)]);
            assert_eq!(s.min_max(lo, hi), want, "{lo}..{hi}");
        }
    }

    #[test]
    fn growing_is_like_starting_over() {
        let value = |i: usize| match i {
            _ if i % 7 == 3 || (900..1000).contains(&i) => f64::NAN,
            1500..1700 if i.is_multiple_of(2) => f64::NAN,
            _ => (i * 7919 % 1000) as f64,
        };
        let all: Vec<f64> = (0..9000).map(value).collect();
        let mut s = Series::new(Arc::new(all[..1].to_vec()));
        let mut runs = Runs::new(&all[..1], false, |_, v| (v / 300.0).floor());
        let mut from = 1;
        for step in [1, 1, 2, 28, 1, 30, 400, 48, 1, 511, 513, 3000, 5, 4458].into_iter().cycle() {
            let to = (from + step).min(all.len());
            s.grow(Arc::new(all[..to].to_vec()), from);
            runs.grow(&all[..to], from, false, |_, v| (v / 300.0).floor());
            let new = Series::new(Arc::new(all[..to].to_vec()));
            assert_eq!((&s.levels, s.range), (&new.levels, new.range), "{to}");
            assert_eq!((s.valid, s.alone, s.sparse), (new.valid, new.alone, new.sparse), "{to}");
            from = to;
            if to == all.len() {
                break;
            }
        }
        let new = Runs::new(&all, false, |_, v| (v / 300.0).floor());
        assert_eq!(runs.start, new.start);
    }

    #[test]
    fn finds_the_values_between_empty_cells() {
        let mut values = vec![f64::NAN; 1000];
        (values[70], values[71], values[500], values[999]) = (1.0, 2.0, f64::INFINITY, 3.0);
        let s = Series::new(Arc::new(values.clone()));
        for lo in 0..=1000 {
            for hi in (lo..=1000).step_by(7).chain([1000]) {
                let first = (lo..hi).find(|i| values[*i].is_finite());
                let last = (lo..hi).rev().find(|i| values[*i].is_finite());
                assert_eq!((s.first_finite(lo..hi), s.last_finite(lo..hi)), (first, last), "{lo}..{hi}");
            }
        }
    }

    #[test]
    fn outliers_are_told_from_the_usual_values() {
        let wave = |i: usize| (i as f64 * 0.01).sin() * 10.0;
        let of = |f: &dyn Fn(usize) -> f64| Series::new(Arc::new((0..50_000).map(f).collect())).usual(0, 50_000);
        let close = |a: MinMax, b: MinMax| (a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01;
        assert!(close(of(&wave), (-10.0, 10.0)));
        assert!(close(of(&|i| if i % 5000 == 77 { -3276.8 } else { wave(i) }), (-10.0, 10.0)));
        // A step that lasts is no outlier, and neither is a moderate peak.
        assert!(close(of(&|i| if i > 45_000 { 300.0 } else { wave(i) }), (-10.0, 300.0)));
        assert!(close(of(&|i| if i == 77 { 25.0 } else { wave(i) }), (-10.0, 25.0)));
        assert_eq!(of(&|i| if i == 77 { 5.0 } else { 0.0 }), (0.0, 5.0));
        assert_eq!(of(&|_| f64::NAN), EMPTY);
    }

    #[test]
    fn sparse_channels_hold_their_value() {
        let n = f64::NAN;
        let s = Series::new(Arc::new(vec![1.0, n, n, 2.0, n, n, 3.0, n]));
        assert!(s.sparse);
        assert_eq!(s.at(5), 2.0);
        let r = Runs::new(&s.values, true, |_, v| v);
        assert_eq!(r.start, [0, 3, 6]);
        assert!(!Series::new(Arc::new(vec![1.0, 2.0, n, n, 2.0, 3.0])).sparse);
    }
}
