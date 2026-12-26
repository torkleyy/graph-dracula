//! CSV loading: sniff the format from samples, then parse all columns in parallel.

pub mod share;

use crate::{
    marks::{count, marks, near},
    numbers::{self, CHUNK, Numbers, Strip},
    par,
    source::{Bytes, CUT_OFF, Text, block},
    time::{self, Like, Stamp},
};
use serde::{Deserialize, Serialize};
use std::{
    borrow::Cow,
    cell::Cell,
    collections::{BTreeMap, HashMap},
    hash::{BuildHasherDefault, Hasher},
    ops::Range,
    sync::{Arc, Mutex},
};

/// Text columns with more distinct values than this are not kept.
const MAX_LABELS: usize = 1 << 16;
const DELIMITERS: [u8; 5] = *b",;\t| ";
/// Up to here, f64 holds every whole number.
pub const EXACT: f64 = (1u64 << 53) as f64;

/// Format settings that replace the detected ones.
#[derive(Clone, Default, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overrides {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimal: Option<char>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    /// Column name (or pattern) → factor for its values.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub scale: BTreeMap<String, f64>,
    /// Every line is a row, even if a quote in it is not closed.
    #[serde(skip)]
    pub lines: bool,
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What this one leaves out is taken from `base`.
    pub fn over(self, base: Self) -> Self {
        let mut scale = base.scale;
        scale.extend(self.scale);
        Self {
            delimiter: self.delimiter.or(base.delimiter),
            decimal: self.decimal.or(base.decimal),
            header: self.header.or(base.header),
            scale,
            lines: self.lines || base.lines,
        }
    }

    pub fn scale(&self, columns: &mut [Column]) {
        for c in columns {
            if let Some(factor) = self.factor(&c.name) {
                c.scale(factor);
            }
        }
    }

    /// The factor for a column. Its exact name wins over a pattern.
    fn factor(&self, column: &str) -> Option<f64> {
        let pattern = || self.scale.iter().find(|(p, _)| glob(p, column)).map(|(_, f)| f);
        self.scale.get(column).or_else(pattern).copied()
    }
}

/// Case-insensitive match where `*` stands for any text and `?` for one character.
pub fn glob(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();
    let (mut i, mut j, mut star) = (0, 0, None);
    while j < t.len() {
        if i < p.len() && p[i] == '*' {
            star = Some((i, j));
            i += 1;
        } else if i < p.len() && (p[i] == '?' || p[i] == t[j]) {
            (i, j) = (i + 1, j + 1);
        } else if let Some((si, sj)) = star {
            star = Some((si, sj + 1));
            (i, j) = (si + 1, sj + 1);
        } else {
            return false;
        }
    }
    p[i..].iter().all(|c| *c == '*')
}

/// Columns that `pattern` refers to: an exact name wins over reading it as a pattern.
pub fn find_columns(pattern: &str, columns: &[String]) -> Vec<usize> {
    if let Some(i) = columns.iter().position(|c| c == pattern) {
        return vec![i];
    }
    (0..columns.len()).filter(|i| glob(pattern, &columns[*i])).collect()
}

#[derive(Clone)]
pub struct Format {
    pub delimiter: u8,
    pub decimal: u8,
    pub header: bool,
    pub encoding: &'static str,
    /// See `Overrides`.
    pub lines: bool,
}

#[derive(Clone)]
pub enum Data {
    Empty,
    /// Text with too many distinct values to plot.
    Prose,
    Number(Arc<Numbers>),
    /// Nanoseconds since the epoch (or midnight); `i64::MIN` where empty.
    Time {
        ns: Arc<Vec<i64>>,
        stamp: Stamp,
        offset: Option<i32>,
    },
    /// Indices into `labels`, NaN where empty.
    Text {
        codes: Arc<Numbers>,
        labels: Arc<Vec<String>>,
    },
}

#[derive(Clone)]
pub struct Column {
    pub name: String,
    pub unit: Option<String>,
    pub data: Data,
    /// Digits after the decimal separator, as written in the file.
    pub decimals: u8,
    /// Cells that were not empty but did not fit the column type.
    pub bad: usize,
    /// Written as `0x…`, so probably a register.
    pub hex: bool,
    /// Every bit of whole numbers beyond 2⁵³, which `data` rounds; 0 where empty.
    pub exact: Option<Arc<Vec<u64>>>,
}

impl Column {
    /// How many rows it has, unless none of them has a value.
    pub fn rows(&self) -> Option<usize> {
        match &self.data {
            Data::Number(v) | Data::Text { codes: v, .. } => Some(v.len()),
            Data::Time { ns, .. } => Some(ns.len()),
            Data::Empty | Data::Prose => None,
        }
    }

    fn scale(&mut self, factor: f64) {
        let Data::Number(values) = &mut self.data else { return };
        // Dividing by 10 is exact where multiplying by 0.1 is not.
        let inverse = (1.0 / factor).round();
        let exact = (1.0 / factor - inverse).abs() < 1e-9 * inverse.abs();
        *values = Arc::new(values.map(|v| if exact { v / inverse } else { v * factor }));
        self.decimals = (self.decimals as f64 - factor.abs().log10().floor()).clamp(0.0, 9.0) as u8;
        self.exact = None;
    }
}

#[derive(Clone)]
pub struct Table {
    /// How the text is written; none for files that are not text.
    pub format: Option<Format>,
    /// What kind of file it is, unless it is plain text.
    pub source: &'static str,
    pub columns: Vec<Column>,
    pub rows: usize,
    /// What the user should know about the content.
    pub notes: Vec<String>,
}

impl Table {
    /// Whether there is something to plot, and not only notes.
    pub fn is_useful(&self) -> bool {
        let count = |f: fn(&Data) -> bool| self.columns.iter().filter(|c| f(&c.data)).count();
        let (numbers, times) = (count(|d| matches!(d, Data::Number(_))), count(|d| matches!(d, Data::Time { .. })));
        self.rows > 1 && (numbers > 0 || times > 0 && self.columns.len() > 1)
    }
}

// ---------------------------------------------------------------- fields

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    delimiter: u8,
    /// Quoted text ends with its line.
    lines: bool,
    /// The delimiters and line breaks that were not passed yet in the 64 bytes before `marked`.
    marks: u64,
    marked: usize,
}

#[inline(always)]
fn trim(mut b: &[u8]) -> &[u8] {
    while let [b' ' | b'\r' | b'\t', rest @ ..] = b {
        b = rest;
    }
    while let [rest @ .., b' ' | b'\r' | b'\t'] = b {
        b = rest;
    }
    b
}

/// What a cell has inside of its quotes, or without the blanks around it.
#[inline(always)]
fn content(cell: &[u8]) -> &[u8] {
    if let [b'"', inner @ .., b'"'] = cell { inner } else { trim(cell) }
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8], pos: usize, delimiter: u8, lines: bool) -> Self {
        Self { data, pos, delimiter, lines, marks: 0, marked: pos }
    }

    /// The first delimiter or line break from `from` on, or the end of the data.
    #[inline(always)]
    fn stop(&mut self, from: usize) -> usize {
        loop {
            while self.marks == 0 {
                if self.marked >= self.data.len() {
                    return self.data.len();
                }
                let [delimiters, breaks] = marks(&near(self.data, self.marked), [self.delimiter, b'\n']);
                (self.marks, self.marked) = (delimiters | breaks, self.marked + 64);
            }
            let at = self.marked - 64 + self.marks.trailing_zeros() as usize;
            if at >= from {
                return at;
            }
            self.marks &= self.marks - 1;
        }
    }

    /// Finds the cells of the next records, as long as all of these have as many as there are `columns`, and nothing in
    /// them needs a closer look. Returns how many records there are.
    fn regular(&mut self, columns: usize, cells: &mut Found) -> usize {
        let d = self.data;
        // A run of blanks is one separator there.
        if self.delimiter == b' ' || self.pos >= d.len() {
            return 0;
        }
        let starts = &mut cells.starts;
        starts[0] = self.pos;
        // How many separators there are so far, and how many of them are line breaks.
        let (mut at, mut found, mut lines, mut good) = (self.pos, 0, 0, true);
        // Whether the bytes before are inside of quotes, for all bits, and whether the last one is a separator.
        let (mut inside, mut before) = (0u64, 1);
        while good && found < cells.limit && at + 64 <= d.len() {
            let [delimiters, mut breaks, quotes] = marks(&near(d, at), [self.delimiter, b'\n', b'"']);
            let mut all = delimiters | breaks;
            if quotes | inside != 0 {
                // From each opening quote up to before the closing one.
                let mut within = quotes;
                for n in [1, 2, 4, 8, 16, 32] {
                    within ^= within << n;
                }
                within ^= inside;
                let hidden = breaks & within;
                (all, breaks) = (all & !within, breaks & !within);
                let [returns] = marks(&near(d, at), *b"\r");
                let next = d.get(at + 64).is_none_or(|c| *c == self.delimiter || matches!(c, b'\n' | b'\r'));
                let after = (all | returns) >> 1 | (next as u64) << 63;
                // Quotes that are not around a whole cell, or go on in the next line.
                let bad = quotes & within & !(all << 1 | before) | quotes & !within & !after | hidden;
                if bad != 0 {
                    let earlier = bad.isolate_lowest_one() - 1;
                    (all, breaks, good) = (all & earlier, breaks & earlier, false);
                }
                inside = (within as i64 >> 63) as u64;
            }
            before = all >> 63;
            let count = all.count_ones() as usize;
            // Always some at once, as the number of them is hard to foresee.
            for starts in starts[found + 1..][..64].as_chunks_mut::<8>().0.iter_mut().take(count.div_ceil(8).max(1)) {
                for start in starts {
                    *start = at + all.trailing_zeros() as usize + 1;
                    all &= all.wrapping_sub(1);
                }
            }
            (at, found, lines) = (at + 64, found + count, lines + breaks.count_ones() as usize);
        }
        let mut records = found / columns;
        // Blank lines and comments are no records.
        let odd = |start: usize| d.get(start).is_none_or(|c| matches!(c, b'\n' | b'\r' | b'#'));
        let ends = |start: usize| d[start - 1] == b'\n';
        let wrong = (0..records)
            .fold(records != lines, |any, k| any | odd(starts[k * columns]) | !ends(starts[(k + 1) * columns]));
        if wrong {
            let regular = |k: &usize| {
                let cells = &starts[k * columns..][..=columns];
                !odd(cells[0]) && ends(cells[columns]) && !cells[1..columns].iter().any(|s| ends(*s))
            };
            records = (0..records).take_while(regular).count();
        }
        // The next time, it may be the same.
        cells.limit = if wrong || !good { (records * columns).max(1) } else { (cells.limit * 2).min(CELLS) };
        if records > 0 {
            self.pos = starts[records * columns];
            (self.marks, self.marked) = (0, self.pos);
        }
        records
    }

    /// The next field without quotes and blanks, and whether it ended its record.
    #[inline]
    fn field(&mut self) -> (&'a [u8], bool) {
        let (d, n) = (self.data, self.data.len());
        let mut i = self.pos;
        while i < n && d[i] == b' ' {
            i += 1;
        }
        let mut start = i;
        let mut quoted = None;
        if i < n
            && d[i] == b'"'
            && let Some(end) = self.closing_quote(i + 1)
        {
            start = i + 1;
            i = end;
            quoted = Some(&d[start..i]);
        }
        i = self.stop(i).min(n);
        let field = quoted.unwrap_or_else(|| trim(&d[start.min(i)..i]));
        (field, self.end(i))
    }

    /// Goes on behind a field that ends at `i`. Returns whether that is the end of its record.
    #[inline(always)]
    fn end(&mut self, mut i: usize) -> bool {
        let (d, n) = (self.data, self.data.len());
        if self.delimiter == b' ' {
            // Aligned columns: a run of blanks is one separator.
            while i < n && matches!(d[i], b' ' | b'\r') {
                i += 1;
            }
            let end = i >= n || d[i] == b'\n';
            self.pos = if end { i + 1 } else { i };
            return end;
        }
        self.pos = i + 1;
        i >= n || d[i] == b'\n'
    }

    /// Where the quoted text from `from` on ends. None if its quote is part of the text: one that is never closed
    /// would otherwise swallow the rows up to the next quote.
    fn closing_quote(&self, from: usize) -> Option<usize> {
        let d = self.data;
        let (mut i, mut lines) = (from, false);
        while *d.get(i)? != b'"' || d.get(i + 1) == Some(&b'"') {
            lines |= d[i] == b'\n';
            if lines && self.lines {
                return None;
            }
            i += if d[i] == b'"' { 2 } else { 1 };
        }
        let after = || d[i + 1..].iter().find(|c| **c == self.delimiter || !matches!(c, b' ' | b'\r' | b'\t'));
        (!lines || after().is_none_or(|c| *c == self.delimiter || *c == b'\n')).then_some(i)
    }

    /// Skips blank lines and `#` comments. False at the end of the data.
    #[inline]
    fn seek_record(&mut self) -> bool {
        let (d, n) = (self.data, self.data.len());
        while self.pos < n {
            match d[self.pos] {
                b'\n' => self.pos += 1,
                b'\r' if d.get(self.pos + 1).is_none_or(|c| *c == b'\n') => self.pos += 2,
                b'#' => self.pos = next_line(d, self.pos),
                _ => return true,
            }
        }
        false
    }

    fn record(&mut self, out: &mut Vec<&'a [u8]>) {
        out.clear();
        loop {
            let (f, end) = self.field();
            out.push(f);
            if end {
                return;
            }
        }
    }
}

fn next_line(d: &[u8], from: usize) -> usize {
    d[from.min(d.len())..].iter().position(|c| *c == b'\n').map_or(d.len(), |i| from + i + 1)
}

pub fn text(field: &[u8]) -> String {
    let s = match std::str::from_utf8(field) {
        Ok(s) => s.to_owned(),
        Err(_) => field.iter().map(|&b| latin1(b)).collect(),
    };
    if s.contains("\"\"") { s.replace("\"\"", "\"") } else { s }
}

/// Windows-1252 differs from Latin-1 only in 0x80..0xa0; keep its common symbols.
pub fn latin1(b: u8) -> char {
    match b {
        0x80 => '€',
        0x85 => '…',
        0x89 => '‰',
        0x91 | 0x92 => '\'',
        0x93 | 0x94 => '"',
        0x96 | 0x97 => '–',
        _ => b as char,
    }
}

#[inline(always)]
pub fn is_null(f: &[u8]) -> bool {
    fn known(f: &[u8]) -> bool {
        const WORDS: [&str; 11] = ["nan", "null", "n/a", "na", "none", "-", "--", "?", ":", "nil", "#n/a"];
        WORDS.iter().any(|w| f.eq_ignore_ascii_case(w.as_bytes()))
    }
    match f.first() {
        None => true,
        // Few others need to be compared.
        Some(b'n' | b'N' | b'-' | b'?' | b':' | b'#') if f.len() < 5 => known(f),
        _ => false,
    }
}

/// Whether two short texts are the same, without a call.
#[inline(always)]
fn same(a: &[u8], b: &[u8]) -> bool {
    let ends = |s: &[u8]| Some((u64::from_le_bytes(*s.first_chunk()?), u64::from_le_bytes(*s.last_chunk()?)));
    let less = |s: &[u8]| Some((u32::from_le_bytes(*s.first_chunk()?), u32::from_le_bytes(*s.last_chunk()?)));
    a.len() == b.len()
        && match a.len() {
            0 => true,
            1..4 => a[0] == b[0] && a[a.len() / 2] == b[b.len() / 2] && a[a.len() - 1] == b[b.len() - 1],
            4..8 => less(a) == less(b),
            8..=16 => ends(a) == ends(b),
            _ => a == b,
        }
}

// ---------------------------------------------------------------- numbers

const POW10: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20,
    1e21, 1e22,
];

/// Tables have more entries than they need, so that no index has to be compared.
const TABLE: usize = 32;

/// What keeps the last bytes of 16.
const LAST: [[u8; 16]; TABLE] = {
    let (mut out, mut n) = ([[0; 16]; TABLE], 1);
    while n <= 16 {
        out[n] = (u128::MAX << (128 - n * 8)).to_le_bytes();
        n += 1;
    }
    out
};

/// How much larger a number is without its decimal separator, for each number of digits behind it. The 17th one is for
/// a number without a separator.
const PER: [f64; TABLE] = {
    let (mut out, mut n) = ([1.0; TABLE], 0);
    while n < 16 {
        out[n] = POW10[n];
        n += 1;
    }
    out
};

/// The value of a cell that ends behind these characters, and whether it is a plain number of up to 16 characters.
/// Then it is the same as that of `number`, but from all characters at once and without any branches.
#[inline(always)]
pub fn plain(near: &[u8; 16], len: usize, decimal: u8) -> (f64, bool) {
    let negative = near[16usize.wrapping_sub(len) % 16] == b'-';
    let n = len.wrapping_sub(negative as usize) % TABLE;
    let (whole, places, good) = digits(near, n, decimal);
    let value = whole as f64 / PER[places % TABLE];
    (if negative { -value } else { value }, good & (1..=16).contains(&len))
}

/// Where each digit comes from, for each number of them after the separator, which has to go. Beyond the end, there
/// are zeros.
#[cfg(any(target_arch = "aarch64", target_feature = "simd128"))]
const MOVES: [[u8; 16]; TABLE] = {
    let (mut out, mut places) = ([[0; 16]; TABLE], 0);
    while places <= 16 {
        let mut i = 0;
        while i < 16 {
            out[places][i] = if i + places > 15 || places == 16 { i as u8 } else { (i as u8).wrapping_sub(1) };
            i += 1;
        }
        places += 1;
    }
    out
};

/// The number that the digits among the last `n` of 16 characters make, how many of them come after the separator, or
/// 16 without one, and whether there is nothing else.
#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn digits(near: &[u8; 16], n: usize, decimal: u8) -> (u64, usize, bool) {
    use std::arch::aarch64::*;
    // Every such processor can do this.
    unsafe {
        let v = vld1q_u8(near.as_ptr());
        // Four bits for each character.
        let separators = vshrn_n_u16::<4>(vreinterpretq_u16_u8(vceqq_u8(v, vdupq_n_u8(decimal))));
        let behind = vget_lane_u64::<0>(vreinterpret_u64_u8(separators)).leading_zeros() as usize / 4;
        let (places, n) = if behind < n { (behind, n - 1) } else { (16, n) };
        let moved = vqtbl1q_u8(veorq_u8(v, vdupq_n_u8(b'0')), vld1q_u8(MOVES[places % TABLE].as_ptr()));
        let digits = vandq_u8(moved, vld1q_u8(LAST[n % TABLE].as_ptr()));
        let good = n > 0 && vmaxvq_u8(digits) < 10;
        // Two of them become a number each time.
        let v = vpaddlq_u8(vmulq_u8(digits, vreinterpretq_u8_u16(vdupq_n_u16(1 << 8 | 10))));
        let v = vpaddlq_u16(vmulq_u16(v, vreinterpretq_u16_u32(vdupq_n_u32(1 << 16 | 100))));
        let v = vpaddlq_u32(vmulq_u32(v, vreinterpretq_u32_u64(vdupq_n_u64(1 << 32 | 10_000))));
        (vgetq_lane_u64::<0>(v) * 100_000_000 + vgetq_lane_u64::<1>(v), places, good)
    }
}

/// What keeps the characters before the separator, and those after it, for each number of the latter.
#[cfg(any(test, not(any(target_arch = "aarch64", target_feature = "simd128"))))]
const AROUND: [[u128; 2]; TABLE] = {
    let (mut out, mut places) = ([[0, u128::MAX]; TABLE], 0);
    while places < 16 {
        let before = (1 << ((15 - places) * 8)) - 1;
        out[places] = [before, !(before << 8 | 0xff)];
        places += 1;
    }
    out
};

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn digits(near: &[u8; 16], n: usize, decimal: u8) -> (u64, usize, bool) {
    use std::arch::x86_64::*;
    // Every such processor can do this.
    unsafe {
        let load = |bytes: *const u8| _mm_loadu_si128(bytes.cast());
        let v = load(near.as_ptr());
        let separators = _mm_movemask_epi8(_mm_cmpeq_epi8(v, _mm_set1_epi8(decimal as i8))) as u16;
        let behind = separators.leading_zeros() as usize;
        let (places, n) = if behind < n { (behind, n - 1) } else { (16, n) };
        let v = _mm_xor_si128(v, _mm_set1_epi8(b'0' as i8));
        let [before, after] = &AROUND[places % TABLE];
        let before = _mm_slli_si128::<1>(_mm_and_si128(v, load(std::ptr::from_ref(before).cast())));
        let moved = _mm_or_si128(before, _mm_and_si128(v, load(std::ptr::from_ref(after).cast())));
        let digits = _mm_and_si128(moved, load(LAST[n % TABLE].as_ptr()));
        let wrong = _mm_subs_epu8(digits, _mm_set1_epi8(9));
        let good = n > 0 && _mm_movemask_epi8(_mm_cmpeq_epi8(wrong, _mm_setzero_si128())) == 0xffff;
        // Two of them become a number each time.
        let tens = _mm_mullo_epi16(_mm_and_si128(digits, _mm_set1_epi16(0xff)), _mm_set1_epi16(10));
        let v = _mm_add_epi16(tens, _mm_srli_epi16::<8>(digits));
        let v = _mm_madd_epi16(v, _mm_set1_epi32(1 << 16 | 100));
        let v = _mm_madd_epi16(_mm_packs_epi32(v, v), _mm_set1_epi32(1 << 16 | 10_000));
        let both = _mm_cvtsi128_si64(v) as u64;
        ((both & u32::MAX as u64) * 100_000_000 + (both >> 32), places, good)
    }
}

#[cfg(target_feature = "simd128")]
#[inline(always)]
fn digits(near: &[u8; 16], n: usize, decimal: u8) -> (u64, usize, bool) {
    use std::arch::wasm32::*;
    // The loads are within arrays of 16 bytes.
    let load = |bytes: *const u8| unsafe { v128_load(bytes.cast()) };
    let v = load(near.as_ptr());
    let separators = u8x16_bitmask(u8x16_eq(v, u8x16_splat(decimal)));
    let behind = separators.leading_zeros() as usize;
    let (places, n) = if behind < n { (behind, n - 1) } else { (16, n) };
    let v = v128_xor(v, u8x16_splat(b'0'));
    let moved = u8x16_swizzle(v, load(MOVES[places % TABLE].as_ptr()));
    let digits = v128_and(moved, load(LAST[n % TABLE].as_ptr()));
    let good = n > 0 && !v128_any_true(u8x16_gt(digits, u8x16_splat(9)));
    // Two of them become a number each time.
    let tens = i16x8_mul(v128_and(digits, i16x8_splat(0xff)), i16x8_splat(10));
    let v = i16x8_add(tens, u16x8_shr(digits, 8));
    let v = i32x4_dot_i16x8(v, i32x4_splat(1 << 16 | 100));
    let v = i32x4_dot_i16x8(i16x8_narrow_i32x4(v, v), i32x4_splat(1 << 16 | 10_000));
    let both = u64x2_extract_lane::<0>(v);
    ((both & u32::MAX as u64) * 100_000_000 + (both >> 32), places, good)
}

/// The same for all others.
#[cfg(any(test, not(any(target_arch = "aarch64", target_arch = "x86_64", target_feature = "simd128"))))]
#[inline]
fn digits_in_words(near: &[u8; 16], n: usize, decimal: u8) -> (u64, usize, bool) {
    const LOW: u128 = u128::from_ne_bytes([0x7f; 16]);
    const TOP: u128 = !LOW;
    let v = u128::from_le_bytes(*near);
    let other = v ^ u128::from_ne_bytes([decimal; 16]);
    let separators = !(((other & LOW) + LOW) | other) & TOP;
    let behind = separators.leading_zeros() as usize / 8;
    let (places, n) = if behind < n { (behind, n - 1) } else { (16, n) };
    let v = v ^ u128::from_ne_bytes([b'0'; 16]);
    let [before, after] = AROUND[places % TABLE];
    let v = ((v & before) << 8 | v & after) & u128::from_le_bytes(LAST[n % TABLE]);
    // The top bit of everything but digits.
    let wrong = (((v & LOW) + u128::from_ne_bytes([0x76; 16])) | v) & TOP;
    let whole = time::eight(v as u64) * 100_000_000 + time::eight((v >> 64) as u64);
    (whole, places, n > 0 && wrong == 0)
}

#[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_feature = "simd128")))]
use digits_in_words as digits;

/// Parses a number with separated thousands, such as `1.234,5`, `1,234.5` or `1'234.5`.
#[cold]
fn grouped(b: &[u8], decimal: u8) -> Option<f64> {
    let group = *b.iter().find(|c| matches!(c, b'.' | b',' | b'\''))?;
    let (whole, rest) = b.split_at(b.iter().position(|c| *c == decimal).unwrap_or(b.len()));
    let digits = whole.strip_prefix(b"-").or(whole.strip_prefix(b"+")).unwrap_or(whole);
    let mut parts = digits.split(|c| *c == group);
    let first = parts.next().filter(|p| matches!(p, [b'1'..=b'9', ..]) && p.len() <= 3)?;
    let threes = parts.all(|p| p.len() == 3 && p.iter().all(u8::is_ascii_digit));
    if group == decimal || !threes || !first.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let plain: Vec<u8> = whole.iter().filter(|c| **c != group).chain(rest).copied().collect();
    number(&plain, decimal)
}

/// All 64 bits of a whole number, which may be negative or `0x…`.
fn whole(b: &[u8]) -> Option<u64> {
    let digits = b.strip_prefix(b"-").or(b.strip_prefix(b"+")).unwrap_or(b);
    let s = std::str::from_utf8(digits).ok()?;
    let v = match s.strip_prefix("0x").or(s.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16).ok()?,
        None => s.parse().ok()?,
    };
    Some(if b[0] == b'-' { v.wrapping_neg() } else { v })
}

/// Parses a decimal or `0x` number that fills the whole field.
#[inline]
pub fn number(b: &[u8], decimal: u8) -> Option<f64> {
    let (neg, start) = match b.first()? {
        b'-' => (true, 1),
        b'+' => (false, 1),
        _ => (false, 0),
    };
    let mut i = start;
    let (mut mantissa, mut digits, mut exp) = (0u64, 0usize, 0i32);
    while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
        mantissa = mantissa.wrapping_mul(10).wrapping_add((c - b'0') as u64);
        digits += 1;
        i += 1;
    }
    if b.get(i) == Some(&decimal) {
        i += 1;
        while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
            mantissa = mantissa.wrapping_mul(10).wrapping_add((c - b'0') as u64);
            digits += 1;
            exp -= 1;
            i += 1;
        }
    }
    if digits == 0 {
        return None;
    }
    if i < b.len() {
        match b[i] {
            b'e' | b'E' => {
                i += 1;
                let neg = b.get(i) == Some(&b'-');
                i += matches!(b.get(i), Some(b'-' | b'+')) as usize;
                let from = i;
                let mut e = 0i32;
                while let Some(c) = b.get(i).filter(|c| c.is_ascii_digit()) {
                    e = (e * 10 + (c - b'0') as i32).min(9999);
                    i += 1;
                }
                if i == from || i != b.len() {
                    return None;
                }
                exp += if neg { -e } else { e };
            }
            b'x' | b'X' if i == start + 1 && b[start] == b'0' => {
                let hex = std::str::from_utf8(&b[i + 1..]).ok()?;
                let v = u64::from_str_radix(hex, 16).ok()? as f64;
                return Some(if neg { -v } else { v });
            }
            _ => return grouped(b, decimal),
        }
    }
    // Exact when the mantissa and the power of ten are both exact doubles.
    if digits <= 19 && mantissa <= 1 << 53 && exp.abs() <= 22 {
        let m = mantissa as f64;
        let v = if exp < 0 { m / POW10[-exp as usize] } else { m * POW10[exp as usize] };
        return Some(if neg { -v } else { v });
    }
    let s = std::str::from_utf8(b).ok()?;
    if decimal == b'.' { s.parse().ok() } else { s.replace(decimal as char, ".").parse().ok() }
}

// ---------------------------------------------------------------- sniffing

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Number,
    Time(Stamp, Option<i32>),
    Text,
    Skip,
}

struct Layout {
    format: Format,
    names: Vec<String>,
    units: Vec<Option<String>>,
}

pub fn is_stamp(f: &[u8]) -> bool {
    f.first().is_some_and(u8::is_ascii_alphanumeric) && f.len() >= 4 && time::detect(&[f]).is_some()
}

pub fn is_typed(f: &[u8], decimal: u8) -> bool {
    number(f, decimal).is_some() || is_stamp(f)
}

struct Records<'a> {
    /// Byte offset and fields of each record.
    rows: Vec<(usize, Vec<&'a [u8]>)>,
    width: usize,
    score: f64,
}

/// The cells of a single line.
pub fn cells(line: &[u8], delimiter: u8) -> Vec<&[u8]> {
    let mut cells = Vec::new();
    if !line.is_empty() {
        Reader::new(line, 0, delimiter, true).record(&mut cells);
    }
    cells
}

fn records(data: &[u8], delimiter: u8, lines: bool, limit: usize) -> Records<'_> {
    let mut r = Reader::new(data, 0, delimiter, lines);
    let mut rows = Vec::new();
    // Keep `#` lines here: they may hold the header.
    while r.pos < data.len() && rows.len() < limit {
        if matches!(data[r.pos], b'\n' | b'\r') {
            r.pos += 1;
            continue;
        }
        let (at, mut f) = (r.pos, Vec::new());
        r.record(&mut f);
        rows.push((at, f));
    }
    let mut counts = HashMap::new();
    for (_, f) in &rows {
        *counts.entry(f.len()).or_insert(0usize) += 1;
    }
    let (width, hits) = counts.into_iter().max_by_key(|(w, n)| (*n, *w)).unwrap_or((1, 0));
    let decimal = if delimiter == b',' { b'.' } else { b',' };
    let (mut typed, mut cells) = (0, 0);
    for f in rows.iter().map(|(_, f)| f).filter(|f| f.len() == width).skip(1).take(50).flatten() {
        cells += !f.is_empty() as usize;
        typed += (!f.is_empty() && (is_typed(f, b'.') || is_typed(f, decimal))) as usize;
    }
    let score = if width < 2 || rows.is_empty() {
        0.0
    } else {
        let consistent = hits as f64 / rows.len() as f64;
        consistent * (0.3 + 0.7 * typed as f64 / (cells as f64).max(1.0)) - if delimiter == b' ' { 0.1 } else { 0.0 }
    };
    Records { rows, width, score }
}

/// `Name [unit]` or `Name (unit)` → name and unit.
fn split_unit(name: &str) -> (String, Option<String>) {
    let t = name.trim();
    for (open, close) in [('[', ']'), ('(', ')')] {
        if let Some(rest) = t.strip_suffix(close)
            && let Some(i) = rest.rfind(open)
        {
            let unit = rest[i + 1..].trim();
            let base = t[..i].trim_end_matches([' ', '_', '/']);
            // `Error[0]` is an index, not a unit.
            let is_index = unit.parse::<f64>().is_ok();
            if !base.is_empty() && !unit.is_empty() && !is_index && unit.chars().count() <= 12 {
                return (base.to_owned(), Some(unit.to_owned()));
            }
        }
    }
    (t.to_owned(), None)
}

/// The names of columns, each one different, and their units.
pub fn headings(raw: Vec<String>) -> (Vec<String>, Vec<Option<String>>) {
    further_headings(&[], raw)
}

/// The same for columns that come after others.
fn further_headings(before: &[String], raw: Vec<String>) -> (Vec<String>, Vec<Option<String>>) {
    let mut seen: HashMap<String, usize> = before.iter().map(|n| (n.clone(), 1)).collect();
    let one = |(c, raw): (usize, String)| {
        let c = before.len() + c;
        let (mut name, unit) = split_unit(&raw);
        if name.is_empty() {
            name = format!("Column {}", c + 1);
        }
        let mut n = seen.get(&name).copied().unwrap_or(0) + 1;
        let first = name.clone();
        while n > 1 && seen.contains_key(&name) {
            name = format!("{first} ({n})");
            n += 1;
        }
        // The next number is likely free.
        seen.insert(first, n.max(2) - 1);
        seen.entry(name.clone()).or_insert(1);
        (name, unit)
    };
    raw.into_iter().enumerate().map(one).unzip()
}

pub fn names_time(name: &str) -> bool {
    let name = name.to_lowercase();
    ["time", "date", "stamp", "zeit", "datum"].iter().any(|w| name.contains(w))
}

fn decimal_of<'a>(cells: impl Iterator<Item = &'a [u8]> + Clone) -> u8 {
    // Counts what is a number only with this separator, or more likely with it: 1.234 may have thousands.
    let count = |sep: u8, other: u8| {
        let fits = |f: &&[u8]| number(f, sep).is_some() && (f.contains(&sep) || number(f, other).is_none());
        cells.clone().filter(fits).count()
    };
    if count(b',', b'.') > count(b'.', b',') { b',' } else { b'.' }
}

/// What the filled cells of a column are, going by some of them.
fn kind_of<C: AsRef<[u8]>>(name: &str, cells: &[C], decimal: u8) -> Kind {
    let cells: Vec<&[u8]> = cells.iter().map(C::as_ref).collect();
    let cells = &cells[..];
    let numeric = cells.iter().filter(|c| number(c, decimal).is_some()).count();
    let packed = names_time(name) && !cells.is_empty() && cells.iter().all(|c| matches!(c.len(), 8 | 14));
    if numeric * 50 >= cells.len() * 49 && !packed {
        Kind::Number
    } else if let Some((stamp, offset)) = time::detect(cells) {
        Kind::Time(stamp, offset)
    } else if numeric == cells.len() {
        Kind::Number
    } else {
        Kind::Text
    }
}

fn decimals_of<C: AsRef<[u8]>>(cells: &[C], decimal: u8) -> u8 {
    let places = |c: &[u8]| c.iter().position(|b| *b == decimal).map_or(0, |i| c.len() - i - 1);
    cells.iter().map(|c| places(c.as_ref())).max().unwrap_or(0).min(9) as u8
}

fn is_hex<C: AsRef<[u8]>>(cells: &[C]) -> bool {
    cells.iter().any(|f| f.as_ref().starts_with(b"0x") || f.as_ref().starts_with(b"0X"))
}

/// Finds out how a text is written, where its first row is, and how many records are before that one.
fn sniff(data: &[u8], overrides: &Overrides, encoding: &'static str) -> Result<(usize, usize, Layout), String> {
    let mut start = 0;
    let mut forced = overrides.delimiter.map(|c| c as u8);
    // Excel's explicit `sep=;` first line.
    if data.len() > 5 && data[..4].eq_ignore_ascii_case(b"sep=") {
        forced = forced.or(Some(data[4]));
        start = next_line(data, 0);
    }
    let mut head = &data[start..data.len().min(start + (1 << 18))];
    if start + head.len() < data.len()
        && let Some(end) = head.iter().rposition(|c| *c == b'\n')
    {
        head = &head[..=end];
    }
    let delimiter = forced.unwrap_or_else(|| {
        let scored = DELIMITERS.map(|d| (records(head, d, overrides.lines, 200).score, d));
        // The first candidate wins ties; a single column has no delimiter at all.
        scored.iter().rev().max_by(|a, b| a.0.total_cmp(&b.0)).filter(|s| s.0 > 0.2).map_or(b',', |s| s.1)
    });
    let Records { rows, width, .. } = records(head, delimiter, overrides.lines, 400);
    if rows.is_empty() {
        return Err("The file is empty.".into());
    }

    let decimal = overrides.decimal.map(|c| c as u8).unwrap_or_else(|| {
        if delimiter == b',' { b'.' } else { decimal_of(rows.iter().flat_map(|(_, f)| f).copied()) }
    });

    // The table starts at the first record of the usual width; lines above are a preamble.
    let mut first = rows.iter().position(|(_, f)| f.len() == width).unwrap_or(0);
    let typed_cells = |f: &[&[u8]]| f.iter().filter(|c| is_typed(c, decimal)).count();
    // A header may be one field shorter or longer than its rows (trailing delimiter).
    if first > 0 && typed_cells(&rows[first].1) > 0 {
        let above = &rows[first - 1].1;
        if above.len().abs_diff(width) == 1 && above.len() > 1 && typed_cells(above) == 0 {
            first -= 1;
        }
    }

    let body = &rows[(first + 1).min(rows.len())..];
    let below = |c: usize| {
        let cells = body.iter().skip(1).filter_map(move |(_, f)| f.get(c).copied()).filter(|f| !is_null(f));
        let (mut typed, mut all) = (0, 0);
        for cell in cells.take(20) {
            typed += is_typed(cell, decimal) as usize;
            all += 1;
        }
        all > 0 && typed * 2 > all
    };
    let typed_below: Vec<bool> = (0..width).map(below).collect();

    let head_row = &rows[first].1;
    let mut votes = 0i32;
    for (c, cell) in head_row.iter().enumerate() {
        // A device sends `nan` for a sensor that fails, even in the first line.
        let missing = cell.is_empty() || overrides.lines && is_null(cell);
        if typed_below.get(c) == Some(&true) && !missing {
            votes += if is_typed(cell, decimal) { -1 } else { 1 };
        }
    }
    let nameless = overrides.lines && head_row.iter().all(|c| is_null(c));
    let named = votes > 0 || (votes == 0 && typed_cells(head_row) == 0);
    let has_header = overrides.header.unwrap_or(named && !nameless);

    let mut names = vec![String::new(); width];
    let mut body_at = first;
    if has_header {
        for (c, name) in names.iter_mut().enumerate() {
            let raw = head_row.get(c).map(|f| text(f)).unwrap_or_default();
            *name = if c == 0 { raw.trim_start_matches(['#', '%', ' ']).to_owned() } else { raw };
        }
        body_at += 1;
    }
    let (names, mut units) = headings(names);
    if has_header {
        // A second header row with units: text where the rows below hold numbers.
        if let Some((_, u)) = rows.get(body_at) {
            let typed = (0..width).filter(|c| typed_below[*c]).count();
            let texty = (0..width)
                .filter(|c| typed_below[*c] && u.get(*c).is_some_and(|f| !is_null(f) && !is_typed(f, decimal)))
                .count();
            if typed > 0 && texty * 2 > typed {
                for (c, f) in u.iter().enumerate().take(width).filter(|(_, f)| !f.is_empty()) {
                    let s = text(f);
                    units[c] = Some(s.trim_matches(['[', ']', '(', ')', ' ']).to_owned());
                }
                body_at += 1;
            }
        }
    }
    let data_start = start + rows.get(body_at).map_or(head.len(), |r| r.0);
    let format = Format { delimiter, decimal, header: has_header, encoding, lines: overrides.lines };
    Ok((data_start.min(data.len()), body_at, Layout { format, names, units }))
}

/// From how many places in the first block and in each of the others the samples come.
const FIRST_WINDOWS: usize = 16;
const WINDOWS: usize = 2;

/// Filled cells of each column from all over the file, so that late surprises are rare.
pub struct Samples(Vec<Vec<Vec<u8>>>);

impl Samples {
    /// How many rows are taken at each place.
    const ROWS: usize = 64;

    fn new(columns: usize) -> Self {
        Self(vec![Vec::new(); columns])
    }

    /// Adds some from places that are evenly spread.
    fn take(&mut self, body: Body, format: &Format, windows: usize) {
        let body = match body {
            Body::Text(text) => text,
            Body::Cells(all, first) => {
                let rows = all.rows - first;
                // Those of a short table come several times, like the lines below.
                let windows = if rows <= Self::ROWS { 1 } else { windows };
                for from in (0..windows).map(|w| first + rows * w / windows) {
                    for (c, cells) in self.0.iter_mut().enumerate() {
                        let Some(lane) = all.lane(c) else { continue };
                        let some = (from..all.rows.min(from + Self::ROWS)).map(|row| content(lane.get(row)));
                        cells.extend(some.filter(|f| !is_null(f)).map(<[u8]>::to_vec));
                    }
                }
                return;
            }
            // These were taken before the others began.
            Body::Found(_) => return,
        };
        for w in 0..windows {
            let at = body.len() / windows * w;
            let at = if w == 0 { 0 } else { next_line(body, at) };
            let end = self.take_rows(body, at, format);
            if body.len() < 1 << 16 && w == 0 && end >= body.len() {
                break;
            }
        }
    }

    /// Adds the rows from a place on, and returns where they end.
    fn take_rows(&mut self, text: &[u8], at: usize, format: &Format) -> usize {
        let mut r = Reader::new(text, at, format.delimiter, format.lines);
        let mut fields = Vec::new();
        for _ in 0..Self::ROWS {
            if !r.seek_record() {
                break;
            }
            r.record(&mut fields);
            for (cells, f) in self.0.iter_mut().zip(&fields) {
                if !is_null(f) {
                    cells.push(f.to_vec());
                }
            }
        }
        r.pos
    }

    fn kind(&self, column: usize, l: &Layout) -> Kind {
        kind_of(&l.names[column], &self.0[column], l.format.decimal)
    }
}

// ---------------------------------------------------------------- parsing

#[derive(Default)]
struct Fx(u64);

impl Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0; 8];
            w[..c.len()].copy_from_slice(c);
            self.0 = (self.0.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    fn finish(&self) -> u64 {
        self.0 ^ (self.0 >> 29)
    }
}

type Dictionary<'a> = HashMap<&'a [u8], u32, BuildHasherDefault<Fx>>;

enum Buffer<'a> {
    Skip,
    Number { v: Strip, decimal: u8, bad: usize, filled: usize, large: bool },
    Time { v: Vec<i64>, like: Like, bad: usize },
    Text { v: Vec<u32>, words: Vec<&'a [u8]>, map: Dictionary<'a>, last: (&'a [u8], u32) },
}

const NO_TEXT: u32 = u32::MAX;

impl<'a> Buffer<'a> {
    /// `row` is the one of the first cell, unless some lines before it are not records.
    fn new(kind: Kind, decimal: u8, row: usize, rows: usize) -> Self {
        match kind {
            Kind::Skip => Self::Skip,
            Kind::Number => Self::Number { v: Strip::new(row), decimal, bad: 0, filled: 0, large: false },
            Kind::Time(stamp, _) => Self::Time { v: Vec::with_capacity(rows), like: Like::new(stamp), bad: 0 },
            Kind::Text => Self::Text {
                v: Vec::with_capacity(rows),
                words: Vec::new(),
                map: Dictionary::default(),
                last: (b"", NO_TEXT),
            },
        }
    }

    /// How many cells were read.
    fn len(&self) -> usize {
        match self {
            Self::Skip => 0,
            Self::Number { v, .. } => v.len(),
            Self::Time { v, .. } => v.len(),
            Self::Text { v, .. } => v.len(),
        }
    }

    #[inline]
    fn push(&mut self, f: &'a [u8]) {
        match self {
            Self::Skip => {}
            Self::Number { v, decimal, bad, filled, large } => {
                let new = number(f, *decimal).unwrap_or_else(|| {
                    *bad += !is_null(f) as usize;
                    f64::NAN
                });
                (*filled, *large) = (*filled + !new.is_nan() as usize, *large | (new.abs() > EXACT));
                v.add(|all| all.push(new));
            }
            Self::Time { v, like, bad } => v.push(match like.parse(f) {
                Some(ns) => ns,
                None => {
                    *bad += !is_null(f) as usize;
                    i64::MIN
                }
            }),
            Self::Text { v, words, map, last } => {
                if !same(f, last.0) {
                    let code = if f.is_empty() || words.len() > MAX_LABELS {
                        NO_TEXT
                    } else {
                        *map.entry(f).or_insert_with(|| {
                            words.push(f);
                            words.len() as u32 - 1
                        })
                    };
                    *last = (f, code);
                }
                v.push(last.1);
            }
        }
    }
}

/// About how many cells are found before they are read, so that all of it stays in the fastest memory.
const CELLS: usize = 2048;
const ODD: usize = 4096;

struct Found {
    /// Where each cell starts, and the one after the last. There is room for another record, so that all have a next one.
    starts: [usize; 2 * (CELLS + 64) + 1],
    /// How many to find at once, which are fewer if some records are not regular.
    limit: usize,
    /// Which records have a number that needs a closer look.
    odd: [u16; ODD],
}

impl<'a> Buffer<'a> {
    /// Adds the cells of a column from some records, of which each has one at `column`, by where they start.
    fn fill(&mut self, d: &'a [u8], cells: &mut Found, records: usize, column: usize, columns: usize) {
        let Found { starts, odd, .. } = cells;
        let [from, next] = [column, column + 1].map(|c| starts[c..c + records * columns].chunks_exact(columns));
        let all = from.zip(next).map(|(start, next)| (start[0], next[0] - 1));
        // The last cell of a line may have half of the line break.
        if column + 1 == columns {
            self.add(d, odd, all.map(|(start, end)| (start, end - (end > start && d[end - 1] == b'\r') as usize)));
        } else {
            self.add(d, odd, all);
        }
    }

    /// The same for rows whose cells are known already, up to as many as `odd` has.
    fn fill_known(&mut self, lane: Option<Lane<'a>>, odd: &mut [u16; ODD], rows: Range<usize>) {
        let Some(lane) = lane else { return rows.for_each(|_| self.push(b"")) };
        let place = |c: &Place| (c[0] as usize, c[1] as usize);
        if lane.step == 1 {
            self.add(lane.text, odd, lane.places[rows].iter().map(place));
        } else {
            let some = &lane.places[rows.start * lane.step..rows.end * lane.step];
            self.add(lane.text, odd, some.chunks_exact(lane.step).map(|c| place(&c[lane.first])));
        }
    }

    /// Adds cells by where they start and end.
    #[inline(always)]
    fn add(&mut self, d: &'a [u8], odd: &mut [u16; ODD], all: impl ExactSizeIterator<Item = (usize, usize)> + Clone) {
        match self {
            Self::Skip => {}
            Self::Number { v, decimal, bad, filled, large } => v.add(|out| {
                let (decimal, before) = (*decimal, out.len());
                out.resize(before + all.len(), 0.0);
                let new = &mut out[before..];
                let mut count = 0;
                for (i, (v, (start, end))) in new.iter_mut().zip(all.clone()).enumerate() {
                    let near = d.get(end.wrapping_sub(16)..end).and_then(|b| b.first_chunk()).unwrap_or(&[0; 16]);
                    let (value, good) = plain(near, end - start, decimal);
                    *v = value;
                    odd[count % ODD] = i as u16;
                    count += !good as usize;
                }
                for i in &odd[..count] {
                    let i = *i as usize;
                    let Some((start, end)) = all.clone().nth(i) else { break };
                    let cell = content(&d[start..end]);
                    new[i] = number(cell, decimal).unwrap_or_else(|| {
                        *bad += !is_null(cell) as usize;
                        f64::NAN
                    });
                }
                *filled += new.iter().filter(|v| !v.is_nan()).count();
                *large |= new.iter().fold(false, |any, v| any | (v.abs() > EXACT));
            }),
            Self::Time { v, like, bad } => v.extend(all.map(|(start, end)| {
                let cell = content(&d[start..end]);
                like.parse(cell).unwrap_or_else(|| {
                    *bad += !is_null(cell) as usize;
                    i64::MIN
                })
            })),
            Self::Text { .. } => {
                // Most cells are the same as the one before.
                let (mut before, mut length, mut same) = (0, usize::MAX, NO_TEXT);
                for (start, end) in all {
                    let n = end - start;
                    let near = d.get(end.wrapping_sub(16)..end).and_then(|b| b.first_chunk());
                    let (Some(near), Some(last)) = (near, LAST.get(n).filter(|_| n <= 16)) else {
                        self.push(content(&d[start..end]));
                        continue;
                    };
                    let text = u128::from_le_bytes(*near) & u128::from_le_bytes(*last);
                    if text != before || n != length {
                        self.push(content(&d[start..end]));
                        let Self::Text { last, .. } = self else { return };
                        (before, length, same) = (text, n, last.1);
                    } else if let Self::Text { v, .. } = self {
                        v.push(same);
                    }
                }
            }
        }
    }
}

/// `rows` are those that come before in each column.
fn parse_chunk<'a>(part: &Part<'a>, format: &Format, kinds: &[Kind], rows: &[usize]) -> Vec<Buffer<'a>> {
    let data = part.data;
    let new = |(k, rows): (&Kind, &usize)| Buffer::new(*k, format.decimal, rows + part.line, part.lines);
    let mut out: Vec<_> = kinds.iter().zip(rows).map(new).collect();
    let mut r = Reader::new(data, 0, format.delimiter, format.lines);
    let mut cells = Box::new(Found { starts: [0; _], limit: CELLS, odd: [0; _] });
    loop {
        let records = r.regular(kinds.len(), &mut cells);
        if records > 0 {
            for (c, b) in out.iter_mut().enumerate() {
                b.fill(data, &mut cells, records, c, kinds.len());
            }
            continue;
        }
        if !r.seek_record() {
            return out;
        }
        let mut ended = false;
        for b in &mut out {
            if ended {
                b.push(b"");
            } else {
                let (f, end) = r.field();
                b.push(f);
                ended = end;
            }
        }
        while !ended {
            ended = r.field().1;
        }
    }
}

/// The same for some rows whose cells are known already.
fn parse_known<'a>(
    all: &'a Cells,
    part: Range<usize>,
    first: usize,
    l: (&Format, &[Kind], &[usize]),
) -> Vec<Buffer<'a>> {
    let (format, kinds, rows) = l;
    let new = |(k, rows): (&Kind, &usize)| Buffer::new(*k, format.decimal, rows + part.start - first, part.len());
    let mut out: Vec<_> = kinds.iter().zip(rows).map(new).collect();
    let mut odd = Box::new([0; ODD]);
    // Cells that are next to each other are best read together.
    let step = if all.by_column() { ODD } else { (CELLS / all.columns.max(1)).max(1) };
    for from in part.clone().step_by(step) {
        for (c, b) in out.iter_mut().enumerate() {
            b.fill_known(all.lane(c), &mut odd, from..part.end.min(from + step));
        }
    }
    out
}

struct Part<'a> {
    data: &'a [u8],
    /// How many line breaks there are before it, and in it.
    line: usize,
    lines: usize,
}

/// Cuts the data at record boundaries, taking quoted line breaks into account.
fn split(data: &[u8], lines: bool, parts: usize) -> Vec<Part<'_>> {
    let size = data.len().div_ceil(parts.max(1)).max(1);
    let chunks: Vec<_> = data.chunks(size).collect();
    let counts = par::map(chunks.len(), |k| count(chunks[k], *b"\"\n"));
    let balanced = !lines && counts.iter().map(|c| c[0]).sum::<usize>() % 2 == 0;
    let (mut out, mut from, mut line, mut inside) = (Vec::new(), 0, 0, false);
    let mut before = 0;
    for (k, [quotes, breaks]) in counts.iter().enumerate() {
        inside ^= balanced && quotes % 2 == 1;
        before += breaks;
        let mut at = ((k + 1) * size).min(data.len());
        let (mut quoted, mut end) = (inside, before);
        while at < data.len() && (quoted || data[at - 1] != b'\n') {
            quoted ^= balanced && data[at] == b'"';
            end += (data[at] == b'\n') as usize;
            at += 1;
        }
        if at > from {
            out.push(Part { data: &data[from..at], line, lines: end - line });
            (from, line) = (at, end);
        }
    }
    out
}

/// One part of the data for each core.
fn shares(data: &[u8], lines: bool) -> Vec<Part<'_>> {
    split(data, lines, (data.len() >> 20).clamp(1, par::free()))
}

/// Reads a column of whole numbers again, without rounding. None if it holds other numbers, too.
fn parse_exact(body: Body, format: &Format, column: usize) -> Option<Vec<u64>> {
    let one = |cell: &[u8]| match whole(cell) {
        None if number(cell, format.decimal).is_some() => None,
        v => Some(v.unwrap_or(0)),
    };
    let data = match body {
        Body::Text(text) => text,
        Body::Cells(all, first) => {
            let cell = |row| all.lane(column).map_or(&b""[..], |l| content(l.get(row)));
            return (first..all.rows).map(|row| one(cell(row))).collect();
        }
        // Only the text has all digits.
        Body::Found(_) => return None,
    };
    let parts = shares(data, format.lines);
    let chunks = par::map(parts.len(), |k| {
        let mut r = Reader::new(parts[k].data, 0, format.delimiter, format.lines);
        let (mut fields, mut out) = (Vec::new(), Vec::new());
        while r.seek_record() {
            r.record(&mut fields);
            out.push(one(fields.get(column).copied().unwrap_or_default())?);
        }
        Some(out)
    });
    Some(chunks.into_iter().collect::<Option<Vec<_>>>()?.concat())
}

/// Reads some more rows of the columns.
fn parse_columns(body: Body, format: &Format, kinds: &[Kind], out: &mut [Building]) {
    let rows: Vec<_> = out.iter().map(|b| b.rows).collect();
    let chunks = match body {
        Body::Text(data) => {
            let parts = shares(data, format.lines);
            par::map(parts.len(), |k| parse_chunk(&parts[k], format, kinds, &rows))
        }
        Body::Cells(all, first) => {
            let n = all.rows - first;
            let parts = ((n * all.columns) >> 17).clamp(1, par::free());
            // Whole chunks of numbers are made by one core.
            let cut = |k: usize| first + if k == parts { n } else { (n * k / parts).next_multiple_of(CHUNK).min(n) };
            par::map(parts, |k| parse_known(all, cut(k)..cut(k + 1), first, (format, kinds, &rows)))
        }
        Body::Found(found) => vec![share::cells(found, kinds, format.decimal)],
    };

    // Turn chunks × columns into columns × chunks and join the columns in parallel.
    let mut columns: Vec<Vec<Buffer>> = kinds.iter().map(|_| Vec::new()).collect();
    for chunk in chunks {
        for (c, b) in columns.iter_mut().zip(chunk) {
            c.push(b);
        }
    }
    let cells = columns.iter().flatten().map(Buffer::len).sum();
    let columns: Vec<_> = out.iter_mut().zip(columns).map(|c| Mutex::new(Some(c))).collect();
    par::map_some(columns.len(), cells, |i| {
        if let Some((b, parts)) = columns[i].lock().unwrap().take() {
            parts.into_iter().for_each(|p| b.add(p));
        }
    });
}

enum Filling {
    Skip,
    Number(numbers::Builder),
    Time(Vec<i64>, Stamp, Option<i32>),
    Text(numbers::Builder, HashMap<Box<[u8]>, u32, BuildHasherDefault<Fx>>),
    /// Text with too many words.
    Prose,
}

/// A column that becomes longer with each part of the file.
struct Building {
    data: Filling,
    rows: usize,
    /// Cells that have a value, and those that do not fit.
    filled: usize,
    bad: usize,
    /// Whether some numbers are too large for f64 to hold every bit of them.
    large: bool,
}

impl Building {
    /// The first `rows` are empty.
    fn new(kind: Kind, rows: usize) -> Self {
        let empty = || {
            let mut b = numbers::Builder::default();
            (0..rows).for_each(|_| b.push(f64::NAN));
            b
        };
        let data = match kind {
            Kind::Skip => Filling::Skip,
            Kind::Number => Filling::Number(empty()),
            Kind::Time(stamp, offset) => Filling::Time(vec![i64::MIN; rows], stamp, offset),
            Kind::Text => Filling::Text(empty(), HashMap::default()),
        };
        Self { data, rows, filled: 0, bad: 0, large: false }
    }

    fn add(&mut self, part: Buffer) {
        match (&mut self.data, part) {
            (Filling::Number(out), Buffer::Number { v, bad, filled, large, .. }) => {
                (self.rows, self.bad) = (self.rows + v.len(), self.bad + bad);
                (self.filled, self.large) = (self.filled + filled, self.large | large);
                out.join(v);
            }
            (Filling::Time(out, ..), Buffer::Time { v, bad, .. }) => {
                self.filled += v.iter().filter(|v| **v != i64::MIN).count();
                (self.rows, self.bad) = (self.rows + v.len(), self.bad + bad);
                append(out, &v);
            }
            (Filling::Text(out, map), Buffer::Text { v, words, .. }) => {
                let mut code = |w: &&[u8]| {
                    if let Some(code) = map.get(*w) {
                        return *code as f64;
                    }
                    let new = map.len() as u32;
                    map.insert((*w).into(), new);
                    new as f64
                };
                let codes: Vec<f64> = words.iter().map(&mut code).collect();
                let mut some = [0.0; 1024];
                for v in v.chunks(some.len()) {
                    let some = &mut some[..v.len()];
                    let code = |c: &u32| codes.get(*c as usize).copied().unwrap_or(f64::NAN);
                    some.iter_mut().zip(v).for_each(|(out, c)| *out = code(c));
                    out.extend(some);
                }
                self.rows += v.len();
                if map.len() > MAX_LABELS {
                    self.data = Filling::Prose;
                }
            }
            (Filling::Prose, Buffer::Text { v, .. }) => self.rows += v.len(),
            _ => {}
        }
    }

    /// Whether too many cells do not fit the kind of the column.
    fn misread(&self) -> bool {
        matches!(self.data, Filling::Number(_) | Filling::Time(..)) && too_many(self.bad, self.filled)
    }

    fn finish(self) -> Data {
        match self.data {
            Filling::Skip => Data::Empty,
            Filling::Prose => Data::Prose,
            Filling::Number(_) if self.filled == 0 && self.bad == 0 => Data::Empty,
            Filling::Number(v) => Data::Number(Arc::new(v.finish())),
            Filling::Time(mut v, stamp, offset) => {
                if v.capacity() > v.len() / 8 * 9 {
                    v.shrink_to_fit();
                }
                Data::Time { ns: Arc::new(v), stamp, offset }
            }
            Filling::Text(_, map) if map.is_empty() => Data::Empty,
            Filling::Text(v, map) => {
                let mut words: Vec<_> = map.into_iter().collect();
                words.sort_unstable_by_key(|w| w.1);
                two_state(v.finish(), words.iter().map(|w| text(&w.0)).collect())
            }
        }
    }
}

/// Without room for twice as many, as there may be more than the memory has.
pub fn append<T: Copy>(all: &mut Vec<T>, more: &[T]) {
    if all.capacity() - all.len() < more.len() {
        all.reserve_exact(more.len().max(all.len() / 4));
    }
    all.extend_from_slice(more);
}

fn is_switch(on: &str, off: &str) -> bool {
    const OFF: [&str; 7] = ["false", "off", "no", "inactive", "closed", "low", "nein"];
    const ON: [&str; 7] = ["true", "on", "yes", "active", "open", "high", "ja"];
    let has = |set: &[&str], s: &str| set.iter().any(|w| s.eq_ignore_ascii_case(w));
    has(&ON, on) && has(&OFF, off)
}

/// Gives on/off style words the values 1 and 0, whichever came first in the file.
pub fn two_state(mut codes: Numbers, mut labels: Vec<String>) -> Data {
    if labels.len() == 2 && is_switch(&labels[0], &labels[1]) {
        labels.swap(0, 1);
        codes = codes.map(|c| 1.0 - c);
    }
    Data::Text { codes: Arc::new(codes), labels: Arc::new(labels) }
}

/// The text as UTF-8, or as a legacy encoding that has ASCII in common with it.
pub fn decode(bytes: &[u8]) -> (Cow<'_, [u8]>, &'static str) {
    let utf16 = |swap: bool| {
        let units = bytes[2..].as_chunks().0.iter();
        let units = units.map(|c| if swap { u16::from_be_bytes(*c) } else { u16::from_le_bytes(*c) });
        let s: String = char::decode_utf16(units).map(|c| c.unwrap_or('\u{fffd}')).collect();
        Cow::Owned(s.into_bytes())
    };
    match bytes {
        [0xef, 0xbb, 0xbf, rest @ ..] => (Cow::Borrowed(rest), "UTF-8"),
        [0xff, 0xfe, ..] => (utf16(false), "UTF-16"),
        [0xfe, 0xff, ..] => (utf16(true), "UTF-16"),
        _ => {
            let head = &bytes[..bytes.len().min(1 << 20)];
            let legacy = std::str::from_utf8(head).is_err_and(|e| e.error_len().is_some());
            (Cow::Borrowed(bytes), if legacy { "Latin-1" } else { "UTF-8" })
        }
    }
}

/// Whether lines end with a lone `\r`, as in “CSV (Macintosh)” from Excel. Quoted cells may have a few `\n` then.
fn has_cr_lines(data: &[u8]) -> bool {
    let head = &data[..data.len().min(1 << 16)];
    let lone = |(i, c): &(usize, &u8)| **c == b'\r' && data.get(i + 1) != Some(&b'\n');
    head.iter().enumerate().filter(lone).count() > head.iter().filter(|c| **c == b'\n').count()
}

fn too_many(bad: usize, filled: usize) -> bool {
    bad * 20 > filled
}

/// Whether too many cells do not fit the kind of their column.
fn misread(data: &Data, bad: usize) -> bool {
    let filled = match data {
        Data::Number(v) => v.iter().filter(|v| !v.is_nan()).count(),
        Data::Time { ns, .. } => ns.iter().filter(|v| **v != i64::MIN).count(),
        _ => return false,
    };
    too_many(bad, filled)
}

/// Passes all cells of a column to a function, some at a time.
pub type Texts<'c> = dyn Fn(&mut dyn FnMut(&[&[u8]])) -> Result<(), String> + 'c;

/// A column that its file has as text, which may still be numbers or times.
pub fn text_column(name: String, unit: Option<String>, pass: &Texts) -> Result<Column, String> {
    let mut samples: Vec<Vec<u8>> = Vec::new();
    let mut found: Option<(Kind, u8, Building)> = None;
    let look = |samples: &[Vec<u8>]| {
        let decimal = decimal_of(samples.iter().map(Vec::as_slice));
        (kind_of(&name, samples, decimal), decimal)
    };
    let add = |cells: &[&[u8]], (kind, decimal, out): &mut (Kind, u8, Building)| {
        let mut b = Buffer::new(*kind, *decimal, out.rows, cells.len());
        cells.iter().for_each(|c| b.push(trim(c)));
        out.add(b);
    };
    let mut empty = 0;
    pass(&mut |cells| {
        let filled = cells.iter().map(|c| trim(c)).filter(|c| !is_null(c));
        let most = if found.is_none() { 1000 } else { 100 };
        samples.extend(filled.step_by((cells.len() / most).max(1)).map(<[u8]>::to_vec));
        if found.is_none() && samples.is_empty() {
            empty += cells.len();
            return;
        }
        let found = found.get_or_insert_with(|| {
            let (kind, decimal) = look(&samples);
            (kind, decimal, Building::new(kind, empty))
        });
        add(cells, found);
    })?;
    let (mut kind, mut decimal, mut b) = found.unwrap_or_else(|| (Kind::Number, b'.', Building::new(Kind::Number, 0)));
    let again = |kind, decimal| {
        let mut now = (kind, decimal, Building::new(kind, 0));
        pass(&mut |cells| add(cells, &mut now)).map(|()| now)
    };
    if (kind, decimal) != look(&samples) && !samples.is_empty() {
        (kind, decimal) = look(&samples);
        (_, _, b) = again(kind, decimal)?;
    }
    if b.misread() {
        (_, _, b) = again(Kind::Text, decimal)?;
    }
    let (hex, decimals, bad) = (is_hex(&samples), decimals_of(&samples, decimal), b.bad);
    let mut exact = None;
    if b.large && decimals == 0 && !names_time(&name) {
        let mut all = Some(Vec::with_capacity(b.rows));
        let bits = |c: &&[u8]| match whole(trim(c)) {
            None if number(trim(c), decimal).is_some() => None,
            v => Some(v.unwrap_or(0)),
        };
        pass(&mut |cells| {
            all = all.take().and_then(|mut all| {
                append(&mut all, &cells.iter().map(bits).collect::<Option<Vec<_>>>()?);
                Some(all)
            });
        })?;
        exact = all.map(Arc::new);
    }
    Ok(Column { name, unit, data: b.finish(), decimals, bad, hex, exact })
}

// ---------------------------------------------------------------- blocks

/// Where a cell starts and ends in its text.
pub type Place = [u32; 2];

/// Rows whose cells are known, so that nothing has to look for them.
pub struct Cells {
    pub rows: usize,
    pub columns: usize,
    /// One text with the cells of all rows, one after the other, or one text for each column. Empty cells are between
    /// two equal places.
    pub parts: Vec<(Vec<u8>, Vec<Place>)>,
}

/// The cells of one column.
#[derive(Clone, Copy)]
struct Lane<'a> {
    text: &'a [u8],
    places: &'a [Place],
    /// How far it is from one row to the next one, and to the cell in the first row.
    step: usize,
    first: usize,
}

impl<'a> Lane<'a> {
    fn get(&self, row: usize) -> &'a [u8] {
        let [start, end] = self.places[row * self.step + self.first];
        &self.text[start as usize..end as usize]
    }
}

impl Cells {
    /// The text of a cell.
    pub fn get(&self, row: usize, column: usize) -> &[u8] {
        self.lane(column).map_or(b"", |l| l.get(row))
    }

    fn by_column(&self) -> bool {
        self.parts.len() == self.columns
    }

    /// None for a column that comes up later.
    fn lane(&self, column: usize) -> Option<Lane<'_>> {
        if column >= self.columns {
            return None;
        }
        let ((text, places), step, first) =
            if self.by_column() { (&self.parts[column], 1, 0) } else { (self.parts.first()?, self.columns, column) };
        Some(Lane { text, places, step, first })
    }
}

/// The rows of a block, without what comes before them.
#[derive(Clone, Copy)]
enum Body<'a> {
    Text(&'a [u8]),
    /// From a row on.
    Cells(&'a Cells, usize),
    /// What another program has found.
    Found(&'a [u8]),
}

/// Some rows of a text, of which the last one is complete.
#[derive(Default)]
pub struct Block {
    pub text: Vec<u8>,
    /// All rows. The text of the first block has only the first ones of them then, and others have none. The flag tells
    /// whether the text has a line with names before them.
    pub cells: Option<(Cells, bool)>,
    /// The names of further columns that no block before this one had.
    pub added: Vec<String>,
    /// The decimal separator, if it is known.
    pub decimal: Option<u8>,
    /// What another program has found in the text, see `share`.
    pub found: Option<Vec<u8>>,
}

/// Gives a text block by block, so that it does not have to fit into the memory.
pub trait Blocks {
    fn next(&mut self) -> Result<Option<Block>, String>;
}

/// Starts from the beginning.
pub type Open<'o> = dyn Fn() -> Result<Box<dyn Blocks + 'o>, String> + 'o;

/// The blocks of a text file.
struct FileBlocks<'a> {
    text: Text<'a>,
    /// What was read of the next block.
    rest: Vec<u8>,
    /// How much of the text to read at once.
    step: usize,
    lines: bool,
    /// Whether lines end with a lone `\r`.
    old: Option<bool>,
    encoding: &'a Cell<&'static str>,
    /// Whether the text is in the file as it is, or was changed on the way.
    plain: &'a Cell<bool>,
    cut_off: &'a Cell<bool>,
}

/// Cells are not longer than this. A quote without an end would keep everything after it back.
const LONGEST: usize = 1 << 20;

/// Where the last record ends that is complete, taking quoted line breaks into account.
fn last_end(data: &[u8], lines: bool) -> Option<usize> {
    let end = data.iter().rposition(|c| *c == b'\n')? + 1;
    if lines || count(&data[..end], *b"\"")[0].is_multiple_of(2) {
        return Some(end);
    }
    let mut inside = true;
    for i in (end.saturating_sub(LONGEST)..end).rev() {
        inside ^= data[i] == b'"';
        if !inside && i > 0 && data[i - 1] == b'\n' {
            return Some(i);
        }
    }
    Some(end)
}

impl Blocks for FileBlocks<'_> {
    fn next(&mut self) -> Result<Option<Block>, String> {
        let mut out = std::mem::take(&mut self.rest);
        loop {
            let from = out.len();
            let goal = from.max(1) + self.step;
            let mut ended = false;
            out.reserve_exact(goal - from);
            while out.len() < goal && !ended {
                ended = self.text.fill(&mut out, goal - from)? == 0;
            }
            if self.old.is_none() {
                let old = has_cr_lines(&out);
                self.old = Some(old);
                self.plain.set(!old && !self.text.is_wide());
                let legacy =
                    std::str::from_utf8(&out[..out.len().min(1 << 20)]).is_err_and(|e| e.error_len().is_some());
                self.encoding.set(if self.text.is_wide() { "UTF-16" } else { ["UTF-8", "Latin-1"][legacy as usize] });
            }
            if self.old == Some(true) {
                out[from..].iter_mut().filter(|c| **c == b'\r').for_each(|c| *c = b'\n');
            }
            if ended {
                self.cut_off.set(self.text.is_cut_off());
                return Ok((!out.is_empty()).then(|| Block { text: out, ..Default::default() }));
            }
            if let Some(end) = last_end(&out, self.lines) {
                self.rest = out.split_off(end);
                return Ok(Some(Block { text: out, ..Default::default() }));
            }
        }
    }
}

/// The rows of a text, which can be read several times.
struct Rows<'r, 'o> {
    open: &'r Open<'o>,
    /// The first block and what follows, until they are read. A text with only one block stays in the memory.
    first: Option<Block>,
    rest: Option<Box<dyn Blocks + 'o>>,
    /// Where the rows start in the first block, and how many records are before them.
    start: usize,
    before: usize,
    /// Those from the whole text, if others read it.
    samples: Option<Samples>,
}

impl Block {
    fn body(&self, start: usize, before: usize) -> Body<'_> {
        match (&self.cells, &self.found) {
            (Some((cells, named)), _) => Body::Cells(cells, before.saturating_sub(*named as usize).min(cells.rows)),
            (_, Some(found)) => Body::Found(found),
            _ => Body::Text(&self.text[start.min(self.text.len())..]),
        }
    }
}

impl Rows<'_, '_> {
    fn pass(&mut self, each: &mut dyn FnMut(Body, Vec<String>)) -> Result<(), String> {
        if self.rest.is_none() && self.first.is_none() {
            let mut rest = (self.open)()?;
            (self.first, self.rest) = (Some(rest.next()?.unwrap_or_default()), Some(rest));
        }
        let first = self.first.take().unwrap_or_default();
        each(first.body(self.start, self.before), Vec::new());
        let Some(mut rest) = self.rest.take() else {
            self.first = Some(first);
            return Ok(());
        };
        let mut next = rest.next()?;
        if next.is_none() {
            self.first = Some(first);
            return Ok(());
        }
        drop(first);
        while let Some(mut b) = next {
            let added = std::mem::take(&mut b.added);
            each(b.body(0, 0), added);
            next = rest.next()?;
        }
        Ok(())
    }
}

/// Loads a text that is in the memory.
pub fn load(text: &[u8], overrides: &Overrides) -> Result<Table, String> {
    load_file(&Bytes::new(&text), overrides)
}

pub fn load_file(bytes: &Bytes, overrides: &Overrides) -> Result<Table, String> {
    let (encoding, plain, cut_off) = (Cell::new(""), Cell::new(false), Cell::new(false));
    let step = Cell::new(share::step(bytes));
    let open = || {
        let (text, lines, step) = (Text::new(bytes)?, overrides.lines, step.get());
        let (encoding, plain, cut_off) = (&encoding, &plain, &cut_off);
        Ok(Box::new(FileBlocks { text, rest: Vec::new(), step, lines, old: None, encoding, plain, cut_off })
            as Box<dyn Blocks>)
    };
    let (mut rows, mut layout) = begin(&open, overrides)?;
    if step.get() < block() && !share::join_in(&mut rows, &layout, bytes, plain.get())? {
        // Nobody can help, so this has to be like with any other file.
        step.set(block());
        (rows, layout) = begin(&open, overrides)?;
    }
    let mut table = read(rows, layout, overrides)?;
    if let Some(f) = &mut table.format {
        f.encoding = encoding.get();
    }
    if cut_off.get() {
        table.notes.push(CUT_OFF.into());
    }
    Ok(table)
}

pub fn load_blocks(open: &Open, overrides: &Overrides) -> Result<Table, String> {
    let (rows, layout) = begin(open, overrides)?;
    read(rows, layout, overrides)
}

/// Reads the first block, which tells what the others are like.
fn begin<'r, 'o>(open: &'r Open<'o>, overrides: &Overrides) -> Result<(Rows<'r, 'o>, Layout), String> {
    let mut rest = open()?;
    let first = rest.next()?.unwrap_or_default();
    if first.text[..first.text.len().min(4096)].contains(&0) {
        return Err("This is not a text file.".into());
    }
    let how = Overrides { decimal: overrides.decimal.or(first.decimal.map(char::from)), ..overrides.clone() };
    let (start, before, layout) = sniff(&first.text, &how, "")?;
    Ok((Rows { open, first: Some(first), rest: Some(rest), start, before, samples: None }, layout))
}

/// Reads lines with commas between their cells, without a header.
pub fn load_named(lines: &[u8], names: Vec<String>, overrides: &Overrides) -> Table {
    struct One(Option<Vec<u8>>);
    impl Blocks for One {
        fn next(&mut self) -> Result<Option<Block>, String> {
            Ok(self.0.take().map(|text| Block { text, ..Default::default() }))
        }
    }
    let format = Format { delimiter: b',', decimal: b'.', header: true, encoding: "UTF-8", lines: true };
    let (names, units) = headings(names);
    let open = || Ok(Box::new(One(Some(lines.to_vec()))) as Box<dyn Blocks>);
    let rows = Rows { open: &open, first: None, rest: None, start: 0, before: 0, samples: None };
    read(rows, Layout { format, names, units }, overrides).expect("text in the memory")
}

fn read(mut rows: Rows, mut l: Layout, overrides: &Overrides) -> Result<Table, String> {
    let given = rows.samples.take();
    let complete = given.is_some();
    let mut samples = given.unwrap_or_else(|| Samples::new(l.names.len()));
    let (mut kinds, mut columns): (Vec<Kind>, Vec<Building>) = (Vec::new(), Vec::new());
    rows.pass(&mut |body, added| {
        if !added.is_empty() {
            let (names, units) = further_headings(&l.names, added);
            l.names.extend(names);
            l.units.extend(units);
            samples.0.resize(l.names.len(), Vec::new());
        }
        if !complete {
            samples.take(body, &l.format, if columns.is_empty() { FIRST_WINDOWS } else { WINDOWS });
        }
        let before = columns.iter().map(|c| c.rows).max().unwrap_or(0);
        for c in columns.len()..l.names.len() {
            kinds.push(samples.kind(c, &l));
            columns.push(Building::new(kinds[c], before));
        }
        parse_columns(body, &l.format, &kinds, &mut columns);
    })?;

    // Columns that turned out to be something else get another pass. If the samples were misleading, it is text.
    let mut changed: Vec<Kind> = (0..columns.len())
        .map(|c| match samples.kind(c, &l) {
            kind if kind != kinds[c] => kind,
            _ if columns[c].misread() => Kind::Text,
            _ => Kind::Skip,
        })
        .collect();
    while changed.iter().any(|k| *k != Kind::Skip) {
        let mut again: Vec<_> = changed.iter().map(|k| Building::new(*k, 0)).collect();
        rows.pass(&mut |body, _| parse_columns(body, &l.format, &changed, &mut again))?;
        for ((c, new), k) in columns.iter_mut().zip(again).zip(&mut changed) {
            if *k != Kind::Skip {
                *k = if new.misread() { Kind::Text } else { Kind::Skip };
                *c = new;
            }
        }
    }
    let total = columns.iter().map(|c| c.rows).max().unwrap_or(0);
    if columns.iter().any(|c| c.rows != total) {
        return Err("The file has changed while it was read.".into());
    }

    let decimals: Vec<u8> = samples.0.iter().map(|c| decimals_of(c, l.format.decimal)).collect();
    // Times may be this large, too, but nobody looks at their bits.
    let large = |c: usize| columns[c].large && decimals[c] == 0 && !names_time(&l.names[c]);
    let large: Vec<usize> = (0..columns.len()).filter(|c| large(*c)).collect();
    let mut exact: Vec<Option<Arc<Vec<u64>>>> = vec![None; columns.len()];
    for c in large {
        let mut all = Some(Vec::with_capacity(total));
        rows.pass(&mut |body, _| {
            all = all.take().and_then(|mut all| {
                append(&mut all, &parse_exact(body, &l.format, c)?);
                Some(all)
            });
        })?;
        exact[c] = all.filter(|a| a.len() == total).map(Arc::new);
    }

    let mut out = Vec::new();
    for (i, (((c, name), unit), exact)) in columns.into_iter().zip(l.names).zip(l.units).zip(exact).enumerate() {
        let (bad, hex) = (c.bad, is_hex(&samples.0[i]));
        out.push(Column { name, unit, data: c.finish(), decimals: decimals[i], bad, hex, exact });
    }
    overrides.scale(&mut out);
    Ok(Table { format: Some(l.format), source: "", columns: out, rows: total, notes: Vec::new() })
}

// ---------------------------------------------------------------- further lines

impl Table {
    /// Reads lines that follow the text that this table is from, for its first `columns` columns. Of labels, the result
    /// has only the new ones. None if a column turns out to be something else, so that all has to be read again.
    pub fn more(&self, lines: &[u8], columns: usize, overrides: &Overrides) -> Option<Table> {
        let format = self.format.as_ref()?;
        // A cell with line breaks may have begun earlier or go on later.
        if !format.lines && count(lines, *b"\"")[0] % 2 == 1 {
            return None;
        }
        let kind = |c: &Column| match c.data {
            Data::Number(_) => Kind::Number,
            Data::Time { stamp, offset, .. } => Kind::Time(stamp, offset),
            Data::Text { .. } | Data::Empty => Kind::Text,
            Data::Prose => Kind::Skip,
        };
        let kinds: Vec<Kind> = self.columns[..columns].iter().map(kind).collect();
        let (mut out, mut rows) = (Vec::new(), None);
        let part = Part { data: lines, line: 0, lines: count(lines, *b"\n")[0] };
        for (i, buffer) in parse_chunk(&part, format, &kinds, &vec![0; columns]).into_iter().enumerate() {
            let c = &self.columns[i];
            let scaled = overrides.factor(&c.name).is_some();
            let (mut exact, mut decimals, mut wrong) = (None, c.decimals, 0);
            let data = match (&c.data, buffer) {
                (Data::Number(_), Buffer::Number { v, bad, large, .. }) => {
                    let v = v.into_vec();
                    let large = || c.decimals == 0 && !names_time(&c.name) && large;
                    if c.exact.is_some() {
                        exact = Some(Arc::new(parse_exact(Body::Text(lines), format, i)?));
                    } else if !scaled && large() && parse_exact(Body::Text(lines), format, i).is_some() {
                        return None;
                    }
                    if !scaled && decimals < 9 {
                        decimals = decimals.max(crate::formats::decimals(&v, false));
                    }
                    (rows, wrong) = (Some(v.len()), bad);
                    Data::Number(Arc::new(v.into()))
                }
                (Data::Time { stamp, offset, .. }, Buffer::Time { v, bad, .. }) => {
                    (rows, wrong) = (Some(v.len()), bad);
                    Data::Time { ns: Arc::new(v), stamp: *stamp, offset: *offset }
                }
                (Data::Text { labels, .. }, Buffer::Text { v, words, .. }) => {
                    let (codes, new) = codes(labels, &words);
                    // “on” and “off” have their own order, but only by themselves. With too many they are no labels.
                    let ordered = labels.len() < 2 || is_switch(&labels[1], &labels[0]);
                    if !new.is_empty() && (ordered || labels.len() + new.len() > MAX_LABELS) {
                        return None;
                    }
                    rows = Some(v.len());
                    let code = |c: &u32| codes.get(*c as usize).copied().unwrap_or(f64::NAN);
                    Data::Text { codes: Arc::new(v.iter().map(code).collect()), labels: Arc::new(new) }
                }
                (Data::Empty, Buffer::Text { v, words, .. }) => {
                    if !words.iter().all(|w| is_null(w)) {
                        return None;
                    }
                    rows = Some(v.len());
                    Data::Empty
                }
                _ => Data::Prose,
            };
            if wrong > 0 && misread(&c.data, c.bad + wrong) {
                return None;
            }
            out.push(Column { name: c.name.clone(), unit: None, data, decimals, bad: wrong, hex: false, exact });
        }
        overrides.scale(&mut out);
        // Those of scaled columns are known already, and must not be moved again.
        for (new, c) in out.iter_mut().zip(&self.columns).filter(|(_, c)| overrides.factor(&c.name).is_some()) {
            new.decimals = c.decimals;
        }
        Some(Table { format: None, source: "", columns: out, rows: rows?, notes: Vec::new() })
    }

    /// Adds the rows that `more` has read.
    pub fn extend(&mut self, more: Table) {
        for (c, new) in self.columns.iter_mut().zip(more.columns) {
            match (&mut c.data, new.data) {
                (Data::Number(v), Data::Number(new)) => Arc::make_mut(v).extend(new.iter()),
                (Data::Time { ns, .. }, Data::Time { ns: new, .. }) => Arc::make_mut(ns).extend_from_slice(&new),
                (Data::Text { codes, labels }, Data::Text { codes: new, labels: words }) => {
                    Arc::make_mut(codes).extend(new.iter());
                    if !words.is_empty() {
                        Arc::make_mut(labels).extend(words.iter().cloned());
                    }
                }
                _ => {}
            }
            if let (Some(all), Some(new)) = (&mut c.exact, new.exact) {
                Arc::make_mut(all).extend_from_slice(&new);
            }
            c.decimals = c.decimals.max(new.decimals);
            c.bad += new.bad;
        }
        self.rows += more.rows;
    }
}

/// The codes of `words`, and those that are not among the labels yet.
fn codes(labels: &[String], words: &[&[u8]]) -> (Vec<f64>, Vec<String>) {
    // Mostly there are a few words, for which it does not pay to index all labels.
    let index: HashMap<&str, usize> = if words.len() > 8 {
        labels.iter().enumerate().map(|(i, l)| (l.as_str(), i)).collect()
    } else {
        HashMap::new()
    };
    let mut new = Vec::new();
    let mut code = |word: &&[u8]| {
        let word = text(word);
        let known =
            if words.len() > 8 { index.get(word.as_str()).copied() } else { labels.iter().position(|l| *l == word) };
        known.unwrap_or_else(|| {
            new.push(word);
            labels.len() + new.len() - 1
        }) as f64
    };
    let codes = words.iter().map(&mut code).collect();
    (codes, new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::Order;

    #[test]
    fn counts_every_byte() {
        // All pairs of neighbours, at every distance from the start of a word.
        let bytes: Vec<u8> = (0..=255u8).flat_map(|a| (0..=255u8).flat_map(move |b| [a, b])).collect();
        for from in 0..9 {
            for byte in [0, 1, b'"', b'#', 0x7f, 0x80, 0xa2, 0xff] {
                let part = &bytes[from..bytes.len() - from / 2];
                assert_eq!(count(part, [byte])[0], part.iter().filter(|b| **b == byte).count(), "{byte} from {from}");
            }
        }
    }

    #[test]
    fn names_are_different() {
        let names = |before: &[&str], raw: &[&str]| {
            let own = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
            further_headings(&own(before), own(raw)).0
        };
        assert_eq!(names(&[], &["a", "a [V]", "", "a", "b"]), ["a", "a (2)", "Column 3", "a (3)", "b"]);
        assert_eq!(names(&["a", "a (2)"], &["a", "b", "a"]), ["a (3)", "b", "a (4)"]);
        assert_eq!(names(&[], &["a (2)", "a", "a"]), ["a (2)", "a", "a (3)"]);
    }

    #[test]
    fn globs() {
        assert!(glob("*.csv", "Log.CSV") && glob("a*b?d", "aXXbcd") && glob("*", ""));
        assert!(!glob("a*b", "abc") && !glob("", "x") && glob("temp*", "Temp °C"));
    }

    fn load_str(s: &str) -> Table {
        load(s.as_bytes(), &Overrides::default()).unwrap()
    }

    fn format(t: &Table) -> &Format {
        t.format.as_ref().unwrap()
    }

    fn numbers(t: &Table, c: usize) -> Vec<f64> {
        match &t.columns[c].data {
            Data::Number(v) => v.to_vec(),
            Data::Text { codes, .. } => codes.to_vec(),
            _ => panic!("column {c} is not numeric"),
        }
    }

    #[test]
    fn columns_are_scaled_by_their_names() {
        let scale = [("*_FP10", 0.1), ("b_FP10", 2.0), ("half", 0.5)].map(|(k, f)| (k.to_owned(), f)).into();
        let how = Overrides { scale, ..Default::default() };
        let t = load(b"a_FP10,b_FP10,half,c\n3,3,3,3\n235,-1,4,1.5\n", &how).unwrap();
        assert_eq!(numbers(&t, 0), [0.3, 23.5]);
        assert_eq!(numbers(&t, 1), [6.0, -2.0]);
        assert_eq!(numbers(&t, 2), [1.5, 2.0]);
        assert_eq!(numbers(&t, 3), [3.0, 1.5]);
        assert_eq!([0, 1, 2, 3].map(|c| t.columns[c].decimals), [1, 0, 1, 1]);
    }

    #[test]
    fn numbers_match_std() {
        for s in [
            "0",
            "-1.5",
            "+3",
            "1e3",
            "2.5E-4",
            "123456789012345678",
            "0.1",
            "9007199254740993",
            "1.7976931348623157e308",
            "14.038330",
            ".5",
            "5.",
            "1e-320",
            "0.30000000000000004",
        ] {
            assert_eq!(number(s.as_bytes(), b'.'), s.parse().ok(), "{s}");
        }
        assert_eq!(number(b"0x1F", b'.'), Some(31.0));
        assert_eq!(number(b"3,25", b','), Some(3.25));
        for s in ["", "-", "1a", "1.2.3", "e5", "1e", "0x", "--1", "."] {
            assert_eq!(number(s.as_bytes(), b'.'), None, "{s}");
        }
    }

    /// Numbers that do not follow each other in an obvious way.
    fn random() -> impl FnMut(usize) -> usize {
        let mut seed = 5u64;
        move |n| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % n
        }
    }

    #[test]
    fn numbers_at_once_are_the_same() {
        let mut next = random();
        let mut quick = 0;
        for round in 0..200_000 {
            // Mostly digits, and sometimes anything else that a cell could have.
            let n = next(20);
            let odd = round % 4 == 0;
            let mut cell: Vec<u8> = (0..n).map(|_| b'0' + next(10) as u8).collect();
            if n > 0 && next(3) > 0 {
                cell[next(n)] = b".,"[next(2)];
            }
            if n > 0 && next(3) == 0 {
                cell[0] = b"-+ "[next(3)];
            }
            if n > 0 && odd {
                cell[next(n)] = b" .,eExX-+\"/:;@\xe9"[next(15)];
            }
            for decimal in *b".," {
                // What stands before a cell must not matter.
                let row = [b"1.5,7;-3.25;99.5".as_slice(), &cell].concat();
                let near = row.last_chunk().unwrap();
                let want = number(&cell, decimal);
                for (v, places, good) in [digits(near, n, decimal), digits_in_words(near, n, decimal)] {
                    if good && n <= 16 {
                        assert_eq!(Some(v as f64 / PER[places]), want, "{}", text(&cell));
                    }
                }
                let (v, good) = plain(near, n, decimal);
                if good {
                    assert_eq!(Some(v.to_bits()), want.map(f64::to_bits), "{}", text(&cell));
                    quick += 1;
                }
                // Those that are common have to be among them.
                let digits = cell.strip_prefix(b"-").unwrap_or(&cell);
                let simple = digits.iter().all(|c| c.is_ascii_digit() || *c == decimal) && n <= 16;
                assert_eq!(good, simple && want.is_some() && !digits.is_empty(), "{}", text(&cell));
            }
        }
        assert!(quick > 100_000);
    }

    #[test]
    fn regular_records_are_the_same() {
        let mut next = random();
        for _ in 0..3000 {
            let (columns, rows) = (1 + next(6), next(120));
            // Some files have nothing odd at all.
            let odd = next(3) * 30;
            let mut data = Vec::new();
            for _ in 0..rows {
                for c in 0..columns {
                    let common =
                        ["12.5", "-7", "", "word", "\"a, b\"", "\"3.5\"", "2025-06-14 10:00:00", "123456789012345678"];
                    let rare = [
                        "5\" pipe",
                        "\"a\nb\"",
                        " \"x\" ",
                        "\"a \"\"b\"\"\"",
                        "\"open",
                        " 8 ",
                        "\"\"",
                        "\"x\"y",
                        "#1",
                        "1,2",
                        "\n",
                    ];
                    let cell =
                        if odd > 0 && next(1000) < odd { rare[next(rare.len())] } else { common[next(common.len())] };
                    data.extend_from_slice(cell.as_bytes());
                    data.extend_from_slice(if c + 1 < columns {
                        b","
                    } else {
                        [b"\n".as_slice(), b"\r\n"][next(8) / 7]
                    });
                }
            }
            let format = Format { delimiter: b',', decimal: b'.', header: false, encoding: "", lines: next(2) == 0 };
            let kinds: Vec<Kind> = (0..columns)
                .map(|_| [Kind::Number, Kind::Text, Kind::Time(Stamp::DateTime(Order::Ymd), None)][next(3)])
                .collect();
            let part = Part { data: &data, line: 0, lines: rows };
            let all = parse_chunk(&part, &format, &kinds, &vec![0; columns]);

            // Cell by cell.
            let mut want: Vec<_> = kinds.iter().map(|k| Buffer::new(*k, b'.', 0, 0)).collect();
            let (mut r, mut fields) = (Reader::new(&data, 0, b',', format.lines), Vec::new());
            while r.seek_record() {
                r.record(&mut fields);
                want.iter_mut().enumerate().for_each(|(c, b)| b.push(fields.get(c).copied().unwrap_or_default()));
            }
            let shown = |b: Buffer| match b {
                Buffer::Skip => String::new(),
                Buffer::Number { v, bad, filled, .. } => format!("{:?} {bad} {filled}", v.into_vec()),
                Buffer::Time { v, bad, .. } => format!("{v:?} {bad}"),
                Buffer::Text { v, words, .. } => {
                    format!("{v:?} {:?}", words.iter().map(|w| text(w)).collect::<Vec<_>>())
                }
            };
            for (a, b) in all.into_iter().zip(want) {
                assert_eq!(shown(a), shown(b), "{}", text(&data));
            }
        }
    }

    #[test]
    fn thousands() {
        for (s, want) in [("1,234", 1234.0), ("-12,345,678.25", -12_345_678.25), ("1'234.5e1", 12_345.0)] {
            assert_eq!(number(s.as_bytes(), b'.'), Some(want), "{s}");
        }
        assert_eq!(number(b"+1.234,5", b','), Some(1234.5));
        for s in ["1,23", "0,123", "1234,567", "1,234,56", "1,2345", ",123", "1,", "1,,234", "1,234'567", "1.234,567"] {
            assert_eq!(number(s.as_bytes(), b'.'), None, "{s}");
        }
        assert_eq!(number(b"01.02.2025", b','), None, "a date");

        let t = load_str("t;P;n\n0;1.234,5;1.000.000\n1;12.345,5;2.000.000\n2;999,5;3.000.000\n");
        assert_eq!((format(&t).decimal, t.columns[1].decimals, t.columns[2].decimals), (b',', 1, 0));
        assert_eq!(numbers(&t, 1), [1234.5, 12_345.5, 999.5]);
        assert_eq!(numbers(&t, 2), [1e6, 2e6, 3e6]);
        let t = load_str("t,P\n0,\"1,234.5\"\n1,\"2,345.5\"\n2,999.5\n");
        assert_eq!(numbers(&t, 1), [1234.5, 2345.5, 999.5]);
        // Three decimals are no thousands.
        let t = load_str("t;P\n0;1.234\n1;2.345\n2;3.456\n");
        assert_eq!(numbers(&t, 1), [1.234, 2.345, 3.456]);
    }

    #[test]
    fn unclosed_quotes_keep_the_rows() {
        let labels = |t: &Table| match &t.columns[2].data {
            Data::Text { labels, .. } => labels.to_vec(),
            _ => panic!("no text"),
        };
        // To the end of the file, or up to the next quote.
        for note in ["ok", "\"fine\"", "\"\"", "5\" pipe", "\"a \"\"b\"\"\""] {
            let row = |i: i32| format!("{i},{},{}\n", i * 2, if i == 100 { "\"oops" } else { note });
            let t = load_str(&("t,v,note\n".to_owned() + &(0..1000).map(row).collect::<String>()));
            assert_eq!(t.rows, 1000, "{note}");
            assert!(numbers(&t, 1).iter().enumerate().all(|(i, v)| *v == i as f64 * 2.0), "{note}");
            assert!(labels(&t).contains(&"\"oops".to_owned()), "{note}");
        }
        // Closed ones may go over several lines, with blanks behind them.
        let t = load_str("t,v,note\n0,1,\"a\nb\" \r\n1,2,\"c\n\"\"d\"\"\"\n2,3,\"e\nf\"");
        assert_eq!((t.rows, labels(&t)), (3, ["a\nb", "c\n\"d\"", "e\nf"].map(str::to_owned).to_vec()));
    }

    #[test]
    fn lines_may_end_with_cr() {
        let text = "t,v,note\n0,1.5,ok\n1,2.5,\"two\nlines\"\n2,3.5,ok\n";
        for (end, quoted) in [("\r", "\n"), ("\r", "\r"), ("\r\n", "\n"), ("\r\n", "\r"), ("\n", "\r")] {
            let s = text.replace("two\nlines", "two\0lines").replace('\n', end).replace('\0', quoted);
            let t = load_str(&s);
            assert_eq!((t.rows, t.columns.len(), numbers(&t, 1)), (3, 3, vec![1.5, 2.5, 3.5]), "{s:?}");
        }
    }

    #[test]
    fn large_whole_numbers_keep_their_bits() {
        let exact = |t: &Table| t.columns[1].exact.as_ref().map(|v| v.to_vec());
        let t = load_str("t,flags\n0,0x8000000000000001\n1,\n2,0xFFFFFFFFFFFFFFFF\n3,-1\n4,9007199254740993\n");
        assert_eq!(exact(&t), Some(vec![1 << 63 | 1, 0, u64::MAX, u64::MAX, (1 << 53) + 1]));
        // Not needed for small numbers and times, and not possible for others.
        for s in ["t,a\n0,0xFF\n1,2\n", "t,timestamp\n0,1750000000000000001\n", "t,a\n0,1e300\n1,2\n"] {
            assert_eq!(exact(&load_str(s)), None, "{s}");
        }
        let mut s = String::from("t,flags\n");
        (0..100_000u64).for_each(|i| s += &format!("{i},{}\n", u64::MAX - i));
        assert!(exact(&load_str(&s)).unwrap().iter().enumerate().all(|(i, v)| *v == u64::MAX - i as u64));
    }

    #[test]
    fn plain_csv() {
        let t = load_str("time,a,b [V]\n2025-01-01 00:00:00,1,1.5\n2025-01-01 00:00:01,,2.25\n");
        assert_eq!((format(&t).delimiter, format(&t).header, t.rows), (b',', true, 2));
        assert!(matches!(t.columns[0].data, Data::Time { stamp: Stamp::DateTime(_), .. }));
        assert!(numbers(&t, 1)[1].is_nan());
        assert_eq!(numbers(&t, 2), [1.5, 2.25]);
        assert_eq!((t.columns[2].name.as_str(), t.columns[2].unit.as_deref()), ("b", Some("V")));
        assert_eq!(t.columns[2].decimals, 2);
    }

    #[test]
    fn german_excel() {
        let t = load_str("Datum;Zeit;Druck (bar)\r\n01.02.2025;10:00:00;1,5\r\n01.02.2025;10:00:05;2,5\r\n");
        assert_eq!((format(&t).delimiter, format(&t).decimal), (b';', b','));
        assert!(matches!(t.columns[0].data, Data::Time { stamp: Stamp::Date(Order::Dmy), .. }));
        assert!(matches!(t.columns[1].data, Data::Time { stamp: Stamp::Clock, .. }));
        assert_eq!(numbers(&t, 2), [1.5, 2.5]);
    }

    #[test]
    fn preamble_units_row_and_comments() {
        let t = load_str("Logger X100\nSerial: 42\n\nTime\tU\tI\ns\tV\tA\n0.0\t1\t2\n# pause\n0.1\t3\t4\n0.2\t5\t6\n");
        assert_eq!((format(&t).delimiter, t.rows), (b'\t', 3));
        assert_eq!(t.columns[1].name, "U");
        assert_eq!(t.columns[2].unit.as_deref(), Some("A"));
        assert_eq!(numbers(&t, 2), [2.0, 4.0, 6.0]);
    }

    #[test]
    fn headerless_and_aligned() {
        let t = load_str("0 1.5  7\n1 2.5  8\n2 3.5  9\n");
        assert_eq!((format(&t).delimiter, format(&t).header, t.rows), (b' ', false, 3));
        assert_eq!(numbers(&t, 2), [7.0, 8.0, 9.0]);
        assert_eq!(t.columns[0].name, "Column 1");
        let t = load_str("# t, x\n0, 1\n1, 2\n2, 3\n");
        assert_eq!((t.columns[0].name.as_str(), t.rows), ("t", 3));
    }

    #[test]
    fn text_states_quotes_and_duplicates() {
        let t = load_str("a,a,\"say \"\"hi\"\", ok\"\n1,on,\"x\ny\"\n2,off,z\n3,on,\"x\ny\"\n");
        assert_eq!(t.rows, 3);
        assert_eq!(t.columns[1].name, "a (2)");
        assert_eq!(t.columns[2].name, "say \"hi\", ok");
        assert_eq!(numbers(&t, 1), [1.0, 0.0, 1.0]);
        let Data::Text { labels, .. } = &t.columns[2].data else { panic!() };
        assert_eq!(**labels, ["x\ny", "z"]);
    }

    #[test]
    fn legacy_encodings() {
        let t = load(b"t,T (\xb0C)\n0,1\n1,2\n", &Overrides::default()).unwrap();
        assert_eq!((t.columns[1].unit.as_deref(), format(&t).encoding), (Some("°C"), "Latin-1"));
        let wide: Vec<u8> =
            [0xfeffu16].into_iter().chain("t;ü\n0;1\n1;2\n".encode_utf16()).flat_map(u16::to_le_bytes).collect();
        let t = load(&wide, &Overrides::default()).unwrap();
        assert_eq!((t.columns[1].name.as_str(), t.rows), ("ü", 2));
    }

    #[test]
    fn chunks_agree_with_one_pass() {
        let mut s = String::from("t,v,note\n");
        for i in 0..200_000 {
            let note = if i % 1000 == 0 { "\"multi\nline, \"\"q\"\"\"" } else { "" };
            s += &format!("{i},{}.5,{note}\n", i * 3);
        }
        let t = load_str(&s);
        assert_eq!(t.rows, 200_000);
        assert!(numbers(&t, 1).iter().enumerate().all(|(i, v)| *v == i as f64 * 3.0 + 0.5));
        assert!(numbers(&t, 0).iter().enumerate().all(|(i, v)| *v == i as f64));
    }

    #[test]
    fn misleading_samples_fall_back_to_text() {
        let mut s = String::from("t,v\n");
        for i in 0..50_000 {
            // Text hides between the sampled windows.
            let texty = i % 3000 > 400 && i % 3000 < 2000;
            s += &if texty { format!("{i},word\n") } else { format!("{i},7\n") };
        }
        let t = load_str(&s);
        assert!(matches!(t.columns[1].data, Data::Text { .. }));
    }

    #[test]
    fn binary_input_is_an_error() {
        assert!(load(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR", &Default::default()).is_err());
    }

    #[test]
    fn empty_input_is_an_error() {
        assert!(load(b"", &Overrides::default()).is_err());
        assert!(load(b"\n\n", &Overrides::default()).is_err());
        assert_eq!(load_str("a,b\n").rows, 0);
    }
}
