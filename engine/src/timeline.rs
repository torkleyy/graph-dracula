//! Finds the column that the rows of a table go by, and reads its times.

use crate::{
    csv::{Column, Data, Table, find_columns},
    join,
    numbers::{Builder, CHUNK, Kept, Numbers, Scale, Stored},
    par,
    time::{self, Backwards, SEC, Stamp, duration},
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
            s.extend(v, 0);
        }
        s
    }

    /// Takes the values from a row on into account.
    fn extend(&mut self, values: &Numbers, from: usize) {
        values.kept(from..values.len(), |_, kept| match kept {
            Kept::Same(v, n) => {
                self.add(&[v]);
                if v.is_finite() && n > 1 {
                    self.filled += n - 1;
                    self.counter = false;
                } else if n > 1 {
                    self.add(&[v]);
                }
            }
            Kept::Byte(s, v) => self.stored(s, v),
            Kept::Short(s, v) => self.stored(s, v),
            Kept::Int(s, v) => self.stored(s, v),
            Kept::Plain(v) => self.add(v),
        });
    }

    fn add(&mut self, values: &[f64]) {
        if values.iter().fold(true, |all, v| all & v.is_finite()) {
            return self.see(values, |v| v, |v| v.iter().all(|v| is_whole(*v)));
        }
        if values.iter().any(|v| v.is_infinite()) {
            (self.integer, self.counter) = (false, false);
        }
        let mut filled = [0.0; CHUNK];
        let n = keep(values, &mut filled, |v| v.is_finite());
        self.see(&filled[..n], |v| v, |v| v.iter().all(|v| is_whole(*v)));
    }

    fn stored<T: Stored>(&mut self, scale: Scale, values: &[T]) {
        let whole = |v: &[T]| scale.per == 1.0 || v.iter().all(|k| is_whole(scale.of(*k)));
        if !values.iter().fold(false, |any, k| any | (*k == T::NONE)) {
            return self.see(values, |k| scale.of(k), whole);
        }
        let mut filled = [T::NONE; CHUNK];
        let n = keep(values, &mut filled, |k| k != T::NONE);
        self.see(&filled[..n], |k| scale.of(k), whole);
    }

    /// Takes values into account that are in the same order as the numbers that `of` makes of them, which are finite.
    fn see<T: Copy + PartialOrd>(&mut self, all: &[T], of: impl Fn(T) -> f64, whole: impl Fn(&[T]) -> bool) {
        let Some(first) = all.first().map(|v| of(*v)) else { return };
        // How the first one goes on.
        if self.filled > 0 && first != self.last {
            self.changes += 1;
            self.increasing &= first > self.last;
            self.counter &= first == self.last + 1.0;
        } else if self.filled > 0 {
            self.counter = false;
        }
        self.filled += all.len();

        let less = |a: T, b: T| if b < a { b } else { a };
        let more = |a: T, b: T| if b > a { b } else { a };
        let (mut least, mut most) = ([all[0]; 8], [all[0]; 8]);
        let (now, rest) = all[1..].as_chunks::<8>();
        let before = all.as_chunks::<8>().0;
        // Many at once, which only works while the counts are small.
        for (now, before) in now.chunks(16).zip(before.chunks(16)) {
            let (mut changes, mut falls) = ([0u8; 8], [0u8; 8]);
            for (now, before) in now.iter().zip(before) {
                for i in 0..8 {
                    let (a, b) = (before[i], now[i]);
                    changes[i] += (a != b) as u8;
                    falls[i] |= (b < a) as u8;
                    (least[i], most[i]) = (less(least[i], b), more(most[i], b));
                }
            }
            self.changes += changes.iter().map(|n| *n as usize).sum::<usize>();
            self.increasing &= falls == [0; 8];
        }
        for (b, a) in rest.iter().zip(&all[now.len() * 8..]) {
            self.changes += (a != b) as usize;
            self.increasing &= b >= a;
            (least[0], most[0]) = (less(least[0], *b), more(most[0], *b));
        }
        let (lo, hi) = (least.into_iter().fold(least[0], less), most.into_iter().fold(most[0], more));
        (self.min, self.max) = (self.min.min(of(lo)), self.max.max(of(hi)));
        self.counter = self.counter && all.array_windows().all(|[a, b]| of(*b) == of(*a) + 1.0);
        self.integer = self.integer && whole(all);
        // Few values are soon known, and many are soon counted.
        let mut last = None;
        for v in all {
            if self.distinct == self.seen.len() {
                break;
            }
            if last != Some(*v) {
                last = Some(*v);
                let v = of(*v);
                if !self.seen[..self.distinct].contains(&v) {
                    self.seen[self.distinct] = v;
                    self.distinct += 1;
                }
            }
        }
        self.last = of(all[all.len() - 1]);
    }

    /// Adds what the same column has in other rows.
    pub fn combine(&mut self, o: &Self) {
        if self.filled == 0 || o.filled == 0 {
            *self = if self.filled == 0 { *o } else { *self };
            return;
        }
        (self.min, self.max) = (self.min.min(o.min), self.max.max(o.max));
        self.integer &= o.integer;
        self.increasing &= o.increasing;
        self.counter &= o.counter;
        self.changes += o.changes + (self.last != o.last) as usize;
        self.filled += o.filled;
        self.last = o.last;
        for v in o.values() {
            if self.distinct < self.seen.len() && !self.values().contains(v) {
                self.seen[self.distinct] = *v;
                self.distinct += 1;
            }
        }
    }

    /// Lets some rows look like `all` of them, to which they belong. They change as often if they change at all.
    pub fn widen(&mut self, all: &Self) {
        if self.filled == 0 {
            *self = *all;
            return;
        }
        let part = self.filled as f64 / all.filled.max(self.filled) as f64;
        self.changes = self.changes.max((all.changes as f64 * part).ceil() as usize);
        (self.min, self.max) = (self.min.min(all.min), self.max.max(all.max));
        self.integer &= all.integer;
        // An index of all rows never starts over.
        self.counter &= all.increasing;
        (self.seen, self.distinct) = (all.seen, all.distinct);
    }

    /// The first distinct values.
    pub fn values(&self) -> &[f64] {
        &self.seen[..self.distinct]
    }

    pub fn two_state(&self) -> bool {
        self.integer && self.min == 0.0 && self.max == 1.0
    }
}

/// Whether a finite number has no fraction.
fn is_whole(v: f64) -> bool {
    // There is no room for one in a number this large.
    const ROUND: f64 = (1u64 << 52) as f64;
    (v.abs() + ROUND) - ROUND == v.abs() || v.abs() >= ROUND
}

/// Puts some of the values together and returns how many there are.
fn keep<T: Copy>(values: &[T], out: &mut [T; CHUNK], wanted: impl Fn(T) -> bool) -> usize {
    let mut n = 0;
    for v in values {
        out[n] = *v;
        n += wanted(*v) as usize;
    }
    n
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
    let dated = |c: &&Column| matches!(c.data, Data::Time { stamp: Stamp::DateTime(_), .. });
    let several = t.columns[..columns].iter().filter(dated).count() > 1;
    for (i, c) in t.columns[..columns].iter().enumerate() {
        let Data::Time { ns, stamp, .. } = &c.data else { continue };
        let (mut filled, mut backwards) = ((ns.first().is_some_and(|v| *v != i64::MIN)) as usize, 0);
        for (now, before) in ns.get(1..).filter(|_| several).unwrap_or_default().iter().zip(ns.iter()) {
            filled += (*now != i64::MIN) as usize;
            backwards += (now < before) as usize;
        }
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
    median(x.len(), |i| x.at(i))
}

fn median(n: usize, x: impl Fn(usize) -> f64) -> f64 {
    let stride = (n / 1000).max(1);
    let steps = (1..n).step_by(stride).map(|i| x(i) - x(i - 1));
    let mut d: Vec<f64> = steps.filter(|d| *d > 0.0).collect();
    let middle = d.len() / 2;
    if d.is_empty() { 1.0 } else { *d.select_nth_unstable_by(middle, f64::total_cmp).1 }
}

/// The times of all rows in nanoseconds; `i64::MIN` where empty.
pub struct Times {
    pub ns: Arc<Vec<i64>>,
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
            (Arc::new(a.iter().zip(b.iter()).map(add).collect()), None, true)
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
                (Arc::new(ns.iter().map(unwrap).collect()), None, false)
            }
            Data::Time { ns, offset, .. } => (ns.clone(), *offset, true),
            Data::Number(v) => {
                let Some(scale) = epoch_scale(&t.columns[i].name, &stats[i]) else { return Ok(None) };
                let to_ns = |v: &f64| if !v.is_finite() { i64::MIN } else { (v * scale).round() as i64 };
                let mut ns = Vec::with_capacity(v.len());
                v.each(0..v.len(), |_, v| ns.extend(v.iter().map(to_ns)));
                (Arc::new(ns), None, true)
            }
            _ => return Err(format!("“{}” cannot be an x axis", t.columns[i].name)),
        },
    };
    Ok(Some(Times { ns, offset, dated }))
}

/// Rows on an axis of times.
pub struct Placed {
    /// In seconds after the base. They never decrease.
    pub values: Numbers,
    pub base_ns: i64,
    /// The rows in this order, if it is not the one of the file.
    pub order: Option<Vec<u32>>,
    /// Times jump back somewhere in the file.
    pub turned: bool,
    /// Where the clock was set back and by how much, in seconds.
    pub jumps: Vec<(f64, f64)>,
    pub note: Option<String>,
}

/// Brings rows in the order of their times, to which `shift` is added.
pub fn place(times: Times, shift: i64, backwards: Option<Backwards>) -> Placed {
    let Times { mut ns, dated, .. } = times;
    // No time is before the base, and the distance may be too large for i64.
    let base = |first: Option<i64>| first.filter(|_| dated).map_or(0, |v| v.div_euclid(SEC) * SEC);
    let second = |v: i64, base_ns: i64| v.abs_diff(base_ns) as f64 / SEC as f64;
    let mut values = Builder::default();
    let mut some = [0.0; CHUNK];
    let gaps = ns.iter().fold(false, |any, v| any | (*v == i64::MIN));
    if !gaps && !time::falls(&ns) {
        let base_ns = base(ns.first().map(|v| v.saturating_add(shift)));
        for part in ns.chunks(CHUNK) {
            some.iter_mut().zip(part).for_each(|(out, v)| *out = second(v.saturating_add(shift), base_ns));
            values.extend(&some[..part.len()]);
        }
        return Placed { values: values.finish(), base_ns, order: None, turned: false, jumps: Vec::new(), note: None };
    }

    if shift != 0 {
        let ns = Arc::make_mut(&mut ns).iter_mut();
        ns.filter(|v| **v != i64::MIN).for_each(|v| *v = v.saturating_add(shift));
    }
    // Its size is known, and there may not be room for a larger one.
    let mut keep: Vec<u32> = Vec::with_capacity(ns.len());
    keep.extend((0..ns.len() as u32).filter(|i| ns[*i as usize] != i64::MIN));
    let skipped = ns.len() - keep.len();
    let turned = keep.array_windows().any(|[a, b]| ns[*a as usize] > ns[*b as usize]);
    let (mut ordered, mut jumps, mut note) = (!turned, Vec::new(), None);
    if turned {
        let mut kept: Vec<i64> = keep.iter().map(|i| ns[*i as usize]).collect();
        if backwards.unwrap_or_else(|| time::choose(&kept, dated)) == Backwards::Continue {
            (jumps, note) = go_on(&mut kept);
            let ns = Arc::make_mut(&mut ns);
            keep.iter().zip(kept).for_each(|(i, v)| ns[*i as usize] = v);
            ordered = true;
        }
    }
    let at = |i: &u32| ns[*i as usize];
    if !ordered {
        keep.sort_by_key(at);
        note = Some("Rows were sorted by time".into());
    }
    if skipped > 0 {
        let more = format!("{skipped} rows without a valid time are left out");
        note = Some(note.map_or(more.clone(), |n| format!("{n}; {more}")));
    }
    let base_ns = base(keep.first().map(at));
    for part in keep.chunks(CHUNK) {
        some.iter_mut().zip(part).for_each(|(out, i)| *out = second(at(i), base_ns));
        values.extend(&some[..part.len()]);
    }
    let values = values.finish();
    let jumps = jumps.iter().map(|j| (values.at(j.row), j.by as f64 / SEC as f64)).collect();
    let order = (!ordered || skipped > 0).then_some(keep);
    Placed { values, base_ns, order, turned, jumps, note }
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
    par::map_some(t.columns.len(), t.rows * t.columns.len(), |i| {
        Stats::new(plain_values(&t.columns[i].data).map(|v| &**v))
    })
}

/// Updates the statistics after rows were added, of which `from` is the first.
pub fn extend_statistics(stats: &mut [Stats], t: &Table, from: usize) {
    for (s, c) in stats.iter_mut().zip(&t.columns) {
        if let Some(v) = plain_values(&c.data) {
            s.extend(v, from);
        }
    }
}

/// Lets the time go on wherever a clock was set back, and tells so.
pub fn go_on(ns: &mut [i64]) -> (Vec<time::Jump>, Option<String>) {
    let step = median(ns.len(), |i| ns[i].abs_diff(ns[0]) as f64 / SEC as f64);
    let jumps = time::go_on(ns, (step * SEC as f64) as i64);
    let note = jumps.first().map(|first| {
        let by = duration((first.by as f64 / SEC as f64).round());
        match jumps.len() {
            1 => format!("The clock was set back by {by}; time goes on there"),
            n => format!("The clock was set back {n} times, first by {by}; time goes on there"),
        }
    });
    (jumps, note)
}
