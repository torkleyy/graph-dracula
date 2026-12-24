//! Puts the rows of several tables on one timeline. Columns go by their names.

use crate::{
    csv::{Column, Data, Table},
    par, series,
    time::{self, Backwards, Order, Stamp},
    timeline,
};
use std::{collections::HashMap, sync::Arc};

/// Text with more distinct values is not plotted.
const MAX_LABELS: usize = 1 << 16;

/// What the rows of a table are ordered by.
pub enum Axis {
    Times(Times),
    /// A column with numbers that rise, such as the seconds since the start.
    Rising(String),
    Other,
}

pub struct Times {
    /// Nanoseconds since the epoch; `i64::MIN` where empty.
    pub ns: Vec<i64>,
    pub offset: Option<i32>,
    /// The columns that they are from, and the nanoseconds in 1 if that has numbers.
    pub from: (Vec<usize>, Option<f64>),
}

pub struct Joined {
    pub table: Table,
    pub shares: Vec<Share>,
    pub notes: Vec<String>,
    /// How many tables were left out.
    pub without: usize,
}

/// What a column has of a joined table.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Share {
    /// Its rows lie between those of files without it. Their empty cells say nothing.
    pub patchy: bool,
    /// The rows of the files that have it.
    pub rows: usize,
}

/// Where the rows of a table go, and what is added to a column that starts over.
struct Place {
    rows: Vec<u32>,
    shift: f64,
    range: Option<(i64, i64)>,
}

/// `x` is the column for the x axis, if a config names one. There has to be at least one table.
pub fn join(mut named: Vec<(String, Table)>, x: Option<&str>, backwards: Option<Backwards>) -> Joined {
    let mut axes = par::map(named.len(), |i| timeline::axis_of(&named[i].1, x));
    let (mut notes, mut without) = (Vec::new(), 0);
    if axes.iter().any(|a| matches!(a, Axis::Times(_))) {
        for i in (0..named.len()).rev().filter(|i| !matches!(axes[*i], Axis::Times(_))).collect::<Vec<_>>() {
            notes.push(format!("{} is left out, since it has no times", named.remove(i).0));
            axes.remove(i);
        }
        without = notes.len();
        let corrected = backwards != Some(Backwards::Sort) && correct_clocks(&named, &mut axes, &mut notes);
        unify(&mut named, &mut axes, x, corrected);
        let start = |a: &Axis| range(a).map_or(i64::MAX, |r| r.0);
        let mut order: Vec<_> = named.into_iter().zip(axes).collect();
        order.sort_by_key(|(_, a)| start(a));
        (named, axes) = order.into_iter().unzip();
    }
    let tables: Vec<Table> = named.into_iter().map(|(_, t)| t).collect();
    let (places, rows) = place(&tables, &axes);
    let restarting = match axes.first() {
        Some(Axis::Rising(name)) => Some(name.as_str()),
        _ => None,
    };

    let mut index: HashMap<String, usize> = HashMap::new();
    let mut found: Vec<(String, Vec<Option<&Column>>)> = Vec::new();
    for (k, t) in tables.iter().enumerate() {
        for c in &t.columns {
            let unit = |i: usize| found[i].1.iter().flatten().find_map(|c| c.unit.as_ref());
            // The same quantity in another unit is no part of the same line.
            let name = match (index.get(&c.name).and_then(|i| unit(*i)), &c.unit) {
                (Some(a), Some(b)) if a != b => format!("{} [{b}]", c.name),
                _ => c.name.clone(),
            };
            let i = *index.entry(name).or_insert_with_key(|name| {
                found.push((name.clone(), vec![None; tables.len()]));
                found.len() - 1
            });
            found[i].1[k] = Some(c);
        }
    }
    let columns = par::map(found.len(), |i| {
        let (name, parts) = &found[i];
        Column { name: name.clone(), ..stack(parts, &places, rows, Some(name.as_str()) == restarting) }
    });
    let overlap = |a: usize, b: usize| {
        let (Some(a), Some(b)) = (places[a].range, places[b].range) else { return false };
        a.0 <= b.1 && b.0 <= a.1
    };
    let share = |(_, of): &(String, Vec<Option<&Column>>)| {
        let (with, without): (Vec<usize>, Vec<usize>) = (0..of.len()).partition(|k| of[*k].is_some());
        let patchy = with.iter().any(|a| without.iter().any(|b| overlap(*a, *b)));
        Share { patchy, rows: with.iter().map(|k| tables[*k].rows).sum::<usize>().min(rows) }
    };
    let shares = found.iter().map(share).collect();
    drop(found);
    let mut table = tables.into_iter().next().expect("a table");
    (table.columns, table.rows) = (columns, rows);
    Joined { table, shares, notes, without }
}

fn range(a: &Axis) -> Option<(i64, i64)> {
    let Axis::Times(t) = a else { return None };
    let valid = || t.ns.iter().copied().filter(|t| *t != i64::MIN);
    valid().min().zip(valid().max())
}

fn overlap(axes: &[Axis]) -> bool {
    let mut ranges: Vec<_> = axes.iter().filter_map(range).collect();
    ranges.sort_unstable();
    let mut last = i64::MIN;
    ranges.iter().any(|r| {
        let overlaps = r.0 <= last;
        last = last.max(r.1);
        overlaps
    })
}

fn is_set_back(a: &Axis) -> bool {
    let Axis::Times(t) = a else { return false };
    let valid: Vec<i64> = t.ns.iter().copied().filter(|t| *t != i64::MIN).collect();
    !valid.is_sorted() && time::choose(&valid, true) == Backwards::Continue
}

/// Devices that log side by side have a clock each, so one that was set back says nothing about the others.
/// Files with the same columns are from one device, where all that follows is late as well.
fn correct_clocks(named: &[(String, Table)], axes: &mut [Axis], notes: &mut Vec<String>) -> bool {
    let columns = |t: &Table| {
        let mut names: Vec<String> = t.columns.iter().map(|c| c.name.clone()).collect();
        names.sort();
        names
    };
    let one_device = named.windows(2).all(|w| columns(&w[0].1) == columns(&w[1].1));
    if one_device || !overlap(axes) {
        return false;
    }
    let mut corrected = false;
    for ((name, _), a) in named.iter().zip(axes).filter(|(_, a)| is_set_back(a)) {
        let Axis::Times(t) = a else { continue };
        let keep: Vec<usize> = (0..t.ns.len()).filter(|i| t.ns[*i] != i64::MIN).collect();
        let mut kept: Vec<i64> = keep.iter().map(|i| t.ns[*i]).collect();
        let (_, note) = timeline::go_on(&mut kept);
        keep.iter().zip(kept).for_each(|(i, ns)| t.ns[*i] = ns);
        notes.extend(note.map(|note| format!("{name}: {note}")));
        corrected = true;
    }
    corrected
}

/// Gives the tables one column for the time, unless they have the same one already.
fn unify(named: &mut [(String, Table)], axes: &mut [Axis], x: Option<&str>, corrected: bool) {
    let source = |t: &Table, a: &Axis| {
        let Axis::Times(times) = a else { return (Vec::new(), None) };
        (times.from.0.iter().map(|i| t.columns[*i].name.clone()).collect::<Vec<_>>(), times.from.1)
    };
    let sources: Vec<_> = named.iter().zip(&*axes).map(|((_, t), a)| source(t, a)).collect();
    if !corrected && sources.windows(2).all(|w| w[0] == w[1]) {
        return;
    }
    let mut names: Vec<String> = sources.iter().map(|s| s.0.join(" ")).collect();
    names.sort_by_key(|n| (Some(n.as_str()) != x, !timeline::names_time(n)));
    names.extend((1..).map(|n| format!("time {n}")).take(named.len() + 1));
    // Something else may go by that name in another file.
    let taken = |name: &String| {
        named.iter().zip(&sources).any(|((_, t), s)| t.columns.iter().any(|c| c.name == *name && !s.0.contains(name)))
    };
    let name = names.iter().find(|n| !taken(n)).unwrap_or(&names[0]).clone();
    for ((_, t), a) in named.iter_mut().zip(axes) {
        let Axis::Times(times) = a else { continue };
        let stamp = times.from.0.iter().find_map(|i| match t.columns[*i].data {
            Data::Time { stamp, .. } if stamp != Stamp::Clock => Some(stamp),
            _ => None,
        });
        let data = Data::Time {
            ns: Arc::new(times.ns.clone()),
            stamp: stamp.unwrap_or(Stamp::DateTime(Order::Ymd)),
            offset: times.offset,
        };
        let bad = times.from.0.iter().map(|i| t.columns[*i].bad).sum();
        let mut i = 0..;
        t.columns.retain(|_| !times.from.0.contains(&i.next().expect("a number")));
        // In front, where it wins over others that are as good.
        t.columns.insert(0, Column { name: name.clone(), unit: None, data, decimals: 0, bad, hex: false, exact: None });
        times.from = (vec![0], None);
    }
}

/// Finds a row for each row of the tables. Those of different files with the same time become one.
fn place(tables: &[Table], axes: &[Axis]) -> (Vec<Place>, usize) {
    let ranges: Vec<_> = axes.iter().map(range).collect();
    // Rows after a clock was set back must stay behind the others of their file.
    if overlap(axes) && !axes.iter().any(is_set_back) {
        return merge(axes, ranges);
    }
    let (mut next, mut end) = (0u32, f64::NEG_INFINITY);
    let mut places = Vec::new();
    for ((t, a), range) in tables.iter().zip(axes).zip(ranges) {
        let mut shift = 0.0;
        if let Some((from, to, step)) = rising(t, a, &axes[0]) {
            shift = if from <= end { end + step - from } else { 0.0 };
            end = to + shift;
        }
        places.push(Place { rows: (next..next + t.rows as u32).collect(), shift, range });
        next += t.rows as u32;
    }
    (places, next as usize)
}

/// Where the numbers on the x axis start and end, and their usual distance.
fn rising(t: &Table, a: &Axis, first: &Axis) -> Option<(f64, f64, f64)> {
    let (Axis::Rising(name), Axis::Rising(wanted)) = (a, first) else { return None };
    let column = t.columns.iter().find(|c| c.name == *name && name == wanted)?;
    let Data::Number(v) = &column.data else { return None };
    let last = (0..v.len()).rev().map(|i| v.at(i)).find(|v| v.is_finite());
    let (from, to) = (v.iter().find(|v| v.is_finite())?, last?);
    Some((from, to, timeline::median_step(v)))
}

fn merge(axes: &[Axis], ranges: Vec<Option<(i64, i64)>>) -> (Vec<Place>, usize) {
    let mut all: Vec<(i64, u32, u32)> = Vec::new();
    let mut places = Vec::new();
    for ((k, a), range) in axes.iter().enumerate().zip(ranges) {
        let Axis::Times(Times { ns, .. }) = a else { continue };
        all.extend(ns.iter().enumerate().map(|(row, t)| (*t, k as u32, row as u32)));
        places.push(Place { rows: vec![0; ns.len()], shift: 0.0, range });
    }
    // The rows of each file mostly are in order already, which only the stable sort makes use of.
    all.sort();
    let mut next = 0;
    for same in all.chunk_by(|a, b| a.0 == b.0) {
        // A file may have several rows with the same time, which stay apart.
        let mut most = 0;
        for of_one in same.chunk_by(|a, b| a.1 == b.1) {
            for (n, (_, k, row)) in of_one.iter().enumerate() {
                places[*k as usize].rows[*row as usize] = next + n as u32;
            }
            most = most.max(of_one.len() as u32);
        }
        next += most;
    }
    (places, next as usize)
}

/// One column out of those with the same name. Where several files have a value, the last one counts.
fn stack(parts: &[Option<&Column>], places: &[Place], rows: usize, shifted: bool) -> Column {
    let present = || parts.iter().zip(places).filter_map(|(c, p)| Some(((*c)?, p)));
    let first = present().next().expect("a column").0;
    let has = |f: fn(&Data) -> bool| present().any(|(c, _)| f(&c.data));
    let numbers = has(|d| matches!(d, Data::Number(_)));
    let texts = has(|d| matches!(d, Data::Text { .. }));
    let mut lost = 0;
    let data = if has(|d| matches!(d, Data::Time { .. })) {
        stack_times(present(), rows, &mut lost)
    } else if has(|d| matches!(d, Data::Prose)) {
        Data::Prose
    } else if texts {
        stack_texts(present(), rows)
    } else if numbers {
        let mut out = vec![f64::NAN; rows];
        for (c, p) in present() {
            let Data::Number(v) = &c.data else { continue };
            let shift = if shifted { p.shift } else { 0.0 };
            for (v, row) in v.iter().zip(&p.rows).filter(|(v, _)| !v.is_nan()) {
                out[*row as usize] = v + shift;
            }
        }
        Data::Number(Arc::new(out.into()))
    } else {
        Data::Empty
    };
    let exact = matches!(data, Data::Number(_)) && !shifted && present().any(|(c, _)| c.exact.is_some());
    Column {
        name: first.name.clone(),
        unit: present().find_map(|(c, _)| c.unit.clone()),
        data,
        decimals: present().map(|(c, _)| c.decimals).max().unwrap_or(0),
        bad: present().map(|(c, _)| c.bad).sum::<usize>() + lost,
        hex: present().any(|(c, _)| c.hex),
        exact: exact.then(|| Arc::new(stack_exact(present(), rows))),
    }
}

fn stack_exact<'a>(parts: impl Iterator<Item = (&'a Column, &'a Place)>, rows: usize) -> Vec<u64> {
    let mut out = vec![0; rows];
    for (c, p) in parts {
        let Data::Number(v) = &c.data else { continue };
        for (i, (row, v)) in p.rows.iter().zip(v.iter()).enumerate().filter(|(_, (_, v))| !v.is_nan()) {
            out[*row as usize] = c.exact.as_ref().map_or_else(|| series::register(v), |e| e[i]);
        }
    }
    out
}

fn stack_times<'a>(parts: impl Iterator<Item = (&'a Column, &'a Place)>, rows: usize, lost: &mut usize) -> Data {
    let mut out = vec![i64::MIN; rows];
    let mut kind: Option<(Stamp, Option<i32>)> = None;
    for (c, p) in parts {
        match &c.data {
            // A time of day says nothing next to dates.
            Data::Time { ns, stamp, offset }
                if kind.is_none_or(|(s, _)| (s == Stamp::Clock) == (*stamp == Stamp::Clock)) =>
            {
                kind = Some(kind.map_or((*stamp, *offset), |(s, o)| (s, o.or(*offset))));
                for (t, row) in ns.iter().zip(&p.rows).filter(|(t, _)| **t != i64::MIN) {
                    out[*row as usize] = *t;
                }
            }
            Data::Empty => {}
            _ => *lost += p.rows.len(),
        }
    }
    let (stamp, offset) = kind.unwrap_or((Stamp::Clock, None));
    Data::Time { ns: Arc::new(out), stamp, offset }
}

/// Numbers among the texts become texts as well.
fn stack_texts<'a>(parts: impl Iterator<Item = (&'a Column, &'a Place)>, rows: usize) -> Data {
    let mut out = vec![f64::NAN; rows];
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut labels: Vec<String> = Vec::new();
    let mut code = |label: &str| {
        index.get(label).copied().unwrap_or_else(|| {
            labels.push(label.to_owned());
            index.insert(label.to_owned(), labels.len() - 1);
            labels.len() - 1
        })
    };
    for (c, p) in parts {
        match &c.data {
            Data::Text { codes, labels } => {
                let new: Vec<f64> = labels.iter().map(|l| code(l) as f64).collect();
                for (v, row) in codes.iter().zip(&p.rows).filter(|(v, _)| !v.is_nan()) {
                    out[*row as usize] = new[v as usize];
                }
            }
            Data::Number(v) => {
                let mut last = (f64::NAN, 0.0);
                for (v, row) in v.iter().zip(&p.rows).filter(|(v, _)| !v.is_nan()) {
                    if v != last.0 {
                        last = (v, code(&v.to_string()) as f64);
                    }
                    out[*row as usize] = last.1;
                }
            }
            _ => {}
        }
    }
    if labels.len() > MAX_LABELS {
        return Data::Prose;
    }
    Data::Text { codes: Arc::new(out.into()), labels: Arc::new(labels) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{csv, time::SEC};

    fn joined(files: &[&str]) -> Joined {
        let load = |(i, f): (usize, &&str)| (format!("{i}.csv"), csv::load(f.as_bytes(), &Default::default()).unwrap());
        join(files.iter().enumerate().map(load).collect(), None, None)
    }

    fn numbers(j: &Joined, name: &str) -> Vec<Option<f64>> {
        let c = j.table.columns.iter().find(|c| c.name == name).unwrap();
        let (Data::Number(v) | Data::Text { codes: v, .. }) = &c.data else { panic!("{name}") };
        v.iter().map(|v| Some(v).filter(|v| !v.is_nan())).collect()
    }

    #[test]
    fn files_follow_each_other_in_time() {
        let j = joined(&[
            "time,v,mode\n2025-01-02 00:00:00,3,ON\n2025-01-02 00:00:01,4,OFF\n",
            "mode,time,w\nOFF,2025-01-01 00:00:00,8\nOFF,2025-01-01 00:00:01,9\n",
        ]);
        assert_eq!(j.table.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["mode", "time", "w", "v"]);
        assert_eq!(numbers(&j, "v"), [None, None, Some(3.0), Some(4.0)]);
        // The labels are numbered anew.
        assert_eq!(numbers(&j, "mode"), [Some(0.0), Some(0.0), Some(1.0), Some(0.0)]);
        // Nothing lies between the rows of a file, so what is empty is empty.
        assert!(j.shares.iter().all(|s| !s.patchy) && j.notes.is_empty());
    }

    #[test]
    fn rows_of_the_same_time_become_one() {
        let j = joined(&[
            "time,a\n2025-01-01 00:00:00,1\n2025-01-01 00:00:02,2\n2025-01-01 00:00:02,3\n2025-01-01 00:00:03,4\n",
            "time,b\n2025-01-01 00:00:01,10\n2025-01-01 00:00:02,20\n",
        ]);
        assert_eq!(numbers(&j, "a"), [Some(1.0), None, Some(2.0), Some(3.0), Some(4.0)]);
        assert_eq!(numbers(&j, "b"), [None, Some(10.0), Some(20.0), None, None]);
        assert_eq!(j.shares.iter().map(|s| (s.patchy, s.rows)).collect::<Vec<_>>(), [(false, 5), (true, 4), (true, 2)]);
        // Exports that overlap.
        let day = |from: i32| (from..from + 5).map(|s| format!("2025-01-01 00:00:0{s},{s}\n")).collect::<String>();
        let j = joined(&[&format!("time,a\n{}", day(0)), &format!("time,a\n{}", day(3))]);
        assert_eq!(numbers(&j, "a"), (0..8).map(|v| Some(v as f64)).collect::<Vec<_>>());
    }

    #[test]
    fn times_that_start_over_go_on() {
        let j = joined(&["time_s,v\n0,1\n1,2\n2,3\n", "time_s,v\n0,4\n1,5\n"]);
        assert_eq!(numbers(&j, "time_s"), [0.0, 1.0, 2.0, 3.0, 4.0].map(Some));
        assert_eq!(numbers(&j, "v"), [1.0, 2.0, 3.0, 4.0, 5.0].map(Some));
    }

    #[test]
    fn times_go_by_different_names_and_formats() {
        let time = |j: &Joined, name: &str| {
            let c = j.table.columns.iter().find(|c| c.name == name).unwrap();
            let Data::Time { ns, .. } = &c.data else { panic!("{name}") };
            ns.iter().map(|t| t / SEC - 1_735_689_600).collect::<Vec<_>>()
        };
        let iso = "time,u\n2025-01-01 00:00:00,1\n2025-01-01 00:00:02,2\n";
        for (other, scale) in [("timestamp,i", 1), ("time,i", 1), ("time,i", 1000), ("Date,Time,i", 0)] {
            let row = |s: i64| match scale {
                0 => format!("2025-01-01,00:00:0{s},{s}\n"),
                k => format!("{},{s}\n", (1_735_689_600 + s) * k),
            };
            let j = joined(&[iso, &format!("{other}\n{}{}", row(1), row(3))]);
            assert_eq!(time(&j, "time"), [0, 1, 2, 3], "{other}");
            assert_eq!(numbers(&j, "i"), [None, Some(1.0), None, Some(3.0)]);
            assert_eq!(j.table.columns.len(), 3);
        }
        // Another column may have that name.
        let j = joined(&["timestamp,time\n2025-01-01 00:00:00,7\n2025-01-01 00:00:02,8\n", iso]);
        assert_eq!(numbers(&j, "time"), [7.0, 8.0].map(Some));
        assert_eq!((time(&j, "timestamp"), numbers(&j, "u")), (vec![0, 2], vec![Some(1.0), Some(2.0)]));
    }

    #[test]
    fn a_clock_that_was_set_back_does_not_move_other_devices() {
        let at = |s: i64| format!("2025-01-01 {:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60);
        let file = |name: &str, times: &mut dyn Iterator<Item = i64>| {
            times.fold(format!("time,{name}\n"), |all, s| all + &format!("{},{s}\n", at(s)))
        };
        let steady = file("a", &mut (0..600).map(|n| 36_000 + n * 10));
        let jump = |n: i64| 36_000 + n * 10 - if n < 300 { 0 } else { 1800 };
        let j = joined(&[&steady, &file("b", &mut (0..600).map(jump))]);
        // Both take one hour and 40 minutes, so they share their rows.
        assert_eq!(j.table.rows, 600);
        assert_eq!(numbers(&j, "b")[599], Some(jump(599) as f64));
        assert!(j.notes.len() == 1 && j.notes[0].starts_with("1.csv: The clock was set back by"), "{:?}", j.notes);
        // One device goes on in the next file with the clock that was set back.
        let next = file("b", &mut (600..700).map(jump));
        let j = joined(&[&file("b", &mut (0..600).map(jump)), &next]);
        assert_eq!((j.table.rows, j.notes.len()), (700, 0));
    }

    #[test]
    fn a_quantity_in_another_unit_stays_apart() {
        let j = joined(&[
            "time,t [°C]\n2025-01-01 00:00:00,20\n2025-01-01 00:00:01,21\n",
            "time,t [°F]\n2025-01-01 00:00:00,68\n2025-01-01 00:00:01,70\n",
        ]);
        let columns: Vec<_> = j.table.columns.iter().map(|c| (c.name.as_str(), c.unit.as_deref())).collect();
        assert_eq!(columns, [("time", None), ("t", Some("°C")), ("t [°F]", Some("°F"))]);
    }

    #[test]
    fn columns_of_different_kinds() {
        let j = joined(&[
            "time,s,e\n2025-01-01 00:00:00,1,\n2025-01-01 00:00:01,2,\n",
            "time,s,e\n2025-01-02 00:00:00,off,5\n2025-01-02 00:00:01,2,6\n",
        ]);
        let Data::Text { labels, .. } = &j.table.columns[1].data else { panic!() };
        assert_eq!(**labels, ["1", "2", "off"]);
        assert_eq!(numbers(&j, "s"), [0.0, 1.0, 2.0, 1.0].map(Some));
        assert_eq!(numbers(&j, "e"), [None, None, Some(5.0), Some(6.0)]);
        let j = joined(&["time,v\n2025-01-01 00:00:00,1\n2025-01-01 00:00:01,2\n", "name,v\na,1\nb,5\n"]);
        assert_eq!(
            (j.table.rows, j.notes.as_slice()),
            (2, &["1.csv is left out, since it has no times".to_owned()][..])
        );
    }
}
