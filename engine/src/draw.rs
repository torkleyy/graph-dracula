//! Turns channel data into pixel geometry. The output size depends on the width
//! of the plot, not on the number of rows.

use crate::{
    numbers::Numbers,
    series::{Runs, Series},
};

/// Position in pixels, and the strength of the segment that ends here.
pub type Point = [f32; 3];

/// Ends a line; no segment is drawn to or from it.
pub const BREAK: Point = [1e30, 1e30, 1.0];

/// Room around the plot that lines are clipped to, so that caps never show.
const MARGIN: f64 = 32.0;

/// Maps x values to pixels and knows which rows are visible.
pub struct XMap<'a> {
    pub x: &'a Numbers,
    lo: f64,
    scale: f64,
    pub width: f64,
    /// Visible rows, plus one on each side so that lines reach the edges.
    pub first: usize,
    pub last: usize,
    /// First row at or right of each pixel column, if there are many rows per pixel.
    bins: Vec<usize>,
    /// The values of x, unless they never decrease.
    pub curve: Option<&'a Series>,
}

/// The first index in `from..` where `x >= v`, fast when it is close to `guess`.
fn seek(x: &Numbers, from: usize, guess: usize, v: f64) -> usize {
    let guess = guess.clamp(from, x.len());
    // All before `lo` is less than `v`, and nothing from `hi` on is.
    let (mut lo, mut hi, mut jump) = (from, x.len(), 1);
    if x.get(guess).is_some_and(|a| a < v) {
        lo = guess + 1;
        while lo + jump < hi {
            if x.at(lo + jump) < v {
                lo += jump + 1;
                jump *= 2;
            } else {
                hi = lo + jump;
            }
        }
    } else {
        hi = guess;
        while lo + jump < hi {
            if x.at(hi - jump) < v {
                lo = hi - jump + 1;
            } else {
                hi -= jump;
                jump *= 2;
            }
        }
    }
    x.partition_point(lo..hi, |a| a < v)
}

/// The rows within a part of an x axis that never decreases, plus one on each side.
pub fn rows_in(x: &Numbers, view: (f64, f64)) -> (usize, usize) {
    let from = x.partition_point(0..x.len(), |v| v < view.0);
    let to = x.partition_point(from..x.len(), |v| v <= view.1);
    (from.saturating_sub(1), (to + 1).min(x.len()))
}

impl<'a> XMap<'a> {
    pub fn new(x: &'a Numbers, view: (f64, f64), width: u32, curve: Option<&'a Series>) -> Self {
        let width = width.max(1) as f64;
        let (lo, scale) = (view.0, width / (view.1 - view.0));
        let (first, last) = if curve.is_some() { (0, x.len()) } else { rows_in(x, view) };
        let mut bins = Vec::new();
        if curve.is_none() && last - first > width as usize * 4 {
            bins.reserve(width as usize + 1);
            // Most samples are evenly spaced, so a column likely has as many rows as the one before.
            let (mut before, mut at) = (first, first);
            for c in 0..=width as usize {
                let next = seek(x, at, at + (at - before), lo + c as f64 / scale).min(last);
                (before, at) = (at, next);
                bins.push(at);
            }
            bins[0] = first;
            bins[width as usize] = last;
        }
        Self { x, lo, scale, width, first, last, bins, curve }
    }

    pub fn px(&self, v: f64) -> f64 {
        (v - self.lo) * self.scale
    }

    /// The row closest to a pixel position.
    pub fn nearest(&self, px: f64) -> Option<usize> {
        let v = self.lo + px / self.scale;
        if self.curve.is_some() {
            let all = self.x.iter().enumerate().filter(|(_, x)| !x.is_nan());
            return all.map(|(i, x)| (i, (x - v).abs())).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i);
        }
        let i = self.x.partition_point(0..self.x.len(), |a| a < v);
        let before = i.checked_sub(1).filter(|b| i >= self.x.len() || v - self.x.at(*b) < self.x.at(i) - v);
        before.or((i < self.x.len()).then_some(i))
    }

    pub fn sparse_samples(&self, spacing: f64) -> bool {
        self.curve.is_none() && ((self.last - self.first) as f64) * spacing < self.width
    }
}

struct Pen<'a> {
    out: &'a mut Vec<Point>,
    size: (f64, f64),
    step: bool,
    last: Option<(f64, f64)>,
    /// The last output point is `last`, so a segment can continue from it.
    joined: bool,
    lonely: bool,
}

impl Pen<'_> {
    fn to(&mut self, x: f64, y: f64) {
        if let Some((_, ly)) = self.last.filter(|l| self.step && l.1 != y) {
            self.segment(x, ly);
        }
        self.segment(x, y);
    }

    fn segment(&mut self, x: f64, y: f64) {
        let Some(from) = self.last.replace((x, y)) else {
            self.lonely = true;
            return;
        };
        self.lonely = false;
        let Some((a, b)) = clip(from, (x, y), self.size) else {
            self.joined = false;
            return;
        };
        let p = |(x, y): (f64, f64)| [x as f32, y as f32, 1.0];
        if !self.joined || a != from {
            self.out.extend([BREAK, p(a)]);
        } else if let [.., q, r] = self.out[..]
            && q[1] == r[1]
            && r[1] == b.1 as f32
            && q[0] <= r[0]
            && r[0] <= b.0 as f32
        {
            // Extend a horizontal run instead of adding to it.
            self.out.pop();
        }
        self.out.push(p(b));
        self.joined = b == (x, y);
    }

    fn lift(&mut self) {
        if let Some((x, y)) = self.last.take().filter(|_| self.lonely)
            && clip((x, y), (x, y), self.size).is_some()
        {
            // A sample without neighbours becomes a dot.
            self.out.extend([BREAK, [x as f32, y as f32, 1.0], [x as f32, y as f32, 1.0]]);
        }
        self.joined = false;
        self.lonely = false;
    }
}

/// Liang–Barsky against the plot plus its margin.
fn clip(a: (f64, f64), b: (f64, f64), size: (f64, f64)) -> Option<((f64, f64), (f64, f64))> {
    let inside = |p: (f64, f64)| p.0 >= -MARGIN && p.0 <= size.0 + MARGIN && p.1 >= -MARGIN && p.1 <= size.1 + MARGIN;
    if inside(a) && inside(b) {
        return Some((a, b));
    }
    let (d, mut t0, mut t1) = ((b.0 - a.0, b.1 - a.1), 0.0f64, 1.0f64);
    for (p, q) in
        [(-d.0, a.0 + MARGIN), (d.0, size.0 + MARGIN - a.0), (-d.1, a.1 + MARGIN), (d.1, size.1 + MARGIN - a.1)]
    {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else if p < 0.0 {
            t0 = t0.max(q / p);
        } else {
            t1 = t1.min(q / p);
        }
    }
    let at = |t: f64| (a.0 + d.0 * t, a.1 + d.1 * t);
    (t0 <= t1).then(|| (if t0 > 0.0 { at(t0) } else { a }, if t1 < 1.0 { at(t1) } else { b }))
}

/// Appends the line of a channel. With many rows per pixel only the first, lowest,
/// highest and last value of each pixel column are kept, which looks the same. Infinite values leave a gap.
pub fn line(out: &mut Vec<Point>, m: &XMap, s: &Series, y: (f64, f64), height: f64, step: bool) {
    let scale = height / (y.1 - y.0);
    let py = |v: f64| (y.1 - v) * scale;
    let mut pen = Pen { out, size: (m.width, height), step, last: None, joined: false, lonely: false };
    let v = &*s.values;
    if let Some(curve) = m.curve {
        let filled = |i: usize| v.at(i).is_finite() && !m.x.at(i).is_nan();
        let mut put = |i: usize| {
            if !filled(i) {
                return pen.lift();
            }
            let (a, b) = (m.px(m.x.at(i)), py(v.at(i)));
            if pen.last.is_none_or(|(la, lb)| (la - a).abs() + (lb - b).abs() > 0.5) {
                pen.segment(a, b);
            }
        };
        let seen = |from: f64, to: f64, size: f64| to >= -MARGIN && from <= size + MARGIN;
        for ((rows, xs), (_, ys)) in curve.blocks().zip(s.blocks()) {
            let (left, right, top, bottom) = (m.px(xs.0), m.px(xs.1), py(ys.1), py(ys.0));
            let ends = [rows.start, rows.end - 1];
            // What lies beyond one edge of the plot, or within a pixel, needs no more than its ends.
            let hidden = !seen(left, right, m.width) || !seen(top, bottom, height);
            if hidden || (right - left + bottom - top <= 0.5 && ends.iter().all(|i| filled(*i))) {
                ends.into_iter().for_each(&mut put);
            } else {
                rows.for_each(&mut put);
            }
        }
    } else if m.bins.is_empty() {
        // Sparse channels start from the value before the view.
        let before = || s.last_finite(0..(m.first + 1).min(v.len())).unwrap_or(0);
        let first = if s.sparse { before() } else { m.first };
        for i in first..m.last {
            let y = v.at(i);
            if y.is_finite() {
                pen.to(m.px(m.x.at(i)), py(y));
            } else if !s.sparse {
                pen.lift();
            }
        }
        if s.sparse
            && let Some(i) = s.first_finite(m.last..v.len())
        {
            pen.to(m.px(m.x.at(i)), py(v.at(i)));
        }
    } else {
        for (c, w) in m.bins.windows(2).enumerate() {
            let (a, b) = (w[0], w[1]);
            if a >= b {
                continue;
            }
            let (lo, hi) = s.min_max(a, b);
            if lo > hi {
                if !s.sparse {
                    pen.lift();
                }
                continue;
            }
            let (first, last) = (s.first_finite(a..b).unwrap_or(a), s.last_finite(a..b).unwrap_or(a));
            let (from, to, left) = (v.at(first), v.at(last), m.px(m.x.at(first)));
            pen.to(left, py(from));
            if lo < from.min(to) || hi > from.max(to) {
                let mid = (c as f64 + 0.5).max(left);
                let (near, far) = if from - lo < hi - from { (lo, hi) } else { (hi, lo) };
                pen.to(mid, py(near));
                pen.to(mid, py(far));
            }
            if last != first {
                pen.to(m.px(m.x.at(last)), py(to));
            }
        }
    }
    pen.lift();
}

/// Weakens a line where it goes up and down so densely that it would become a solid area
/// and hide the lines behind it. Edges and single spikes keep their full strength.
/// Returns the mean strength.
pub fn fade(points: &mut [Point], width: f64, thickness: f32, ppp: f32) -> f32 {
    let size = 12.0 * ppp;
    let n = (width as f32 / size) as usize + 1;
    let bin = |x: f32| ((x / size).max(0.0) as usize).min(n - 1);
    // Vertical travel and extent of the line in each stretch.
    let mut travel = vec![(0.0f32, f32::MAX, f32::MIN); n];
    for w in points.windows(2) {
        let ([ax, ay, _], [bx, by, _]) = (w[0], w[1]);
        if ax < 1e20 && bx < 1e20 {
            let t = &mut travel[bin((ax + bx) / 2.0)];
            *t = (t.0 + (by - ay).abs(), t.1.min(ay.min(by)), t.2.max(ay.max(by)));
        }
    }
    let smooth = |x: f32, a: f32, b: f32| {
        let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let strength: Vec<f32> = travel
        .iter()
        .map(|(travel, lo, hi)| {
            let extent = (hi - lo).max(1.0);
            let filled = travel * thickness / (size * extent);
            1.0 - 0.62 * smooth(filled, 0.4, 1.1) * smooth(extent, 12.0 * ppp, 60.0 * ppp)
        })
        .collect();
    if strength.iter().all(|s| *s > 0.99) {
        return 1.0;
    }
    for p in points.iter_mut().filter(|p| p[0] < 1e20) {
        let at = (p[0] / size - 0.5).clamp(0.0, (n - 1) as f32);
        let (i, t) = (at as usize, at.fract());
        p[2] = strength[i] * (1.0 - t) + strength[(i + 1).min(n - 1)] * t;
    }
    strength.iter().sum::<f32>() / n as f32
}

/// Appends a dot for every visible sample.
pub fn dots(out: &mut Vec<Point>, m: &XMap, s: &Series, y: (f64, f64), height: f64) {
    let scale = height / (y.1 - y.0);
    for i in m.first..m.last {
        let p = (m.px(m.x.at(i)), (y.1 - s.values.at(i)) * scale);
        if p.1.is_finite() && clip(p, p, (m.width, height)).is_some() {
            let p = [p.0 as f32, p.1 as f32, 1.0];
            out.extend([BREAK, p, p]);
        }
    }
}

pub struct Span {
    pub from: f64,
    pub to: f64,
    /// `None` where several values share a pixel.
    pub value: Option<f64>,
}

/// The visible blocks of a lane. Runs narrower than a pixel are merged.
pub fn spans(m: &XMap, runs: &Runs) -> Vec<Span> {
    let mut out = Vec::new();
    let (start, n) = (&runs.start, runs.start.len());
    let end = m.x.last().map_or(0.0, |x| m.px(x));
    let px = |k: usize| start.get(k).map_or(end, |r| m.px(m.x.at(*r as usize)));
    let mut k = start.partition_point(|r| (*r as usize) <= m.first).saturating_sub(1);
    while k < n && px(k) <= m.width {
        let (from, to) = (px(k), px(k + 1));
        if to - from >= 1.0 || k + 1 == n {
            if to >= 0.0 && !runs.value[k].is_nan() {
                out.push(Span { from, to: to.max(from + 1.0), value: Some(runs.value[k]) });
            }
            k += 1;
            continue;
        }
        // Skip every run that also ends within this pixel.
        let (mut lo, mut hi) = (k + 1, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if px(mid) < from + 1.0 { lo = mid + 1 } else { hi = mid }
        }
        let next = (lo - 1).max(k + 1);
        if from >= -1.0 {
            out.push(Span { from, to: from + 1.0, value: None });
        }
        k = next;
    }
    out
}

/// Pixel positions of events: rows where the value changes to something non-empty.
pub fn events(m: &XMap, runs: &Runs) -> Vec<(f64, usize)> {
    let from = runs.start.partition_point(|r| (*r as usize) < m.first);
    let mut out: Vec<(f64, usize)> = Vec::new();
    for k in from..runs.start.len() {
        let p = m.px(m.x.at(runs.start[k] as usize));
        if p > m.width {
            break;
        }
        if p >= 0.0 && !runs.value[k].is_nan() && out.last().is_none_or(|(q, _)| p - q >= 1.0) {
            out.push((p, k));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn wave(n: usize) -> (Vec<f64>, Series) {
        let x: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let y = x.iter().map(|i| (i * 0.37).sin() * 10.0 + if *i as usize == n / 2 { 50.0 } else { 0.0 });
        (x.clone(), Series::new(Arc::new(y.collect())))
    }

    fn run(x: &[f64], s: &Series, view: (f64, f64), step: bool) -> Vec<Point> {
        let x = x.to_vec().into();
        let m = XMap::new(&x, view, 1000, None);
        let mut out = Vec::new();
        line(&mut out, &m, s, (-60.0, 60.0), 400.0, step);
        out
    }

    #[test]
    fn output_is_bounded_and_keeps_spikes() {
        let (x, s) = wave(1_000_000);
        let out = run(&x, &s, (0.0, 999_999.0), false);
        assert!(out.len() < 4100, "{}", out.len());
        let top = out.iter().map(|p| p[1]).fold(f32::MAX, f32::min);
        let want = (60.0 - s.range.1) / 120.0 * 400.0;
        assert!((top as f64 - want).abs() < 0.01, "the single-sample spike must survive");
    }

    #[test]
    fn decimated_columns_match_all_rows() {
        let (x, _) = wave(50_000);
        let all = x.clone().into();
        let m = XMap::new(&all, (100.0, 40_000.0), 1000, None);
        for c in [0usize, 1, 500, 999] {
            let (a, b) = (m.bins[c], m.bins[c + 1]);
            for (i, x) in x.iter().enumerate().take(b).skip(a) {
                let p = m.px(*x);
                let edge = (c == 0 && i == m.first) || (c == 999 && i == m.last - 1);
                assert!(edge || (p >= c as f64 - 1e-6 && p <= c as f64 + 1.0 + 1e-6), "row {i} in column {c}: {p}");
            }
        }
        assert_eq!(m.bins.windows(2).map(|w| w[1] - w[0]).sum::<usize>(), m.last - m.first);
    }

    #[test]
    fn seeks_from_any_guess() {
        // Even at first, then with repeated values and gaps.
        let x: Vec<f64> = (0..300).map(|i| if i < 100 { i as f64 } else { (i / 7 * i / 9) as f64 }).collect();
        assert!(x.is_sorted());
        let all = Numbers::from(x.clone());
        for from in [0, 5, 99, 299, 300] {
            for guess in (0..=310).step_by(3) {
                for v in x.iter().flat_map(|v| [*v, v + 0.5]).chain([-1.0]).step_by(5) {
                    let want = from + x[from..].partition_point(|a| *a < v);
                    assert_eq!(seek(&all, from, guess, v), want, "{v} from {from}, guess {guess}");
                }
            }
        }
    }

    #[test]
    fn gaps_steps_and_dots() {
        let x = [0.0, 1.0, 2.0, 3.0, 4.0, 5.0];
        let n = f64::NAN;
        let s = Series::new(Arc::new(vec![0.0, 0.0, 10.0, n, 5.0, n].into()));
        let out = run(&x, &s, (0.0, 5.0), true);
        // Horizontal, up, break, then a lone dot.
        let breaks = out.iter().filter(|p| **p == BREAK).count();
        assert_eq!((breaks, out.len()), (2, 7), "{out:?}");
        assert_eq!(out[2], [400.0, 200.0, 1.0]);
        assert_eq!(out[5], out[6]);
    }

    #[test]
    fn only_dense_areas_fade() {
        // Flat with one spike and one edge, then full-scale oscillation.
        let x: Vec<f64> = (0..100_000).map(|i| i as f64).collect();
        let y = |i: usize| match i {
            20_000 => 50.0,
            30_000..50_000 => 40.0,
            50_000.. => (i % 7) as f64 * 15.0 - 50.0,
            _ => 0.0,
        };
        let s = Series::new(Arc::new((0..100_000).map(y).collect()));
        let mut out = run(&x, &s, (0.0, 99_999.0), false);
        let mean = fade(&mut out, 1000.0, 1.5, 1.0);
        let within = |a: f32, b: f32| out.iter().filter(move |p| p[0] > a && p[0] < b).map(|p| p[2]);
        assert!(within(0.0, 480.0).all(|s| s == 1.0));
        assert!(within(520.0, 1000.0).all(|s| s < 0.5));
        assert!((0.6..0.8).contains(&mean), "{mean}");
    }

    #[test]
    fn curves_skip_only_what_is_not_seen() {
        let angle = |i: usize| i as f64 * 0.0007;
        let x: Numbers = (0..60_000).map(|i| angle(i).cos() * (1.0 + i as f64 * 1e-4)).collect();
        let gap = |i: usize| (20_000..20_100).contains(&i) || i % 1000 == 7;
        let y = |i: usize| if gap(i) { f64::NAN } else { angle(i).sin() * (1.0 + i as f64 * 1e-4) };
        let s = Series::new(Arc::new((0..60_000).map(y).collect()));
        let curve = Series::new(Arc::new(x.clone()));
        // Blocks that look as if they were large and in view are never skipped.
        let all = |values: &Numbers| {
            let mut s = Series::new(Arc::new(values.clone()));
            s.forget_blocks();
            s
        };
        for (view, range) in [((-8.0, 8.0), (-8.0, 8.0)), ((0.9, 1.4), (-0.2, 0.3)), ((2.79, 2.8), (-0.005, 0.005))] {
            let draw = |curve: &Series, s: &Series| {
                let mut out = Vec::new();
                line(&mut out, &XMap::new(&x, view, 1000, Some(curve)), s, range, 400.0, false);
                out.retain(|p| *p != BREAK && (0.0..=1000.0).contains(&p[0]) && (0.0..=400.0).contains(&p[1]));
                out
            };
            let (some, every) = (draw(&curve, &s), draw(&all(&x), &all(&s.values)));
            let near = |p: &Point, of: &[Point]| of.iter().any(|q| (p[0] - q[0]).abs() + (p[1] - q[1]).abs() <= 1.0);
            assert!(!some.is_empty() && some.len() <= every.len(), "{} of {}", some.len(), every.len());
            assert!(every.iter().step_by(7).all(|p| near(p, &some)), "{view:?}");
        }
    }

    #[test]
    fn deep_zoom_stays_in_f32_range() {
        let (x, s) = wave(1000);
        let x = x.into();
        let m = XMap::new(&x, (500.4, 500.4 + 1e-6), 1000, None);
        let mut out = Vec::new();
        line(&mut out, &m, &s, (0.0, 1e-9), 400.0, false);
        assert!(out.iter().filter(|p| **p != BREAK).all(|p| p[0].abs() < 2000.0 && p[1].abs() < 2000.0));
        assert_eq!(m.nearest(0.0), Some(500));
    }

    #[test]
    fn lanes_merge_narrow_runs() {
        let x: Numbers = (0..100_000).map(|i| i as f64).collect();
        let v: Numbers = (0..100_000).map(|i| if i < 50_000 { 1.0 } else { (i % 2) as f64 }).collect();
        let m = XMap::new(&x, (0.0, 99_999.0), 1000, None);
        let s = spans(&m, &Runs::new(&v, false, |_, v| v));
        assert_eq!(s[0].value, Some(1.0));
        assert!((s[0].to - 500.0).abs() < 1.0 && s[1].value.is_none());
        assert!((400..600).contains(&s.len()), "{}", s.len());
    }
}
