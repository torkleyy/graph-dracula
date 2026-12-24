//! Finds the column that the rows of a table go by, and reads its times.

use crate::{
    csv::{Column, Data, Table, find_columns},
    join,
    numbers::Numbers,
    par,
    time::{self, SEC, Stamp, duration},
};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum XSource {
    Row,
    Column(usize),
    /// A date column and a time-of-day column.
    DateClock(usize, usize),
}

#[derive(Clone, Copy, Debug)]
pub struct Stats {
    pub min: f64,
    pub max: f64,
    /// Finite values.
    pub filled: usize,
    pub integer: bool,
    pub increasing: bool,
    /// Counts 0, 1, 2, … like a row index.
    pub counter: bool,
    pub changes: usize,
    /// Distinct values, counted up to 33.
    pub distinct: usize,
    pub(crate) seen: [f64; 33],
    pub(crate) last: f64,
}

impl Stats {
    fn new(values: Option<&Numbers>) -> Self {
        let mut s = Self {
            min: f64::INFINITY,
            max: f64::NEG_INFINITY,
            filled: 0,
            integer: true,
            increasing: true,
            counter: true,
            changes: 0,
            distinct: 0,
            seen: [0.0; 33],
            last: f64::NAN,
        };
        if let Some(v) = values {
            v.each(0..v.len(), |_, v| s.extend(v));
        }
        s
    }

    /// Takes further values into account.
    fn extend(&mut self, values: &[f64]) {
        let (mut last, s) = (self.last, self);
        for &v in values.iter().filter(|v| !v.is_nan()) {
            if v.is_infinite() {
                (s.integer, s.counter) = (false, false);
                continue;
            }
            s.filled += 1;
            if v == last {
                s.counter = false;
                continue;
            }
            if s.filled > 1 {
                s.changes += 1;
                s.increasing &= v > last;
                s.counter &= v == last + 1.0;
            }
            last = v;
            s.min = s.min.min(v);
            s.max = s.max.max(v);
            s.integer &= v.fract() == 0.0;
            if s.distinct < s.seen.len() && !s.seen[..s.distinct].contains(&v) {
                s.seen[s.distinct] = v;
                s.distinct += 1;
            }
        }
        s.last = last;
    }

    pub fn two_state(&self) -> bool {
        self.integer && self.min == 0.0 && self.max == 1.0
    }
}

pub fn plain_values(d: &Data) -> Option<&Arc<Numbers>> {
    match d {
        Data::Number(v) | Data::Text { codes: v, .. } => Some(v),
        _ => None,
    }
}

fn tokens(name: &str) -> Vec<String> {
    let split = name.to_lowercase();
    split.split(|c: char| !c.is_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

pub fn names_time(name: &str) -> bool {
    const WORDS: [&str; 12] = [
        "time",
        "timestamp",
        "datetime",
        "date",
        "zeit",
        "zeitstempel",
        "elapsed",
        "uptime",
        "epoch",
        "unix",
        "t",
        "ts",
    ];
    tokens(name).iter().any(|t| WORDS.contains(&t.as_str()) || t.starts_with("time") || t.ends_with("time"))
}

/// Nanoseconds per count if the values look like a Unix time.
fn epoch_scale(name: &str, s: &Stats) -> Option<f64> {
    let plausible = |k: f64| s.min * k >= 6e8 && s.max * k <= 4.2e9;
    let found = [1.0, 1e-3, 1e-6, 1e-9].into_iter().find(|k| plausible(*k))?;
    names_time(name).then_some(found * SEC as f64)
}

/// Whether the values rise in mostly even steps, as an x axis does. Counters and totals pause or vary.
fn rises_evenly(v: &Numbers) -> bool {
    let step = median_step(v);
    let next = v.iter().skip(1);
    let even = v.iter().zip(next).filter(|(a, b)| ((b - a) / step - 1.0).abs() <= 0.25).count();
    v.len() >= 4 && even * 5 >= (v.len() - 1) * 4
}

/// The column (or pair) that holds time, or else one that looks like an x axis.
pub fn detect_x(t: &Table, stats: &[Stats]) -> Option<XSource> {
    let even = |i: &usize| match &t.columns[*i].data {
        Data::Number(v) => stats[*i].increasing && stats[*i].filled == t.rows && rises_evenly(v),
        _ => false,
    };
    // The number of the row says less than any other column.
    let index = |i: &usize| stats[*i].counter && stats[*i].min <= 1.0;
    let evenly = || {
        let found: Vec<usize> = (0..t.columns.len()).filter(even).collect();
        found.iter().find(|i| !index(i)).or(found.first()).map(|i| XSource::Column(*i))
    };
    detect_time(t, stats, t.columns.len()).or_else(evenly)
}

/// The column (or pair) that holds time, among the first `columns` ones.
pub fn detect_time(t: &Table, stats: &[Stats], columns: usize) -> Option<XSource> {
    let (mut best, mut date, mut clock) = (None, None, None);
    for (i, c) in t.columns[..columns].iter().enumerate() {
        let Data::Time { ns, stamp, .. } = &c.data else { continue };
        let filled = ns.iter().filter(|v| **v != i64::MIN).count();
        let backwards = ns.windows(2).filter(|w| w[1] < w[0]).count();
        let score = (filled * 2 > t.rows, backwards * 10 < t.rows.max(1), names_time(&c.name), usize::MAX - i);
        match stamp {
            Stamp::DateTime(_) if best.is_none_or(|(s, _)| score > s) => best = Some((score, i)),
            Stamp::Date(_) if date.is_none() => date = Some(i),
            Stamp::Clock if clock.is_none() => clock = Some(i),
            _ => {}
        }
    }
    if let Some((_, i)) = best {
        return Some(XSource::Column(i));
    }
    match (date, clock) {
        (Some(d), Some(c)) => return Some(XSource::DateClock(d, c)),
        (_, Some(c)) => return Some(XSource::Column(c)),
        _ => {}
    }
    const UNITS: [&str; 10] = ["s", "sec", "secs", "second", "seconds", "ms", "millis", "milliseconds", "us", "min"];
    let numeric = |i: &usize| {
        let (c, s) = (&t.columns[*i], &stats[*i]);
        let runs = matches!(c.data, Data::Number(_)) && s.increasing && s.changes > 0 && s.filled * 2 > t.rows;
        let named = names_time(&c.name) || tokens(&c.name).first().is_some_and(|n| UNITS.contains(&n.as_str()));
        runs && named
    };
    (0..columns).find(numeric).or(date).map(XSource::Column)
}

pub fn median_step(x: &Numbers) -> f64 {
    let stride = (x.len() / 1000).max(1);
    let steps = (1..x.len()).step_by(stride).map(|i| x.at(i) - x.at(i - 1));
    let mut d: Vec<f64> = steps.filter(|d| *d > 0.0).collect();
    d.sort_by(f64::total_cmp);
    d.get(d.len() / 2).copied().unwrap_or(1.0)
}

/// The times of all rows in nanoseconds; `i64::MIN` where empty.
pub struct Times {
    pub ns: Vec<i64>,
    /// As spelled out in the file, in minutes.
    pub offset: Option<i32>,
    pub dated: bool,
}

/// Whether some columns may be the time of the rows.
pub fn has_times(t: &Table, stats: &[Stats]) -> bool {
    let one = |(c, s): (&Column, &Stats)| matches!(c.data, Data::Time { .. }) || epoch_scale(&c.name, s).is_some();
    t.columns.iter().zip(stats).any(one)
}

/// None if the x axis is no time.
pub fn times(t: &Table, stats: &[Stats], source: XSource) -> Result<Option<Times>, String> {
    let (ns, offset, dated) = match source {
        XSource::Row => return Ok(None),
        XSource::DateClock(d, c) => {
            let (Data::Time { ns: a, .. }, Data::Time { ns: b, .. }) = (&t.columns[d].data, &t.columns[c].data) else {
                return Err("Date and time columns expected".into());
            };
            let add = |(a, b): (&i64, &i64)| {
                let valid = *a != i64::MIN && *b != i64::MIN;
                a.checked_add(*b).filter(|_| valid).unwrap_or(i64::MIN)
            };
            (a.iter().zip(b.iter()).map(add).collect(), None, true)
        }
        XSource::Column(i) => match &t.columns[i].data {
            Data::Time { ns, stamp: Stamp::Clock, .. } => {
                // Clock times that jump back by hours passed midnight.
                let (mut days, mut last) = (0, i64::MIN);
                let unwrap = |v: &i64| {
                    if *v == i64::MIN {
                        return *v;
                    }
                    if last != i64::MIN && last - v > 12 * 3600 * SEC {
                        days += 1;
                    }
                    last = *v;
                    v + days * time::DAY
                };
                (ns.iter().map(unwrap).collect(), None, false)
            }
            Data::Time { ns, offset, .. } => (ns.to_vec(), *offset, true),
            Data::Number(v) => {
                let Some(scale) = epoch_scale(&t.columns[i].name, &stats[i]) else { return Ok(None) };
                let to_ns = |v: f64| if !v.is_finite() { i64::MIN } else { (v * scale).round() as i64 };
                (v.iter().map(to_ns).collect(), None, true)
            }
            _ => return Err(format!("“{}” cannot be an x axis", t.columns[i].name)),
        },
    };
    Ok(Some(Times { ns, offset, dated }))
}

/// What the rows of a table are ordered by, to join it with others. `x` is the column that a config wants.
pub fn axis_of(t: &Table, x: Option<&str>) -> join::Axis {
    let stats = statistics(t);
    let names: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
    let wanted = x.and_then(|x| find_columns(x, &names).first().copied());
    let Some(source) = wanted.map(XSource::Column).or_else(|| detect_x(t, &stats)) else { return join::Axis::Other };
    match (times(t, &stats, source), source) {
        (Ok(Some(Times { ns, offset, dated: true })), _) => {
            let from = match source {
                XSource::Row => (Vec::new(), None),
                XSource::DateClock(d, c) => (vec![d, c], None),
                XSource::Column(i) if matches!(t.columns[i].data, Data::Number(_)) => {
                    (vec![i], epoch_scale(&names[i], &stats[i]))
                }
                XSource::Column(i) => (vec![i], None),
            };
            join::Axis::Times(join::Times { ns, offset, from })
        }
        (Ok(None), XSource::Column(i)) if stats[i].increasing => join::Axis::Rising(names[i].clone()),
        _ => join::Axis::Other,
    }
}

pub fn statistics(t: &Table) -> Vec<Stats> {
    par::map(t.columns.len(), |i| Stats::new(plain_values(&t.columns[i].data).map(|v| &**v)))
}

/// Updates the statistics after rows were added, of which `from` is the first.
pub fn extend_statistics(stats: &mut [Stats], t: &Table, from: usize) {
    for (s, c) in stats.iter_mut().zip(&t.columns) {
        if let Some(v) = plain_values(&c.data) {
            v.each(from..v.len(), |_, v| s.extend(v));
        }
    }
}

/// Lets the time go on wherever a clock was set back, and tells so.
pub fn go_on(ns: &mut [i64]) -> (Vec<time::Jump>, Option<String>) {
    let seconds: Numbers = ns.iter().map(|v| v.abs_diff(ns[0]) as f64 / SEC as f64).collect();
    let jumps = time::go_on(ns, (median_step(&seconds) * SEC as f64) as i64);
    let note = jumps.first().map(|first| {
        let by = duration((first.by as f64 / SEC as f64).round());
        match jumps.len() {
            1 => format!("The clock was set back by {by}; time goes on there"),
            n => format!("The clock was set back {n} times, first by {by}; time goes on there"),
        }
    });
    (jumps, note)
}
