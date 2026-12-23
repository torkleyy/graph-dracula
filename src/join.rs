//! Puts the rows of several tables on one timeline. Columns go by their names.

use crate::{
    csv::{Column, Data, Table},
    doc::{self, Range},
    par, series,
    time::{self, Backwards, Stamp},
};
use std::{collections::HashMap, sync::Arc};

/// Text with more distinct values is not plotted.
const MAX_LABELS: usize = 1 << 16;

/// What the rows of a table are ordered by.
pub enum Axis {
    /// Nanoseconds since the epoch; `i64::MIN` where empty.
    Times(Vec<i64>),
    /// A column with numbers that rise, such as the seconds since the start.
    Rising(String),
    Other,
}

pub struct Joined {
    pub table: Table,
    /// Columns whose rows lie between those of files without them. Their empty cells say nothing.
    pub patchy: Vec<bool>,
    pub notes: Vec<String>,
}

/// Where the rows of a table go, and what is added to a column that starts over.
struct Place {
    rows: Vec<u32>,
    shift: f64,
    range: Option<(i64, i64)>,
}

/// `x` is the column for the x axis, if a config names one. There has to be at least one table.
pub fn join(mut named: Vec<(String, Table)>, x: Option<&str>) -> Joined {
    let mut axes = par::map(named.len(), |i| doc::axis_of(&named[i].1, x));
    let mut notes = Vec::new();
    if axes.iter().any(|a| matches!(a, Axis::Times(_))) {
        for i in (0..named.len()).rev().filter(|i| !matches!(axes[*i], Axis::Times(_))).collect::<Vec<_>>() {
            notes.push(format!("{} is left out, since it has no times", named.remove(i).0));
            axes.remove(i);
        }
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

    let mut index: HashMap<&str, usize> = HashMap::new();
    let mut found: Vec<Vec<Option<&Column>>> = Vec::new();
    for (k, t) in tables.iter().enumerate() {
        for c in &t.columns {
            let i = *index.entry(&c.name).or_insert_with(|| {
                found.push(vec![None; tables.len()]);
                found.len() - 1
            });
            found[i][k] = Some(c);
        }
    }
    let columns = par::map(found.len(), |i| {
        let shifted = found[i].iter().flatten().next().is_some_and(|c| Some(c.name.as_str()) == restarting);
        stack(&found[i], &places, rows, shifted)
    });
    let overlap = |a: usize, b: usize| {
        let (Some(a), Some(b)) = (places[a].range, places[b].range) else { return false };
        a.0 <= b.1 && b.0 <= a.1
    };
    let patchy = |of: &Vec<Option<&Column>>| {
        let (with, without): (Vec<usize>, Vec<usize>) = (0..of.len()).partition(|k| of[*k].is_some());
        with.iter().any(|a| without.iter().any(|b| overlap(*a, *b)))
    };
    let patchy = found.iter().map(patchy).collect();
    drop(found);
    let mut table = tables.into_iter().next().expect("a table");
    (table.columns, table.rows) = (columns, rows);
    Joined { table, patchy, notes }
}

fn range(a: &Axis) -> Option<(i64, i64)> {
    let Axis::Times(ns) = a else { return None };
    let valid = || ns.iter().copied().filter(|t| *t != i64::MIN);
    valid().min().zip(valid().max())
}

/// Finds a row for each row of the tables. Those of different files with the same time become one.
fn place(tables: &[Table], axes: &[Axis]) -> (Vec<Place>, usize) {
    let ranges: Vec<_> = axes.iter().map(range).collect();
    let mut last = i64::MIN;
    let mut overlap = false;
    for r in ranges.iter().flatten() {
        overlap |= r.0 <= last;
        last = last.max(r.1);
    }
    // Rows after a clock was set back must stay behind the others of their file.
    let set_back = |a: &Axis| {
        let Axis::Times(ns) = a else { return false };
        let valid: Vec<i64> = ns.iter().copied().filter(|t| *t != i64::MIN).collect();
        !valid.is_sorted() && time::choose(&valid, true) == Backwards::Continue
    };
    if overlap && !axes.iter().any(set_back) {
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
    let (from, to): Range = (*v.iter().find(|v| v.is_finite())?, *v.iter().rev().find(|v| v.is_finite())?);
    Some((from, to, doc::median_step(v)))
}

fn merge(axes: &[Axis], ranges: Vec<Option<(i64, i64)>>) -> (Vec<Place>, usize) {
    let mut all: Vec<(i64, u32, u32)> = Vec::new();
    let mut places = Vec::new();
    for ((k, a), range) in axes.iter().enumerate().zip(ranges) {
        let Axis::Times(ns) = a else { continue };
        all.extend(ns.iter().enumerate().map(|(row, t)| (*t, k as u32, row as u32)));
        places.push(Place { rows: vec![0; ns.len()], shift: 0.0, range });
    }
    all.sort_unstable();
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
        Data::Number(Arc::new(out))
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
        for (i, row) in p.rows.iter().enumerate().filter(|(i, _)| !v[*i].is_nan()) {
            out[*row as usize] = c.exact.as_ref().map_or_else(|| series::register(v[i]), |e| e[i]);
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
                    out[*row as usize] = new[*v as usize];
                }
            }
            Data::Number(v) => {
                let mut last = (f64::NAN, 0.0);
                for (v, row) in v.iter().zip(&p.rows).filter(|(v, _)| !v.is_nan()) {
                    if *v != last.0 {
                        last = (*v, code(&v.to_string()) as f64);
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
    Data::Text { codes: Arc::new(out), labels: Arc::new(labels) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::csv;

    fn joined(files: &[&str]) -> Joined {
        let load = |(i, f): (usize, &&str)| (format!("{i}.csv"), csv::load(f.as_bytes(), &Default::default()).unwrap());
        join(files.iter().enumerate().map(load).collect(), None)
    }

    fn numbers(j: &Joined, name: &str) -> Vec<Option<f64>> {
        let c = j.table.columns.iter().find(|c| c.name == name).unwrap();
        let (Data::Number(v) | Data::Text { codes: v, .. }) = &c.data else { panic!("{name}") };
        v.iter().map(|v| Some(*v).filter(|v| !v.is_nan())).collect()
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
        assert!(j.patchy.iter().all(|p| !p) && j.notes.is_empty());
    }

    #[test]
    fn rows_of_the_same_time_become_one() {
        let j = joined(&[
            "time,a\n2025-01-01 00:00:00,1\n2025-01-01 00:00:02,2\n2025-01-01 00:00:02,3\n2025-01-01 00:00:03,4\n",
            "time,b\n2025-01-01 00:00:01,10\n2025-01-01 00:00:02,20\n",
        ]);
        assert_eq!(numbers(&j, "a"), [Some(1.0), None, Some(2.0), Some(3.0), Some(4.0)]);
        assert_eq!(numbers(&j, "b"), [None, Some(10.0), Some(20.0), None, None]);
        assert_eq!(j.patchy, [false, true, true]);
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
