//! Columns of files that say what their values are.

use crate::{
    csv::{self, Column, Data, Table},
    numbers::Strip,
    par,
    time::{DAY, Order, SEC, Stamp},
};
use std::{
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
    fn new(meaning: Meaning, row: usize) -> Self {
        match meaning {
            Meaning::Moment(..) | Meaning::Day | Meaning::Clock(_) => Self::Times(Vec::new()),
            _ => Self::Numbers { values: Strip::new(row), exact: None, decimals: 0, is_empty: true },
        }
    }

    /// Adds the next group.
    fn add(&mut self, meaning: Meaning, cells: Cells) {
        let Cells { values, valid } = cells;
        let empty = |i: usize| valid.as_ref().is_some_and(|v| !v[i]);
        let per_day = |v: i64| v.checked_mul(DAY).unwrap_or(i64::MIN);
        let ns: &dyn Fn(i64) -> i64 = match meaning {
            Meaning::Moment(per_second, _) | Meaning::Clock(per_second) => &move |v| nanoseconds(v, per_second),
            _ => &per_day,
        };
        let (all, exact, decimals, is_empty) = match self {
            Self::Times(all) => {
                let Values::Whole(mut v) = values else { return };
                v.iter_mut().enumerate().for_each(|(i, v)| *v = if empty(i) { i64::MIN } else { ns(*v) });
                if all.is_empty() {
                    *all = v
                } else {
                    all.extend_from_slice(&v)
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
        let mut numbers = |n: usize, get: &dyn Fn(usize) -> f64| {
            let some = match meaning {
                Meaning::Decimal(places) => places.min(9),
                _ => decimals_of((0..n).step_by((n / 500).max(1)).map(get), meaning == Meaning::Single),
            };
            *decimals = some.max(*decimals);
            *is_empty = *is_empty && (0..n).all(|i| get(i).is_nan());
        };
        match values {
            Values::Whole(v) => {
                let float = |v: i64| if meaning == Meaning::Unsigned { v as u64 as f64 } else { v as f64 };
                let large = |(i, v): (usize, &i64)| !empty(i) && float(*v).abs() > csv::EXACT;
                let bits = |(i, v): (usize, &i64)| if empty(i) { 0 } else { *v as u64 };
                if scale == 1.0 && exact.is_none() && v.iter().enumerate().any(large) {
                    // Those before are small enough to be exact.
                    let mut before = Vec::new();
                    all.each(|v| before.extend(v.iter().map(|v| *v as i64 as u64)));
                    *exact = Some(before);
                }
                if let Some(exact) = exact {
                    exact.extend(v.iter().enumerate().map(bits));
                }
                let get = |i: usize| if empty(i) { f64::NAN } else { float(v[i]) / scale };
                numbers(v.len(), &get);
                all.extend((0..v.len()).map(get));
            }
            Values::Real(v) => {
                let get = |i: usize| if empty(i) { f64::NAN } else { v[i] / scale };
                numbers(v.len(), &get);
                all.extend((0..v.len()).map(get));
            }
            Values::Text(t) => all.extend(t.places.iter().map(|_| f64::NAN)),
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
    // Small groups are read together, since each part takes some memory of its own.
    let mut runs: Vec<(Range<usize>, usize)> = Vec::new();
    for (group, n) in sizes.iter().enumerate() {
        match runs.last_mut() {
            Some((run, rows)) if *rows + n <= RUN => (run.end, *rows) = (group + 1, *rows + n),
            _ => runs.push((group..group + 1, *n)),
        }
    }
    let mut pieces = par::map(numeric.len() * runs.len(), |i| {
        let (column, run) = (numeric[i / runs.len()], runs[i % runs.len()].0.clone());
        let mut piece = Piece::new(meanings[column], starts[run.start]);
        for group in run {
            piece.add(meanings[column], get(group, column)?);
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

    /// The same rows in groups of some size.
    struct Split(Vec<usize>);

    impl Groups for Split {
        fn sizes(&self) -> &[usize] {
            &self.0
        }

        fn cells(&self, group: usize, column: usize) -> Result<Cells, String> {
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
            Ok(Cells { values, valid: (column > 0).then(|| rows.map(|i| i % 7 != 3).collect()) })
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
