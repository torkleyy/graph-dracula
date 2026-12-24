//! Arrow files and streams, which are also known as Feather.

use super::{
    typed::{self, Cells, Groups, Meaning, Packed, Texts, Values, Width},
    unpack, zstd,
};
use crate::{csv::Table, cut::Cut, source::Bytes, spare};
use std::{borrow::Cow, collections::HashMap, sync::Arc};

const DAMAGED: &str = "The Arrow file is damaged or incomplete.";

// ---------------------------------------------------------------- FlatBuffers

/// A table of the metadata. Its fields go by their numbers.
#[derive(Clone, Copy)]
struct Flat<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Flat<'a> {
    fn root(data: &'a [u8]) -> Option<Self> {
        Some(Self { data, at: Cut(data).size()? })
    }

    fn cut(&self, at: usize) -> Option<Cut<'a>> {
        Cut::at(self.data, at)
    }

    /// Where a field is, unless it has its default value.
    fn field(&self, id: usize) -> Option<usize> {
        let back = self.cut(self.at)?.u32()? as i32;
        let fields = (self.at as i64 - back as i64).try_into().ok()?;
        let size = self.cut(fields)?.u16()? as usize;
        let entry = 4 + id * 2;
        let offset = if entry < size { self.cut(fields + entry)?.u16()? as usize } else { 0 };
        (offset > 0).then_some(self.at + offset)
    }

    fn u8(&self, id: usize) -> Option<u8> {
        self.cut(self.field(id)?)?.u8()
    }

    fn i16(&self, id: usize) -> i16 {
        self.field(id).and_then(|at| self.cut(at)?.u16()).unwrap_or(0) as i16
    }

    fn i32(&self, id: usize) -> Option<i32> {
        self.cut(self.field(id)?)?.u32().map(|v| v as i32)
    }

    fn i64(&self, id: usize) -> i64 {
        self.field(id).and_then(|at| self.cut(at)?.u64()).unwrap_or(0) as i64
    }

    /// Follows an offset.
    fn target(&self, at: usize) -> Option<usize> {
        at.checked_add(self.cut(at)?.size()?)
    }

    fn table(&self, id: usize) -> Option<Self> {
        Some(Self { data: self.data, at: self.target(self.field(id)?)? })
    }

    /// The items of a list with `size` bytes each, and how many there are.
    fn list(&self, id: usize, size: usize) -> Option<(Cut<'a>, usize)> {
        let mut c = self.cut(self.target(self.field(id)?)?)?;
        let n = c.size()?;
        Some((Cut(c.take(n.checked_mul(size)?)?), n))
    }

    fn text(&self, id: usize) -> Option<String> {
        self.list(id, 1).map(|(c, _)| String::from_utf8_lossy(c.0).into_owned())
    }

    fn tables(&self, id: usize) -> Vec<Self> {
        let Some((_, n)) = self.list(id, 4) else { return Vec::new() };
        let first = self.field(id).and_then(|at| self.target(at)).map_or(0, |at| at + 4);
        (0..n).filter_map(|i| Some(Self { data: self.data, at: self.target(first + i * 4)? })).collect()
    }
}

// ---------------------------------------------------------------- schema

#[derive(Clone, PartialEq, Debug)]
enum Stored {
    Nothing,
    Bits,
    /// Bytes, and whether there is a sign.
    Int(usize, bool),
    /// Bytes
    Float(usize),
    /// A decimal number with this many bytes.
    Decimal(usize),
    /// Text or bytes with offsets of this many bytes.
    Bytes(usize),
    /// Text with short pieces in place.
    Views,
    Fixed(usize),
    Struct,
    /// Lists, with their offsets in this many bytes.
    List(usize),
    ListView(usize),
    FixedList,
    Union(bool),
    Runs,
}

struct Field {
    name: String,
    stored: Stored,
    meaning: Meaning,
    /// The number of its dictionary, and how it is referred to.
    words: Option<(i64, Stored)>,
    children: Vec<Field>,
}

fn int(t: Option<Flat>) -> Option<Stored> {
    let t = t?;
    let bytes = t.i32(0).filter(|n| matches!(n, 8 | 16 | 32 | 64))? as usize / 8;
    Some(Stored::Int(bytes, t.u8(1) == Some(1)))
}

/// `+02:00` in minutes. The rules of a place like Europe/Berlin are not known here, so its times stay in UTC.
fn offset(zone: &str) -> i32 {
    let sign = if zone.starts_with('-') { -1 } else { 1 };
    let digits = zone.strip_prefix(['+', '-']).and_then(|z| z.split_once(':'));
    digits.and_then(|(h, m)| Some(sign * (h.parse::<i32>().ok()? * 60 + m.parse::<i32>().ok()?))).unwrap_or(0)
}

impl Field {
    fn read(f: Flat, depth: usize) -> Option<Self> {
        const UNITS: [i64; 4] = [1, 1000, 1_000_000, 1_000_000_000];
        if depth > 32 {
            return None;
        }
        let t = f.table(3);
        let get = |id: usize| t.map_or(0, |t| t.i16(id));
        let unit = |id: usize, default: usize| {
            let set = t.and_then(|t| t.field(id)).is_some();
            UNITS.get(if set { get(id) as usize } else { default }).copied()
        };
        let (stored, meaning) = match f.u8(2)? {
            1 => (Stored::Nothing, Meaning::Number),
            2 => match int(t)? {
                s @ Stored::Int(_, true) => (s, Meaning::Number),
                s => (s, Meaning::Unsigned),
            },
            3 => match get(0) {
                0 => (Stored::Float(2), Meaning::Single),
                1 => (Stored::Float(4), Meaning::Single),
                _ => (Stored::Float(8), Meaning::Number),
            },
            4 => (Stored::Bytes(4), Meaning::Other),
            5 => (Stored::Bytes(4), Meaning::Text),
            6 => (Stored::Bits, Meaning::Flag),
            7 => {
                let bytes = t?.i32(2).unwrap_or(128) as usize / 8;
                (Stored::Decimal(bytes), Meaning::Decimal(t?.i32(1).unwrap_or(0).clamp(0, 76) as u8))
            }
            8 if t.and_then(|t| t.field(0)).is_some() && get(0) == 0 => (Stored::Int(4, true), Meaning::Day),
            8 => (Stored::Int(8, true), Meaning::Moment(1000, None)),
            9 => (Stored::Int(t?.i32(1).unwrap_or(32) as usize / 8, true), Meaning::Clock(unit(0, 1)?)),
            10 => {
                let zone = t.and_then(|t| t.text(1)).filter(|z| !z.is_empty());
                (Stored::Int(8, true), Meaning::Moment(unit(0, 0)?, zone.map(|z| offset(&z))))
            }
            11 => (Stored::Fixed([4, 8, 16][(get(0) as usize).min(2)]), Meaning::Other),
            12 | 17 => (Stored::List(4), Meaning::Other),
            13 => (Stored::Struct, Meaning::Number),
            14 => (Stored::Union(get(0) == 1), Meaning::Other),
            15 => (Stored::Fixed(t?.i32(0)?.try_into().ok()?), Meaning::Other),
            16 => (Stored::FixedList, Meaning::Other),
            18 => (Stored::Int(8, true), Meaning::Duration(unit(0, 1)?)),
            19 => (Stored::Bytes(8), Meaning::Other),
            20 => (Stored::Bytes(8), Meaning::Text),
            21 => (Stored::List(8), Meaning::Other),
            22 => (Stored::Runs, Meaning::Other),
            23 => (Stored::Views, Meaning::Other),
            24 => (Stored::Views, Meaning::Text),
            25 => (Stored::ListView(4), Meaning::Other),
            26 => (Stored::ListView(8), Meaning::Other),
            _ => return None,
        };
        let words = match f.table(4) {
            Some(d) => Some((d.i64(0), if d.field(1).is_some() { int(d.table(1))? } else { Stored::Int(4, true) })),
            None => None,
        };
        let children = f.tables(5).into_iter().map(|c| Self::read(c, depth + 1)).collect::<Option<_>>()?;
        Some(Self { name: f.text(0).unwrap_or_default(), stored, meaning, words, children })
    }

    fn is_struct(&self) -> bool {
        self.stored == Stored::Struct && self.words.is_none()
    }

    /// How many columns this field stands for.
    fn width(&self) -> usize {
        if self.is_struct() { self.children.iter().map(Self::width).sum() } else { 1 }
    }

    /// Those columns: more than one if it has others inside.
    fn columns(&self, path: &str, out: &mut Vec<(String, Meaning)>) {
        let name = if path.is_empty() { self.name.clone() } else { format!("{path}.{}", self.name) };
        if self.is_struct() {
            self.children.iter().for_each(|c| c.columns(&name, out));
        } else {
            out.push((name, self.meaning));
        }
    }
}

// ---------------------------------------------------------------- batches

/// The values of a column in one batch.
#[derive(Clone)]
struct Part {
    values: Raw,
    valid: Option<Vec<bool>>,
    rows: usize,
}

#[derive(Clone)]
enum Raw {
    Whole(Vec<i64>),
    Real(Vec<f64>),
    Packed(Packed),
    /// All texts, and where each one is.
    Text(Arc<Vec<u8>>, Vec<(usize, usize)>),
}

/// The columns of a batch, of which only one is read.
struct Batch<'a> {
    nodes: Cut<'a>,
    buffers: Cut<'a>,
    file: &'a Bytes<'a>,
    /// Where the values start in the file, and their size.
    body: (u64, u64),
    /// The number of a compression.
    codec: Option<u8>,
    /// How many buffers each column of short texts has.
    views: Vec<usize>,
    /// Why the file could not be read.
    trouble: Option<String>,
}

fn bits(data: &[u8], n: usize) -> Option<Vec<bool>> {
    let data = data.get(..n.div_ceil(8))?;
    Some((0..n).map(|i| data[i / 8] >> (i % 8) & 1 == 1).collect())
}

fn whole(data: &[u8], size: usize, signed: bool, n: usize) -> Option<Vec<i64>> {
    let data = data.get(..n.checked_mul(size)?)?;
    Some(match (size, signed) {
        (1, true) => data.iter().map(|b| *b as i8 as i64).collect(),
        (1, false) => data.iter().map(|b| *b as i64).collect(),
        (2, true) => data.as_chunks().0.iter().map(|b| i16::from_le_bytes(*b) as i64).collect(),
        (2, false) => data.as_chunks().0.iter().map(|b| u16::from_le_bytes(*b) as i64).collect(),
        (4, true) => data.as_chunks().0.iter().map(|b| i32::from_le_bytes(*b) as i64).collect(),
        (4, false) => data.as_chunks().0.iter().map(|b| u32::from_le_bytes(*b) as i64).collect(),
        (8, _) => data.as_chunks().0.iter().map(|b| i64::from_le_bytes(*b)).collect(),
        _ => return None,
    })
}

impl<'a> Batch<'a> {
    fn new(b: Flat<'a>, file: &'a Bytes<'a>, body: (u64, u64)) -> Self {
        let views = b.list(4, 8).map(|(c, _)| c.0.as_chunks().0.iter().map(|n| u64::from_le_bytes(*n) as usize));
        let mut views: Vec<usize> = views.map(Iterator::collect).unwrap_or_default();
        views.reverse();
        let codec = b.table(3).map(|c| c.u8(0).unwrap_or(0));
        let empty = (Cut(&[]), 0);
        let (nodes, buffers) = (b.list(1, 16).unwrap_or(empty).0, b.list(2, 16).unwrap_or(empty).0);
        Self { nodes, buffers, file, body, codec, views, trouble: None }
    }

    fn skip(&mut self, buffers: usize) -> Option<()> {
        self.buffers.take(buffers.checked_mul(16)?).map(|_| ())
    }

    fn buffer(&mut self) -> Option<Cow<'a, [u8]>> {
        let (at, n) = (self.buffers.u64()?, self.buffers.u64()?);
        at.checked_add(n).filter(|end| *end <= self.body.1)?;
        let data = match self.file.exact(self.body.0 + at, n.try_into().ok()?) {
            Ok(data) => data?,
            Err(e) => {
                self.trouble = Some(e);
                return None;
            }
        };
        let Some(codec) = self.codec.filter(|_| n > 0) else { return Some(data) };
        let mut c = Cut(&data);
        let size = c.u64()?;
        if size == u64::MAX {
            return Some(Cow::Owned(c.0.to_vec()));
        }
        let out = match codec {
            0 => unpack::lz4_frame(c.0, size as usize)?,
            1 => zstd::block(c.0)?,
            _ => return None,
        };
        if let Cow::Owned(data) = data {
            spare::give(data);
        }
        Some(Cow::Owned(out))
    }

    /// The first `size` bytes of the next buffer.
    fn packed(&mut self, width: Width, size: usize) -> Option<Raw> {
        let mut bytes = self.buffer()?.into_owned();
        (bytes.len() >= size).then(|| bytes.truncate(size))?;
        Some(Raw::Packed(Packed { width, bytes }))
    }

    /// Goes to the next field.
    fn pass(&mut self, f: &Field) -> Option<()> {
        self.nodes.take(16)?;
        let stored = f.words.as_ref().map_or(&f.stored, |w| &w.1);
        let own = match stored {
            Stored::Nothing | Stored::Runs => 0,
            Stored::Struct | Stored::FixedList => 1,
            Stored::Bits | Stored::Int(..) | Stored::Float(_) | Stored::Decimal(_) | Stored::Fixed(_) => 2,
            Stored::List(_) => 2,
            Stored::Bytes(_) | Stored::ListView(_) => 3,
            Stored::Union(dense) => 1 + *dense as usize,
            Stored::Views => 2 + self.views.pop().unwrap_or(0),
        };
        self.skip(own)?;
        let inside = if f.words.is_none() { &f.children[..] } else { &[] };
        inside.iter().try_for_each(|c| self.pass(c))
    }

    /// Reads the column with this number from some fields.
    fn column(&mut self, fields: &[Field], mut number: usize, parent: Option<&[bool]>) -> Option<Part> {
        for f in fields {
            let width = f.width();
            if number < width {
                return self.field(f, number, parent);
            }
            self.pass(f)?;
            number -= width;
        }
        None
    }

    /// The same for the columns of one field.
    fn field(&mut self, f: &Field, number: usize, parent: Option<&[bool]>) -> Option<Part> {
        let (rows, _) = (self.nodes.u64()? as usize, self.nodes.u64()?);
        if rows > u32::MAX as usize {
            return None;
        }
        let stored = f.words.as_ref().map_or(&f.stored, |w| &w.1);
        let has_valid = !matches!(stored, Stored::Nothing | Stored::Union(_) | Stored::Runs);
        let valid = if has_valid { self.buffer()? } else { Cow::Borrowed(&[][..]) };
        let mut valid = if valid.is_empty() { None } else { Some(bits(&valid, rows)?) };
        if let Some(p) = parent {
            // Without the parent, there is no value.
            let p = p.get(..rows)?;
            valid = Some(valid.map_or(p.to_vec(), |v| v.iter().zip(p).map(|(a, b)| *a && *b).collect()));
        }
        let values = match *stored {
            Stored::Nothing => {
                valid = Some(vec![false; rows]);
                Raw::Whole(vec![0; rows])
            }
            Stored::Bits => Raw::Whole(bits(&self.buffer()?, rows)?.into_iter().map(i64::from).collect()),
            Stored::Int(size, signed) => {
                let width = match (size, signed) {
                    (1, true) => Width::I8,
                    (1, false) => Width::U8,
                    (2, true) => Width::I16,
                    (2, false) => Width::U16,
                    (4, true) => Width::I32,
                    (4, false) => Width::U32,
                    (8, _) => Width::I64,
                    _ => return None,
                };
                self.packed(width, rows.checked_mul(size)?)?
            }
            Stored::Float(2) => {
                let data = self.buffer()?;
                let data = data.get(..rows.checked_mul(2)?)?;
                Raw::Real(data.as_chunks().0.iter().map(|b| typed::half(u16::from_le_bytes(*b))).collect())
            }
            Stored::Float(size) => {
                self.packed(if size == 4 { Width::F32 } else { Width::F64 }, rows.checked_mul(size)?)?
            }
            Stored::Decimal(size) => {
                let data = self.buffer()?;
                let data = data.get(..rows.checked_mul(size)?)?;
                Raw::Real(data.chunks_exact(size.max(1)).map(|b| typed::big(b.iter().rev().copied())).collect())
            }
            Stored::Bytes(size) => {
                let (ends, data) = (self.buffer()?, self.buffer()?);
                // Without rows, there may be no offsets at all.
                let ends = if rows == 0 { Vec::new() } else { whole(&ends, size, true, rows + 1)? };
                // One below zero becomes one that is far too large.
                let good = ends.windows(2).fold(true, |good, w| good & (w[0] as u64 <= w[1] as u64));
                if !good || ends.last().is_some_and(|end| *end as u64 > data.len() as u64) {
                    return None;
                }
                let places = ends.windows(2).map(|w| (w[0] as usize, (w[1] - w[0]) as usize)).collect();
                Raw::Text(Arc::new(data.into_owned()), places)
            }
            Stored::Views => {
                let views = self.buffer()?;
                let count = self.views.pop().unwrap_or(0);
                let (mut data, mut starts) = (Vec::new(), Vec::new());
                for _ in 0..count {
                    let b = self.buffer()?;
                    starts.push((data.len(), b.len()));
                    data.extend_from_slice(&b);
                }
                let mut places = Vec::with_capacity(rows.min(views.len()));
                for (i, v) in views.get(..rows.checked_mul(16)?)?.as_chunks::<16>().0.iter().enumerate() {
                    let mut c = Cut(v);
                    let n = c.size()?;
                    if valid.as_ref().is_some_and(|v| !v[i]) {
                        places.push((0, 0));
                    } else if n <= 12 {
                        places.push((data.len(), n));
                        data.extend_from_slice(c.take(n)?);
                    } else {
                        c.take(4)?;
                        let (start, size) = *starts.get(c.size()?)?;
                        let at = c.size()?;
                        if at.checked_add(n)? > size {
                            return None;
                        }
                        places.push((start + at, n));
                    }
                }
                Raw::Text(Arc::new(data), places)
            }
            Stored::Struct => return self.column(&f.children, number, valid.as_deref()),
            // These cannot be plotted.
            Stored::Fixed(_)
            | Stored::List(_)
            | Stored::ListView(_)
            | Stored::Union(_)
            | Stored::FixedList
            | Stored::Runs => return None,
        };
        Some(Part { values, valid, rows })
    }
}

impl Raw {
    /// The same, but not packed.
    fn plain(self) -> Self {
        let Self::Packed(p) = self else { return self };
        match p.whole() {
            Some(v) => Self::Whole(v),
            None => Self::Real(p.real()),
        }
    }
}

/// Replaces the references of a column with the texts or numbers of its dictionary.
fn look_up(part: Part, words: &Part) -> Option<Part> {
    let Part { values, mut valid, rows } = part;
    let Raw::Whole(keys) = values.plain() else { return None };
    let filled = |i: usize| valid.as_ref().is_none_or(|v| v[i]);
    let known = |k: i64| words.valid.as_ref().is_none_or(|v| usize::try_from(k).is_ok_and(|k| v.get(k) == Some(&true)));
    if words.valid.is_some() {
        valid = Some((0..rows).map(|i| filled(i) && known(keys[i])).collect());
    }
    let filled = |i: usize| valid.as_ref().is_none_or(|v| v[i]);
    fn pick<T: Copy + Default>(from: &[T], keys: &[i64], filled: impl Fn(usize) -> bool) -> Option<Vec<T>> {
        let one = |(i, k): (usize, &i64)| {
            if filled(i) { from.get(usize::try_from(*k).ok()?).copied() } else { Some(T::default()) }
        };
        keys.iter().enumerate().map(one).collect()
    }
    let values = match &words.values {
        Raw::Whole(v) => Raw::Whole(pick(v, &keys, filled)?),
        Raw::Real(v) => Raw::Real(pick(v, &keys, filled)?),
        Raw::Packed(_) => return None,
        Raw::Text(data, places) => Raw::Text(data.clone(), pick(places, &keys, filled)?),
    };
    Some(Part { values, valid, rows })
}

/// Adds more words to a dictionary.
fn extend(old: &mut Part, new: Part) -> Option<()> {
    if old.valid.is_some() || new.valid.is_some() {
        let all = |p: &Part| p.valid.clone().unwrap_or_else(|| vec![true; p.rows]);
        old.valid = Some([all(old), all(&new)].concat());
    }
    old.rows += new.rows;
    match (&mut old.values, new.values) {
        (Raw::Whole(a), Raw::Whole(b)) => a.extend(b),
        (Raw::Real(a), Raw::Real(b)) => a.extend(b),
        (Raw::Text(a, places), Raw::Text(b, more)) => {
            places.extend(more.into_iter().map(|(at, n)| (at + a.len(), n)));
            Arc::make_mut(a).extend_from_slice(&b);
        }
        _ => return None,
    }
    Some(())
}

/// Fields with dictionaries, also those inside of others.
fn with_words<'f>(fields: &'f [Field], out: &mut HashMap<i64, &'f Field>) {
    for f in fields {
        out.extend(f.words.as_ref().map(|w| (w.0, f)));
        with_words(&f.children, out);
    }
}

/// A part of the file, without its values.
struct Message {
    kind: u8,
    meta: Vec<u8>,
    /// Where the values start, and their size.
    body: (u64, u64),
}

impl Message {
    fn head(&self) -> Option<Flat<'_>> {
        Flat::root(&self.meta)?.table(2)
    }
}

/// The message at `at`, which moves to the end of it.
fn message(file: &Bytes, at: &mut u64) -> Result<Option<Message>, String> {
    let head = file.read(*at, 8)?;
    let mut c = Cut(&head);
    let Some(mut size) = c.u32() else { return Ok(None) };
    *at += 4;
    // Older files do not have this mark.
    if size == u32::MAX {
        let Some(next) = c.u32() else { return Ok(None) };
        size = next;
        *at += 4;
    }
    if size == 0 {
        return Ok(None);
    }
    let Some(meta) = file.exact(*at, size as usize)?.map(Cow::into_owned) else { return Ok(None) };
    let start = *at + size as u64;
    let read = || {
        let root = Flat::root(&meta)?;
        root.table(2)?;
        Some((root.u8(1)?, u64::try_from(root.i64(3)).ok()?))
    };
    let Some((kind, n)) = read().filter(|(_, n)| start.checked_add(*n).is_some_and(|end| end <= file.size())) else {
        return Ok(None);
    };
    *at = start + n;
    Ok(Some(Message { kind, meta, body: (start, n) }))
}

/// The schema and what follows.
struct Content {
    fields: Vec<Field>,
    big_endian: bool,
    messages: Vec<Message>,
}

impl Content {
    fn new(schema: Flat, messages: Vec<Message>) -> Option<Self> {
        let fields = schema.tables(1).into_iter().map(|f| Field::read(f, 0)).collect::<Option<_>>()?;
        Some(Self { fields, big_endian: schema.i16(0) != 0, messages })
    }
}

/// By the directory at the end of a file.
fn directory(file: &Bytes) -> Result<Option<Content>, String> {
    let end = file.size().saturating_sub(10);
    let tail = file.read(end, 10)?;
    let Some(size) = tail.strip_suffix(b"ARROW1").and_then(|t| Cut(t).size()) else { return Ok(None) };
    let Some(at) = end.checked_sub(size as u64) else { return Ok(None) };
    let footer = file.read(at, size)?;
    let Some(footer) = Flat::root(&footer) else { return Ok(None) };
    let mut out = Vec::new();
    // Dictionaries come before the rows that need them.
    for id in [2, 3] {
        let Some((mut c, n)) = footer.list(id, 24) else { continue };
        for _ in 0..n {
            let Some(mut at) = c.u64() else { return Ok(None) };
            c.take(16);
            let Some(m) = message(file, &mut at)? else { return Ok(None) };
            out.push(m);
        }
    }
    Ok(footer.table(1).and_then(|schema| Content::new(schema, out)))
}

/// The same from the start to the end, which also works while a program is still writing.
fn stream(file: &Bytes, notes: &mut Vec<String>) -> Result<Option<Content>, String> {
    let mut at = if file.read(0, 6)?.starts_with(b"ARROW1") { 8 } else { 0 };
    let Some(schema) = message(file, &mut at)?.filter(|m| m.kind == 1) else { return Ok(None) };
    let mut out = Vec::new();
    loop {
        let rest = file.read(at, 8)?;
        let Some(m) = message(file, &mut at)? else {
            // The mark of the end is missing then.
            let ended =
                rest.is_empty() || rest.starts_with(&[0; 4]) || rest.starts_with(&[255, 255, 255, 255, 0, 0, 0, 0]);
            if !ended {
                notes.push("The file is incomplete, so the end is missing".to_owned());
            }
            return Ok(schema.head().and_then(|schema| Content::new(schema, out)));
        };
        out.push(m);
    }
}

/// Dictionaries by their numbers.
/// Which dictionary each number stands for.
type Words = HashMap<i64, usize>;

/// Keeps a dictionary for the rows that come next.
fn dictionary(
    file: &Bytes,
    m: &Message,
    owners: &HashMap<i64, &Field>,
    known: &mut Arc<Words>,
    all: &mut Vec<Part>,
) -> Option<()> {
    let head = m.head()?;
    let (id, content) = (head.i64(0), head.table(1)?);
    let owner = owners.get(&id)?;
    if owner.stored == Stored::Struct || owner.meaning == Meaning::Other {
        return Some(());
    }
    // Its values are like the field, but no references.
    let (name, children) = (String::new(), Vec::new());
    let f = Field { name, stored: owner.stored.clone(), meaning: owner.meaning, words: None, children };
    let mut new = Batch::new(content, file, m.body).field(&f, 0, None)?;
    new.values = new.values.plain();
    match known.get(&id) {
        // The rows before do not need the new words, but those that they need stay in their places.
        Some(old) if head.u8(2) == Some(1) => extend(&mut all[*old], new)?,
        _ => {
            Arc::make_mut(known).insert(id, all.len());
            all.push(new);
        }
    }
    Some(())
}

/// The rows of a file, in batches.
struct File<'a> {
    bytes: &'a Bytes<'a>,
    fields: Vec<Field>,
    batches: Vec<Message>,
    rows: Vec<usize>,
    /// The dictionaries for each batch, which may change in between.
    words: Vec<Arc<Words>>,
    dictionaries: Vec<Part>,
}

impl File<'_> {
    /// The dictionary of a column.
    fn words(&self, batch: usize, mut column: usize) -> Option<Option<&Part>> {
        let mut fields = self.fields.iter().collect::<Vec<_>>();
        while !fields.is_empty() {
            let mut inside = None;
            for f in fields {
                let width = f.width();
                if column < width {
                    inside = Some(f);
                    break;
                }
                column -= width;
            }
            let f = inside?;
            if !f.is_struct() {
                return Some(match &f.words {
                    Some((id, _)) => Some(&self.dictionaries[*self.words[batch].get(id)?]),
                    None => None,
                });
            }
            fields = f.children.iter().collect();
        }
        None
    }
}

impl Groups for File<'_> {
    fn sizes(&self) -> &[usize] {
        &self.rows
    }

    fn cells(&self, group: usize, column: usize, each: &mut dyn FnMut(&Cells)) -> Result<(), String> {
        let m = &self.batches[group];
        let mut batch = Batch::new(m.head().ok_or(DAMAGED)?, self.bytes, m.body);
        let Some(mut part) = batch.column(&self.fields, column, None) else {
            return Err(batch.trouble.unwrap_or(DAMAGED.into()));
        };
        if let Some(words) = self.words(group, column).ok_or(DAMAGED)? {
            part = look_up(part, words).ok_or(DAMAGED)?;
        }
        let values = match part.values {
            Raw::Whole(v) => Values::Whole(v),
            Raw::Real(v) => Values::Real(v),
            Raw::Packed(v) => Values::Packed(v),
            Raw::Text(data, places) => {
                let places = places.into_iter().map(|(at, n)| (0, n as u32, at as u64)).collect();
                Values::Text(Texts { buffers: vec![data], places })
            }
        };
        let cells = Cells { values, valid: part.valid };
        each(&cells);
        if let Values::Packed(p) = cells.values {
            spare::give(p.bytes);
        }
        Ok(())
    }
}

pub fn load(bytes: &Bytes) -> Result<Table, String> {
    let mut notes = Vec::new();
    let content = match directory(bytes)? {
        Some(c) => Some(c),
        None => stream(bytes, &mut notes)?,
    };
    let Content { fields, big_endian, messages } = content.ok_or(DAMAGED)?;
    if big_endian {
        return Err("The Arrow file is from a big-endian computer, which is not supported.".into());
    }
    let (mut columns, mut owners) = (Vec::new(), HashMap::new());
    fields.iter().for_each(|f| f.columns("", &mut columns));
    with_words(&fields, &mut owners);

    let (mut batches, mut rows, mut words) = (Vec::new(), Vec::new(), Vec::new());
    let (mut known, mut dictionaries) = (Arc::<Words>::default(), Vec::new());
    for m in messages {
        if m.kind == 2 {
            dictionary(bytes, &m, &owners, &mut known, &mut dictionaries).ok_or(DAMAGED)?;
        } else if m.kind == 3 {
            let n: usize = m.head().and_then(|h| h.i64(0).try_into().ok()).ok_or(DAMAGED)?;
            if n > 0 {
                rows.push(n);
                words.push(known.clone());
                batches.push(m);
            }
        }
    }
    let all = rows.iter().try_fold(0usize, |a, b| a.checked_add(*b)).filter(|n| *n <= u32::MAX as usize);
    all.ok_or(DAMAGED)?;
    drop(owners);
    let mut table = typed::table("Arrow", columns, &File { bytes, fields, batches, rows, words, dictionaries })?;
    table.notes.extend(notes);
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones() {
        assert_eq!(["+02:00", "-05:30", "UTC", "Europe/Berlin"].map(offset), [120, -330, 0, 0]);
    }
}
