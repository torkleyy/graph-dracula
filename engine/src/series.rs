//! Values of one channel plus a min/max pyramid, so that both drawing and
//! auto-ranging cost O(pixels) instead of O(rows).

use crate::numbers::{CHUNK, Chunk, Kept, Numbers, Scale, Stored};
use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

pub const BLOCK: usize = 32;
const FANOUT: usize = 16;

type MinMax = (f64, f64);
const EMPTY: MinMax = (f64::INFINITY, f64::NEG_INFINITY);

pub struct Series {
    pub values: Arc<Numbers>,
    levels: Vec<Vec<Extent>>,
    pub range: MinMax,
    /// How many values there are, and how many of them stand between empty cells.
    valid: usize,
    alone: usize,
    /// Most samples stand alone between empty cells, as in logs that write each
    /// channel at its own rate. Lines then bridge the empty cells.
    pub sparse: bool,
    seen: Mutex<Seen>,
}

/// Stretches of rows from the last picture. The next one often has most of them, too.
#[derive(Default)]
struct Seen {
    /// The place of the first one.
    start: i64,
    all: Vec<((usize, usize), Stretch)>,
    /// Memory for the next ones.
    spare: Vec<((usize, usize), Stretch)>,
}

fn fold(values: &[f64]) -> MinMax {
    // f64::min/max ignore NaN. An infinite value has no place on an axis and would hide the others.
    let finite = |v: f64| if v.is_finite() { v } else { f64::NAN };
    let of = |(lo, hi): MinMax, v: f64| (lo.min(v), hi.max(v));
    let (parts, rest) = values.as_chunks::<4>();
    let mut all = [EMPTY; 4];
    parts.iter().for_each(|v| (0..4).for_each(|i| all[i] = of(all[i], v[i])));
    let out = both(both(all[0], all[1]), both(all[2], all[3]));
    let out = rest.iter().fold(out, |all, v| of(all, *v));
    if out.0 != f64::NEG_INFINITY && out.1 != f64::INFINITY {
        return out;
    }
    values.iter().fold(EMPTY, |all, v| of(all, finite(*v)))
}

/// The same for each block of stored numbers. Tells whether cells are empty.
fn fold_stored<T: Stored>(s: Scale, v: &[T], out: &mut Vec<Extent>) -> bool {
    let mut gaps = false;
    for v in v.as_chunks::<BLOCK>().0 {
        let lo = v.iter().fold(T::NONE, |lo, k| lo.min(*k));
        let mut hi = v.iter().fold(T::default(), |hi, k| hi.max(*k));
        if hi == T::NONE {
            gaps = true;
            if lo == T::NONE {
                out.push(Extent::EMPTY);
                continue;
            }
            hi = v.iter().fold(lo, |hi, k| if *k == T::NONE { hi } else { hi.max(*k) });
        }
        out.push(Extent::of((s.of(lo), s.of(hi))));
    }
    gaps
}

/// One bit for each of up to 64 cells that is empty.
fn empty(n: usize, is_empty: impl Fn(usize) -> bool) -> u64 {
    let mut bits = 0;
    for from in (0..n).step_by(8) {
        let mut some = [0; 8];
        for (i, one) in some.iter_mut().enumerate().take(n - from) {
            *one = is_empty(from + i) as u8;
        }
        // Brings the lowest bits of all bytes together.
        bits |= (u64::from_le_bytes(some).wrapping_mul(0x0102_0408_1020_4080) >> 56) << from;
    }
    bits
}

/// Counts values, and those that stand between empty cells.
#[derive(Default)]
struct Count {
    valid: usize,
    alone: usize,
    /// Whether the last cell has a value, and whether it stands behind an empty one.
    filled: bool,
    behind: bool,
}

impl Count {
    /// Goes on with some cells, of which none is empty.
    fn all(&mut self, n: usize) {
        self.valid += n;
        if n == 1 {
            self.behind = !self.filled;
            self.filled = true;
        } else if n > 1 {
            (self.filled, self.behind) = (true, false);
        }
    }

    fn add(&mut self, n: usize, is_empty: impl Fn(usize) -> bool) {
        for from in (0..n).step_by(64) {
            let len = (n - from).min(64);
            let bits = empty(len, |i| is_empty(from + i));
            self.valid += len - bits.count_ones() as usize;
            let before = bits << 1 | !self.filled as u64;
            // The one before that only counts next to a value.
            let earlier = before << 1 | self.behind as u64;
            self.alone += (bits & !before & earlier).count_ones() as usize;
            self.filled = bits >> (len - 1) & 1 == 0;
            self.behind = before >> (len - 1) & 1 == 1;
        }
    }
}

fn both(a: MinMax, b: MinMax) -> MinMax {
    // None of them is NaN.
    (if b.0 < a.0 { b.0 } else { a.0 }, if b.1 > a.1 { b.1 } else { a.1 })
}

/// Min and max of a block. The min is negated, so that the same step finds both for several blocks.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Extent([f64; 2]);

impl Extent {
    const EMPTY: Self = Self([f64::NEG_INFINITY; 2]);

    fn of((lo, hi): MinMax) -> Self {
        Self([-lo, hi])
    }

    fn range(self) -> MinMax {
        (-self.0[0], self.0[1])
    }
}

fn join(blocks: &[Extent]) -> Extent {
    // The same number of steps for most lengths, as the processor can't guess the end of a loop that varies. Some
    // blocks count twice, which makes no difference.
    fn all<const N: usize>(blocks: &[Extent], last: &[Extent; N]) -> [Extent; N] {
        let mut all = *last;
        blocks[..blocks.len() - 1].as_chunks::<N>().0.iter().for_each(|b| more(&mut all, b));
        all
    }
    #[inline(always)]
    fn more<const N: usize>(all: &mut [Extent; N], b: &[Extent; N]) {
        for i in 0..N {
            for k in 0..2 {
                // None of them is NaN.
                let (one, other) = (all[i].0[k], b[i].0[k]);
                all[i].0[k] = if other > one { other } else { one };
            }
        }
    }
    #[inline(always)]
    fn halves<const N: usize, const HALF: usize>(all: [Extent; N]) -> [Extent; HALF] {
        let (mut one, other) = (*all.first_chunk().unwrap(), all.last_chunk().unwrap());
        more(&mut one, other);
        one
    }
    let four = if let Some(last) = blocks.last_chunk::<8>() {
        halves::<8, 4>(all(blocks, last))
    } else if let Some(last) = blocks.last_chunk::<4>() {
        all(blocks, last)
    } else {
        let mut out = [Extent::EMPTY];
        blocks.as_chunks::<1>().0.iter().for_each(|b| more(&mut out, b));
        return out[0];
    };
    halves::<2, 1>(halves::<4, 2>(four))[0]
}

/// Min and max of the rows `lo..hi` of a block.
#[inline(always)]
fn part<T: Stored>(s: &Scale, v: &[T], lo: usize, hi: usize) -> MinMax {
    let (from, to) = (&T::EDGES[BLOCK - lo..][..BLOCK], &T::EDGES[2 * BLOCK - hi..][..BLOCK]);
    let v = &v[..BLOCK];
    let (mut least, mut next) = (T::NONE, T::default());
    for i in 0..BLOCK {
        let k = v[i].or(from[i]).or(to[i]);
        (least, next) = (least.min(k), next.max(k.next()));
    }
    if least == T::NONE { EMPTY } else { (s.of(least), s.of(next.before())) }
}

/// Adds the blocks from a row on, which is the first one of a block.
fn extend(blocks: &mut Vec<Extent>, values: &Numbers, from: usize, mut count: Option<&mut Count>) {
    fn stored<T: Stored>(blocks: &mut Vec<Extent>, count: Option<&mut &mut Count>, s: Scale, v: &[T]) {
        let gaps = fold_stored(s, v, blocks);
        if let Some(c) = count {
            if gaps { c.add(v.len(), |i| v[i] == T::NONE) } else { c.all(v.len()) }
        }
    }
    values.kept(from..values.len(), |_, kept| match kept {
        Kept::Same(v, n) => {
            blocks.extend(std::iter::repeat_n(Extent::of(fold(&[v])), n / BLOCK));
            if let Some(c) = &mut count {
                if v.is_nan() { c.add(n, |_| true) } else { c.all(n) }
            }
        }
        Kept::Byte(s, v) => stored(blocks, count.as_mut(), s, v),
        Kept::Short(s, v) => stored(blocks, count.as_mut(), s, v),
        Kept::Int(s, v) => stored(blocks, count.as_mut(), s, v),
        Kept::Plain(v) => {
            blocks.extend(v.chunks(BLOCK).map(|v| Extent::of(fold(v))));
            if let Some(c) = &mut count {
                let gaps = v.iter().fold(false, |any, v| any | v.is_nan());
                if gaps { c.add(v.len(), |i| v[i].is_nan()) } else { c.all(v.len()) }
            }
        }
    });
}

/// Values at a row where a stretch ends and the next one starts.
struct Cut {
    /// Min and max of the rows of its block before it, and from it on.
    before: MinMax,
    after: MinMax,
    /// The values right before it and at it.
    last: f64,
    first: f64,
}

/// `at` is not the first row of the block.
#[inline(always)]
fn cut<T: Stored>(s: &Scale, v: &[T], at: usize) -> Cut {
    // Leaves out the rows from `at` on, or those before.
    let (behind, before) = (&T::EDGES[2 * BLOCK - at..][..BLOCK], &T::EDGES[BLOCK - at..][..BLOCK]);
    let v = &v[..BLOCK];
    let mut least = [T::NONE; 2];
    let mut next = [T::default(); 2];
    for i in 0..BLOCK {
        let (a, b) = (v[i].or(behind[i]), v[i].or(before[i]));
        least = [least[0].min(a), least[1].min(b)];
        next = [next[0].max(a.next()), next[1].max(b.next())];
    }
    let range = |i: usize| if least[i] == T::NONE { EMPTY } else { (s.of(least[i]), s.of(next[i].before())) };
    Cut { before: range(0), after: range(1), last: s.of(v[at - 1]), first: s.of(v[at]) }
}

/// Some rows that follow each other.
#[derive(Clone, Copy)]
pub struct Stretch {
    /// Of the finite values, or `(inf, -inf)`.
    pub range: MinMax,
    /// The first and the last value.
    pub first: f64,
    pub last: f64,
}

impl Series {
    pub fn new(values: Arc<Numbers>) -> Self {
        let mut blocks = Vec::with_capacity(values.len().div_ceil(BLOCK));
        let mut count = Count::default();
        extend(&mut blocks, &values, 0, Some(&mut count));
        let (valid, alone) = (count.valid, count.alone + (count.filled && count.behind) as usize);
        let mut levels = vec![blocks];
        while levels.last().is_some_and(|l| l.len() > FANOUT) {
            let next = levels.last().unwrap().chunks(FANOUT).map(join).collect();
            levels.push(next);
        }
        let range = join(levels.last().unwrap()).range();
        let seen = Mutex::default();
        Self { sparse: valid > 1 && alone * 2 > valid, values, levels, range, valid, alone, seen }
    }

    /// Goes on with `values`, of which the first `from` are those from before.
    pub fn grow(&mut self, values: Arc<Numbers>, from: usize) {
        let empty = |i: usize| values.get(i).is_none_or(|v| v.is_nan());
        let alone = |i: usize| !empty(i) && empty(i.wrapping_sub(1)) && empty(i + 1);
        // What was the last value may have a neighbour now.
        if from > 0 && !empty(from - 1) && empty((from - 1).wrapping_sub(1)) {
            self.alone -= 1;
        }
        self.alone += (from.saturating_sub(1)..values.len()).filter(|i| alone(*i)).count();
        self.valid += values.range(from..values.len()).filter(|v| !v.is_nan()).count();
        self.sparse = self.valid > 1 && self.alone * 2 > self.valid;

        let mut keep = from / BLOCK;
        self.levels[0].truncate(keep);
        extend(&mut self.levels[0], &values, keep * BLOCK, None);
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
        self.range = join(self.levels.last().unwrap()).range();
        self.values = values;
    }

    /// Min and max of the finite values in a part of one block.
    fn part(&self, lo: usize, hi: usize) -> MinMax {
        if lo >= hi {
            return EMPTY;
        }
        let (chunks, tail) = self.values.chunks();
        let Some(chunk) = chunks.get(lo / CHUNK) else {
            let before = chunks.len() * CHUNK;
            return fold(&tail[lo - before..hi - before]);
        };
        let (at, rows) = (lo % CHUNK / BLOCK * BLOCK, lo % CHUNK..lo % CHUNK + hi - lo);
        let (lo, hi) = (rows.start - at, rows.end - at);
        match chunk {
            Chunk::Same(v) => fold(&[*v]),
            Chunk::Byte(s, v) => part(s, &v[at..], lo, hi),
            Chunk::Short(s, v) => part(s, &v[at..], lo, hi),
            Chunk::Int(s, v) => part(s, &v[at..], lo, hi),
            Chunk::Single(v) => {
                let mut some = [0.0; BLOCK];
                some.iter_mut().zip(&v[rows]).for_each(|(out, v)| *out = *v as f64);
                fold(&some[..hi - lo])
            }
            Chunk::Double(v) => fold(&v[rows]),
        }
    }

    #[inline(always)]
    fn cut(&self, row: usize) -> Cut {
        let (from, at) = (row / BLOCK * BLOCK, row % BLOCK);
        let block = from % CHUNK;
        match self.values.chunks().0.get(row / CHUNK) {
            Some(Chunk::Byte(s, v)) if at > 0 => cut(s, &v[block..], at),
            Some(Chunk::Short(s, v)) if at > 0 => cut(s, &v[block..], at),
            Some(Chunk::Int(s, v)) if at > 0 => cut(s, &v[block..], at),
            _ => self.slow_cut(row),
        }
    }

    #[inline(never)]
    fn slow_cut(&self, row: usize) -> Cut {
        let from = row / BLOCK * BLOCK;
        let end = row.next_multiple_of(BLOCK).min(self.values.len());
        let at = |row: usize| self.values.get(row).unwrap_or(f64::NAN);
        let last = if row > 0 { at(row - 1) } else { f64::NAN };
        Cut { before: self.part(from, row), after: self.part(row, end), last, first: at(row) }
    }

    /// Passes on stretches of rows that follow each other, each of which ends at one of these rows.
    #[inline(always)]
    pub fn stretches(&self, from: usize, ends: impl Iterator<Item = usize> + Clone, mut each: impl FnMut(Stretch)) {
        // Rows far apart are rarely in the cache. Asked for early, they arrive while others are looked at.
        const AHEAD: usize = 24;
        let mut later = ends.clone();
        later.by_ref().take(AHEAD).for_each(|row| self.values.fetch(row / BLOCK * BLOCK));
        // The block with the end of a stretch belongs to the next one, too, so it is only looked at once.
        let (mut lo, mut cut, mut block) = (from, self.cut(from), from.div_ceil(BLOCK));
        for hi in ends {
            if let Some(row) = later.next() {
                self.values.fetch(row / BLOCK * BLOCK);
            }
            let first = cut.first;
            let mut range = cut.after;
            if hi < block * BLOCK {
                // Both are in the same block.
                range = self.part(lo, hi);
                cut = self.slow_cut(hi);
            } else {
                cut = self.cut(hi);
                range = both(both(range, cut.before), self.whole(block, hi / BLOCK));
                block = hi.div_ceil(BLOCK);
            }
            each(Stretch { range, first, last: cut.last });
            lo = hi;
        }
    }

    /// Like `stretches`, for `n` stretches with these rows. They have places from `start` on, and those that had the
    /// same rows in the last call are not looked at again.
    pub fn stretches_again(
        &self,
        start: i64,
        n: usize,
        rows: impl Fn(usize) -> (usize, usize),
        mut each: impl FnMut(&Stretch),
    ) {
        // Nothing can go wrong while it is locked.
        let seen = &mut *self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let shift = start - seen.start;
        let known = |c: usize| {
            let old = seen.all.get(usize::try_from(c as i64 + shift).ok()?)?;
            (old.0 == rows(c)).then_some(old)
        };
        let new = &mut seen.spare;
        new.clear();
        while new.len() < n {
            let c = new.len();
            if let Some(old) = known(c) {
                new.push(*old);
                continue;
            }
            let to = (c + 1..n).find(|c| known(*c).is_some()).unwrap_or(n);
            self.stretches(rows(c).0, (c..to).map(|c| rows(c).1), |stretch| new.push((rows(new.len()), stretch)));
        }
        seen.start = start;
        std::mem::swap(&mut seen.all, &mut seen.spare);
        seen.all.iter().for_each(|(_, stretch)| each(stretch));
    }

    /// Min and max of some blocks.
    #[inline]
    fn whole(&self, mut a: usize, mut b: usize) -> MinMax {
        let mut out = EMPTY;
        for (i, level) in self.levels.iter().enumerate() {
            let (up_a, up_b) = (a.div_ceil(FANOUT), b / FANOUT);
            if up_a >= up_b || i + 1 == self.levels.len() {
                return both(out, join(&level[a..b]).range());
            }
            for blocks in [&level[a..up_a * FANOUT], &level[up_b * FANOUT..b]] {
                out = both(out, join(blocks).range());
            }
            (a, b) = (up_a, up_b);
        }
        out
    }

    /// Min and max of the finite values in `lo..hi`, or `(inf, -inf)`.
    pub fn min_max(&self, lo: usize, hi: usize) -> MinMax {
        let hi = hi.min(self.values.len());
        if lo >= hi {
            return EMPTY;
        }
        let (a, b) = (lo.div_ceil(BLOCK), hi / BLOCK);
        if a > b {
            return self.part(lo, hi);
        }
        both(both(self.part(lo, a * BLOCK), self.part(b * BLOCK, hi)), self.whole(a, b))
    }

    /// Short stretches of rows, each with its lowest and highest finite value, or `(inf, -inf)`.
    pub fn blocks(&self) -> impl Iterator<Item = (Range<usize>, MinMax)> {
        let rows = |b: usize| b * BLOCK..((b + 1) * BLOCK).min(self.values.len());
        self.levels[0].iter().enumerate().map(move |(b, extent)| (rows(b), extent.range()))
    }

    /// The first row in `rows` with a finite value. Blocks without one are skipped at once.
    pub fn first_finite(&self, rows: Range<usize>) -> Option<usize> {
        let mut i = rows.start;
        while i < rows.end {
            if i.is_multiple_of(BLOCK) && self.levels[0][i / BLOCK] == Extent::EMPTY {
                i += BLOCK;
            } else if self.values.at(i).is_finite() {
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
            if end.is_multiple_of(BLOCK) && self.levels[0][end / BLOCK - 1] == Extent::EMPTY {
                end -= BLOCK;
            } else if self.values.at(end - 1).is_finite() {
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
        let part = lo.min(self.values.len())..hi.min(self.values.len());
        let step = part.len() / SAMPLES + 1;
        let mut some = if step == 1 {
            let mut some = vec![0.0; part.len()];
            self.values.read(part.start, &mut some);
            some
        } else {
            part.step_by(step).map(|i| self.values.at(i)).collect()
        };
        some.retain(|v| v.is_finite());
        let at = |q: f64| ((some.len() as f64 - 1.0) * q).round() as usize;
        let (low, high) = (at(0.05), at(0.95));
        if some.is_empty() {
            return all;
        }
        // What comes behind the high one has none that is lower.
        let high = *some.select_nth_unstable_by(high, f64::total_cmp).1;
        let low = *some.select_nth_unstable_by(low, f64::total_cmp).1;
        let wide = (high - low) * 2.0;
        if wide == 0.0 || (all.0 >= low - wide && all.1 <= high + wide) {
            return all;
        }
        let usual = |v: f64| if (low - wide..=high + wide).contains(&v) { v } else { f64::NAN };
        // The blocks have the extremes that the samples missed, as long as no outlier covers them.
        let blocks = lo.div_ceil(BLOCK)..(hi.min(self.values.len()) / BLOCK).max(lo.div_ceil(BLOCK));
        let blocks = self.levels[0][blocks].iter().map(|b| b.range()).flat_map(|(lo, hi)| [lo, hi]);
        some.iter().copied().chain(blocks).map(usual).fold(EMPTY, |(lo, hi), v| (lo.min(v), hi.max(v)))
    }

    /// The value in force at row `i`: the last non-empty one for sparse channels.
    pub fn at(&self, i: usize) -> f64 {
        self.held(i).map_or(f64::NAN, |i| self.values.at(i))
    }

    /// The row that the value at row `i` comes from.
    pub fn held(&self, i: usize) -> Option<usize> {
        let first = if self.sparse { i.saturating_sub(99_999) } else { i };
        (first..(i + 1).min(self.values.len())).rev().find(|i| !self.values.at(*i).is_nan())
    }
}

#[cfg(test)]
impl Series {
    /// Makes every block look as if it could have any value.
    pub fn forget_blocks(&mut self) {
        self.levels[0].fill(Extent::of((-1e9, 1e9)));
    }
}

/// The bits of a register that was read as a number.
pub fn register(v: f64) -> u64 {
    if v < 0.0 { v as i64 as u64 } else { v as u64 }
}

/// The bits that are set in any of the values from a row on. `exact` has all bits of values that are too large.
pub fn used(values: &Numbers, exact: Option<&[u64]>, from: usize) -> u64 {
    let mut used = 0;
    values.each(from..values.len(), |row, v| {
        used |= match exact {
            Some(e) => v.iter().zip(&e[row..]).fold(0, |all, (v, e)| all | if v.is_nan() { 0 } else { *e }),
            None => v.iter().fold(0, |all, v| all | register(*v)),
        }
    });
    used
}

/// Finds the cells that differ from the one before, and the first one. Returns how many there are.
fn differing<T: Copy>(rows: &mut [u32; CHUNK], row: usize, v: &[T], differ: impl Fn(T, T) -> bool) -> usize {
    let mut n = 1;
    rows[0] = row as u32;
    // States mostly last for long, and a counter always changes.
    for (k, (now, before)) in v[1..].chunks(64).zip(v.chunks(64)).enumerate() {
        let first = (row + 1 + k * 64) as u32;
        let all = now.iter().zip(before).fold(0, |n, (a, b)| n + differ(*a, *b) as u8) as usize;
        if all == now.len() {
            rows[n..n + all].iter_mut().zip(first..).for_each(|(out, row)| *out = row);
            n += all;
        } else if all > 0 {
            for ((a, b), row) in now.iter().zip(before).zip(first..) {
                rows[n] = row;
                n += differ(*a, *b) as usize;
            }
        }
    }
    n
}

/// Passes on the rows from `from` on whose value is another one than in the row before, with their values. The first row
/// of a chunk always counts.
fn changes(values: &Numbers, exact: Option<&[u64]>, from: usize, mut each: impl FnMut(&[u32], &[f64])) {
    let (mut rows, mut new) = ([0; CHUNK], [0.0; CHUNK]);
    let all = from..values.len();
    if let Some(e) = exact {
        // Values that are the same may differ in bits that were rounded.
        return values.each(all, |row, v| {
            let e = &e[row..];
            let differ = |a: usize, b: usize| e[a] != e[b] || v[a].is_nan() != v[b].is_nan();
            let mut n = 0;
            for i in (0..v.len()).filter(|i| *i == 0 || differ(*i, i - 1)) {
                (rows[n], new[n]) = ((row + i) as u32, v[i]);
                n += 1;
            }
            each(&rows[..n], &new[..n]);
        });
    }
    fn stored<T: Stored>(rows: &mut [u32; CHUNK], new: &mut [f64; CHUNK], row: usize, s: Scale, v: &[T]) -> usize {
        let n = differing(rows, row, v, |a, b| a != b);
        if n == v.len() {
            new.iter_mut().zip(v).for_each(|(new, k)| *new = s.of(*k));
        } else {
            new.iter_mut().zip(&rows[..n]).for_each(|(new, at)| *new = s.of(v[*at as usize - row]));
        }
        n
    }
    values.kept(all, |row, kept| {
        let n = match kept {
            Kept::Same(v, _) => {
                (rows[0], new[0]) = (row as u32, v);
                1
            }
            Kept::Byte(s, v) => stored(&mut rows, &mut new, row, s, v),
            Kept::Short(s, v) => stored(&mut rows, &mut new, row, s, v),
            Kept::Int(s, v) => stored(&mut rows, &mut new, row, s, v),
            Kept::Plain(v) => {
                let n = differing(&mut rows, row, v, |a, b| a != b && !(a.is_nan() && b.is_nan()));
                new.iter_mut().zip(&rows[..n]).for_each(|(new, at)| *new = v[*at as usize - row]);
                n
            }
        };
        each(&rows[..n], &new[..n]);
    });
}

/// Run-length encoding for lanes (bits and states).
#[derive(Default)]
pub struct Runs {
    pub start: Vec<u32>,
    pub value: Vec<f64>,
}

impl Runs {
    pub fn new(values: &Numbers, sparse: bool) -> Self {
        let mut runs = Self::default();
        runs.grow(values, 0, sparse);
        runs
    }

    /// Goes on with the values from row `from` on.
    pub fn grow(&mut self, values: &Numbers, from: usize, sparse: bool) {
        changes(values, None, from, |rows, new| {
            // The rest likely changes as often, and moving what is there already takes long.
            if self.start.capacity() < self.start.len() + rows.len() {
                let left = (values.len() - rows[0] as usize).div_ceil(CHUNK);
                self.start.reserve(rows.len() * left);
                self.value.reserve(rows.len() * left);
            }
            self.push(rows, new, sparse);
        });
    }

    /// Adds values that differ from each other.
    fn push(&mut self, rows: &[u32], new: &[f64], sparse: bool) {
        let mut last = self.last();
        if sparse && new.iter().any(|v| v.is_nan()) {
            for (row, v) in rows.iter().zip(new).filter(|(_, v)| !v.is_nan()) {
                if *v != last {
                    self.start.push(*row);
                    self.value.push(*v);
                    last = *v;
                }
            }
            return;
        }
        let same = new[0] == last || (new[0].is_nan() && last.is_nan());
        self.start.extend_from_slice(&rows[same as usize..]);
        self.value.extend_from_slice(&new[same as usize..]);
    }

    fn last(&self) -> f64 {
        self.value.last().copied().unwrap_or(f64::INFINITY)
    }
}

/// Goes on with the lanes of some bits, or with one that is never on. `exact` has all bits of values that are too large.
pub fn grow_bits(
    lanes: &mut [(Option<u8>, &mut Runs)],
    values: &Numbers,
    exact: Option<&[u64]>,
    from: usize,
    sparse: bool,
) {
    const VALUES: [f64; 3] = [0.0, 1.0, f64::NAN];
    let (mut bits, mut start, mut value) = ([0; CHUNK], [0; CHUNK], [0.0; CHUNK]);
    changes(values, exact, from, |rows, new| {
        for ((bits, row), v) in bits.iter_mut().zip(rows).zip(new) {
            *bits = exact.map_or_else(|| register(*v), |e| e[*row as usize]);
        }
        let gaps = new.iter().any(|v| v.is_nan());
        for (bit, runs) in lanes.iter_mut() {
            let last = runs.last();
            let mut last = if last.is_nan() { 2 } else { last.min(3.0) as usize };
            let mut n = 0;
            for (i, row) in rows.iter().enumerate() {
                let now = if gaps && new[i].is_nan() { 2 } else { bit.map_or(0, |b| (bits[i] >> b & 1) as usize) };
                let keep = now != last && !(now == 2 && sparse);
                (start[n], value[n]) = (*row, VALUES[now]);
                n += keep as usize;
                last = if keep { now } else { last };
            }
            runs.start.extend_from_slice(&start[..n]);
            runs.value.extend_from_slice(&value[..n]);
        }
    });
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
        let s = Series::new(Arc::new(values.clone().into()));
        assert_eq!(s.range, fold(&values));
        assert!(s.range.0 >= -5e4 && s.range.1 < 5e4);
        for _ in 0..5000 {
            let (a, b) = (next() % 20_050, next() % 20_050);
            let (lo, hi) = (a.min(b), a.max(b));
            let want = fold(&values[lo.min(20_011)..hi.min(20_011)]);
            assert_eq!(s.min_max(lo, hi), want, "{lo}..{hi}");
        }
        for most in [3, 40, 200, 9000] {
            let mut row = next() % 50;
            let mut ends = vec![row];
            while row < 20_011 {
                row = (row + next() % most).min(20_011);
                ends.push(row);
            }
            let mut all = ends.windows(2);
            s.stretches(ends[0], ends[1..].iter().copied(), |found| {
                let rows = all.next().unwrap();
                let part = &values[rows[0]..rows[1]];
                assert_eq!(found.range, fold(part), "{rows:?}");
                let ends = [found.first, found.last].map(f64::to_bits);
                assert!(part.is_empty() || ends == [part[0], part[part.len() - 1]].map(|v| (v + 0.0).to_bits()));
            });
            assert!(all.next().is_none());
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
        let some = |n: usize| Numbers::from(all[..n].to_vec());
        let mut s = Series::new(Arc::new(some(1)));
        let steps = |n: usize| some(n).map(|v| (v / 300.0).floor());
        let mut runs = Runs::new(&steps(1), false);
        let mut from = 1;
        for step in [1, 1, 2, 28, 1, 30, 400, 48, 1, 511, 513, 3000, 5, 4458].into_iter().cycle() {
            let to = (from + step).min(all.len());
            s.grow(Arc::new(some(to)), from);
            runs.grow(&steps(to), from, false);
            let new = Series::new(Arc::new(some(to)));
            assert_eq!((&s.levels, s.range), (&new.levels, new.range), "{to}");
            assert_eq!((s.valid, s.alone, s.sparse), (new.valid, new.alone, new.sparse), "{to}");
            from = to;
            if to == all.len() {
                break;
            }
        }
        assert_eq!(runs.start, Runs::new(&steps(all.len()), false).start);
    }

    /// The runs of values, one after another.
    fn plain_runs(values: &[f64], sparse: bool, map: impl Fn(usize, f64) -> f64) -> Vec<(u32, String)> {
        let mut out: Vec<(u32, f64)> = Vec::new();
        for (row, v) in values.iter().enumerate() {
            let v = if v.is_nan() { *v } else { map(row, *v) };
            let last = out.last().map_or(f64::INFINITY, |o| o.1);
            if v != last && !(v.is_nan() && (last.is_nan() || sparse)) {
                out.push((row as u32, v));
            }
        }
        out.into_iter().map(|(row, v)| (row, v.to_string())).collect()
    }

    #[test]
    fn runs_are_like_those_of_single_values() {
        let mut seed = 11u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let texts = |r: &Runs| r.start.iter().copied().zip(r.value.iter().map(|v| v.to_string())).collect::<Vec<_>>();
        for (often, gaps, most, plus) in [
            (1, 0, 3, 0.0),
            (1, 9, 200, 0.0),
            (700, 0, 5, 0.25),
            (5000, 3000, 70_000, 0.0),
            (3, 2, 1 << 40, 0.1),
            (90, 400, 4, 1e16),
        ] {
            let mut last = 0;
            let mut one = |i: usize| match i {
                9000..13_000 => 7.0,
                13_000..20_000 => i as f64 + plus,
                _ => {
                    last = if next(often) == 0 { next(most) } else { last };
                    if gaps > 0 && next(gaps) == 0 { f64::NAN } else { last as f64 * (1.0 - plus) + plus }
                }
            };
            let v: Vec<f64> = (0..30_000).map(&mut one).collect();
            let all = Numbers::from(v.clone());
            // Differ in bits that the values have no room for.
            let exact: Vec<u64> = (0..v.len() as u64).map(|i| (1 << 60) + i / 700).collect();
            for sparse in [false, true] {
                for cut in [0, 1, 4096, 10_050, 30_000] {
                    let mut r = Runs::new(&Numbers::from(v[..cut].to_vec()), sparse);
                    r.grow(&all, cut, sparse);
                    assert_eq!(texts(&r), plain_runs(&v, sparse, |_, v| v), "{often} {gaps} {cut}");
                }
                let bits = [Some(0), Some(1), Some(5), Some(60), None];
                for exact in [None, Some(&exact[..])] {
                    let register = |row: usize, v: f64| exact.map_or_else(|| register(v), |e| e[row]);
                    let mut lanes = bits.map(|_| Runs::default());
                    let mut of: Vec<_> = bits.into_iter().zip(&mut lanes).collect();
                    grow_bits(&mut of, &Numbers::from(v[..5000].to_vec()), exact, 0, sparse);
                    grow_bits(&mut of, &all, exact, 5000, sparse);
                    for (bit, runs) in bits.iter().zip(&lanes) {
                        let map = |row, v| bit.map_or(0.0, |b| (register(row, v) >> b & 1) as f64);
                        assert_eq!(texts(runs), plain_runs(&v, sparse, map), "{often} {gaps} {bit:?}");
                    }
                    let filled = v.iter().enumerate().filter(|(_, v)| !v.is_nan());
                    let want = filled.fold(0, |all, (row, v)| all | register(row, *v));
                    assert_eq!(used(&all, exact, 0), want);
                }
            }
        }
    }

    #[test]
    fn finds_the_values_between_empty_cells() {
        let mut values = vec![f64::NAN; 1000];
        (values[70], values[71], values[500], values[999]) = (1.0, 2.0, f64::INFINITY, 3.0);
        let s = Series::new(Arc::new(values.clone().into()));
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
        let s = Series::new(Arc::new(vec![1.0, n, n, 2.0, n, n, 3.0, n].into()));
        assert!(s.sparse);
        assert_eq!(s.at(5), 2.0);
        let r = Runs::new(&s.values, true);
        assert_eq!(r.start, [0, 3, 6]);
        assert!(!Series::new(Arc::new(vec![1.0, 2.0, n, n, 2.0, 3.0].into())).sparse);
    }

    #[test]
    fn values_that_stand_alone_are_counted() {
        let mut seed = 3u64;
        for n in [1, 2, 3, 40, 4096, 4097, 9000] {
            for rare in [1, 2, 3, 50] {
                let mut next = || {
                    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                    if (seed >> 33).is_multiple_of(rare) { 1.5 } else { f64::NAN }
                };
                let v: Vec<f64> = (0..n).map(|_| next()).collect();
                let empty = |i: usize| v.get(i).is_none_or(|v| v.is_nan());
                let alone = (0..n).filter(|i| !empty(*i) && empty(i.wrapping_sub(1)) && empty(i + 1)).count();
                let s = Series::new(Arc::new(v.clone().into()));
                assert_eq!((s.alone, s.valid), (alone, v.iter().filter(|v| !v.is_nan()).count()), "{n} {rare}");
            }
        }
    }
}
