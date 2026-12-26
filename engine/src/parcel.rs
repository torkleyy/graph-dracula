//! Tables as pieces of bytes. The web version loads files in a worker, which shares no memory with the page.

use crate::{
    csv::{Column, Data, Format, Overrides, Table},
    cut::Cut,
    join::Share,
    numbers::{CHUNK, Chunk, Numbers, Scale},
    time::{Backwards, Order, Stamp},
    timeline::{Stats, plain_values},
};
use std::{collections::BTreeMap, sync::Arc};

/// About how many bytes a piece has. Taking over one of them should not hold up the page.
const PIECE: usize = 8 << 20;

/// What can be written as bytes and read again.
pub trait Pack: Sized {
    fn put(&self, out: &mut Vec<u8>);
    fn get(from: &mut Cut) -> Option<Self>;

    /// Several at once, which is faster for plain numbers.
    fn put_all(all: &[Self], out: &mut Vec<u8>) {
        all.iter().for_each(|v| v.put(out));
    }

    fn get_all(from: &mut Cut, n: usize) -> Option<Vec<Self>> {
        (0..n).map(|_| Self::get(from)).collect()
    }
}

macro_rules! numbers {
    ($($kind:ty),*) => {$(
        impl Pack for $kind {
            fn put(&self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }

            fn get(from: &mut Cut) -> Option<Self> {
                from.array().map(Self::from_le_bytes)
            }

            fn put_all(all: &[Self], out: &mut Vec<u8>) {
                let start = out.len();
                out.resize(start + size_of_val(all), 0);
                let places = out[start..].as_chunks_mut().0;
                places.iter_mut().zip(all).for_each(|(place, v)| *place = v.to_le_bytes());
            }

            fn get_all(from: &mut Cut, n: usize) -> Option<Vec<Self>> {
                let all = from.take(n.checked_mul(size_of::<Self>())?)?;
                Some(all.as_chunks().0.iter().map(|b| Self::from_le_bytes(*b)).collect())
            }
        }
    )*};
}
numbers!(u8, u16, u32, u64, i32, i64, f32, f64);

impl Pack for usize {
    fn put(&self, out: &mut Vec<u8>) {
        (*self as u64).put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        u64::get(from)?.try_into().ok()
    }
}

impl Pack for bool {
    fn put(&self, out: &mut Vec<u8>) {
        out.push(*self as u8);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(from.u8()? != 0)
    }
}

impl Pack for char {
    fn put(&self, out: &mut Vec<u8>) {
        (*self as u32).put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        char::from_u32(u32::get(from)?)
    }
}

impl Pack for String {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        out.extend_from_slice(self.as_bytes());
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let n = usize::get(from)?;
        String::from_utf8(from.take(n)?.to_vec()).ok()
    }
}

/// The names of formats and encodings.
impl Pack for &'static str {
    fn put(&self, out: &mut Vec<u8>) {
        self.to_string().put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        const KNOWN: [&str; 9] =
            ["", "Arrow", "Excel workbook", "JSON", "OpenDocument sheet", "Parquet", "UTF-8", "UTF-16", "Latin-1"];
        let name = String::get(from)?;
        KNOWN.into_iter().find(|k| *k == name)
    }
}

impl<A: Pack, B: Pack> Pack for (A, B) {
    fn put(&self, out: &mut Vec<u8>) {
        self.0.put(out);
        self.1.put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some((A::get(from)?, B::get(from)?))
    }
}

impl<T: Pack> Pack for Option<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.is_some().put(out);
        self.iter().for_each(|v| v.put(out));
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(if bool::get(from)? { Some(T::get(from)?) } else { None })
    }
}

impl<K: Pack + Ord, V: Pack> Pack for BTreeMap<K, V> {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        for (k, v) in self {
            k.put(out);
            v.put(out);
        }
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(Vec::<(K, V)>::get(from)?.into_iter().collect())
    }
}

impl<T: Pack> Pack for Vec<T> {
    fn put(&self, out: &mut Vec<u8>) {
        self.len().put(out);
        T::put_all(self, out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let n = usize::get(from)?;
        T::get_all(from, n)
    }
}

impl<T: Pack + Copy + Default, const N: usize> Pack for [T; N] {
    fn put(&self, out: &mut Vec<u8>) {
        T::put_all(self, out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let mut all = [T::default(); N];
        for v in &mut all {
            *v = T::get(from)?;
        }
        Some(all)
    }
}

/// Writes the fields of a type one after the other.
#[macro_export]
macro_rules! pack {
    ($kind:ty { $($field:ident),* $(,)? }) => {
        impl $crate::parcel::Pack for $kind {
            fn put(&self, out: &mut Vec<u8>) {
                $($crate::parcel::Pack::put(&self.$field, out);)*
            }

            fn get(from: &mut $crate::cut::Cut) -> Option<Self> {
                $(let $field = $crate::parcel::Pack::get(from)?;)*
                Some(Self { $($field),* })
            }
        }
    };
}
pack!(Share { patchy, rows });
pack!(Overrides { delimiter, decimal, header, scale, lines });
pack!(Format { delimiter, decimal, header, encoding, lines });
pack!(Stats { min, max, filled, integer, increasing, counter, changes, distinct, seen, last });

impl Pack for Backwards {
    fn put(&self, out: &mut Vec<u8>) {
        (*self == Self::Sort).put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        Some(if bool::get(from)? { Self::Sort } else { Self::Continue })
    }
}

impl Pack for Stamp {
    fn put(&self, out: &mut Vec<u8>) {
        let order = |o: &Order| match o {
            Order::Ymd => 0,
            Order::Dmy => 1,
            Order::Mdy => 2,
        };
        out.push(match self {
            Stamp::DateTime(o) => order(o),
            Stamp::Date(o) => 3 + order(o),
            Stamp::Clock => 6,
        });
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let n = from.u8()?;
        let order = [Order::Ymd, Order::Dmy, Order::Mdy][n as usize % 3];
        Some(match n {
            0..3 => Stamp::DateTime(order),
            3..6 => Stamp::Date(order),
            _ => Stamp::Clock,
        })
    }
}

/// A column without the values of its rows, which follow in pieces.
impl Pack for Column {
    fn put(&self, out: &mut Vec<u8>) {
        self.name.put(out);
        self.unit.put(out);
        self.decimals.put(out);
        self.hex.put(out);
        self.bad.put(out);
        self.exact.is_some().put(out);
        match &self.data {
            Data::Empty => out.push(0),
            Data::Prose => out.push(1),
            Data::Number(_) => out.push(2),
            Data::Text { labels, .. } => {
                out.push(3);
                labels.put(out);
            }
            Data::Time { stamp, offset, .. } => {
                out.push(4);
                stamp.put(out);
                offset.put(out);
            }
        }
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let (name, unit) = (Pack::get(from)?, Pack::get(from)?);
        let (decimals, hex, bad) = (Pack::get(from)?, Pack::get(from)?, Pack::get(from)?);
        let exact = bool::get(from)?.then(Arc::default);
        let data = match from.u8()? {
            0 => Data::Empty,
            1 => Data::Prose,
            2 => Data::Number(Arc::default()),
            3 => Data::Text { codes: Arc::default(), labels: Arc::new(Pack::get(from)?) },
            _ => Data::Time { ns: Arc::default(), stamp: Pack::get(from)?, offset: Pack::get(from)? },
        };
        Some(Self { name, unit, data, decimals, bad, hex, exact })
    }
}

impl Pack for Table {
    fn put(&self, out: &mut Vec<u8>) {
        self.format.put(out);
        self.source.put(out);
        self.columns.put(out);
        self.rows.put(out);
        self.notes.put(out);
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let (format, source, columns) = (Pack::get(from)?, Pack::get(from)?, Pack::get(from)?);
        Some(Self { format, source, columns, rows: Pack::get(from)?, notes: Pack::get(from)? })
    }
}

/// The part of a column that a piece has.
#[derive(Clone, Copy, PartialEq)]
enum Field {
    Chunks,
    /// The numbers after the last full chunk.
    Tail,
    Times,
    Exact,
}

const FIELDS: [Field; 4] = [Field::Chunks, Field::Tail, Field::Times, Field::Exact];

impl Pack for Chunk {
    fn put(&self, out: &mut Vec<u8>) {
        let scaled = |out: &mut Vec<u8>, kind: u8, s: &Scale| {
            out.push(kind);
            s.base.put(out);
            s.per.put(out);
        };
        match self {
            Chunk::Same(v) => {
                out.push(0);
                v.put(out);
            }
            Chunk::Byte(s, v) => {
                scaled(out, 1, s);
                out.extend_from_slice(v);
            }
            Chunk::Short(s, v) => {
                scaled(out, 2, s);
                u16::put_all(v, out);
            }
            Chunk::Int(s, v) => {
                scaled(out, 3, s);
                u32::put_all(v, out);
            }
            Chunk::Single(v) => {
                out.push(4);
                f32::put_all(v, out);
            }
            Chunk::Double(v) => {
                out.push(5);
                f64::put_all(v, out);
            }
        }
    }

    fn get(from: &mut Cut) -> Option<Self> {
        let kind = from.u8()?;
        let mut scale = || Some(Scale { base: from.f64()?, per: from.f64()? });
        Some(match kind {
            0 => Chunk::Same(from.f64()?),
            1 => Chunk::Byte(scale()?, from.take(CHUNK)?.into()),
            2 => Chunk::Short(scale()?, u16::get_all(from, CHUNK)?.into()),
            3 => Chunk::Int(scale()?, u32::get_all(from, CHUNK)?.into()),
            4 => Chunk::Single(f32::get_all(from, CHUNK)?.into()),
            _ => Chunk::Double(f64::get_all(from, CHUNK)?.into()),
        })
    }
}

fn numbers_of(c: &Column) -> Option<&Arc<Numbers>> {
    plain_values(&c.data)
}

/// The values of some tables, piece by piece.
pub struct Sender {
    columns: Vec<Column>,
    column: usize,
    field: usize,
    at: usize,
}

impl Sender {
    pub fn new<'t>(tables: impl Iterator<Item = &'t Table>) -> Self {
        Self { columns: tables.flat_map(|t| &t.columns).cloned().collect(), column: 0, field: 0, at: 0 }
    }

    /// The bytes that the values take up in the memory.
    pub fn size(&self) -> u64 {
        let of = |c: &Column| {
            let times = if let Data::Time { ns, .. } = &c.data { ns.len() * 8 } else { 0 };
            let exact = c.exact.as_ref().map_or(0, |e| e.len() * 8);
            (numbers_of(c).map_or(0, |v| v.bytes()) + times + exact) as u64
        };
        self.columns.iter().map(of).sum()
    }
}

impl Iterator for Sender {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        while let Some(c) = self.columns.get(self.column) {
            let mut out = Vec::new();
            (self.column as u32).put(&mut out);
            out.push(self.field as u8);
            let start = out.len();
            match (FIELDS[self.field], &c.data) {
                (Field::Chunks, _) => {
                    let chunks = numbers_of(c).map_or(&[][..], |v| v.chunks().0);
                    if self.at < chunks.len() {
                        // The last chunk may go beyond the size of a piece.
                        out.reserve(numbers_of(c).map_or(0, |v| v.bytes()).min(PIECE + 9 * CHUNK));
                    }
                    while out.len() < PIECE
                        && let Some(chunk) = chunks.get(self.at)
                    {
                        chunk.put(&mut out);
                        self.at += 1;
                    }
                }
                (Field::Tail, _) if self.at == 0 => {
                    let tail = numbers_of(c).map_or(&[][..], |v| v.chunks().1);
                    f64::put_all(tail, &mut out);
                    self.at = tail.len();
                }
                (Field::Times, Data::Time { ns, .. }) => some_of(ns, &mut self.at, &mut out),
                (Field::Exact, _) => c.exact.iter().for_each(|e| some_of(e, &mut self.at, &mut out)),
                _ => {}
            }
            if out.len() > start {
                return Some(out);
            }
            (self.field, self.at) = (self.field + 1, 0);
            if self.field == FIELDS.len() {
                (self.column, self.field) = (self.column + 1, 0);
            }
        }
        None
    }
}

/// Writes the next ones of many numbers.
fn some_of<T: Pack>(all: &[T], at: &mut usize, out: &mut Vec<u8>) {
    let part = &all[*at..all.len().min(*at + PIECE / 8)];
    out.reserve_exact(part.len() * 8);
    T::put_all(part, out);
    *at += part.len();
}

/// The values of a column that have arrived.
#[derive(Default)]
struct Arrived {
    chunks: Vec<Chunk>,
    tail: Vec<f64>,
    times: Vec<i64>,
    exact: Vec<u64>,
}

/// Puts the values back together.
pub struct Receiver(Vec<Arrived>);

impl Receiver {
    /// Takes the memory for long columns at once, since vectors that grow need more than that. None if there is too
    /// little.
    pub fn new<'t>(tables: impl Iterator<Item = &'t Table>) -> Option<Self> {
        let mut all = Vec::new();
        for t in tables {
            for c in &t.columns {
                let mut new = Arrived::default();
                if let Data::Time { .. } = c.data {
                    new.times.try_reserve_exact(t.rows).ok()?;
                }
                if c.exact.is_some() {
                    new.exact.try_reserve_exact(t.rows).ok()?;
                }
                all.push(new);
            }
        }
        Some(Self(all))
    }

    /// Takes over a piece. None if it is not from a `Sender` for the same tables.
    pub fn add(&mut self, piece: &[u8]) -> Option<()> {
        let mut from = Cut(piece);
        let to = self.0.get_mut(from.size()?)?;
        match FIELDS.get(from.u8()? as usize)? {
            Field::Chunks => {
                while !from.0.is_empty() {
                    to.chunks.push(Pack::get(&mut from)?);
                }
            }
            Field::Tail => to.tail.extend(from.0.as_chunks().0.iter().map(|b| f64::from_le_bytes(*b))),
            Field::Times => to.times.extend(from.0.as_chunks().0.iter().map(|b| i64::from_le_bytes(*b))),
            Field::Exact => to.exact.extend(from.0.as_chunks().0.iter().map(|b| u64::from_le_bytes(*b))),
        }
        Some(())
    }

    /// Hands the values to their columns. None if some are missing.
    pub fn finish<'t>(self, tables: impl Iterator<Item = &'t mut Table>) -> Option<()> {
        let mut all = self.0.into_iter();
        for t in tables {
            let rows = t.rows;
            for (c, new) in t.columns.iter_mut().zip(all.by_ref()) {
                match &mut c.data {
                    Data::Number(v) | Data::Text { codes: v, .. } => {
                        *v = Arc::new(Numbers::from_chunks(new.chunks, new.tail));
                        (v.len() == rows).then_some(())?;
                    }
                    Data::Time { ns, .. } => {
                        (new.times.len() == rows).then_some(())?;
                        *ns = Arc::new(new.times);
                    }
                    _ => {}
                }
                if let Some(e) = &mut c.exact {
                    *e = Arc::new(new.exact);
                }
            }
        }
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{csv, timeline::statistics};

    #[test]
    fn tables_arrive_as_they_were() {
        let row = |i: usize| {
            let large = if i % 9000 == 7 { String::new() } else { (u64::MAX - i as u64).to_string() };
            let some = if i.is_multiple_of(5) { String::new() } else { format!("{}", (i * i) as f64 * 1.7e-13) };
            format!(
                "2025-01-01T{:02}:{:02}:{:02}+01:00,{large},{some},{},,7,{i} km/h\n",
                i / 3600,
                i / 60 % 60,
                i % 60,
                ["on", "off"][i / 99 % 2]
            )
        };
        let src = "when,id,x,state,none,same,v\n".to_owned() + &(0..20_000).map(row).collect::<String>();
        let load = |src: &[u8]| csv::load(src, &Default::default()).unwrap();
        let wide: Vec<u8> = "\u{feff}a,b\n1,2\n3,4\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut sent = vec![load(&wide), load(src.as_bytes()), load(b"a [\xb0C],b\n5,x\n6,\n")];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/files");
        for file in std::fs::read_dir(dir).unwrap() {
            let data = std::fs::read(file.unwrap().path()).unwrap();
            sent.extend(crate::formats::tables("x", &data, &[], 9).unwrap().list.into_iter().map(|(_, t)| t));
        }
        sent[1].notes.push("Note".into());
        let mut out = Vec::new();
        sent.put(&mut out);
        let mut got: Vec<Table> = Pack::get(&mut Cut(&out)).unwrap();
        let mut to = Receiver::new(got.iter()).unwrap();
        for piece in Sender::new(sent.iter()) {
            to.add(&piece).unwrap();
        }
        to.finish(got.iter_mut()).unwrap();
        for (a, b) in sent.iter().zip(&got) {
            assert_eq!((a.rows, &a.notes, a.source), (b.rows, &b.notes, b.source));
            let encoding = |t: &Table| t.format.as_ref().map(|f| f.encoding);
            assert_eq!(encoding(a), encoding(b));
            assert_eq!(format!("{:?}", statistics(a)), format!("{:?}", statistics(b)));
            for (a, b) in a.columns.iter().zip(&b.columns) {
                let same = match (&a.data, &b.data) {
                    (Data::Empty, Data::Empty) => true,
                    (Data::Number(a), Data::Number(b)) => a.iter().map(f64::to_bits).eq(b.iter().map(f64::to_bits)),
                    (Data::Text { codes: a, labels: c }, Data::Text { codes: b, labels: d }) => {
                        c == d && a.iter().map(f64::to_bits).eq(b.iter().map(f64::to_bits))
                    }
                    (Data::Time { ns: a, stamp: c, offset: e }, Data::Time { ns: b, stamp: d, offset: f }) => {
                        (a, c, e) == (b, d, f)
                    }
                    _ => false,
                };
                assert!(same, "{}", a.name);
                assert_eq!(
                    (&a.name, &a.unit, a.decimals, a.bad, a.hex, &a.exact),
                    (&b.name, &b.unit, b.decimals, b.bad, b.hex, &b.exact)
                );
            }
        }
        assert!(sent[1].columns[1].exact.is_some() && matches!(sent[1].columns[0].data, Data::Time { .. }));
        // Half of the data is no table.
        assert!(<Vec<Table>>::get(&mut Cut(&out[..out.len() / 2])).is_none());
    }
}
