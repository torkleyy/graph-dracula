//! Columns of files that say what their values are.

use crate::{
    csv::{self, Column, Data, Table},
    numbers::Strip,
    par,
    time::{DAY, Order, SEC, Stamp},
};
use std::sync::{Arc, Mutex};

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

#[derive(Clone)]
pub enum Values {
    Whole(Vec<i64>),
    Real(Vec<f64>),
    Text(Texts),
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
    fn cells(&self, group: usize, column: usize) -> Result<Cells, String>;
}

/// `v` of `per_second` in nanoseconds.
fn nanoseconds(v: i64, per_second: i64) -> i64 {
    v.checked_mul(SEC / per_second).unwrap_or(i64::MIN)
}

/// The most decimals that some of the numbers have.
pub fn decimals(v: &[f64], single: bool) -> u8 {
    decimals_of(v.iter().step_by((v.len() / 500).max(1)).copied(), single)
}

fn decimals_of(some: impl Iterator<Item = f64>, single: bool) -> u8 {
    let places = |v: f64| {
        let s = if single { (v as f32).to_string() } else { v.to_string() };
        s.find('.').map_or(0, |i| s.len() - i - 1)
    };
    some.filter(|v| v.is_finite()).map(places).max().unwrap_or(0).min(9) as u8
}

/// The values of a column in one group.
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

/// `row` is the first one of the group.
fn piece(meaning: Meaning, row: usize, cells: Cells) -> Piece {
    let Cells { values, valid } = cells;
    let empty = |i: usize| valid.as_ref().is_some_and(|v| !v[i]);
    let times = |mut v: Vec<i64>, ns: &dyn Fn(i64) -> i64| {
        v.iter_mut().enumerate().for_each(|(i, v)| *v = if empty(i) { i64::MIN } else { ns(*v) });
        Piece::Times(v)
    };
    let scale = match meaning {
        Meaning::Decimal(places) => 10f64.powi(places as i32),
        Meaning::Duration(per_second) => per_second as f64,
        _ => 1.0,
    };
    match (values, meaning) {
        (Values::Whole(v), Meaning::Moment(per_second, _) | Meaning::Clock(per_second)) => {
            times(v, &|v| nanoseconds(v, per_second))
        }
        (Values::Whole(v), Meaning::Day) => times(v, &|v| v.checked_mul(DAY).unwrap_or(i64::MIN)),
        (Values::Whole(v), _) => {
            let float = |v: i64| if meaning == Meaning::Unsigned { v as u64 as f64 } else { v as f64 };
            let large = |(i, v): (usize, &i64)| !empty(i) && float(*v).abs() > csv::EXACT;
            let bits = |(i, v): (usize, &i64)| if empty(i) { 0 } else { *v as u64 };
            let exact = scale == 1.0 && v.iter().enumerate().any(large);
            let exact = exact.then(|| v.iter().enumerate().map(bits).collect());
            numbers(row, v.len(), |i| if empty(i) { f64::NAN } else { float(v[i]) / scale }, meaning, exact)
        }
        (Values::Real(v), _) => {
            numbers(row, v.len(), |i| if empty(i) { f64::NAN } else { v[i] / scale }, meaning, None)
        }
        (Values::Text(t), _) => numbers(row, t.places.len(), |_| f64::NAN, meaning, None),
    }
}

fn numbers(row: usize, n: usize, get: impl Fn(usize) -> f64, meaning: Meaning, exact: Option<Vec<u64>>) -> Piece {
    let decimals = match meaning {
        Meaning::Decimal(places) => places.min(9),
        _ => decimals_of((0..n).step_by((n / 500).max(1)).map(&get), meaning == Meaning::Single),
    };
    let is_empty = (0..n).all(|i| get(i).is_nan());
    Piece::Numbers { values: Strip::new(row, (0..n).map(get)), exact, decimals, is_empty }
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
        let mut ns = Vec::with_capacity(rows);
        for p in pieces {
            if let Piece::Times(v) = p {
                ns.extend_from_slice(&v);
            }
        }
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
    let get = |group: usize, column: usize| -> Result<Cells, String> {
        let cells = groups.cells(group, places[column])?;
        let n = match &cells.values {
            Values::Whole(v) => v.len(),
            Values::Real(v) => v.len(),
            Values::Text(v) => v.places.len(),
        };
        let good = n == sizes[group] && cells.valid.as_ref().is_none_or(|v| v.len() == n);
        if good { Ok(cells) } else { Err(format!("The {source} file is damaged or incomplete.")) }
    };

    // Large columns are read in parts, so that a table with few of them uses all cores, too.
    let numeric: Vec<usize> = (0..names.len()).filter(|c| meanings[*c] != Meaning::Text).collect();
    let mut pieces = par::map(numeric.len() * sizes.len(), |i| {
        let (column, group) = (numeric[i / sizes.len()], i % sizes.len());
        get(group, column).map(|cells| piece(meanings[column], starts[group], cells))
    })
    .into_iter();
    let mut parts: Vec<Mutex<Vec<Piece>>> = names.iter().map(|_| Mutex::default()).collect();
    for c in &numeric {
        *parts[*c].get_mut().unwrap() = pieces.by_ref().take(sizes.len()).collect::<Result<_, _>>()?;
    }
    let columns = par::map(names.len(), |c| {
        let (name, unit) = (names[c].clone(), units[c].clone());
        if meanings[c] != Meaning::Text {
            return Ok(join(name, unit, meanings[c], rows, std::mem::take(&mut parts[c].lock().unwrap())));
        }
        csv::text_column(name, unit, &|each| {
            for group in 0..sizes.len() {
                let cells = get(group, c)?;
                let Values::Text(t) = &cells.values else { continue };
                let one = |i: usize| if cells.valid.as_ref().is_some_and(|v| !v[i]) { b"" } else { t.get(i) };
                each(&(0..sizes[group]).map(one).collect::<Vec<_>>());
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
}
