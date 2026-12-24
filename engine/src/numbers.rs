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

const POWERS: [f64; 10] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9];

/// The least and the greatest value times `per`, if all of them are whole then.
fn whole(values: &[f64], per: f64) -> Option<(f64, f64)> {
    let (mut lo, mut hi) = (f64::INFINITY, f64::NEG_INFINITY);
    for part in values.chunks(64) {
        let mut good = true;
        for v in part {
            // Ties do not matter, since they are not whole. WebAssembly can only do it this way at once.
            let k = (v * per).round_ties_even();
            // Nothing is wrong with an empty cell.
            good &= (k / per == *v && k.abs() < 9e15) | v.is_nan();
            (lo, hi) = (lo.min(k), hi.max(k));
        }
        if !good {
            return None;
        }
    }
    Some((lo, hi))
}

impl Chunk {
    /// `places` is how many decimals the values before had, which are likely the same.
    pub fn new(values: &[f64], places: &mut usize) -> Self {
        let first = values.first().copied().unwrap_or(f64::NAN);
        if values.iter().all(|v| *v == first) {
            return Self::Same(first);
        }
        if values.iter().all(|v| v.is_nan()) {
            return Self::Same(f64::NAN);
        }
        let single = || values.iter().all(|v| *v as f32 as f64 == *v || v.is_nan());
        // More than they have make the numbers larger, after a single value with many of them.
        let fewer = places.checked_sub(1).is_some_and(|p| whole(values, POWERS[p]).is_some());
        let likely = (!fewer).then_some(*places);
        let found = likely.into_iter().chain(0..POWERS.len()).find_map(|p| Some((p, whole(values, POWERS[p])?)));
        if let Some((p, (lo, hi))) = found {
            *places = p;
            let scale = Scale { base: lo, per: POWERS[p] };
            // The cast turns an empty cell into 0, so it needs its own number.
            let stored =
                |v: &f64, none: u32| if v.is_nan() { none } else { ((v * scale.per).round_ties_even() - lo) as u32 };
            match hi - lo {
                0.0..255.0 => return Self::Byte(scale, values.iter().map(|v| stored(v, 255) as u8).collect()),
                255.0..65_535.0 => {
                    return Self::Short(scale, values.iter().map(|v| stored(v, 65_535) as u16).collect());
                }
                65_535.0..4_294_967_295.0 if !single() => {
                    return Self::Int(scale, values.iter().map(|v| stored(v, u32::MAX)).collect());
                }
                _ => {}
            }
        }
        if single() { Self::Single(values.iter().map(|v| *v as f32).collect()) } else { Self::Double(values.into()) }
    }

    #[inline]
    fn at(&self, i: usize) -> f64 {
        let scaled = |s: &Scale, k: u32, none: u32| if k == none { f64::NAN } else { (s.base + k as f64) / s.per };
        match self {
            Self::Same(v) => *v,
            Self::Byte(s, v) => scaled(s, v[i] as u32, 255),
            Self::Short(s, v) => scaled(s, v[i] as u32, 65_535),
            Self::Int(s, v) => scaled(s, v[i], u32::MAX),
            Self::Single(v) => v[i] as f64,
            Self::Double(v) => v[i],
        }
    }

    /// Writes the values from `from` on to `out`.
    #[inline]
    fn read(&self, from: usize, out: &mut [f64]) {
        fn scaled<T: Copy + PartialEq + Into<f64>>(s: &Scale, v: &[T], none: T, out: &mut [f64]) {
            for (out, k) in out.iter_mut().zip(v) {
                *out = if *k == none { f64::NAN } else { (s.base + (*k).into()) / s.per };
            }
        }
        let to = from + out.len();
        match self {
            Self::Same(v) => out.fill(*v),
            Self::Byte(s, v) => scaled(s, &v[from..to], 255, out),
            Self::Short(s, v) => scaled(s, &v[from..to], 65_535, out),
            Self::Int(s, v) => scaled(s, &v[from..to], u32::MAX, out),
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

    /// Passes the values of some rows to `each`, up to `CHUNK` at once, with the row of the first one.
    pub fn each(&self, rows: Range<usize>, mut each: impl FnMut(usize, &[f64])) {
        let mut buffer = [0.0; CHUNK];
        let mut at = rows.start;
        while at < rows.end {
            let n = (CHUNK - at % CHUNK).min(rows.end - at);
            match self.chunks.get(at / CHUNK) {
                Some(c) => {
                    c.read(at % CHUNK, &mut buffer[..n]);
                    each(at, &buffer[..n]);
                }
                None => {
                    let from = at - self.chunks.len() * CHUNK;
                    each(at, &self.tail[from..from + n]);
                }
            }
            at += n;
        }
    }

    /// The value that all rows of a chunk have, if it is the same, and the first row after them.
    pub fn same(&self, row: usize) -> Option<(f64, usize)> {
        match self.chunks.get(row / CHUNK) {
            Some(Chunk::Same(v)) => Some((*v, (row / CHUNK + 1) * CHUNK)),
            _ => None,
        }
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

    pub fn map(&self, f: impl Fn(f64) -> f64) -> Self {
        let mut out = Builder::default();
        self.each(0..self.len(), |_, v| v.iter().for_each(|v| out.push(f(*v))));
        out.finish()
    }

    pub fn extend(&mut self, more: impl IntoIterator<Item = f64>) {
        for v in more {
            self.tail.push(v);
            if self.tail.len() == CHUNK {
                self.chunks.push(Chunk::new(&self.tail, &mut self.places));
                self.tail.clear();
            }
        }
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
        self.0.chunks.push(Chunk::new(&self.0.tail, &mut self.0.places));
        self.0.tail.clear();
    }

    pub fn extend(&mut self, mut v: &[f64]) {
        while !v.is_empty() {
            let (now, rest) = v.split_at(v.len().min(CHUNK - self.0.tail.len()));
            if now.len() == CHUNK {
                self.0.chunks.push(Chunk::new(now, &mut self.0.places));
            } else {
                self.0.tail.extend_from_slice(now);
                if self.0.tail.len() == CHUNK {
                    self.flush();
                }
            }
            v = rest;
        }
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

impl Strip {
    /// `row` is the one of the first value.
    pub fn new(row: usize) -> Self {
        let missing = (CHUNK - row % CHUNK) % CHUNK;
        Self { head: Vec::new(), missing, chunks: Vec::new(), tail: Vec::new(), places: 0 }
    }

    pub fn extend(&mut self, values: impl IntoIterator<Item = f64>) {
        let mut values = values.into_iter();
        let before = self.head.len();
        self.head.extend(values.by_ref().take(self.missing));
        self.missing -= self.head.len() - before;
        for v in values {
            self.tail.push(v);
            if self.tail.len() == CHUNK {
                self.chunks.push(Chunk::new(&self.tail, &mut self.places));
                self.tail.clear();
            }
        }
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

    /// Joins strips that follow each other.
    pub fn join(strips: impl IntoIterator<Item = Self>) -> Numbers {
        let mut out = Builder::default();
        for mut s in strips {
            out.extend(&s.head);
            debug_assert!(s.chunks.is_empty() || out.0.tail.is_empty());
            out.0.chunks.append(&mut s.chunks);
            out.extend(&s.tail);
        }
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
                v.chunks(size / 3 + 1).for_each(|v| s.extend(v.iter().copied()));
                s
            });
            assert!(same(Strip::join(strips).iter(), &values), "{size}");
        }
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
