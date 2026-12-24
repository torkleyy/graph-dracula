//! Columns of files that say what their values are.

use crate::{
    csv::{self, Column, Data, Table},
    numbers::{self, Strip},
    par,
    time::{DAY, Order, SEC, Stamp},
};
use std::{
    borrow::Cow,
    ops::Range,
    sync::{Arc, Mutex},
};

/// What the values of a column stand for.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Meaning {
    Number,
    /// All 64 bits count, so none is a sign.
    Unsigned,
    /// Numbers with 32 bits, which look better without the digits that come from storing them with 64.
    Single,
    Flag,
    /// Whole numbers with this many decimals.
    Decimal(u8),
    /// Moments that count from 1970, so many in a second, and the offset from UTC in minutes if the file has one.
    Moment(i64, Option<i32>),
    /// Days since 1970.
    Day,
    /// The time of day.
    Clock(i64),
    Duration(i64),
    Text,
    /// Lists and binary data, which cannot be plotted.
    Other,
}

/// Texts and what they are in: the number of a buffer, their length in bytes, and where they start.
#[derive(Clone, Default)]
pub struct Texts {
    pub buffers: Vec<Arc<Vec<u8>>>,
    pub places: Vec<(u32, u32, u64)>,
}

impl Texts {
    fn get<'a>(&'a self, i: usize) -> &'a [u8] {
        let (buffer, n, at) = self.places[i];
        let text = |b: &'a Arc<Vec<u8>>| b.get(at as usize..at as usize + n as usize);
        self.buffers.get(buffer as usize).and_then(text).unwrap_or_default()
    }
}

/// Whole numbers with a sign or without, or others, by their size in bits. Those with 64 have none, see `Meaning`.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Width {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    F32,
    F64,
}

/// Numbers as they are in a file, with the lowest byte first.
#[derive(Clone)]
pub struct Packed {
    pub width: Width,
    pub bytes: Vec<u8>,
}

impl Packed {
    fn size(&self) -> usize {
        match self.width {
            Width::I8 | Width::U8 => 1,
            Width::I16 | Width::U16 => 2,
            Width::I32 | Width::U32 | Width::F32 => 4,
            Width::I64 | Width::F64 => 8,
        }
    }

    pub fn len(&self) -> usize {
        self.bytes.len() / self.size()
    }

    /// Writes the values from `from` on to `out`.
    fn read(&self, from: usize, out: &mut [f64], unsigned: bool) {
        fn each<const N: usize>(b: &[u8], out: &mut [f64], get: impl Fn([u8; N]) -> f64) {
            out.iter_mut().zip(b.as_chunks::<N>().0).for_each(|(out, b)| *out = get(*b));
        }
        let b = &self.bytes[from * self.size()..];
        match self.width {
            Width::I8 => each(b, out, |b| i8::from_le_bytes(b) as f64),
            Width::U8 => each(b, out, |b| u8::from_le_bytes(b) as f64),
            Width::I16 => each(b, out, |b| i16::from_le_bytes(b) as f64),
            Width::U16 => each(b, out, |b| u16::from_le_bytes(b) as f64),
            Width::I32 => each(b, out, |b| i32::from_le_bytes(b) as f64),
            Width::U32 => each(b, out, |b| u32::from_le_bytes(b) as f64),
            Width::I64 if unsigned => each(b, out, |b| u64::from_le_bytes(b) as f64),
            Width::I64 => each(b, out, |b| i64::from_le_bytes(b) as f64),
            Width::F32 => each(b, out, |b| f32::from_le_bytes(b) as f64),
            Width::F64 => each(b, out, f64::from_le_bytes),
        }
    }

    pub fn real(&self) -> Vec<f64> {
        let mut out = vec![0.0; self.len()];
        self.read(0, &mut out, false);
        out
    }

    /// None if they are not whole.
    pub fn whole(&self) -> Option<Vec<i64>> {
        let mut out = Vec::with_capacity(self.len());
        self.append_to(&mut out, |v| v).then_some(out)
    }

    /// Whether the values are whole numbers, of which `out` gets what `f` makes of them.
    fn append_to(&self, out: &mut Vec<i64>, f: impl Fn(i64) -> i64) -> bool {
        let b = &self.bytes;
        match self.width {
            Width::I8 => out.extend(b.iter().map(|b| f(*b as i8 as i64))),
            Width::U8 => out.extend(b.iter().map(|b| f(*b as i64))),
            Width::I16 => out.extend(b.as_chunks().0.iter().map(|b| f(i16::from_le_bytes(*b) as i64))),
            Width::U16 => out.extend(b.as_chunks().0.iter().map(|b| f(u16::from_le_bytes(*b) as i64))),
            Width::I32 => out.extend(b.as_chunks().0.iter().map(|b| f(i32::from_le_bytes(*b) as i64))),
            Width::U32 => out.extend(b.as_chunks().0.iter().map(|b| f(u32::from_le_bytes(*b) as i64))),
            Width::I64 => out.extend(b.as_chunks().0.iter().map(|b| f(i64::from_le_bytes(*b)))),
            Width::F32 | Width::F64 => return false,
        }
        true
    }
}

#[derive(Clone)]
pub enum Values {
    Whole(Vec<i64>),
    Real(Vec<f64>),
    Packed(Packed),
    Text(Texts),
}

impl Values {
    fn len(&self) -> usize {
        match self {
            Self::Whole(v) => v.len(),
            Self::Real(v) => v.len(),
            Self::Packed(v) => v.len(),
            Self::Text(v) => v.places.len(),
        }
    }
}

/// One value for each row, and which rows have one; none if all do.
pub struct Cells {
    pub values: Values,
    pub valid: Option<Vec<bool>>,
}

/// A table whose rows come in groups, of which each one can be read by itself.
pub trait Groups: Sync {
    /// The rows of each group.
    fn sizes(&self) -> &[usize];
    /// Passes the values of a column on, some rows at a time.
    fn cells(&self, group: usize, column: usize, each: &mut dyn FnMut(&Cells)) -> Result<(), String>;
}

/// The most decimals that some of the numbers have.
pub fn decimals(v: &[f64], single: bool) -> u8 {
    decimals_of(v.iter().step_by((v.len() / 500).max(1)).copied(), single)
}

fn decimals_of(some: impl Iterator<Item = f64>, single: bool) -> u8 {
    some.map(|v| places(v, single)).max().unwrap_or(0)
}

/// How many decimals a number needs, up to 9.
fn places(v: f64, single: bool) -> u8 {
    if !v.is_finite() {
        return 0;
    }
    let mut per = 1.0;
    for n in 0..9 {
        let whole = (v * per).round_ties_even();
        if n > 0 && whole.abs() > csv::EXACT {
            // Not all bits of it are left, so only its text can tell.
            let s = if single { (v as f32).to_string() } else { v.to_string() };
            return s.find('.').map_or(0, |i| s.len() - i - 1).min(9) as u8;
        }
        let near = whole / per;
        if near == v || single && near as f32 == v as f32 {
            return n;
        }
        per *= 10.0;
    }
    9
}

/// The values of a column in some groups that follow each other.
enum Piece {
    Times(Vec<i64>),
    Numbers {
        values: Strip,
        /// All bits, if some numbers are too large for f64 to hold them.
        exact: Option<Vec<u64>>,
        decimals: u8,
        is_empty: bool,
    },
}

impl Piece {
    /// `row` is the first one of the groups.
    fn new(meaning: Meaning, row: usize, rows: usize) -> Self {
        match meaning {
            Meaning::Moment(..) | Meaning::Day | Meaning::Clock(_) => Self::Times(Vec::with_capacity(rows)),
            _ => Self::Numbers { values: Strip::new(row), exact: None, decimals: 0, is_empty: true },
        }
    }

    /// Adds the next rows.
    fn add(&mut self, meaning: Meaning, cells: &Cells) {
        let Cells { values, valid } = cells;
        let (all, exact, decimals, is_empty) = match self {
            Self::Times(all) => {
                let per = match meaning {
                    Meaning::Moment(per_second, _) | Meaning::Clock(per_second) => SEC / per_second,
                    _ => DAY,
                };
                let ns = |v: i64| v.checked_mul(per).unwrap_or(i64::MIN);
                let before = all.len();
                match values {
                    Values::Whole(v) => all.extend(v.iter().map(|v| ns(*v))),
                    Values::Packed(p) if per == 1 => _ = p.append_to(all, |v| v),
                    Values::Packed(p) => _ = p.append_to(all, ns),
                    _ => {}
                }
                if let Some(valid) = valid {
                    all[before..].iter_mut().zip(valid).filter(|(_, v)| !**v).for_each(|(v, _)| *v = i64::MIN);
                }
                return;
            }
            Self::Numbers { values, exact, decimals, is_empty } => (values, exact, decimals, is_empty),
        };
        let scale = match meaning {
            Meaning::Decimal(places) => 10f64.powi(places as i32),
            Meaning::Duration(per_second) => per_second as f64,
            _ => 1.0,
        };
        let unsigned = meaning == Meaning::Unsigned;
        let float = |v: i64| if unsigned { v as u64 as f64 } else { v as f64 };
        let empty = |i: usize| valid.as_ref().is_some_and(|v| !v[i]);

        // Others are small enough, or have no bits that anybody looks at.
        let whole = match values {
            Values::Whole(v) => Some(Cow::Borrowed(v)),
            Values::Packed(p) if p.width == Width::I64 || exact.is_some() => p.whole().map(Cow::Owned),
            _ => None,
        };
        if let Some(v) = whole {
            let large = |(i, v): (usize, &i64)| !empty(i) && float(*v).abs() > csv::EXACT;
            let any = || v.iter().fold(false, |any, v| any | (float(*v).abs() > csv::EXACT));
            if scale == 1.0 && exact.is_none() && any() && v.iter().enumerate().any(large) {
                // Those before are small enough to be exact.
                let mut before = Vec::new();
                all.each(|v| before.extend(v.iter().map(|v| *v as i64 as u64)));
                *exact = Some(before);
            }
            if let Some(exact) = exact {
                exact.extend(v.iter().enumerate().map(|(i, v)| if empty(i) { 0 } else { *v as u64 }));
            }
        }

        let n = values.len();
        // Some of them tell how many decimals there are.
        let (step, mut next) = ((n / 500).max(1), 0);
        if let Meaning::Decimal(places) = meaning {
            (*decimals, next) = ((*decimals).max(places.min(9)), n);
        }
        let (mut some, mut at) = ([0.0; numbers::CHUNK], 0);
        while at < n {
            let some = &mut some[..all.room().min(n - at)];
            let end = at + some.len();
            match values {
                Values::Whole(v) => some.iter_mut().zip(&v[at..end]).for_each(|(out, v)| *out = float(*v)),
                Values::Real(v) => some.copy_from_slice(&v[at..end]),
                Values::Packed(p) => p.read(at, some, unsigned),
                Values::Text(_) => some.fill(f64::NAN),
            }
            if scale != 1.0 {
                some.iter_mut().for_each(|v| *v /= scale);
            }
            if let Some(valid) = valid {
                some.iter_mut().zip(&valid[at..end]).for_each(|(v, valid)| *v = if *valid { *v } else { f64::NAN });
            }
            while next < end {
                *decimals = (*decimals).max(places(some[next - at], meaning == Meaning::Single));
                next += step;
            }
            *is_empty = *is_empty && some.iter().all(|v| v.is_nan());
            all.append(some);
            at = end;
        }
    }
}

/// Joins the parts of a column in their order.
fn join(name: String, unit: Option<String>, meaning: Meaning, rows: usize, pieces: Vec<Piece>) -> Column {
    let mut c = Column { name, unit, data: Data::Empty, decimals: 0, bad: 0, hex: false, exact: None };
    let stamp = match meaning {
        Meaning::Moment(_, offset) => Some((Stamp::DateTime(Order::Ymd), offset)),
        Meaning::Day => Some((Stamp::Date(Order::Ymd), None)),
        Meaning::Clock(_) => Some((Stamp::Clock, None)),
        _ => None,
    };
    if let Some((stamp, offset)) = stamp {
        let mut parts: Vec<_> =
            pieces.into_iter().filter_map(|p| if let Piece::Times(v) = p { Some(v) } else { None }).collect();
        let ns = if parts.len() == 1 { parts.remove(0) } else { parts.concat() };
        c.data = Data::Time { ns: Arc::new(ns), stamp, offset };
        return c;
    }
    // Times may be this large, too, but nobody looks at their bits.
    let large = |p: &Piece| matches!(p, Piece::Numbers { exact: Some(_), .. });
    let mut bits = (pieces.iter().any(large) && !csv::names_time(&c.name)).then(|| Vec::with_capacity(rows));
    let (mut strips, mut all_empty) = (Vec::new(), true);
    for p in pieces {
        let Piece::Numbers { values, exact, decimals, is_empty } = p else { continue };
        match (&mut bits, exact) {
            (Some(all), Some(v)) => all.extend_from_slice(&v),
            // The others are small enough to be exact.
            (Some(all), None) => values.each(|v| all.extend(v.iter().map(|v| *v as i64 as u64))),
            _ => {}
        }
        c.decimals = c.decimals.max(decimals);
        all_empty &= is_empty;
        strips.push(values);
    }
    c.exact = bits.map(Arc::new);
    if matches!(meaning, Meaning::Duration(_)) {
        c.unit = c.unit.or(Some("s".into()));
    }
    let values = Arc::new(Strip::join(strips));
    c.data = match meaning {
        Meaning::Flag => Data::Text { codes: values, labels: Arc::new(vec!["false".into(), "true".into()]) },
        _ if all_empty => Data::Empty,
        _ => Data::Number(values),
    };
    if meaning == Meaning::Flag {
        c.decimals = 0;
    }
    c
}

/// The table with those columns that can be plotted.
pub fn table(source: &'static str, columns: Vec<(String, Meaning)>, groups: &impl Groups) -> Result<Table, String> {
    /// So many rows are read at once if the groups are smaller.
    const RUN: usize = 1 << 17;
    let (columns, mut skipped): (Vec<_>, Vec<_>) =
        columns.into_iter().enumerate().partition(|(_, (_, meaning))| *meaning != Meaning::Other);
    // The parts of a list have the same name.
    skipped.dedup_by(|a, b| a.1.0 == b.1.0);
    let mut notes = Vec::new();
    if !skipped.is_empty() {
        let names: Vec<_> = skipped.iter().take(5).map(|(_, (name, _))| name.as_str()).collect();
        let more = if skipped.len() > 5 { format!(" and {} more", skipped.len() - 5) } else { String::new() };
        notes.push(format!("Lists and binary data are left out: {}{more}", names.join(", ")));
    }
    let (places, columns): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    let (names, meanings): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
    let (names, units) = csv::headings(names);

    let sizes = groups.sizes();
    let starts: Vec<usize> = sizes.iter().scan(0, |at, n| Some(std::mem::replace(at, *at + n))).collect();
    let rows = sizes.iter().sum();
    let get = |group: usize, column: usize, each: &mut dyn FnMut(&Cells)| -> Result<(), String> {
        let (mut rows, mut good) = (0, true);
        groups.cells(group, places[column], &mut |cells| {
            let n = cells.values.len();
            rows += n;
            good &= rows <= sizes[group] && cells.valid.as_ref().is_none_or(|v| v.len() == n);
            if good {
                each(cells);
            }
        })?;
        if good && rows == sizes[group] { Ok(()) } else { Err(format!("The {source} file is damaged or incomplete.")) }
    };

    // Large columns are read in parts, so that a table with few of them uses all cores, too.
    let numeric: Vec<usize> = (0..names.len()).filter(|c| meanings[*c] != Meaning::Text).collect();
    // Small groups are read together, since each part takes some memory of its own.
    let mut runs: Vec<(Range<usize>, usize)> = Vec::new();
    for (group, n) in sizes.iter().enumerate() {
        match runs.last_mut() {
            Some((run, rows)) if *rows + n <= RUN => (run.end, *rows) = (group + 1, *rows + n),
            _ => runs.push((group..group + 1, *n)),
        }
    }
    let mut pieces = par::map(numeric.len() * runs.len(), |i| {
        let (column, (run, rows)) = (numeric[i / runs.len()], runs[i % runs.len()].clone());
        let mut piece = Piece::new(meanings[column], starts[run.start], rows);
        for group in run {
            get(group, column, &mut |cells| piece.add(meanings[column], cells))?;
        }
        Ok::<_, String>(piece)
    })
    .into_iter();
    let mut parts: Vec<Mutex<Vec<Piece>>> = names.iter().map(|_| Mutex::default()).collect();
    for c in &numeric {
        *parts[*c].get_mut().unwrap() = pieces.by_ref().take(runs.len()).collect::<Result<_, _>>()?;
    }
    let columns = par::map(names.len(), |c| {
        let (name, unit) = (names[c].clone(), units[c].clone());
        if meanings[c] != Meaning::Text {
            return Ok(join(name, unit, meanings[c], rows, std::mem::take(&mut parts[c].lock().unwrap())));
        }
        csv::text_column(name, unit, &|each| {
            for group in 0..sizes.len() {
                get(group, c, &mut |cells| {
                    let Values::Text(t) = &cells.values else { return };
                    let one = |i: usize| if cells.valid.as_ref().is_some_and(|v| !v[i]) { b"" } else { t.get(i) };
                    each(&(0..t.places.len()).map(one).collect::<Vec<_>>());
                })?;
            }
            Ok(())
        })
    });
    Ok(Table { format: None, source, columns: columns.into_iter().collect::<Result<_, String>>()?, rows, notes })
}

/// Half-precision numbers.
pub fn half(b: u16) -> f64 {
    let sign = if b >> 15 == 1 { -1.0 } else { 1.0 };
    let (exp, mantissa) = ((b >> 10 & 31) as i32, (b & 1023) as f64);
    match exp {
        0 => sign * mantissa * 2f64.powi(-24),
        31 if mantissa == 0.0 => sign * f64::INFINITY,
        31 => f64::NAN,
        _ => sign * (1.0 + mantissa / 1024.0) * 2f64.powi(exp - 15),
    }
}

/// A whole number of up to 32 bytes, the highest one first.
pub fn big(bytes: impl Iterator<Item = u8> + Clone) -> f64 {
    let negative = bytes.clone().next().is_some_and(|b| b >= 0x80);
    let flip = if negative { 0xff } else { 0 };
    let v = bytes.fold(0.0, |v, b| v * 256.0 + (b ^ flip) as f64);
    if negative { -v - 1.0 } else { v }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn odd_numbers() {
        assert_eq!([0x3c00, 0xc000, 0x3555, 1].map(half), [1.0, -2.0, 0.333_251_953_125, 2f64.powi(-24)]);
        assert_eq!((half(0x7c00), half(0x7e00).is_nan()), (f64::INFINITY, true));
        assert_eq!(big([0x01, 0x00].into_iter()), 256.0);
        assert_eq!(big([0xff, 0xfe].into_iter()), -2.0);
        assert_eq!(big((-123_456_789_012i128).to_be_bytes().into_iter()), -123_456_789_012.0);
    }

    #[test]
    fn decimals_are_those_of_the_text() {
        let mut seed = 5u64;
        let mut next = move |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 20) % n
        };
        for i in 0..200_000 {
            let whole = next(10u64.pow(1 + i % 12)) as f64;
            let v = match i % 5 {
                0 => whole / 10f64.powi(next(12) as i32),
                1 => -whole / 1e3,
                2 => f64::from_bits(next(1 << 44) << 20),
                3 => whole * 1.000_000_1,
                _ => (whole as f32 / 100.0) as f64,
            };
            for single in [false, true] {
                let v = if single { v as f32 as f64 } else { v };
                if !v.is_finite() {
                    continue;
                }
                let s = if single { (v as f32).to_string() } else { v.to_string() };
                let want = s.find('.').map_or(0, |i| s.len() - i - 1).min(9) as u8;
                assert_eq!(places(v, single), want, "{s} {single}");
            }
        }
        assert_eq!([f64::NAN, f64::INFINITY, 1e300, 0.1 + 0.2].map(|v| places(v, false)), [0, 0, 0, 9]);
    }

    /// The same rows in groups of some size.
    struct Split(Vec<usize>);

    impl Groups for Split {
        fn sizes(&self) -> &[usize] {
            &self.0
        }

        fn cells(&self, group: usize, column: usize, each: &mut dyn FnMut(&Cells)) -> Result<(), String> {
            let start: usize = self.0[..group].iter().sum();
            let rows = start..start + self.0[group];
            let values = match column {
                0 => Values::Whole(rows.clone().map(|i| i as i64).collect()),
                1 => Values::Real(rows.clone().map(|i| (i % 301) as f64 / 4.0).collect()),
                // Only some of them are too large for f64.
                _ => {
                    Values::Whole(rows.clone().map(|i| if i < 7000 { i as i64 } else { i64::MAX - i as i64 }).collect())
                }
            };
            each(&Cells { values, valid: (column > 0).then(|| rows.map(|i| i % 7 != 3).collect()) });
            Ok(())
        }
    }

    #[test]
    fn small_groups_are_like_large_ones() {
        let load = |sizes: Vec<usize>| {
            let columns = [("t", Meaning::Moment(1, None)), ("v", Meaning::Number), ("id", Meaning::Number)];
            let t = table("Test", columns.map(|(n, m)| (n.to_owned(), m)).to_vec(), &Split(sizes)).unwrap();
            let one = |c: &Column| {
                let values: Vec<u64> = match &c.data {
                    Data::Time { ns, .. } => ns.iter().map(|v| *v as u64).collect(),
                    Data::Number(v) => v.iter().map(f64::to_bits).collect(),
                    _ => panic!(),
                };
                (values, c.exact.clone(), c.decimals)
            };
            t.columns.iter().map(one).collect::<Vec<_>>()
        };
        let whole = load(vec![300_000]);
        assert_eq!(
            (whole[1].0[1], whole[2].1.as_ref().unwrap()[299_999]),
            (0.25f64.to_bits(), i64::MAX as u64 - 299_999)
        );
        assert!(whole == load(vec![1000; 300]));
        assert!(whole == load([vec![1; 5000], vec![295_000]].concat()));
        assert!(whole == load([vec![90_000, 0, 41_999, 8001], vec![160_000]].concat()));
    }
}
