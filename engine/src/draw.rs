//! Turns channel data into pixel geometry. The output size depends on the width
//! of the plot, not on the number of rows.

use crate::{
    numbers::Numbers,
    series::{BLOCK, Runs, Series, Stretch},
};

/// Position in pixels, and the strength of the segment that ends here.
pub type Point = [f32; 3];

/// Ends a line; no segment is drawn to or from it.
pub const BREAK: Point = [1e30, 1e30, 1.0];

/// Room around the plot that lines are clipped to, so that caps never show.
const MARGIN: f64 = 32.0;

/// Where the pixel columns start: at `origin`, and after each pixel from there on. This stays the same while the view
/// only moves, so that most columns keep their rows and need no second look.
#[derive(Clone, Copy, Default)]
pub struct Grid {
    origin: f64,
    /// Pixels for each unit.
    scale: f64,
}

/// Maps x values to pixels and knows which rows are visible.
pub struct XMap<'a> {
    pub x: &'a Numbers,
    lo: f64,
    scale: f64,
    pub width: f64,
    /// Visible rows, plus one on each side so that lines reach the edges.
    pub first: usize,
    pub last: usize,
    /// The rows of each pixel column, if there are many rows per pixel.
    columns: Vec<PixelColumn>,
    grid: Grid,
    /// The place of the first column on the grid, and how much of it is left of the view.
    start: i64,
    hidden: f64,
    /// Whether the picture before had the same grid.
    moved: bool,
    /// Otherwise the position of each visible row.
    near: Vec<f64>,
    /// The values of x, unless they never decrease.
    pub curve: Option<&'a Series>,
}

/// The rows within a pixel, and the positions of the first and the last one.
struct PixelColumn {
    rows: (usize, usize),
    left: f64,
    right: f64,
}

/// The first of `from..to` for which `before` is not true, if it is true for all up to some point. Fast when that is
/// close to `guess`.
#[inline]
fn seek(from: usize, to: usize, guess: usize, before: impl Fn(usize) -> bool) -> usize {
    let guess = guess.clamp(from, to);
    // `before` is true for all before `lo`, and for none from `hi` on.
    let (mut lo, mut hi, mut jump) = (from, to, 1);
    if guess < to && before(guess) {
        lo = guess + 1;
        while lo + jump <= hi {
            if !before(lo + jump - 1) {
                hi = lo + jump - 1;
                break;
            }
            lo += jump;
            jump *= 2;
        }
    } else {
        hi = guess;
        while lo + jump <= hi {
            if before(hi - jump) {
                lo = hi - jump + 1;
                break;
            }
            hi -= jump;
            jump *= 2;
        }
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if before(mid) { lo = mid + 1 } else { hi = mid }
    }
    lo
}

/// The rows within a part of an x axis that never decreases, plus one on each side.
pub fn rows_in(x: &Numbers, view: (f64, f64)) -> (usize, usize) {
    let from = x.partition_point(0..x.len(), |v| v < view.0);
    let to = x.partition_point(from..x.len(), |v| v <= view.1);
    (from.saturating_sub(1), (to + 1).min(x.len()))
}

impl<'a> XMap<'a> {
    pub fn new(x: &'a Numbers, view: (f64, f64), width: u32, curve: Option<&'a Series>) -> Self {
        Self::on(&mut Grid::default(), x, view, width, curve)
    }

    /// `grid` is the one of the picture before.
    pub fn on(grid: &mut Grid, x: &'a Numbers, view: (f64, f64), width: u32, curve: Option<&'a Series>) -> Self {
        let width = width.max(1) as f64;
        let (lo, scale) = (view.0, width / (view.1 - view.0));
        let (first, last) = if curve.is_some() { (0, x.len()) } else { rows_in(x, view) };
        let mut shift = (lo - grid.origin) * scale;
        // A view that moves is not always exactly as wide as before.
        let moved = shift.abs() < 1e6 && (scale / grid.scale - 1.0).abs() * (shift.abs() + width) < 0.01;
        if !moved {
            (*grid, shift) = (Grid { origin: lo, scale }, 0.0);
        }
        let (start, hidden) = (shift.floor() as i64, shift - shift.floor());
        let (columns, near, grid) = (Vec::new(), Vec::new(), *grid);
        let mut new = Self { x, lo, scale, width, first, last, columns, grid, start, hidden, moved, near, curve };
        if curve.is_none() && last - first > width as usize * 4 {
            new.split();
        } else if curve.is_none() {
            new.near = vec![0.0; last - first];
            x.read(first, &mut new.near);
            new.near.iter_mut().for_each(|x| *x = (*x - lo) * scale);
        }
        new
    }

    /// Finds the rows of each pixel column.
    fn split(&mut self) {
        let (x, n) = (self.x, (self.width + self.hidden).ceil() as usize);
        self.columns.reserve(n);
        let (mut at, mut value) = (self.first, x.at(self.first));
        // Most rows are evenly spaced, so a column tells where all later ones end, until that turns out to be wrong.
        let (mut from, mut from_value, mut rows_per_x) = (at, value, 0.0);
        for c in 0..n {
            let end = self.grid.origin + (self.start + c as i64 + 1) as f64 / self.grid.scale;
            let guess = from + ((end - from_value) * rows_per_x).min(1e15) as usize + 1;
            let guess = guess.clamp(self.first + 1, self.last - 1);
            let (mut before, mut next, mut to) = (x.at(guess - 1), x.at(guess), guess);
            if c + 1 == n {
                (before, to) = (x.at(self.last - 1), self.last);
            } else if !(before < end && next >= end && to >= at) {
                to = seek(at, x.len(), guess, |i| x.at(i) < end).min(self.last);
                before = x.at(to.max(1) - 1);
                next = x.at(to.min(x.len() - 1));
                if next > value {
                    rows_per_x = (to - at) as f64 / (next - value);
                    (from, from_value) = (to, next);
                }
            }
            self.columns.push(PixelColumn { rows: (at, to), left: self.px(value), right: self.px(before) });
            // Where a later one probably ends.
            x.fetch(to + (to - at) * 16);
            (at, value) = (to, next);
        }
    }

    pub fn px(&self, v: f64) -> f64 {
        (v - self.lo) * self.scale
    }

    /// The row closest to a pixel position.
    pub fn nearest(&self, px: f64) -> Option<usize> {
        let v = self.lo + px / self.scale;
        if let Some(curve) = self.curve {
            let mut best = (f64::INFINITY, None);
            for (rows, (lo, hi)) in curve.blocks() {
                // No row of a block is closer than its range.
                if (lo - v).max(v - hi) < best.0 {
                    let away = rows.map(|i| ((self.x.at(i) - v).abs(), Some(i)));
                    best = away.fold(best, |best, one| if one.0 < best.0 { one } else { best });
                }
            }
            return best.1;
        }
        let on_grid = px + self.hidden;
        let (from, to, part) = match self.columns.get(on_grid as usize) {
            Some(c) if px >= 0.0 => (c.rows.0, c.rows.1, on_grid.fract()),
            None if (0.0..self.width).contains(&px) => (self.first, self.last, px / self.width),
            _ => (0, self.x.len(), 0.5),
        };
        let i = seek(from, to, from + ((to - from) as f64 * part) as usize, |i| self.x.at(i) < v);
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
    fade: Option<&'a mut Fade>,
    /// The last point that it knows.
    seen: usize,
}

impl Pen<'_> {
    /// Tells `fade` about all points so far.
    fn settle(&mut self) {
        if let Some(fade) = &mut self.fade {
            fade.add(&self.out[self.seen..]);
            self.seen = self.out.len().saturating_sub(1).max(self.seen);
        }
    }

    /// Whether the points of a pixel column can be added to the current line. They start at `y`, and `level` if the
    /// second one is there, too.
    #[inline]
    fn may_add(&mut self, y: f32, level: bool) -> bool {
        // Three points at the same height have to be joined.
        let joins = match self.out[..] {
            [.., q, r] => r[1] == y && (level || q[1] == y),
            _ => true,
        };
        let may = self.joined && !self.step && !joins;
        if may {
            self.settle();
        }
        may
    }

    #[inline]
    fn to(&mut self, x: f64, y: f64) {
        if self.step
            && let Some((_, ly)) = self.last.filter(|l| l.1 != y)
        {
            self.segment(x, ly);
        }
        self.segment(x, y);
    }

    #[inline]
    fn segment(&mut self, x: f64, y: f64) {
        if self.joined && inside((x, y), self.size) {
            // Goes on from a point that is inside, too.
            self.last = Some((x, y));
            self.go_on([x as f32, y as f32, 1.0]);
        } else {
            self.clipped(x, y);
        }
    }

    /// Adds a point to the current line.
    #[inline]
    fn go_on(&mut self, b: Point) {
        if let [.., q, r] = &mut self.out[..]
            && r[1] == b[1]
            && q[1] == b[1]
            && q[0] <= r[0]
            && r[0] <= b[0]
        {
            // Extend a horizontal run instead of adding to it.
            *r = b;
            return;
        }
        self.out.push(b);
    }

    #[inline(never)]
    fn clipped(&mut self, x: f64, y: f64) {
        let Some(from) = self.last.replace((x, y)) else {
            self.lonely = true;
            return;
        };
        self.lonely = false;
        let Some((a, b)) = clip(from, (x, y), self.size) else {
            self.joined = false;
            return;
        };
        if !self.joined || a != from {
            self.out.extend([BREAK, [a.0 as f32, a.1 as f32, 1.0]]);
        }
        self.go_on([b.0 as f32, b.1 as f32, 1.0]);
        // Only a point inside is left as it is.
        self.joined = b == (x, y);
    }

    fn lift(&mut self) {
        if let Some((x, y)) = self.last.take().filter(|_| self.lonely)
            && inside((x, y), self.size)
        {
            // A sample without neighbours becomes a dot.
            self.out.extend([BREAK, [x as f32, y as f32, 1.0], [x as f32, y as f32, 1.0]]);
        }
        self.joined = false;
        self.lonely = false;
    }
}

/// Whether a point is in the plot or its margin.
#[inline]
fn inside(p: (f64, f64), size: (f64, f64)) -> bool {
    (p.0 >= -MARGIN) & (p.0 <= size.0 + MARGIN) & (p.1 >= -MARGIN) & (p.1 <= size.1 + MARGIN)
}

/// Liang–Barsky against the plot plus its margin.
fn clip(a: (f64, f64), b: (f64, f64), size: (f64, f64)) -> Option<((f64, f64), (f64, f64))> {
    if inside(a, size) && inside(b, size) {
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
///
/// `fade` gets to know the line. It has to be a new one, and may only be there if the line never goes back.
pub fn line(
    out: &mut Vec<Point>,
    m: &XMap,
    s: &Series,
    y: (f64, f64),
    height: f64,
    step: bool,
    fade: Option<&mut Fade>,
) {
    let scale = height / (y.1 - y.0);
    let py = |v: f64| (y.1 - v) * scale;
    let seen = out.len();
    let mut pen = Pen { out, size: (m.width, height), step, last: None, joined: false, lonely: false, fade, seen };
    let v = &*s.values;
    if let Some(curve) = m.curve {
        let mut put = |x: f64, y: f64| {
            if !y.is_finite() || x.is_nan() {
                return pen.lift();
            }
            if pen.last.is_none_or(|(la, lb)| (la - x).abs() + (lb - y).abs() > 0.5) {
                pen.segment(x, y);
            }
        };
        let seen = |from: f64, to: f64, size: f64| to >= -MARGIN && from <= size + MARGIN;
        let filled = |i: usize| v.at(i).is_finite() && !m.x.at(i).is_nan();
        let (mut xs, mut ys) = ([0.0; BLOCK], [0.0; BLOCK]);
        for ((rows, x), (_, y)) in curve.blocks().zip(s.blocks()) {
            let (left, right, top, bottom) = (m.px(x.0), m.px(x.1), py(y.1), py(y.0));
            let ends = [rows.start, rows.end - 1];
            // What lies beyond one edge of the plot, or within a pixel, needs no more than its ends.
            let hidden = !seen(left, right, m.width) || !seen(top, bottom, height);
            if hidden || (right - left + bottom - top <= 0.5 && ends.iter().all(|i| filled(*i))) {
                ends.into_iter().for_each(|i| put(m.px(m.x.at(i)), py(v.at(i))));
            } else {
                let (xs, ys) = (&mut xs[..rows.len()], &mut ys[..rows.len()]);
                m.x.read(rows.start, xs);
                v.read(rows.start, ys);
                xs.iter_mut().for_each(|x| *x = m.px(*x));
                ys.iter_mut().for_each(|y| *y = py(*y));
                xs.iter().zip(ys).for_each(|(x, y)| put(*x, *y));
            }
        }
    } else if m.columns.is_empty() {
        // Sparse channels start from the value before the view.
        if s.sparse
            && let Some(i) = s.last_finite(0..m.first)
            && v.get(m.first).is_none_or(|y| !y.is_finite())
        {
            pen.to(m.px(m.x.at(i)), py(v.at(i)));
        }
        let mut some = [0.0; 128];
        for (part, xs) in m.near.chunks(some.len()).enumerate() {
            v.read(m.first + part * some.len(), &mut some[..xs.len()]);
            for (x, y) in xs.iter().zip(&some) {
                if y.is_finite() {
                    pen.to(*x, py(*y));
                } else if !s.sparse {
                    pen.lift();
                }
            }
        }
        if s.sparse
            && let Some(i) = s.first_finite(m.last..v.len())
        {
            pen.to(m.px(m.x.at(i)), py(v.at(i)));
        }
    } else {
        pen.out.reserve(m.columns.len() * 4 + 8);
        let mut some = Columns::new(m, s, y, height);
        let mut add = |stretch: &Stretch| {
            some.add(stretch);
            if some.n == COLUMNS {
                some.draw(&mut pen);
            }
        };
        if m.moved {
            s.stretches_again(m.start, m.columns.len(), |c| m.columns[c].rows, add);
        } else {
            s.stretches(m.first, m.columns.iter().map(|c| c.rows.1), |stretch| add(&stretch));
        }
        some.draw(&mut pen);
    }
    pen.lift();
    pen.settle();
}

/// How many pixel columns are drawn at once.
const COLUMNS: usize = 128;

/// Some pixel columns next to each other, with the lowest, the highest, the first and the last value of each.
struct Columns<'a> {
    m: &'a XMap<'a>,
    s: &'a Series,
    /// The highest value of the plot, and the pixels for each unit.
    top: f64,
    scale: f64,
    height: f64,
    /// The first one, and how many there are.
    from: usize,
    n: usize,
    lo: [f64; COLUMNS],
    hi: [f64; COLUMNS],
    first: [f64; COLUMNS],
    last: [f64; COLUMNS],
    left: [f64; COLUMNS],
    right: [f64; COLUMNS],
}

impl<'a> Columns<'a> {
    fn new(m: &'a XMap, s: &'a Series, y: (f64, f64), height: f64) -> Self {
        let [lo, hi, first, last, left, right] = [[0.0; COLUMNS]; 6];
        let scale = height / (y.1 - y.0);
        Self { m, s, top: y.1, scale, height, from: 0, n: 0, lo, hi, first, last, left, right }
    }

    #[inline(always)]
    fn add(&mut self, s: &Stretch) {
        let (i, column) = (self.n, &self.m.columns[self.from + self.n]);
        (self.lo[i], self.hi[i]) = s.range;
        (self.first[i], self.last[i]) = (s.first, s.last);
        (self.left[i], self.right[i]) = (column.left, column.right);
        self.n += 1;
    }

    fn py(&self, v: f64) -> f64 {
        (self.top - v) * self.scale
    }

    #[inline(never)]
    fn draw(&mut self, pen: &mut Pen) {
        // Mostly each one has four points: the first value, the lowest and the highest one, and the last value. Where
        // it only goes up or down, the first and the last one are enough.
        let (mut mid, mut count) = ([0.0; COLUMNS], [0u32; COLUMNS]);
        let [mut first, mut near, mut far, mut last] = [[0.0; COLUMNS]; 4];
        let (from, right) = (self.from as f64 + 0.5 - self.m.hidden, self.m.width + MARGIN);
        let bottom = self.height + MARGIN;
        for i in 0..COLUMNS {
            let (lo, hi) = (self.lo[i], self.hi[i]);
            let (a, b) = (self.first[i], self.last[i]);
            let center = from + i as f64;
            mid[i] = (if self.left[i] > center { self.left[i] } else { center }) as f32;
            let (low, high) = ((self.top - lo) * self.scale, (self.top - hi) * self.scale);
            let down = a - lo < hi - a;
            first[i] = ((self.top - a) * self.scale) as f32;
            last[i] = ((self.top - b) * self.scale) as f32;
            near[i] = (if down { low } else { high }) as f32;
            far[i] = (if down { high } else { low }) as f32;
            // Infinite and empty values fail one of these.
            let good = (a >= lo) & (a <= hi) & (b >= lo) & (b <= hi) & (self.left[i] < self.right[i]);
            let inside = (self.left[i] >= -MARGIN) & (self.right[i] <= right) & (high >= -MARGIN) & (low <= bottom);
            let beyond = (lo < a) & (lo < b) | (hi > a) & (hi > b);
            count[i] = if good & inside { if beyond { 4 } else { 2 } } else { 0 };
        }
        // Whether the first and the last two points are level, and the length and the extent of the line in the column.
        let (mut starts, mut ends) = ([0u32; COLUMNS], [0u32; COLUMNS]);
        let [mut all, mut low, mut high] = [[0.0; COLUMNS]; 3];
        for i in 0..COLUMNS {
            if count[i] == 2 {
                (mid[i], near[i], far[i]) = (self.right[i] as f32, last[i], last[i]);
            }
            let four = count[i] == 4;
            starts[i] = (first[i] == near[i]) as u32;
            ends[i] = (last[i] == if four { far[i] } else { first[i] }) as u32;
            count[i] = if four & (near[i] == far[i]) { 0 } else { count[i] };
            all[i] = (near[i] - first[i]).abs() + (far[i] - near[i]).abs() + (last[i] - far[i]).abs();
            low[i] = least(least(first[i], near[i]), far[i]);
            high[i] = most(most(first[i], near[i]), far[i]);
        }
        let mut i = 0;
        while i < self.n {
            if count[i] == 0 || !pen.may_add(first[i], starts[i] == 1) {
                self.one(i, pen);
                i += 1;
                continue;
            }
            // Those that can follow. Three points at the same height have to be joined.
            let good = |i: usize| count[i] > 0 && (last[i - 1] != first[i] || (starts[i] | ends[i - 1]) == 0);
            let from = i;
            i = (i + 1..self.n).find(|i| !good(*i)).unwrap_or(self.n);
            let at = pen.out.len();
            pen.out.resize(at + (i - from) * 4, [0.0; 3]);
            let (before, mut room) = pen.out.split_at_mut(at);
            let mut before = before[at - 1];
            for i in from..i {
                let Some((p, _)) = room.split_first_chunk_mut::<4>() else { break };
                *p = [
                    [self.left[i] as f32, first[i], 1.0],
                    [mid[i], near[i], 1.0],
                    [mid[i], far[i], 1.0],
                    [self.right[i] as f32, last[i], 1.0],
                ];
                if let Some(fade) = &mut pen.fade {
                    fade.add_column(before, p, all[i], (low[i], high[i]));
                }
                before = p[3];
                room = &mut room[count[i] as usize..];
            }
            let unused = room.len();
            pen.out.truncate(pen.out.len() - unused);
            pen.seen = pen.out.len() - 1;
            pen.last = Some((self.right[i - 1], self.py(self.last[i - 1])));
        }
        (self.from, self.n) = (self.from + self.n, 0);
    }

    /// Draws one that needs a closer look.
    fn one(&self, i: usize, pen: &mut Pen) {
        let (m, s, v) = (self.m, self.s, &*self.s.values);
        let c = self.from + i;
        let ((a, b), (lo, hi)) = (m.columns[c].rows, (self.lo[i], self.hi[i]));
        if a >= b {
            return;
        }
        if lo > hi {
            if !s.sparse {
                pen.lift();
            }
            return;
        }
        // Mostly the first and the last row have values.
        let (mut first, mut from, mut left) = (a, self.first[i], self.left[i]);
        if !from.is_finite() {
            first = s.first_finite(a..b).unwrap_or(a);
            (from, left) = (v.at(first), m.px(m.x.at(first)));
        }
        let (mut last, mut to, mut right) = (b - 1, self.last[i], self.right[i]);
        if !to.is_finite() {
            last = s.last_finite(a..b).unwrap_or(a);
            (to, right) = (v.at(last), m.px(m.x.at(last)));
        }
        pen.to(left, self.py(from));
        if lo < from.min(to) || hi > from.max(to) {
            let mid = (c as f64 + 0.5 - m.hidden).max(left);
            let (near, far) = if from - lo < hi - from { (lo, hi) } else { (hi, lo) };
            pen.to(mid, self.py(near));
            pen.to(mid, self.py(far));
        }
        if last != first {
            pen.to(right, self.py(to));
        }
    }
}

/// Weakens a line where it goes up and down so densely that it would become a solid area
/// and hide the lines behind it. Edges and single spikes keep their full strength.
pub struct Fade {
    thickness: f32,
    ppp: f32,
    /// The width of a stretch of the line.
    size: f32,
    /// Its vertical travel and extent in each one.
    travel: Vec<(f32, f32, f32)>,
    /// The stretch that the last segment was in, and where it starts and ends as a part of all. Mostly the next one is
    /// in the same one, too.
    now: usize,
    from: f32,
    to: f32,
    /// Segments between these pixels are in it for certain.
    inner: (f32, f32),
}

fn least(a: f32, b: f32) -> f32 {
    if b < a { b } else { a }
}

fn most(a: f32, b: f32) -> f32 {
    if b > a { b } else { a }
}

impl Fade {
    pub fn new(width: f64, thickness: f32, ppp: f32) -> Self {
        let size = 12.0 * ppp;
        let n = (width as f32 / size) as usize + 1;
        let travel = vec![(0.0, f32::MAX, f32::MIN); n];
        Self { thickness, ppp, size, travel, now: 0, from: 0.0, to: 0.0, inner: (0.0, 0.0) }
    }

    /// Goes to the stretch at `at`, where the line comes from `y`.
    fn enter(&mut self, at: f32, y: f32) {
        let i = (at.max(0.0) as usize).min(self.travel.len() - 1);
        self.now = i;
        self.from = if i == 0 { f32::MIN } else { i as f32 };
        self.to = if i + 1 == self.travel.len() { 1e19 } else { (i + 1) as f32 };
        let t = &mut self.travel[i];
        (t.1, t.2) = (least(t.1, y), most(t.2, y));
        self.inner = ((self.from + 0.001) * self.size, (self.to - 0.001) * self.size);
    }

    /// Goes on with the segments between these points.
    fn add(&mut self, points: &[Point]) {
        let twice = 2.0 * self.size;
        for [[ax, ay, _], [bx, by, _]] in points.array_windows() {
            let at = (ax + bx) / twice;
            if !(at >= self.from && at < self.to) {
                // Breaks are beyond all stretches.
                if *ax >= 1e20 || *bx >= 1e20 {
                    self.to = self.from;
                    self.inner = (0.0, 0.0);
                    continue;
                }
                self.enter(at, *ay);
            }
            let t = &mut self.travel[self.now];
            *t = (t.0 + (by - ay).abs(), least(t.1, *by), most(t.2, *by));
        }
    }

    /// Goes on with the points of a pixel column. `all` is the vertical travel between them.
    #[inline(always)]
    fn add_column(&mut self, before: Point, p: &[Point; 4], all: f32, (low, high): (f32, f32)) {
        let (left, right) = self.inner;
        if !((before[0] > left) & (p[2][0] < right) & (p[3][0] < right)) {
            self.add(&[before, p[0]]);
            return self.add(p);
        }
        let t = &mut self.travel[self.now];
        *t = (t.0 + ((p[0][1] - before[1]).abs() + all), least(t.1, low), most(t.2, high));
    }

    /// Weakens the line with these points. Returns the mean strength.
    pub fn finish(self, points: &mut [Point]) -> f32 {
        let Self { thickness, ppp, size, travel, .. } = self;
        let n = travel.len();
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
        // Between the middles of two stretches, the strength changes evenly.
        let (mut from, mut to, mut start, mut slope) = (0.0, 0.0, 1.0, 0.0);
        let mut middle = 0.0;
        for p in points {
            if !(p[0] >= from && p[0] < to) {
                if p[0] >= 1e20 {
                    continue;
                }
                let at = p[0] / size - 0.5;
                let i = at.clamp(0.0, (n - 1) as f32) as usize;
                start = strength[i];
                if at < 0.0 {
                    (from, to, slope) = (f32::MIN, 0.5 * size, 0.0);
                } else if i == n - 1 {
                    (from, to, slope) = ((i as f32 + 0.5) * size, 1e19, 0.0);
                } else {
                    (from, to) = ((i as f32 + 0.5) * size, (i as f32 + 1.5) * size);
                    slope = (strength[i + 1] - start) / size;
                }
                middle = from.max(0.0);
            }
            p[2] = start + (p[0] - middle) * slope;
        }
        strength.iter().sum::<f32>() / n as f32
    }
}

/// Appends a dot for every visible sample.
pub fn dots(out: &mut Vec<Point>, m: &XMap, s: &Series, y: (f64, f64), height: f64) {
    let scale = height / (y.1 - y.0);
    for i in m.first..m.last {
        let p = (m.px(m.x.at(i)), (y.1 - s.values.at(i)) * scale);
        if p.1.is_finite() && inside(p, (m.width, height)) {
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
    let (mut skipped, mut from) = (1, px(k));
    while k < n && from <= m.width {
        let to = px(k + 1);
        if to - from >= 1.0 || k + 1 == n {
            if to >= 0.0 && !runs.value[k].is_nan() {
                out.push(Span { from, to: to.max(from + 1.0), value: Some(runs.value[k]) });
            }
            (k, from) = (k + 1, to);
            continue;
        }
        // Skip every run that also ends within this pixel. There are likely as many as in the one before.
        let next = (seek(k + 1, n, k + skipped, |k| px(k) < from + 1.0) - 1).max(k + 1);
        skipped = next - k;
        if from >= -1.0 {
            out.push(Span { from, to: from + 1.0, value: None });
        }
        (k, from) = (next, px(next));
    }
    out
}

/// Pixel positions of events: rows where the value changes to something non-empty.
pub fn events(m: &XMap, runs: &Runs) -> Vec<(f64, usize)> {
    let n = runs.start.len();
    let px = |k: usize| runs.start.get(k).map_or(f64::INFINITY, |r| m.px(m.x.at(*r as usize)));
    let mut out: Vec<(f64, usize)> = Vec::new();
    let mut k = runs.start.partition_point(|r| (*r as usize) < m.first);
    let (mut skipped, mut p) = (1, px(k));
    while k < n && p <= m.width {
        // There are likely as many within a pixel as before.
        let next = if skipped > 1 { p } else { px(k + 1) };
        if p < 0.0 || runs.value[k].is_nan() {
            (skipped, k, p) = (1, k + 1, px(k + 1));
            continue;
        }
        out.push((p, k));
        if next - p >= 1.0 {
            (k, p) = (k + 1, next);
            continue;
        }
        let next = seek(k + 1, n, k + skipped, |k| px(k) - p < 1.0);
        (skipped, k, p) = (next - k, next, px(next));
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
        line(&mut out, &m, s, (-60.0, 60.0), 400.0, step, None);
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
            let (a, b) = m.columns[c].rows;
            for (i, x) in x.iter().enumerate().take(b).skip(a) {
                let p = m.px(*x);
                let edge = (c == 0 && i == m.first) || (c == 999 && i == m.last - 1);
                assert!(edge || (p >= c as f64 - 1e-6 && p <= c as f64 + 1.0 + 1e-6), "row {i} in column {c}: {p}");
            }
        }
        assert_eq!(m.columns.iter().map(|c| c.rows.1 - c.rows.0).sum::<usize>(), m.last - m.first);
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
                    assert_eq!(seek(from, all.len(), guess, |i| all.at(i) < v), want, "{v} from {from}, guess {guess}");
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
    fn a_moving_view_keeps_its_columns() {
        let time = |i| 1.7e9 + i as f64 * 0.01 + if i > 50_000 { 200.0 } else { 0.0 };
        let x: Numbers = (0..90_000).map(time).collect::<Vec<_>>().into();
        let value = |i: i32| if i % 7000 > 6000 { f64::NAN } else { (i as f64 * 0.01).sin() + (i % 13) as f64 * 0.01 };
        let s = Series::new(Arc::new((0..90_000).map(value).collect::<Vec<_>>().into()));
        let mut grid = Grid::default();
        for step in 0..200 {
            // Forth, back, and by parts of a pixel. Sometimes the view is a little wider.
            let from = 1.7e9 - 20.0 + (step % 70) as f64 * 1.7 + (step / 60) as f64 * 150.0;
            let view = (from, from + if step % 90 == 89 { 401.0 } else { 400.0 });
            let m = XMap::on(&mut grid, &x, view, 1000, None);
            assert_eq!(m.moved, step > 0 && step % 90 != 89 && step % 90 != 0, "{step}");
            for (c, column) in m.columns.iter().enumerate().filter(|(_, c)| c.rows.0 < c.rows.1) {
                let c = c as f64 - m.hidden;
                let ends = [m.px(x.at(column.rows.0)), m.px(x.at(column.rows.1 - 1))];
                assert!(ends.iter().all(|at| (c - 0.01..=c + 1.01).contains(at) || !(0.0..=1000.0).contains(at)));
            }
            let draw = |s: &Series| {
                let (mut out, mut fade) = (Vec::new(), Fade::new(1000.0, 1.5, 1.0));
                line(&mut out, &m, s, (-1.0, 1.0), 400.0, false, Some(&mut fade));
                (fade.finish(&mut out), out)
            };
            assert!(draw(&s) == draw(&Series::new(s.values.clone())), "{step}");
            let all: usize = m.columns.iter().map(|c| c.rows.1 - c.rows.0).sum();
            assert_eq!(all, m.last - m.first);
        }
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
        let mut fade = Fade::new(1000.0, 1.5, 1.0);
        fade.add(&out);
        let mean = fade.finish(&mut out);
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
                line(&mut out, &XMap::new(&x, view, 1000, Some(curve)), s, range, 400.0, false, None);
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
        line(&mut out, &m, &s, (0.0, 1e-9), 400.0, false, None);
        assert!(out.iter().filter(|p| **p != BREAK).all(|p| p[0].abs() < 2000.0 && p[1].abs() < 2000.0));
        assert_eq!(m.nearest(0.0), Some(500));
    }

    #[test]
    fn lanes_merge_narrow_runs() {
        let x: Numbers = (0..100_000).map(|i| i as f64).collect();
        let v: Numbers = (0..100_000).map(|i| if i < 50_000 { 1.0 } else { (i % 2) as f64 }).collect();
        let m = XMap::new(&x, (0.0, 99_999.0), 1000, None);
        let s = spans(&m, &Runs::new(&v, false));
        assert_eq!(s[0].value, Some(1.0));
        assert!((s[0].to - 500.0).abs() < 1.0 && s[1].value.is_none());
        assert!((400..600).contains(&s.len()), "{}", s.len());
    }
}
