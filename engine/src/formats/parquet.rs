//! Parquet files.

use super::{
    typed::{self, Cells, Groups, Meaning, Texts, Values},
    unpack, zstd,
};
use crate::{csv::Table, cut::Cut, source::Bytes, spare};
use std::{borrow::Cow, sync::Arc};

const DAMAGED: &str = "The Parquet file is damaged or incomplete.";

// ---------------------------------------------------------------- Thrift

/// A value of the metadata, in Thrift's compact encoding.
enum Thrift<'a> {
    Number(i64),
    Bytes(&'a [u8]),
    List(Vec<Thrift<'a>>),
    Struct(Vec<(i16, Thrift<'a>)>),
}

impl<'a> Thrift<'a> {
    fn read(c: &mut Cut<'a>, kind: u8, depth: usize) -> Option<Self> {
        if depth > 32 {
            return None;
        }
        Some(match kind {
            1 | 2 => Self::Number((kind == 1) as i64),
            3 => Self::Number(c.u8()? as i8 as i64),
            4..=6 => Self::Number(c.zigzag()?),
            7 => Self::Number(c.f64()? as i64),
            8 => {
                let n = c.varint()? as usize;
                Self::Bytes(c.take(n)?)
            }
            9 | 10 => {
                let head = c.u8()?;
                let n = if head >> 4 == 15 { c.varint()? } else { (head >> 4) as u64 };
                let one = |_| match head & 15 {
                    // Outside of structs, flags have a byte.
                    1 | 2 => Some(Self::Number((c.u8()? == 1) as i64)),
                    kind => Self::read(c, kind, depth + 1),
                };
                Self::List((0..n).map(one).collect::<Option<_>>()?)
            }
            12 => {
                let (mut out, mut id) = (Vec::new(), 0i16);
                loop {
                    let head = c.u8()?;
                    if head == 0 {
                        break;
                    }
                    id = if head >> 4 == 0 { c.zigzag()? as i16 } else { id.checked_add((head >> 4) as i16)? };
                    out.push((id, Self::read(c, head & 15, depth + 1)?));
                }
                Self::Struct(out)
            }
            _ => return None,
        })
    }

    fn get(&self, id: i16) -> Option<&Self> {
        let Self::Struct(fields) = self else { return None };
        fields.iter().find(|f| f.0 == id).map(|f| &f.1)
    }

    fn number(&self, id: i16) -> Option<i64> {
        if let Self::Number(v) = self.get(id)? { Some(*v) } else { None }
    }

    fn size(&self, id: i16) -> Option<usize> {
        self.number(id)?.try_into().ok()
    }

    fn list(&self, id: i16) -> &[Self] {
        if let Some(Self::List(v)) = self.get(id) { v } else { &[] }
    }

    fn text(&self, id: i16) -> Option<String> {
        if let Self::Bytes(b) = self.get(id)? { Some(String::from_utf8_lossy(b).into_owned()) } else { None }
    }
}

// ---------------------------------------------------------------- schema

#[derive(Clone, Copy, PartialEq, Debug)]
enum Stored {
    Bits,
    Int32,
    Int64,
    /// Nanoseconds of a day, and the day.
    Int96,
    Float,
    Double,
    Bytes,
    Fixed(usize),
}

/// A column that has values.
struct Leaf {
    name: String,
    stored: Stored,
    meaning: Meaning,
    /// How many of its parents and itself may be empty.
    optional: u32,
}

fn meaning(e: &Thrift, stored: Stored) -> Meaning {
    let logical = |id| e.get(10)?.get(id);
    let unit = |t: &Thrift| {
        let unit = t.get(2)?;
        [(1, 1000), (2, 1_000_000), (3, 1_000_000_000)].into_iter().find(|(id, _)| unit.get(*id).is_some()).map(|u| u.1)
    };
    let old = e.number(6);
    if let Some(per_second) = logical(8).and_then(unit) {
        let utc = logical(8).and_then(|t| t.number(1)) == Some(1);
        return Meaning::Moment(per_second, utc.then_some(0));
    }
    if let Some(per_second) = logical(7).and_then(unit) {
        return Meaning::Clock(per_second);
    }
    if logical(5).is_some() || old == Some(5) {
        let scale = logical(5).and_then(|d| d.number(1)).or(e.number(7)).unwrap_or(0);
        return Meaning::Decimal(scale.clamp(0, 76) as u8);
    }
    if let Some(int) = logical(10)
        && int.number(2) == Some(0)
    {
        return Meaning::Unsigned;
    }
    match (old, stored) {
        (Some(6), _) => Meaning::Day,
        (Some(7), _) => Meaning::Clock(1000),
        (Some(8), _) => Meaning::Clock(1_000_000),
        (Some(9), _) => Meaning::Moment(1000, None),
        (Some(10), _) => Meaning::Moment(1_000_000, None),
        (Some(11..=14), _) => Meaning::Unsigned,
        (_, Stored::Int32) if logical(6).is_some() => Meaning::Day,
        (_, Stored::Int96) => Meaning::Moment(1_000_000_000, None),
        (_, Stored::Bits) => Meaning::Flag,
        (_, Stored::Float) => Meaning::Single,
        (_, Stored::Int32 | Stored::Int64 | Stored::Double) => Meaning::Number,
        (_, Stored::Fixed(2)) if logical(15).is_some() => Meaning::Single,
        (Some(19..=21), _) | (_, Stored::Fixed(_)) => Meaning::Other,
        // Old files do not say whether bytes are text.
        (_, Stored::Bytes) => Meaning::Text,
    }
}

/// Collects the leaves below the element at `at`, and returns the element after them.
fn leaves(
    schema: &[Thrift],
    at: usize,
    path: &str,
    levels: (u32, u32),
    depth: usize,
    out: &mut Vec<Leaf>,
) -> Option<usize> {
    let e = schema.get(at).filter(|_| depth < 64)?;
    let name = e.text(4).unwrap_or_default();
    let repetition = e.number(3).unwrap_or(0);
    let name = match path {
        "" => name,
        // Everything in a list goes by the name of the list.
        _ if repetition == 2 || levels.1 > 0 => path.to_owned(),
        _ => format!("{path}.{name}"),
    };
    let (optional, repeated) = (levels.0 + (repetition > 0) as u32, levels.1 + (repetition == 2) as u32);
    let children = e.size(5).unwrap_or(0);
    if children == 0 {
        let stored = match e.number(1)? {
            0 => Stored::Bits,
            1 => Stored::Int32,
            2 => Stored::Int64,
            3 => Stored::Int96,
            4 => Stored::Float,
            5 => Stored::Double,
            6 => Stored::Bytes,
            7 => Stored::Fixed(e.size(2)?),
            _ => return None,
        };
        let meaning = if repeated > 0 { Meaning::Other } else { meaning(e, stored) };
        out.push(Leaf { name, stored, meaning, optional });
        return Some(at + 1);
    }
    (0..children).try_fold(at + 1, |at, _| leaves(schema, at, &name, (optional, repeated), depth + 1, out))
}

// ---------------------------------------------------------------- encodings

/// Decoded values. Text refers to one of the buffers.
#[derive(Clone)]
enum Raw {
    Whole(Vec<i64>),
    Real(Vec<f64>),
    Text(Vec<(u32, u32, u64)>),
}

impl Raw {
    fn new(leaf: &Leaf) -> Self {
        match leaf.stored {
            Stored::Bits | Stored::Int32 | Stored::Int64 | Stored::Int96 => Self::Whole(Vec::new()),
            Stored::Float | Stored::Double => Self::Real(Vec::new()),
            Stored::Bytes | Stored::Fixed(_) if leaf.meaning == Meaning::Text => Self::Text(Vec::new()),
            Stored::Bytes | Stored::Fixed(_) => Self::Real(Vec::new()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Whole(v) => v.len(),
            Self::Real(v) => v.len(),
            Self::Text(v) => v.len(),
        }
    }

    /// Appends the values of a dictionary at `indices`.
    fn pick(&mut self, from: &Self, indices: &[u32]) -> Option<()> {
        fn copy<T: Copy>(to: &mut Vec<T>, from: &[T], indices: &[u32]) -> Option<()> {
            // All are compared at once, before any is needed.
            let most = indices.iter().fold(0, |most, i| (*i).max(most)) as usize;
            let Some(first) = from.first().copied().filter(|_| most < from.len()) else {
                return indices.is_empty().then_some(());
            };
            to.extend(indices.iter().map(|i| from.get(*i as usize).copied().unwrap_or(first)));
            Some(())
        }
        match (self, from) {
            (Self::Whole(a), Self::Whole(b)) => copy(a, b, indices),
            (Self::Real(a), Self::Real(b)) => copy(a, b, indices),
            (Self::Text(a), Self::Text(b)) => copy(a, b, indices),
            _ => None,
        }
    }

    fn clear(&mut self) {
        match self {
            Self::Whole(v) => v.clear(),
            Self::Real(v) => v.clear(),
            Self::Text(v) => v.clear(),
        }
    }

    /// Moves the values to the rows that have one.
    fn spread(&mut self, valid: &[bool]) -> Option<()> {
        fn apply<T: Copy>(v: &mut Vec<T>, valid: &[bool], none: T) -> Option<()> {
            let mut from = v.len();
            if from != valid.iter().filter(|v| **v).count() {
                return None;
            }
            v.resize(valid.len(), none);
            for i in (0..valid.len()).rev() {
                // Without a branch, as gaps are hard to foresee.
                from -= valid[i] as usize;
                v[i] = if valid[i] { v[from.min(i)] } else { none };
            }
            Some(())
        }
        match self {
            Self::Whole(v) => apply(v, valid, 0),
            Self::Real(v) => apply(v, valid, 0.0),
            Self::Text(v) => apply(v, valid, (0, 0, 0)),
        }
    }
}

/// Appends `n` numbers of `width` bits, up to 57, that `bytes` has one after the other.
fn unpack_bits<T>(
    bytes: &[u8],
    width: usize,
    n: usize,
    out: &mut Vec<T>,
    mut each: impl FnMut(u64) -> T,
) -> Option<()> {
    if bytes.len() < n.checked_mul(width)?.div_ceil(8) {
        return None;
    }
    let mask = (1 << width) - 1;
    // Eight bytes from where a number begins, as long as there are so many.
    let quick = (bytes.len().saturating_sub(8) * 8).checked_div(width).map_or(n, |fit| fit.min(n));
    out.extend((0..quick).map(|i| {
        let word = bytes.get(i * width / 8..).and_then(|b| b.first_chunk()).map_or(0, |b| u64::from_le_bytes(*b));
        each(word >> (i * width % 8) & mask)
    }));
    out.extend((quick..n).map(|i| {
        let rest = &bytes[i * width / 8..];
        let word = rest.iter().take(8).rev().fold(0, |v, b| v << 8 | *b as u64);
        each(word >> (i * width % 8) & mask)
    }));
    Some(())
}

/// Runs of equal numbers and packed ones, all with `width` bits.
fn hybrid(data: &[u8], width: u32, count: usize, out: &mut Vec<u32>) -> Option<()> {
    let mut c = Cut(data);
    if width > 32 {
        return None;
    }
    while out.len() < count {
        let head = c.varint()?;
        let n = (head >> 1) as usize;
        if n == 0 {
            // Would never end.
            return None;
        }
        if head & 1 == 0 {
            let v = one(&mut c, width)?;
            out.resize(out.len() + n.min(count - out.len()), v);
        } else {
            // The last group may be cut off.
            let size = n.checked_mul(width as usize)?.min(c.0.len());
            let bytes = c.take(size)?;
            let n = n.saturating_mul(8).min(count - out.len());
            unpack_bits(bytes, width as usize, n, out, |v| v as u32)?;
        }
    }
    Some(())
}

/// The number of a run.
fn one(c: &mut Cut, width: u32) -> Option<u32> {
    Some(c.take(width.div_ceil(8) as usize)?.iter().rev().fold(0, |v, b| v << 8 | *b as u32))
}

/// Which rows have a value: none if all of them do.
fn filled(levels: &[u8], width: u32, count: usize, full: u32) -> Option<Option<Vec<bool>>> {
    // Mostly a single run tells so.
    let mut c = Cut(levels);
    if let Some(head) = c.varint()
        && head & 1 == 0
        && (head >> 1) as usize >= count
        && one(&mut c, width) == Some(full)
    {
        return Some(None);
    }
    let mut out = Vec::new();
    hybrid(levels, width, count, &mut out)?;
    Some(only_some(out, full))
}

fn only_some(levels: Vec<u32>, full: u32) -> Option<Vec<bool>> {
    let all = levels.iter().fold(true, |all, l| all & (*l == full));
    (!all).then(|| levels.into_iter().map(|l| l == full).collect())
}

/// Packed bits, as an old encoding has them, with the highest one first.
fn packed_levels(data: &[u8], width: u32, count: usize) -> Option<(Vec<u32>, usize)> {
    let size = (count * width as usize).div_ceil(8);
    let bytes = data.get(..size)?;
    let bit = |i: usize| (bytes[i / 8] >> (7 - i % 8) & 1) as u32;
    let one = |i: usize| (0..width as usize).fold(0, |v, k| v << 1 | bit(i * width as usize + k));
    Some(((0..count).map(one).collect(), size))
}

/// Differences between numbers, in blocks.
fn deltas(c: &mut Cut) -> Option<Vec<i64>> {
    let (block, minis, total) = (c.varint()? as usize, c.varint()? as usize, c.varint()? as usize);
    let mut last = c.zigzag()?;
    let per_mini = block.checked_div(minis).filter(|n| *n > 0 && n % 8 == 0 && *n <= 1 << 20)?;
    let mut out = Vec::with_capacity(total.min(1 << 24));
    if total > 0 {
        out.push(last);
    }
    while out.len() < total {
        let least = c.zigzag()?;
        for width in c.take(minis)? {
            if out.len() >= total {
                break;
            }
            let width = *width as usize;
            let bytes = c.take(per_mini / 8 * width)?;
            if width <= 57 {
                let n = per_mini.min(total - out.len());
                unpack_bits(bytes, width, n, &mut out, |v| {
                    last = last.wrapping_add(least).wrapping_add(v as i64);
                    last
                })?;
                continue;
            }
            let (mut bits, mut have, mut at) = (0u128, 0, 0);
            let mask = if width >= 64 { u64::MAX } else { (1 << width) - 1 };
            for _ in 0..per_mini.min(total - out.len()) {
                while have < width {
                    bits |= (*bytes.get(at)? as u128) << have;
                    have += 8;
                    at += 1;
                }
                let v = bits as u64 & mask;
                bits = bits.checked_shr(width as u32)?;
                have -= width;
                last = last.wrapping_add(least).wrapping_add(v as i64);
                out.push(last);
            }
        }
    }
    Some(out)
}

/// The values of a page or a dictionary.
struct Decoder<'l> {
    leaf: &'l Leaf,
    /// What texts refer to.
    buffers: Vec<Arc<Vec<u8>>>,
    /// For the places in a dictionary.
    indices: Vec<u32>,
}

impl Decoder<'_> {
    fn bytes(&self, b: &[u8]) -> f64 {
        if self.leaf.meaning == Meaning::Single && b.len() == 2 {
            typed::half(u16::from_le_bytes([b[0], b[1]]))
        } else {
            typed::big(b.iter().copied())
        }
    }

    /// Appends texts that are at these places in `data`.
    fn texts(&mut self, data: Vec<u8>, places: &[(usize, usize)], out: &mut Raw) -> Option<()> {
        let id = self.buffers.len() as u32;
        match out {
            Raw::Text(v) => v.extend(places.iter().map(|(at, n)| (id, *n as u32, *at as u64))),
            Raw::Real(v) => {
                for (at, n) in places {
                    v.push(self.bytes(data.get(*at..at + n)?));
                }
            }
            Raw::Whole(_) => return None,
        }
        self.buffers.push(Arc::new(data));
        Some(())
    }

    fn whole(&self, v: i32) -> i64 {
        if self.leaf.meaning == Meaning::Unsigned { v as u32 as i64 } else { v as i64 }
    }

    fn plain(&mut self, data: &[u8], n: usize, out: &mut Raw) -> Option<()> {
        let fixed = |size: usize| data.get(..n.checked_mul(size)?);
        match (self.leaf.stored, &mut *out) {
            (Stored::Bits, Raw::Whole(v)) => {
                let bits = data.get(..n.div_ceil(8))?;
                v.extend((0..n).map(|i| (bits[i / 8] >> (i % 8) & 1) as i64));
            }
            (Stored::Int32, Raw::Whole(v)) => {
                v.extend(fixed(4)?.as_chunks().0.iter().map(|b| self.whole(i32::from_le_bytes(*b))));
            }
            (Stored::Int64, Raw::Whole(v)) => {
                v.extend(fixed(8)?.as_chunks().0.iter().map(|b| i64::from_le_bytes(*b)));
            }
            (Stored::Int96, Raw::Whole(v)) => {
                for b in fixed(12)?.as_chunks::<12>().0 {
                    let mut c = Cut(b);
                    let (ns, day) = (c.u64()? as i64, c.u32()? as i64);
                    v.push(
                        (day - 2_440_588)
                            .checked_mul(crate::time::DAY)
                            .and_then(|d| d.checked_add(ns))
                            .unwrap_or(i64::MIN),
                    );
                }
            }
            (Stored::Float, Raw::Real(v)) => {
                v.extend(fixed(4)?.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b) as f64));
            }
            (Stored::Double, Raw::Real(v)) => {
                v.extend(fixed(8)?.as_chunks().0.iter().map(|b| f64::from_le_bytes(*b)));
            }
            (Stored::Fixed(size), _) => {
                let places: Vec<_> = (0..n).map(|i| (i * size, size)).collect();
                self.texts(fixed(size)?.to_vec(), &places, out)?;
            }
            (Stored::Bytes, _) => {
                let (mut c, mut places) = (Cut(data), Vec::with_capacity(n.min(data.len())));
                for _ in 0..n {
                    let size = c.size()?;
                    places.push((data.len() - c.0.len(), size));
                    c.take(size)?;
                }
                self.texts(data.to_vec(), &places, out)?;
            }
            _ => return None,
        }
        Some(())
    }

    /// The bytes of each number one after the other, sorted by their place in it.
    fn split(&mut self, data: &[u8], n: usize, out: &mut Raw) -> Option<()> {
        let size = match self.leaf.stored {
            Stored::Int32 | Stored::Float => 4,
            Stored::Int64 | Stored::Double => 8,
            Stored::Fixed(n) => n,
            _ => return None,
        };
        let data = data.get(..n.checked_mul(size)?)?;
        let mut plain = vec![0; data.len()];
        for k in 0..size {
            data[k * n..(k + 1) * n].iter().enumerate().for_each(|(i, b)| plain[i * size + k] = *b);
        }
        self.plain(&plain, n, out)
    }

    fn page(&mut self, encoding: i64, data: &[u8], n: usize, words: Option<&Raw>, out: &mut Raw) -> Option<()> {
        match encoding {
            0 => self.plain(data, n, out),
            2 | 8 => {
                if n == 0 {
                    return Some(());
                }
                let (width, data) = data.split_first()?;
                self.indices.clear();
                hybrid(data, *width as u32, n, &mut self.indices)?;
                out.pick(words?, &self.indices)
            }
            3 => {
                let mut c = Cut(data);
                let size = c.size()?;
                let Raw::Whole(v) = out else { return None };
                self.indices.clear();
                hybrid(c.take(size)?, 1, n, &mut self.indices)?;
                v.extend(self.indices.iter().map(|v| *v as i64));
                Some(())
            }
            5 => {
                let Raw::Whole(v) = out else { return None };
                let found = deltas(&mut Cut(data))?;
                let narrow = self.leaf.stored == Stored::Int32;
                v.extend(found.into_iter().take(n).map(|v| if narrow { self.whole(v as i32) } else { v }));
                Some(())
            }
            6 => {
                let mut c = Cut(data);
                let mut places = Vec::new();
                let sizes = deltas(&mut c)?;
                let mut at = 0usize;
                for size in sizes.into_iter().take(n) {
                    let size = usize::try_from(size).ok()?;
                    places.push((at, size));
                    at = at.checked_add(size)?;
                }
                self.texts(c.take(at)?.to_vec(), &places, out)
            }
            7 => {
                let mut c = Cut(data);
                let (same, sizes) = (deltas(&mut c)?, deltas(&mut c)?);
                let (mut all, mut places, mut last) = (Vec::new(), Vec::new(), 0..0);
                for (same, size) in same.into_iter().zip(sizes).take(n) {
                    let same = usize::try_from(same).ok().filter(|n| *n <= last.len())?;
                    let at = all.len();
                    all.extend_from_within(last.start..last.start + same);
                    all.extend_from_slice(c.take(usize::try_from(size).ok()?)?);
                    // Short changes to long texts could fill the memory.
                    if all.len() > 1 << 31 {
                        return None;
                    }
                    last = at..all.len();
                    places.push((at, last.len()));
                }
                self.texts(all, &places, out)
            }
            9 => self.split(data, n, out),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------- pages

fn unpacked(codec: i64, data: &[u8], size: usize) -> Result<Cow<'_, [u8]>, String> {
    let out = match codec {
        0 => return Ok(Cow::Borrowed(data)),
        _ if size == 0 => Some(Vec::new()),
        1 => unpack::snappy(data),
        2 => unpack::gzip_block(data),
        // Some programs wrote plain blocks or frames under this number.
        5 => unpack::lz4_hadoop(data, size)
            .or_else(|| unpack::lz4_block(data, size))
            .or_else(|| unpack::lz4_frame(data, size)),
        6 => zstd::block(data),
        7 => unpack::lz4_block(data, size),
        3 | 4 => {
            let name = if codec == 3 { "LZO" } else { "Brotli" };
            return Err(format!("The file is compressed with {name}. Save it with zstd, Snappy, LZ4 or gzip."));
        }
        _ => None,
    };
    out.map(Cow::Owned).ok_or(DAMAGED.into())
}

/// The pages of a column. Not much more than one of them is in the memory at once.
struct Pages<'a> {
    bytes: &'a Bytes<'a>,
    /// Where the bytes after the buffer are.
    at: u64,
    buffer: Vec<u8>,
    used: usize,
}

impl Pages<'_> {
    /// Makes sure that the next `n` bytes are in the buffer, or all that are left.
    fn load(&mut self, n: usize) -> Result<&[u8], String> {
        let have = self.buffer.len() - self.used;
        if have < n {
            // The head of the next page comes along.
            let more = (n - have).saturating_add(1 << 12).max(1 << 16) as u64;
            let more = more.min(self.bytes.size().saturating_sub(self.at)) as usize;
            self.buffer.drain(..self.used);
            self.used = 0;
            self.buffer.resize(have + more, 0);
            let found = self.bytes.read_to(self.at, &mut self.buffer[have..])?;
            self.buffer.truncate(have + found);
            self.at += found as u64;
        }
        Ok(&self.buffer[self.used..])
    }

    /// The head of the next page, and its content.
    fn next(&mut self) -> Result<(Thrift<'_>, &[u8]), String> {
        let mut n = 1 << 12;
        let (head, size) = loop {
            let data = self.load(n)?;
            let mut c = Cut(data);
            match Thrift::read(&mut c, 12, 0) {
                Some(head) => break (data.len() - c.0.len(), head.size(3).ok_or(DAMAGED)?),
                None if data.len() < n || n >= 1 << 24 => return Err(DAMAGED.into()),
                None => n *= 4,
            }
        };
        let size = head.saturating_add(size);
        self.load(size)?;
        let page = self.buffer[self.used..].get(..size).ok_or(DAMAGED)?;
        self.used += size;
        let (head, content) = page.split_at(head);
        // Again, as it may have moved.
        Ok((Thrift::read(&mut Cut(head), 12, 0).ok_or(DAMAGED)?, content))
    }
}

/// Passes on the part of a column that is in one group of rows.
fn chunk(mut pages: Pages, leaf: &Leaf, codec: i64, rows: usize, each: &mut dyn FnMut(&Cells)) -> Result<(), String> {
    let mut d = Decoder { leaf, buffers: Vec::new(), indices: Vec::new() };
    let (mut words, mut out, mut done) = (None, Raw::new(leaf), 0);
    while done < rows {
        let (head, data) = pages.next()?;
        let size = head.size(2).ok_or(DAMAGED)?;
        if let Some(h) = head.get(7) {
            let mut raw = Raw::new(leaf);
            d.plain(&unpacked(codec, data, size)?, h.size(1).ok_or(DAMAGED)?, &mut raw).ok_or(DAMAGED)?;
            words = Some(raw);
            continue;
        }
        let Some(h) = head.get(5).or(head.get(8)) else { continue };
        let n = h.size(1).filter(|n| *n <= rows - done).ok_or(DAMAGED)?;
        let width = leaf.optional.checked_ilog2().map_or(0, |w| w + 1);
        let mut used = 0;
        let (here, content, encoding) = if head.get(8).is_some() {
            // The second version has the levels in front of what is compressed.
            let mut c = Cut(data);
            let sizes = (h.size(6).unwrap_or(0), h.size(5).unwrap_or(0));
            c.take(sizes.0).ok_or(DAMAGED)?;
            let levels = c.take(sizes.1).ok_or(DAMAGED)?;
            let levels = if width > 0 { filled(levels, width, n, leaf.optional).ok_or(DAMAGED)? } else { None };
            let size = size.checked_sub(sizes.0 + sizes.1).ok_or(DAMAGED)?;
            let codec = if h.number(7) == Some(0) { 0 } else { codec };
            (levels, unpacked(codec, c.0, size)?, h.number(4))
        } else {
            let data = unpacked(codec, data, size)?;
            let mut levels = None;
            if width > 0 {
                let mut c = Cut(&data);
                let found = if h.number(3) == Some(4) {
                    let found = packed_levels(c.0, width, n);
                    found.and_then(|(l, size)| c.take(size).map(|_| only_some(l, leaf.optional)))
                } else {
                    c.size().and_then(|size| filled(c.take(size)?, width, n, leaf.optional))
                };
                levels = found.ok_or(DAMAGED)?;
                used = data.len() - c.0.len();
            }
            (levels, data, h.number(2))
        };
        let encoding = encoding.ok_or(DAMAGED)?;
        if !matches!(encoding, 0 | 2 | 3 | 5..=9) {
            return Err(format!(
                "“{}” is written in a new way (encoding {encoding}) that is not known here.",
                leaf.name
            ));
        }
        let filled = here.as_ref().map_or(n, |v| v.iter().filter(|v| **v).count());
        // Those of a dictionary are needed by all pages.
        let buffers = d.buffers.len();
        d.page(encoding, &content[used..], filled, words.as_ref(), &mut out).ok_or(DAMAGED)?;
        if out.len() != filled {
            return Err(DAMAGED.into());
        }
        if let Some(here) = &here {
            out.spread(here).ok_or(DAMAGED)?;
        }
        if let Cow::Owned(content) = content {
            spare::give(content);
        }
        let values = match out {
            Raw::Whole(v) => Values::Whole(v),
            Raw::Real(v) => Values::Real(v),
            Raw::Text(places) => Values::Text(Texts { buffers: d.buffers.clone(), places }),
        };
        let cells = Cells { values, valid: here };
        each(&cells);
        // The same memory is for the next page.
        out = match cells.values {
            Values::Whole(v) => Raw::Whole(v),
            Values::Real(v) => Raw::Real(v),
            Values::Text(t) => Raw::Text(t.places),
            Values::Packed(_) => Raw::new(leaf),
        };
        out.clear();
        d.buffers.truncate(buffers);
        done += n;
    }
    Ok(())
}

/// A column in one group of rows, as the directory of the file has it.
struct Place {
    codec: i64,
    at: u64,
}

struct File<'a> {
    bytes: &'a Bytes<'a>,
    leaves: Vec<Leaf>,
    rows: Vec<usize>,
    /// For each group and column.
    places: Vec<Vec<Option<Place>>>,
}

impl Groups for File<'_> {
    fn sizes(&self) -> &[usize] {
        &self.rows
    }

    fn cells(&self, group: usize, column: usize, each: &mut dyn FnMut(&Cells)) -> Result<(), String> {
        let p = self.places[group].get(column).and_then(Option::as_ref).ok_or(DAMAGED)?;
        let pages = Pages { bytes: self.bytes, at: p.at, buffer: Vec::new(), used: 0 };
        chunk(pages, &self.leaves[column], p.codec, self.rows[group], each)
    }
}

pub fn load(bytes: &Bytes) -> Result<Table, String> {
    let end = bytes.size().checked_sub(8).ok_or(DAMAGED)?;
    let tail = bytes.exact(end, 8)?.ok_or(DAMAGED)?;
    match tail.last_chunk::<4>() {
        Some(b"PAR1") => {}
        Some(b"PARE") => return Err("The Parquet file is encrypted.".into()),
        _ => return Err(DAMAGED.into()),
    }
    let size = Cut(&tail).size().ok_or(DAMAGED)?;
    let footer = bytes.read(end.checked_sub(size as u64).ok_or(DAMAGED)?, size)?;
    let meta = Thrift::read(&mut Cut(&footer), 12, 0).ok_or(DAMAGED)?;
    let schema = meta.list(2);
    let (mut leaves, mut at) = (Vec::new(), 1);
    for _ in 0..schema.first().and_then(|root| root.size(5)).unwrap_or(0) {
        at = self::leaves(schema, at, "", (0, 0), 0, &mut leaves).ok_or(DAMAGED)?;
    }
    let groups = meta.list(4);
    let rows: Vec<usize> = groups.iter().map(|g| g.size(3)).collect::<Option<_>>().ok_or(DAMAGED)?;
    let all = rows.iter().try_fold(0usize, |a, b| a.checked_add(*b)).filter(|n| *n <= u32::MAX as usize);
    all.ok_or(DAMAGED)?;
    let place = |c: &Thrift| {
        let meta = c.get(3)?;
        let positive = |id| meta.number(id).and_then(|n| u64::try_from(n).ok());
        let at = [positive(9), positive(11).filter(|n| *n > 0)].into_iter().flatten().min()?;
        Some(Place { codec: meta.number(4).unwrap_or(0), at })
    };
    let places = groups.iter().map(|g| g.list(1).iter().map(place).collect()).collect();
    let column = |l: &Leaf| {
        // Pandas names the index like this if it has no name.
        let name = if l.name.starts_with("__index_level_") { "index".to_owned() } else { l.name.clone() };
        (name, l.meaning)
    };
    let columns = leaves.iter().map(column).collect();
    typed::table("Parquet", columns, &File { bytes, leaves, rows, places })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_and_packed_numbers() {
        // Four times 5, then 0 to 7 with three bits.
        let data = [4 << 1, 5, 1 << 1 | 1, 0b1000_1000, 0b1100_0110, 0b1111_1010];
        let hybrid = |data: &[u8], width, n| {
            let mut out = Vec::new();
            hybrid(data, width, n, &mut out).map(|_| out)
        };
        assert_eq!(hybrid(&data, 3, 12).unwrap(), [5, 5, 5, 5, 0, 1, 2, 3, 4, 5, 6, 7]);
        assert_eq!(hybrid(&data, 3, 6).unwrap(), [5, 5, 5, 5, 0, 1]);
        assert!(hybrid(&data, 3, 13).is_none() && hybrid(&[0], 3, 1).is_none());
        assert_eq!(packed_levels(&data[3..], 3, 2).unwrap(), (vec![4, 2], 1));
    }

    #[test]
    fn values_move_to_their_rows() {
        let mut r = Raw::Whole(vec![1, 2]);
        r.spread(&[false, true, false, true, false]).unwrap();
        let Raw::Whole(v) = r else { panic!() };
        assert_eq!(v, [0, 1, 0, 2, 0]);
        assert!(Raw::Whole(vec![1]).spread(&[true, true]).is_none());
    }
}
