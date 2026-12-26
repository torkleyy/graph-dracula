//! The values of a column in as few bytes as they need. Most measurements have few digits, so a whole number of one, two
//! or four bytes and a common scale give back exactly what was in the file.

use std::ops::Range;

/// The values that share a scale.
pub const CHUNK: usize = 4096;

/// `(base + stored) / per`. Both are whole, so that the result is rounded only once, like the number in the file.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Scale {
    pub base: f64,
    pub per: f64,
}

/// The highest stored number stands for an empty cell.
#[derive(Clone, Debug)]
pub enum Chunk {
    /// The same value everywhere, which may be none.
    Same(f64),
    Byte(Scale, Box<[u8]>),
    Short(Scale, Box<[u16]>),
    Int(Scale, Box<[u32]>),
    Single(Box<[f32]>),
    Double(Box<[f64]>),
}

/// The whole numbers of a chunk. They are in the same order as the values that they stand for.
pub trait Stored: Copy + Ord + Default + Into<f64> {
    /// Stands for an empty cell.
    const NONE: Self;

    /// Empty cells, then zeros, then empty cells. Brought together with a block of numbers, a part of these leaves out
    /// those before or after some row.
    const EDGES: [Self; 96];

    /// The next number, and zero for an empty cell.
    fn next(self) -> Self;

    /// The number of which the other one is the next.
    fn before(self) -> Self;

    /// The number, or an empty cell if the other one is that. The other one is zero otherwise.
    fn or(self, edge: Self) -> Self;
}

macro_rules! stored {
    ($($of:ty)*) => { $(impl Stored for $of {
        const NONE: Self = Self::MAX;
        const EDGES: [Self; 96] = {
            let mut edges = [Self::MAX; 96];
            let mut i = 32;
            while i < 64 {
                edges[i] = 0;
                i += 1;
            }
            edges
        };

        #[inline(always)]
        fn next(self) -> Self {
            self.wrapping_add(1)
        }

        #[inline(always)]
        fn before(self) -> Self {
            self.wrapping_sub(1)
        }

        #[inline(always)]
        fn or(self, edge: Self) -> Self {
            self | edge
        }
    })* };
}

stored!(u8 u16 u32);

impl Scale {
    /// The value of a stored number.
    #[inline(always)]
    pub fn of<T: Stored>(&self, k: T) -> f64 {
        if k == T::NONE { f64::NAN } else { (self.base + k.into()) / self.per }
    }

    fn read<T: Stored>(&self, v: &[T], out: &mut [f64]) {
        out.iter_mut().zip(v).for_each(|(out, k)| *out = self.of(*k));
    }
}

/// Values of some rows in the way that they are stored.
pub enum Kept<'a> {
    /// One value, and how many rows have it.
    Same(f64, usize),
    Byte(Scale, &'a [u8]),
    Short(Scale, &'a [u16]),
    Int(Scale, &'a [u32]),
    Plain(&'a [f64]),
}

const POWERS: [f64; 10] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9];

/// A number plus this has no room for a fraction, so its bits differ from those of this by the whole number. That is
/// how the compiler can round many at once and make whole numbers of them.
const ROUND: f64 = (3u64 << 51) as f64;
/// For numbers below this.
const LARGE: i64 = 1 << 51;
/// Whole numbers get this added, so that small ones on both sides of zero have the same upper half.
const MIDDLE: i64 = 1 << 31;

/// The least and the greatest of the values times `per`, if all are whole.
struct Whole {
    lo: i64,
    hi: i64,
    /// Whether some cells are empty.
    gaps: bool,
}

/// `v * per + ROUND`, in one step where the processor has one for it.
#[inline(always)]
fn rounded(v: f64, per: f64) -> f64 {
    if cfg!(target_arch = "aarch64") { v.mul_add(per, ROUND) } else { v * per + ROUND }
}

/// How many numbers are checked before the next step. Enough for the compiler to make a loop, which needs less than a long
/// list of all steps.
const PART: usize = 512;

/// Writes the values times `per`, plus `MIDDLE`, to `out`, and `none` for empty cells. Tells whether all are whole.
#[inline(always)]
fn part_whole<const GAPS: bool>(v: &[f64; PART], per: f64, none: u64, out: &mut [u64; PART]) -> bool {
    let mut good = true;
    for i in 0..PART {
        // Ties do not matter, since they are not whole.
        let shifted = rounded(v[i], per);
        let k = shifted.to_bits().wrapping_sub(ROUND.to_bits() - MIDDLE as u64);
        let gap = GAPS && v[i].is_nan();
        out[i] = if gap { none } else { k };
        good &= ((shifted - ROUND) / per == v[i]) | gap;
    }
    good
}

/// Writes the lower half of the values times `per`, plus `MIDDLE`, to `out`. Not all of them may be empty.
fn whole(values: &[f64; CHUNK], per: f64, out: &mut [u32; CHUNK]) -> Option<Whole> {
    let filled = values.iter().find(|v| !v.is_nan())?;
    let right = |v: &f64| v.is_nan() | ((rounded(*v, per) - ROUND) / per == *v);
    // Mostly the first ones tell already.
    if !right(filled) || !values[..16].iter().all(right) {
        return None;
    }
    let none = rounded(*filled, per).to_bits().wrapping_sub(ROUND.to_bits() - MIDDLE as u64);
    let mut all = Whole { lo: i64::MAX, hi: i64::MIN, gaps: values[0].is_nan() };
    let mut whole = [0; PART];
    for (v, out) in values.as_chunks::<PART>().0.iter().zip(out.as_chunks_mut::<PART>().0) {
        all.gaps = all.gaps || !part_whole::<false>(v, per, none, &mut whole);
        if all.gaps && !part_whole::<true>(v, per, none, &mut whole) {
            return None;
        }
        let upper = (whole[0] >> 32) as u32;
        let (mut least, mut most, mut other) = (u32::MAX, 0, 0);
        for i in 0..PART {
            out[i] = whole[i] as u32;
            (least, most) = (least.min(out[i]), most.max(out[i]));
            other |= (whole[i] >> 32) as u32 ^ upper;
        }
        let number = |k: u64| (k as i64).wrapping_sub(MIDDLE);
        if other == 0 {
            let whole = |lower: u32| number((upper as u64) << 32 | lower as u64);
            (all.lo, all.hi) = (all.lo.min(whole(least)), all.hi.max(whole(most)));
        } else {
            all.lo = whole.iter().fold(all.lo, |lo, k| lo.min(number(*k)));
            all.hi = whole.iter().fold(all.hi, |hi, k| hi.max(number(*k)));
        }
    }
    (all.lo > -LARGE && all.hi < LARGE).then_some(all)
}

/// Fills empty cells with the last value.
fn hold<T: Copy>(mut last: T, is_empty: impl Fn(T) -> bool, v: &mut [T]) {
    for v in v {
        last = if is_empty(*v) { last } else { *v };
        *v = last;
    }
}

impl Chunk {
    /// The same with empty cells filled by the last value, if that can be stored like the others.
    fn hold(&self, last: f64) -> Option<Self> {
        fn stored<T: Stored>(v: &[T], last: f64) -> Option<Box<[T]>> {
            let mut out: Box<[T]> = v.into();
            if v.iter().fold(false, |any, k| any | (*k == T::NONE)) {
                if v[0] == T::NONE && !last.is_nan() {
                    return None;
                }
                hold(T::NONE, |k| k == T::NONE, &mut out);
            }
            Some(out)
        }
        Some(match self {
            Self::Same(v) => Self::Same(if v.is_nan() { last } else { *v }),
            Self::Byte(s, v) => Self::Byte(*s, stored(v, last)?),
            Self::Short(s, v) => Self::Short(*s, stored(v, last)?),
            Self::Int(s, v) => Self::Int(*s, stored(v, last)?),
            Self::Single(_) | Self::Double(_) => return None,
        })
    }

    /// `places` is how many decimals the values before had, which are likely the same.
    pub fn new(values: &[f64; CHUNK], places: &mut usize) -> Self {
        let first = values[0];
        if values.iter().all(|v| *v == first) {
            return Self::Same(first);
        }
        if values.iter().all(|v| v.is_nan()) {
            return Self::Same(f64::NAN);
        }
        let single = || values.iter().all(|v| *v as f32 as f64 == *v || v.is_nan());
        let mut lower = [0; CHUNK];
        // More than they have make the numbers larger, after a single value with many of them.
        let fewer = places.checked_sub(1).is_some_and(|p| whole(values, POWERS[p], &mut lower).is_some());
        let likely = (!fewer).then_some(*places);
        let mut tries = likely.into_iter().chain(0..POWERS.len());
        if let Some((p, all)) = tries.find_map(|p| Some((p, whole(values, POWERS[p], &mut lower)?))) {
            *places = p;
            let scale = Scale { base: all.lo as f64, per: POWERS[p] };
            fn stored<T: Stored>(values: &[f64], lower: &[u32], all: &Whole, cut: impl Fn(u32) -> T) -> Box<[T]> {
                let base = (all.lo + MIDDLE) as u32;
                if !all.gaps {
                    return lower.iter().map(|k| cut(k.wrapping_sub(base))).collect();
                }
                let one = |(v, k): (&f64, &u32)| if v.is_nan() { T::NONE } else { cut(k.wrapping_sub(base)) };
                values.iter().zip(lower).map(one).collect()
            }
            match all.hi - all.lo {
                0..255 => return Self::Byte(scale, stored(values, &lower, &all, |k| k as u8)),
                255..65_535 => return Self::Short(scale, stored(values, &lower, &all, |k| k as u16)),
                65_535..4_294_967_295 if !single() => return Self::Int(scale, stored(values, &lower, &all, |k| k)),
                _ => {}
            }
        }
        if single() {
            Self::Single(values.iter().map(|v| *v as f32).collect())
        } else {
            Self::Double(values.as_slice().into())
        }
    }

    #[inline]
    fn at(&self, i: usize) -> f64 {
        match self {
            Self::Same(v) => *v,
            Self::Byte(s, v) => s.of(v[i]),
            Self::Short(s, v) => s.of(v[i]),
            Self::Int(s, v) => s.of(v[i]),
            Self::Single(v) => v[i] as f64,
            Self::Double(v) => v[i],
        }
    }

    /// Writes the values from `from` on to `out`.
    #[inline]
    fn read(&self, from: usize, out: &mut [f64]) {
        let to = from + out.len();
        match self {
            Self::Same(v) => out.fill(*v),
            Self::Byte(s, v) => s.read(&v[from..to], out),
            Self::Short(s, v) => s.read(&v[from..to], out),
            Self::Int(s, v) => s.read(&v[from..to], out),
            Self::Single(v) => out.iter_mut().zip(&v[from..to]).for_each(|(out, v)| *out = *v as f64),
            Self::Double(v) => out.copy_from_slice(&v[from..to]),
        }
    }
}

/// Numbers by their row, with NaN for those that are missing.
#[derive(Clone, Default, Debug)]
pub struct Numbers {
    /// All are full.
    chunks: Vec<Chunk>,
    /// What comes after them, and does not fill another one.
    tail: Vec<f64>,
    places: usize,
}

/// Loads a value into the cache without waiting for it.
#[inline(always)]
fn fetch<T>(v: &T) {
    let v = std::ptr::from_ref(v);
    // SAFETY: neither changes anything.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        std::arch::asm!("prfm pldl1keep, [{v}]", v = in(reg) v, options(nostack, readonly, preserves_flags));
    }
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(v.cast());
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    let _ = v;
}

impl Numbers {
    /// Of chunks that are full, and fewer values than another one has.
    pub fn from_chunks(chunks: Vec<Chunk>, tail: Vec<f64>) -> Self {
        Self { chunks, tail, places: 0 }
    }

    pub fn chunks(&self) -> (&[Chunk], &[f64]) {
        (&self.chunks, &self.tail)
    }

    pub fn len(&self) -> usize {
        self.chunks.len() * CHUNK + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The value in a row that exists.
    #[inline]
    pub fn at(&self, i: usize) -> f64 {
        match self.chunks.get(i / CHUNK) {
            Some(c) => c.at(i % CHUNK),
            None => self.tail[i - self.chunks.len() * CHUNK],
        }
    }

    /// Loads a value into the cache, for a look at it soon after.
    #[inline(always)]
    pub fn fetch(&self, i: usize) {
        match self.chunks.get(i / CHUNK) {
            Some(Chunk::Byte(_, v)) => fetch(&v[i % CHUNK]),
            Some(Chunk::Short(_, v)) => fetch(&v[i % CHUNK]),
            Some(Chunk::Int(_, v)) => fetch(&v[i % CHUNK]),
            Some(Chunk::Single(v)) => fetch(&v[i % CHUNK]),
            Some(Chunk::Double(v)) => fetch(&v[i % CHUNK]),
            Some(Chunk::Same(_)) | None => {}
        }
    }

    pub fn get(&self, i: usize) -> Option<f64> {
        (i < self.len()).then(|| self.at(i))
    }

    pub fn first(&self) -> Option<f64> {
        self.get(0)
    }

    pub fn last(&self) -> Option<f64> {
        self.len().checked_sub(1).map(|i| self.at(i))
    }

    /// Writes the values from row `from` on to `out`.
    #[inline]
    pub fn read(&self, mut from: usize, mut out: &mut [f64]) {
        while !out.is_empty() {
            let at = from % CHUNK;
            let n = match self.chunks.get(from / CHUNK) {
                Some(c) => {
                    let n = out.len().min(CHUNK - at);
                    c.read(at, &mut out[..n]);
                    n
                }
                None => {
                    let at = from - self.chunks.len() * CHUNK;
                    out.copy_from_slice(&self.tail[at..at + out.len()]);
                    return;
                }
            };
            from += n;
            out = &mut out[n..];
        }
    }

    /// Passes the values of some rows to `each` as they are stored, up to `CHUNK` at once, with the row of the first one.
    pub fn kept(&self, rows: Range<usize>, mut each: impl FnMut(usize, Kept)) {
        let mut at = rows.start;
        while at < rows.end {
            let n = (CHUNK - at % CHUNK).min(rows.end - at);
            let some = at % CHUNK..at % CHUNK + n;
            let kept = match self.chunks.get(at / CHUNK) {
                Some(Chunk::Same(v)) => Kept::Same(*v, n),
                Some(Chunk::Byte(s, v)) => Kept::Byte(*s, &v[some]),
                Some(Chunk::Short(s, v)) => Kept::Short(*s, &v[some]),
                Some(Chunk::Int(s, v)) => Kept::Int(*s, &v[some]),
                Some(Chunk::Double(v)) => Kept::Plain(&v[some]),
                Some(Chunk::Single(v)) => {
                    let mut buffer = [0.0; CHUNK];
                    buffer.iter_mut().zip(&v[some]).for_each(|(out, v)| *out = *v as f64);
                    each(at, Kept::Plain(&buffer[..n]));
                    at += n;
                    continue;
                }
                None => Kept::Plain(&self.tail[some]),
            };
            each(at, kept);
            at += n;
        }
    }

    /// Passes the values of some rows to `each`, up to `CHUNK` at once, with the row of the first one.
    pub fn each(&self, rows: Range<usize>, mut each: impl FnMut(usize, &[f64])) {
        let mut buffer = [0.0; CHUNK];
        self.kept(rows, |row, kept| {
            let n = match kept {
                Kept::Plain(v) => return each(row, v),
                Kept::Same(v, n) => {
                    buffer[..n].fill(v);
                    n
                }
                Kept::Byte(s, v) => (s.read(v, &mut buffer), v.len()).1,
                Kept::Short(s, v) => (s.read(v, &mut buffer), v.len()).1,
                Kept::Int(s, v) => (s.read(v, &mut buffer), v.len()).1,
            };
            each(row, &buffer[..n]);
        });
    }

    pub fn iter(&self) -> Iter<'_> {
        self.range(0..self.len())
    }

    pub fn range(&self, rows: Range<usize>) -> Iter<'_> {
        let end = rows.end.min(self.len());
        Iter { numbers: self, buffer: [0.0; 64], next: 0, filled: 0, row: rows.start.min(end), end }
    }

    pub fn to_vec(&self) -> Vec<f64> {
        let mut out = vec![0.0; self.len()];
        self.read(0, &mut out);
        out
    }

    pub fn map(&self, mut f: impl FnMut(f64) -> f64) -> Self {
        let mut out = Builder::default();
        self.each(0..self.len(), |_, v| v.iter().for_each(|v| out.push(f(*v))));
        out.finish()
    }

    pub fn extend(&mut self, more: impl IntoIterator<Item = f64>) {
        for v in more {
            self.tail.push(v);
            if let Some(all) = self.tail.first_chunk() {
                self.chunks.push(Chunk::new(all, &mut self.places));
                self.tail.clear();
            }
        }
    }

    /// Fills empty cells with the last value.
    pub fn hold(&self) -> Self {
        let mut last = f64::NAN;
        let mut places = self.places;
        let mut some = [0.0; CHUNK];
        let fill = |c: &Chunk| {
            let filled = c.hold(last).unwrap_or_else(|| {
                c.read(0, &mut some);
                hold(last, |v| v.is_nan(), &mut some);
                Chunk::new(&some, &mut places)
            });
            last = filled.at(CHUNK - 1);
            filled
        };
        let chunks = self.chunks.iter().map(fill).collect();
        let mut tail = self.tail.clone();
        hold(last, |v| v.is_nan(), &mut tail);
        Self { chunks, tail, places: self.places }
    }

    /// The first of `rows` for which `before` is not true, if it is true for all rows up to some point.
    #[inline]
    pub fn partition_point(&self, rows: Range<usize>, before: impl Fn(f64) -> bool) -> usize {
        let (mut lo, mut hi) = (rows.start, rows.end);
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if before(self.at(mid)) { lo = mid + 1 } else { hi = mid }
        }
        lo
    }

    /// The numbers of `n` rows, from 0 on.
    pub fn counting(n: usize) -> Self {
        let stored: Box<[u16]> = (0..CHUNK as u16).collect();
        let chunk = |k: usize| Chunk::Short(Scale { base: (k * CHUNK) as f64, per: 1.0 }, stored.clone());
        let full = n / CHUNK;
        Self::from_chunks((0..full).map(chunk).collect(), (full * CHUNK..n).map(|i| i as f64).collect())
    }

    /// The values of some rows, one after another.
    pub fn pick(&self, rows: &[u32]) -> Self {
        let mut out = Builder::default();
        let mut some = [0.0; CHUNK];
        for rows in rows.chunks(CHUNK) {
            let some = &mut some[..rows.len()];
            let first = rows[0] as usize;
            // Often only a few rows are left out.
            if rows.array_windows().fold(true, |all, [a, b]| all & (a.wrapping_add(1) == *b)) {
                self.read(first, some);
            } else {
                some.iter_mut().zip(rows).for_each(|(out, row)| *out = self.at(*row as usize));
            }
            out.extend(some);
        }
        out.finish()
    }

    /// Times as seconds, with nothing for `i64::MIN`.
    pub fn seconds(ns: &[i64]) -> Self {
        let mut out = Builder::default();
        let mut some = [0.0; CHUNK];
        for ns in ns.chunks(CHUNK) {
            for (out, v) in some.iter_mut().zip(ns) {
                *out = if *v == i64::MIN { f64::NAN } else { *v as f64 / 1e9 };
            }
            out.extend(&some[..ns.len()]);
        }
        out.finish()
    }

    pub fn is_sorted(&self) -> bool {
        let (mut last, mut sorted) = (f64::NEG_INFINITY, true);
        self.each(0..self.len(), |_, v| {
            sorted &= last <= v[0] && v.array_windows().all(|[a, b]| a <= b);
            last = v[v.len() - 1];
        });
        sorted
    }

    /// The bytes that the values take.
    pub fn bytes(&self) -> usize {
        let of = |c: &Chunk| match c {
            Chunk::Same(_) => 0,
            Chunk::Byte(..) => CHUNK,
            Chunk::Short(..) => CHUNK * 2,
            Chunk::Int(..) | Chunk::Single(_) => CHUNK * 4,
            Chunk::Double(_) => CHUNK * 8,
        };
        self.chunks.iter().map(of).sum::<usize>() + self.chunks.capacity() * size_of::<Chunk>() + self.tail.len() * 8
    }
}

impl PartialEq for Numbers {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other.iter())
    }
}

impl From<Vec<f64>> for Numbers {
    fn from(v: Vec<f64>) -> Self {
        let mut out = Builder::default();
        out.extend(&v);
        out.finish()
    }
}

impl FromIterator<f64> for Numbers {
    fn from_iter<I: IntoIterator<Item = f64>>(values: I) -> Self {
        let mut out = Self::default();
        out.extend(values);
        out
    }
}

pub struct Iter<'a> {
    numbers: &'a Numbers,
    buffer: [f64; 64],
    /// Which one of the buffer comes next, and how many it has.
    next: usize,
    filled: usize,
    /// The row after the buffer.
    row: usize,
    end: usize,
}

impl Iterator for Iter<'_> {
    type Item = f64;

    #[inline]
    fn next(&mut self) -> Option<f64> {
        if self.next == self.filled {
            self.filled = self.buffer.len().min(self.end - self.row);
            if self.filled == 0 {
                self.next = 0;
                return None;
            }
            self.numbers.read(self.row, &mut self.buffer[..self.filled]);
            self.row += self.filled;
            self.next = 0;
        }
        self.next += 1;
        Some(self.buffer[self.next - 1])
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.filled - self.next + self.end - self.row;
        (left, Some(left))
    }
}

impl ExactSizeIterator for Iter<'_> {}

/// Puts numbers together from one row to the next.
#[derive(Default)]
pub struct Builder(Numbers);

impl Builder {
    #[inline]
    pub fn push(&mut self, v: f64) {
        self.0.tail.push(v);
        if self.0.tail.len() == CHUNK {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if let Some(all) = self.0.tail.first_chunk() {
            self.0.chunks.push(Chunk::new(all, &mut self.0.places));
            self.0.tail.clear();
        }
    }

    pub fn extend(&mut self, mut v: &[f64]) {
        while !v.is_empty() {
            let (now, rest) = v.split_at(v.len().min(CHUNK - self.0.tail.len()));
            if let Some(all) = now.first_chunk() {
                self.0.chunks.push(Chunk::new(all, &mut self.0.places));
            } else {
                self.0.tail.extend_from_slice(now);
                if self.0.tail.len() == CHUNK {
                    self.flush();
                }
            }
            v = rest;
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds the same value many times.
    pub fn fill(&mut self, v: f64, mut n: usize) {
        while n > 0 && (!self.0.tail.is_empty() || n < CHUNK) {
            let some = n.min(CHUNK - self.0.tail.len());
            self.0.tail.resize(self.0.tail.len() + some, v);
            self.flush();
            n -= some;
        }
        if n > 0 {
            self.0.chunks.extend(std::iter::repeat_n(Chunk::Same(v), n / CHUNK));
            self.0.tail.resize(n % CHUNK, v);
        }
    }

    /// Adds other numbers, which is faster at the start of a chunk.
    pub fn append(&mut self, more: &Numbers) {
        if self.0.tail.is_empty() {
            self.0.chunks.extend_from_slice(&more.chunks);
            self.extend(&more.tail);
        } else {
            more.each(0..more.len(), |_, v| self.extend(v));
        }
    }

    /// Adds the rows that come next. It is faster if the strip was made for their place.
    pub fn join(&mut self, mut s: Strip) {
        self.extend(&s.head);
        if self.0.tail.is_empty() {
            self.0.chunks.append(&mut s.chunks);
        } else {
            let mut some = [0.0; CHUNK];
            for c in &s.chunks {
                c.read(0, &mut some);
                self.extend(&some);
            }
        }
        self.extend(&s.tail);
    }

    pub fn finish(mut self) -> Numbers {
        self.0.tail.shrink_to_fit();
        self.0
    }
}

/// The numbers of rows in the middle of a column. Several of them can be made at the same time, to be joined afterwards.
pub struct Strip {
    /// Up to where the first chunk begins, and how many of these are still missing.
    head: Vec<f64>,
    missing: usize,
    chunks: Vec<Chunk>,
    tail: Vec<f64>,
    places: usize,
}

crate::pack!(Strip { head, missing, chunks, tail, places });

impl Strip {
    /// `row` is the one of the first value.
    pub fn new(row: usize) -> Self {
        let missing = (CHUNK - row % CHUNK) % CHUNK;
        Self { head: Vec::new(), missing, chunks: Vec::new(), tail: Vec::new(), places: 0 }
    }

    /// Lets `more` add values at the end.
    #[inline]
    pub fn add(&mut self, more: impl FnOnce(&mut Vec<f64>)) {
        more(&mut self.tail);
        if self.tail.len() >= if self.missing > 0 { self.missing } else { CHUNK } {
            self.settle();
        }
    }

    /// How many values fit until the next chunk begins.
    pub fn room(&self) -> usize {
        let next = if self.missing > 0 { self.missing } else { CHUNK };
        next - self.tail.len()
    }

    /// Adds values at the end.
    pub fn append(&mut self, mut v: &[f64]) {
        while !v.is_empty() {
            let (now, rest) = v.split_at(self.room().min(v.len()));
            if let Some(all) = now.first_chunk() {
                self.chunks.push(Chunk::new(all, &mut self.places));
            } else {
                self.add(|all| all.extend_from_slice(now));
            }
            v = rest;
        }
    }

    fn settle(&mut self) {
        let mut done = self.missing;
        if done > 0 {
            self.head = self.tail[..done].to_vec();
            self.missing = 0;
        }
        while let Some(all) = self.tail[done..].first_chunk() {
            self.chunks.push(Chunk::new(all, &mut self.places));
            done += CHUNK;
        }
        self.tail.drain(..done);
    }

    pub fn len(&self) -> usize {
        self.head.len() + self.chunks.len() * CHUNK + self.tail.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Passes all values to `each`, some at a time.
    pub fn each(&self, mut each: impl FnMut(&[f64])) {
        each(&self.head);
        let mut some = [0.0; CHUNK];
        for c in &self.chunks {
            c.read(0, &mut some);
            each(&some);
        }
        each(&self.tail);
    }

    pub fn into_vec(self) -> Vec<f64> {
        if self.head.is_empty() && self.chunks.is_empty() {
            return self.tail;
        }
        let mut out = Vec::with_capacity(self.len());
        self.each(|v| out.extend_from_slice(v));
        out
    }

    /// Joins strips that follow each other.
    pub fn join(strips: impl IntoIterator<Item = Self>) -> Numbers {
        let mut out = Builder::default();
        strips.into_iter().for_each(|s| out.join(s));
        out.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers of many kinds, some of them for a long time.
    fn mixed(n: usize) -> Vec<f64> {
        let mut seed = 5u64;
        let mut next = move || {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        let one = |i: usize| {
            let r = next();
            match i / 5000 % 9 {
                _ if r % 97 == 0 => f64::NAN,
                0 => (r % 200) as f64 / 10.0 - 7.0,
                1 => 1.75e9 + i as f64 / 100.0,
                2 => (r % 9_000_000) as f64 / 1e4 - 300.0,
                3 => r as f64 * 1.234_567e-13,
                4 => (r as f32 / 7.0) as f64,
                5 => 42.0,
                6 => [f64::INFINITY, f64::NEG_INFINITY, 1.5][r as usize % 3],
                7 => f64::NAN,
                _ => r as f64 * 4e9,
            }
        };
        (0..n).map(one).collect()
    }

    fn same(a: impl IntoIterator<Item = f64>, b: &[f64]) -> bool {
        let a: Vec<f64> = a.into_iter().collect();
        a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a == b || a.is_nan() && b.is_nan())
    }

    #[test]
    fn one_long_number_makes_only_its_chunk_larger() {
        let long = |i: usize| if i == 5 { 0.123_456_789 } else { (i % 200) as f64 / 10.0 };
        let n: Numbers = (0..CHUNK * 20).map(long).collect();
        assert!(matches!(n.chunks[0], Chunk::Int(..) | Chunk::Double(_)));
        assert!(n.chunks[1..].iter().all(|c| matches!(c, Chunk::Byte(..))));
    }

    #[test]
    fn nothing_is_lost() {
        let values = mixed(100_000);
        let n = Numbers::from(values.clone());
        assert!(same(n.iter(), &values) && same(n.to_vec(), &values));
        assert!(same((0..values.len()).map(|i| n.at(i)), &values));
        assert!(same(values.iter().copied().collect::<Numbers>().iter(), &values));
        for (lo, hi) in [(0, 1), (4095, 4097), (4090, 13_000), (99_000, 100_000), (70, 70)] {
            assert!(same(n.range(lo..hi), &values[lo..hi]), "{lo}..{hi}");
            let mut all = Vec::new();
            n.each(lo..hi, |row, v| {
                assert_eq!(row, lo + all.len());
                all.extend_from_slice(v);
            });
            assert!(same(all, &values[lo..hi]), "{lo}..{hi}");
        }
        assert_eq!((n.get(100_000), Numbers::default().last()), (None, None));
    }

    #[test]
    fn empty_cells_hold_the_last_value() {
        for n in [0, 5, 4096, 100_000] {
            let values = mixed(n);
            let mut last = f64::NAN;
            let next = |v: &f64| {
                last = if v.is_nan() { last } else { *v };
                last
            };
            let want: Vec<f64> = values.iter().map(next).collect();
            assert!(same(Numbers::from(values).hold().iter(), &want));
        }
    }

    #[test]
    fn few_digits_take_few_bytes() {
        let bytes = |f: &dyn Fn(usize) -> f64| {
            let n: Numbers = (0..CHUNK * 10).map(f).collect();
            n.bytes() / n.len()
        };
        assert_eq!(bytes(&|_| 3.5), 0);
        assert_eq!(bytes(&|i| (i % 200) as f64 / 100.0), 1);
        assert_eq!(bytes(&|i| 1.75e9 + i as f64 / 100.0), 2);
        assert_eq!(bytes(&|i| (i * 7919 % 1_000_003) as f64 / 1e4), 4);
        assert_eq!(bytes(&|i| (i as f64).sqrt()), 8);
    }

    #[test]
    fn strips_join_wherever_they_were_cut() {
        let values = mixed(60_000);
        for size in [1000, 4096, 7001, 60_000] {
            let strips = values.chunks(size).enumerate().map(|(i, v)| {
                let mut s = Strip::new(i * size);
                v.chunks(size / 3 + 1).for_each(|v| s.append(v));
                s
            });
            assert!(same(Strip::join(strips).iter(), &values), "{size}");
        }
    }

    #[test]
    fn numbers_are_appended_anywhere() {
        let mut out = Builder::default();
        let mut want = Vec::new();
        for n in [0, 4096, 3, 10_000, 4093, 20_000, 9_000, 1] {
            let some = mixed(n);
            out.append(&Numbers::from(some.clone()));
            want.extend_from_slice(&some);
            out.fill(2.5, n / 2);
            want.extend(std::iter::repeat_n(2.5, n / 2));
            assert_eq!(out.len(), want.len());
        }
        assert!(same(out.finish().iter(), &want));
    }

    #[test]
    fn searches_and_order() {
        let n: Numbers = (0..20_000).map(|i| i as f64 / 4.0).collect();
        assert_eq!(n.partition_point(0..n.len(), |v| v < 1000.1), 4001);
        assert_eq!(n.partition_point(5000..6000, |v| v < 1.0), 5000);
        assert!(n.is_sorted() && !n.map(|v| -v).is_sorted());
        assert!(Numbers::from(vec![1.0, 1.0]).is_sorted() && !Numbers::from(vec![1.0, f64::NAN]).is_sorted());
    }
}
