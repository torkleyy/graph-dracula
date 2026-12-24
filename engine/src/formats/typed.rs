//! Columns of files that say what their values are.

use crate::{
    csv::{self, Column, Data, Table},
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

#[derive(Clone)]
pub enum Values<'a> {
    Whole(Vec<i64>),
    Real(Vec<f64>),
    Text(Vec<&'a [u8]>),
}

/// One value for each row, and which rows have one; none if all do.
pub struct Cells<'a> {
    pub values: Values<'a>,
    pub valid: Option<Vec<bool>>,
}

/// `v` of `per_second` in nanoseconds.
fn nanoseconds(v: i64, per_second: i64) -> i64 {
    v.checked_mul(SEC / per_second).unwrap_or(i64::MIN)
}

/// The most decimals that some of the numbers have.
pub fn decimals(v: &[f64], single: bool) -> u8 {
    let some = v.iter().step_by((v.len() / 500).max(1)).filter(|v| v.is_finite());
    let places = |v: &f64| {
        let s = if single { (*v as f32).to_string() } else { v.to_string() };
        s.find('.').map_or(0, |i| s.len() - i - 1)
    };
    some.map(places).max().unwrap_or(0).min(9) as u8
}

fn column(name: String, unit: Option<String>, meaning: Meaning, cells: Cells) -> Column {
    let Cells { values, valid } = cells;
    let empty = |i: usize| valid.as_ref().is_some_and(|v| !v[i]);
    let mut c = Column { name, unit, data: Data::Empty, decimals: 0, bad: 0, hex: false, exact: None };
    let times = |v: &[i64], ns: &dyn Fn(i64) -> i64| {
        Arc::new(v.iter().enumerate().map(|(i, v)| if empty(i) { i64::MIN } else { ns(*v) }).collect::<Vec<_>>())
    };
    c.data = match (values, meaning) {
        (Values::Text(v), _) => {
            let mut v = v;
            (0..v.len()).filter(|i| empty(*i)).for_each(|i| v[i] = b"");
            return csv::text_column(c.name, c.unit, &v);
        }
        (Values::Whole(v), Meaning::Moment(per_second, offset)) => {
            let ns = times(&v, &|v| nanoseconds(v, per_second));
            Data::Time { ns, stamp: Stamp::DateTime(Order::Ymd), offset }
        }
        (Values::Whole(v), Meaning::Day) => {
            let ns = times(&v, &|v| v.checked_mul(DAY).unwrap_or(i64::MIN));
            Data::Time { ns, stamp: Stamp::Date(Order::Ymd), offset: None }
        }
        (Values::Whole(v), Meaning::Clock(per_second)) => {
            Data::Time { ns: times(&v, &|v| nanoseconds(v, per_second)), stamp: Stamp::Clock, offset: None }
        }
        (Values::Whole(v), Meaning::Flag) => {
            let codes = v.iter().enumerate().map(|(i, v)| if empty(i) { f64::NAN } else { *v as f64 });
            Data::Text { codes: Arc::new(codes.collect()), labels: Arc::new(vec!["false".into(), "true".into()]) }
        }
        (values, _) => {
            let scale = match meaning {
                Meaning::Decimal(places) => 10f64.powi(places as i32),
                Meaning::Duration(per_second) => per_second as f64,
                _ => 1.0,
            };
            let mut out: Vec<f64> = match values {
                Values::Whole(v) => {
                    let float = |v: &i64| if meaning == Meaning::Unsigned { *v as u64 as f64 } else { *v as f64 };
                    // Times may be this large, too, but nobody looks at their bits.
                    let large = scale == 1.0 && v.iter().any(|v| float(v).abs() > csv::EXACT);
                    if large && !csv::names_time(&c.name) {
                        let bits = v.iter().enumerate().map(|(i, v)| if empty(i) { 0 } else { *v as u64 });
                        c.exact = Some(Arc::new(bits.collect()));
                    }
                    v.iter().map(float).collect()
                }
                Values::Real(v) => v,
                Values::Text(_) => Vec::new(),
            };
            if scale != 1.0 {
                out.iter_mut().for_each(|v| *v /= scale);
            }
            if valid.is_some() {
                out.iter_mut().enumerate().filter(|(i, _)| empty(*i)).for_each(|(_, v)| *v = f64::NAN);
            }
            c.decimals = match meaning {
                Meaning::Decimal(places) => places.min(9),
                _ => decimals(&out, meaning == Meaning::Single),
            };
            if matches!(meaning, Meaning::Duration(_)) {
                c.unit = c.unit.or(Some("s".into()));
            }
            if out.iter().all(|v| v.is_nan()) { Data::Empty } else { Data::Number(Arc::new(out.into())) }
        }
    };
    c
}

/// A table whose columns `get` returns by their number in `columns`. It has only those that can be plotted.
pub fn table<'a>(
    source: &'static str,
    columns: Vec<(String, Meaning)>,
    rows: usize,
    get: impl Fn(usize) -> Result<Cells<'a>, String> + Sync,
) -> Result<Table, String> {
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
    let heads: Vec<_> = names.into_iter().zip(units).map(|h| Mutex::new(Some(h))).collect();
    let columns = par::map(heads.len(), |i| {
        let cells = get(places[i])?;
        let (name, unit) = heads[i].lock().unwrap().take().unwrap_or_default();
        Ok(column(name, unit, meanings[i], cells))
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
