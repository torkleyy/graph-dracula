//! Lines that arrive one after another, such as those from a serial port.
//!
//! They are kept as the text of a CSV file, so all that works for files works for them, too: new lines only add rows to
//! the table, and whenever they show that it looks different, the text is read as a whole again.

use crate::{
    csv::{self, Column, Data, Overrides, Table, is_null, is_typed, number},
    formats,
    time::{Order, SEC, Stamp, fields},
};
use std::{collections::HashMap, io, sync::Arc};

/// The column with the times at which the rows arrived, which is the last one of the table.
const RECEIVED: &str = "Received";
/// After this many rows, what the columns are is settled unless a value does not fit. Before, it is looked at again
/// each time that there are twice as many.
const SETTLED: usize = 4096;
/// After this many lines with values it is settled whether they come with names.
const DECIDED: usize = 64;
/// More names than this are no columns.
const MOST_COLUMNS: usize = 1000;
/// Lines that arrive together are spread over the time since the last ones, if that is no more than this.
const TOGETHER: i64 = SEC / 10;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Form {
    Unknown,
    /// Values as in a CSV file, maybe with a header.
    Cells,
    /// Lines such as `temp:21.5,hum:40` or a JSON object, which are rewritten as cells.
    Named,
}

pub struct Lines {
    how: Overrides,
    form: Form,
    /// Lines that had values with names and without, as long as that is not decided.
    votes: (usize, usize),
    text: Vec<u8>,
    /// When each line arrived, in nanoseconds of UTC.
    received: Vec<i64>,
    /// When something arrived last, whether it was a row or not.
    last: i64,
    /// The columns of lines with names.
    names: Vec<String>,
    columns: HashMap<Vec<u8>, usize>,
    /// The lines above the first row. A device that restarts sends them again.
    head: Vec<Vec<u8>>,
    /// The separator and number of columns, and the decimal separator if there is only one column, of numbers.
    shape: Option<(u8, usize, Option<u8>)>,
    /// There are numbers, but no line has said yet what they are.
    unnamed: bool,
    /// The bytes and lines that the table has.
    read: (usize, usize),
    anew: bool,
    /// The number of rows at which to look at everything again.
    look: usize,
    /// How many lines were left out as they are no rows, and the last one of them.
    pub odd: (usize, String),
    /// How many lines there were when they were saved.
    saved: usize,
}

impl Default for Lines {
    fn default() -> Self {
        Self {
            how: Overrides { lines: true, ..Default::default() },
            form: Form::Unknown,
            votes: (0, 0),
            text: Vec::new(),
            received: Vec::new(),
            last: i64::MIN,
            names: Vec::new(),
            columns: HashMap::new(),
            head: Vec::new(),
            shape: None,
            unnamed: false,
            read: (0, 0),
            anew: true,
            look: 0,
            odd: Default::default(),
            saved: 0,
        }
    }
}

impl Lines {
    /// Sets how the text is written, as a config says. Returns whether that is new.
    pub fn set(&mut self, how: &Overrides) -> bool {
        let how = Overrides { lines: true, ..how.clone() };
        let new = how != self.how;
        (self.how, self.anew) = (how, self.anew | new);
        new
    }

    /// Takes in whole lines that arrived at `at`.
    pub fn push(&mut self, at: i64, lines: &[u8]) {
        let lines = || lines.split(|b| *b == b'\n').filter(|l| !l.trim_ascii().is_empty());
        // The clock of the computer may have been set back.
        let at = at.max(self.last);
        let since = at.saturating_sub(self.last);
        let since = if since <= TOGETHER { since } else { 0 };
        let count = lines().count() as i64;
        for (i, line) in lines().enumerate() {
            self.line(at - since + (since as i128 * (i as i128 + 1) / count as i128) as i64, line);
        }
        self.last = at;
    }

    fn line(&mut self, at: i64, line: &[u8]) {
        if is_garbled(line) {
            return self.leave_out(line);
        }
        let mut values = Vec::new();
        let open = self.votes.0 + self.votes.1 < DECIDED;
        let named = (open || self.form == Form::Named)
            && named(line, &mut |name, value| values.push((name.to_vec(), value.to_vec())));
        if open {
            self.votes.0 += named as usize;
            self.votes.1 += (!named && is_row(line)) as usize;
            let form = match self.votes {
                (named, others) if named > others => Form::Named,
                (named, others) if named < others || self.form == Form::Unknown => Form::Cells,
                _ => self.form,
            };
            if form != self.form {
                // What came before was only a greeting.
                self.clear();
                self.form = form;
            }
        }
        match self.form {
            Form::Named if named => self.add_named(at, values),
            Form::Named if line.starts_with(b"#") => {}
            Form::Named => self.leave_out(line),
            _ => self.add_cells(at, line),
        }
    }

    fn clear(&mut self) {
        self.text.clear();
        self.received.clear();
        self.names.clear();
        self.columns.clear();
        self.head.clear();
        (self.shape, self.unnamed) = (None, false);
        (self.read, self.anew, self.saved) = ((0, 0), true, 0);
    }

    fn leave_out(&mut self, line: &[u8]) {
        self.odd.0 += 1;
        self.odd.1 = csv::text(&line[..line.len().min(400)]).chars().filter(|c| !c.is_control()).take(80).collect();
    }

    fn add_named(&mut self, at: i64, values: Vec<(Vec<u8>, Vec<u8>)>) {
        let mut row: Vec<Vec<u8>> = Vec::new();
        for (name, value) in values {
            let new = self.names.len();
            let column = match self.columns.get(&name) {
                Some(c) => *c,
                None if new >= MOST_COLUMNS => continue,
                None => {
                    self.names.push(csv::text(&name));
                    self.columns.insert(name, new);
                    self.anew = true;
                    new
                }
            };
            row.resize(row.len().max(column + 1), Vec::new());
            row[column] = value;
        }
        for (i, value) in row.iter().enumerate() {
            if i > 0 {
                self.text.push(b',');
            }
            write_cell(&mut self.text, value, b',', i == 0);
        }
        if !row.is_empty() {
            self.text.push(b'\n');
            self.received.push(at);
        }
    }

    fn add_cells(&mut self, at: i64, line: &[u8]) {
        // A header may look like a comment, but only above everything else.
        let comment = line.starts_with(b"#") && !self.text.split(|b| *b == b'\n').all(|l| matches!(l, [] | [b'#', ..]));
        if comment || self.head.iter().any(|h| h == line) {
            return;
        }
        let odd = match self.shape {
            Some((b' ', ..)) | None => false,
            Some((delimiter, 2.., _)) => !line.contains(&delimiter),
            Some((_, _, Some(decimal))) => number(line.trim_ascii(), decimal).is_none() && !is_null(line.trim_ascii()),
            _ => false,
        };
        if odd {
            return self.leave_out(line);
        }
        if let Some((delimiter, columns, _)) = self.shape
            && self.unnamed
            && is_header(line, delimiter, columns)
        {
            // The device was running already. Now it has started again, and says what it sends.
            self.text.splice(0..0, [line, b"\n"].concat());
            self.received.insert(0, self.received[0]);
            self.saved += (self.saved > 0) as usize;
            (self.unnamed, self.anew) = (false, true);
            return;
        }
        self.text.extend_from_slice(line);
        self.text.push(b'\n');
        self.received.push(at);
    }

    /// Whether the table is not only shorter than it should be, but has to be read again with `table`.
    pub fn is_stale(&self) -> bool {
        let (bytes, lines) = self.read;
        let rows = self.received.len() - self.head.len().min(self.received.len());
        // Reading all is faster than one line after another, as it uses all cores.
        let much = self.text.len() - bytes > (bytes / 2).max(1 << 20);
        !self.received.is_empty() && (self.anew || self.received.len() > lines && (rows >= self.look || much))
    }

    /// Makes `is_stale` true, as the table could not take the rows from `more`.
    pub fn start_over(&mut self) {
        self.anew = true;
    }

    /// All rows so far, or none as long as there are only headings.
    pub fn table(&mut self) -> Option<Table> {
        let mut t = match self.form {
            Form::Named => csv::load_named(&self.text, self.names.clone(), &self.how),
            _ => csv::load(&self.text, &self.how).ok()?,
        };
        let lines = self.received.len();
        let head = lines.checked_sub(t.rows).filter(|_| t.rows > 0)?;
        self.head = self.text.split(|b| *b == b'\n').take(head).map(<[u8]>::to_vec).collect();
        self.shape = t.format.as_ref().map(|f| {
            let number = matches!(t.columns[..], [Column { data: Data::Number(_), .. }]).then_some(f.decimal);
            (f.delimiter, t.columns.len(), number)
        });
        let numbers = t.columns.iter().any(|c| matches!(c.data, Data::Number(_)));
        self.unnamed = numbers && self.how.header.is_none() && t.format.as_ref().is_some_and(|f| !f.header);
        (self.read, self.anew) = ((self.text.len(), lines), false);
        self.look = if t.rows < SETTLED { t.rows * 2 } else { usize::MAX };
        let taken = |n: &str| t.columns.iter().any(|c| c.name == n);
        let names = (2..).map(|i| format!("{RECEIVED} ({i})"));
        let name = std::iter::once(RECEIVED.to_owned()).chain(names).find(|n| !taken(n)).unwrap();
        t.columns.push(received(name, self.received[head..].to_vec()));
        Some(t)
    }

    /// The rows that `table` does not have yet. None if there are none, or if it is stale.
    pub fn more(&mut self, table: &Table) -> Option<Table> {
        let ((bytes, lines), all) = (self.read, self.received.len());
        if self.is_stale() || lines == all {
            return None;
        }
        let last = table.columns.len() - 1;
        let more = table.more(&self.text[bytes..], last, &self.how).filter(|t| t.rows == all - lines);
        let Some(mut more) = more else {
            self.anew = true;
            return None;
        };
        more.columns.push(received(table.columns[last].name.clone(), self.received[lines..].to_vec()));
        self.read = (self.text.len(), all);
        Some(more)
    }

    /// Rows in each second, going by the last few.
    pub fn rate(&self, now: i64) -> f64 {
        const SPAN: i64 = 3;
        let from = self.received.partition_point(|t| *t < now - SPAN * SEC);
        // It may have begun only just now.
        let since = self.received.first().map_or(0, |t| now - t).clamp(SEC, SPAN * SEC);
        (self.received.len() - from) as f64 * SEC as f64 / since as f64
    }

    /// How long rows have been arriving that were not saved.
    pub fn unsaved(&self) -> i64 {
        let new = self.received.get(self.saved.max(self.head.len())..).unwrap_or_default();
        new.first().zip(new.last()).map_or(0, |(a, b)| b - a)
    }

    /// Writes all rows as a CSV file, beginning with when each one arrived. `offset` tells the minutes that the clock is
    /// ahead of UTC at a certain time.
    pub fn save(
        &mut self,
        table: &Table,
        out: &mut impl io::Write,
        mut offset: impl FnMut(i64) -> i32,
    ) -> io::Result<()> {
        let Some((delimiter, ..)) = self.shape else { return Ok(()) };
        let mut line = Vec::new();
        let (last, columns) = table.columns.split_last().expect("the column with the times");
        write_cell(&mut line, last.name.as_bytes(), delimiter, true);
        for c in columns {
            let name = c.unit.as_ref().map_or_else(|| c.name.clone(), |u| format!("{} [{u}]", c.name));
            line.push(delimiter);
            write_cell(&mut line, name.as_bytes(), delimiter, false);
        }
        line.push(b'\n');
        out.write_all(&line)?;
        let head = self.head.len();
        let rows = self.text.split_inclusive(|b| *b == b'\n').skip(head);
        for (row, at) in rows.zip(&self.received[head..]) {
            let ahead = offset(*at);
            let t = fields(at + ahead as i64 * 60 * SEC);
            let sign = if ahead < 0 { '-' } else { '+' };
            let (hours, minutes) = (ahead.abs() / 60, ahead.abs() % 60);
            write!(out, "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}", t.year, t.month, t.day, t.hour, t.min, t.sec)?;
            write!(out, ".{:06}{sign}{hours:02}:{minutes:02}", t.ns / 1000)?;
            out.write_all(&[delimiter])?;
            out.write_all(row)?;
        }
        out.flush()?;
        self.saved = self.received.len();
        Ok(())
    }
}

fn received(name: String, ns: Vec<i64>) -> Column {
    let data = Data::Time { ns: Arc::new(ns), stamp: Stamp::DateTime(Order::Dmy), offset: None };
    Column { name, unit: None, data, decimals: 0, bad: 0, hex: false, exact: None }
}

fn write_cell(out: &mut Vec<u8>, cell: &[u8], delimiter: u8, first: bool) {
    let special = |c: &u8| *c == delimiter || *c == b'"' || *c < b' ';
    // A row must not look like a blank line or a comment.
    if !cell.iter().any(special) && !(first && matches!(cell, [] | [b'#', ..])) {
        out.extend_from_slice(cell);
        return;
    }
    out.push(b'"');
    for c in cell {
        match c {
            b'"' => out.extend(b"\"\""),
            0..b' ' => out.push(b' '),
            _ => out.push(*c),
        }
    }
    out.push(b'"');
}

/// Whether this is no text, as with a wrong baud rate.
fn is_garbled(line: &[u8]) -> bool {
    let strange = || line.iter().filter(|b| **b >= 0x80).count() * 3 > line.len();
    line.iter().any(|b| *b < b' ' && *b != b'\t') || std::str::from_utf8(line).is_err() && strange()
}

/// Whether at least half of the cells are numbers or times.
fn is_row(line: &[u8]) -> bool {
    let cells = line.split(|b| b",;\t ".contains(b)).filter(|c| !c.is_empty());
    let (mut typed, mut all) = (0, 0);
    for c in cells {
        typed += (is_typed(c, b'.') || is_typed(c, b',')) as usize;
        all += 1;
    }
    typed > 0 && typed * 2 >= all
}

/// Whether a line has a name for each column.
fn is_header(line: &[u8], delimiter: u8, columns: usize) -> bool {
    let is_name = |c: &[u8]| !c.trim_ascii().is_empty() && !is_typed(c, b'.') && !is_typed(c, b',');
    delimiter != b' ' && line.split(|b| *b == delimiter).filter(|c| is_name(c)).count() == columns
}

/// Whether a line has values, and not only names or a message.
pub fn is_data(line: &[u8]) -> bool {
    is_row(line) || named(line, &mut |_, _| {})
}

/// Passes the values of a line and their names to `each`. False if it is no such line.
fn named(line: &[u8], each: &mut impl FnMut(&[u8], &[u8])) -> bool {
    let line = line.trim_ascii();
    if line.starts_with(b"{") {
        return formats::fields(line, each);
    }
    let sign = |b: &u8| matches!(b, b':' | b'=');
    if !line.iter().any(sign) {
        return false;
    }
    let pair = |piece: &[u8]| -> Option<(Vec<u8>, Vec<u8>)> {
        let (name, value) = piece.split_at(piece.iter().position(sign)?);
        let (name, value) = (name.trim_ascii(), value[1..].trim_ascii());
        // The digits of a clock have no name.
        let named = name.iter().any(|b| b.is_ascii_alphabetic() || *b >= 0x80);
        (named && !value.is_empty()).then(|| (name.to_vec(), value.to_vec()))
    };
    let mut pairs = |pieces: Vec<&[u8]>| {
        let pieces = pieces.into_iter().filter(|p| !p.trim_ascii().is_empty());
        let Some(all) = pieces.map(pair).collect::<Option<Vec<_>>>() else { return false };
        let found = all.iter().any(|(_, v)| number(v, b'.').is_some());
        if found {
            all.iter().for_each(|(name, value)| each(name, value));
        }
        found
    };
    if b",;\t".iter().any(|d| line.contains(d) && pairs(line.split(|b| b == d).collect())) {
        return true;
    }
    // A value may stand apart from its name, as in `temp: 21.5 hum: 40`.
    let (mut pieces, mut from, mut open) = (Vec::new(), 0, true);
    for i in 0..line.len() {
        match line[i] {
            b' ' if !open => {
                pieces.push(&line[from..i]);
                (from, open) = (i + 1, true);
            }
            b' ' => {}
            c => open = sign(&c),
        }
    }
    pieces.push(&line[from..]);
    pairs(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds the lines one by one like the app does. Returns the table and how often all was read again.
    fn feed(l: &mut Lines, table: &mut Option<Table>, text: &str) -> usize {
        let mut whole = 0;
        for line in text.lines() {
            l.push(l.last.max(0) + SEC, line.as_bytes());
            if let Some(t) = table
                && let Some(more) = l.more(t)
            {
                t.extend(more);
            }
            if l.is_stale()
                && let Some(t) = l.table()
            {
                (*table, whole) = (Some(t), whole + 1);
            }
        }
        whole
    }

    fn fed(text: &str) -> (Lines, Table) {
        let (mut l, mut t) = (Lines::default(), None);
        feed(&mut l, &mut t, text);
        (l, t.unwrap())
    }

    fn names(t: &Table) -> Vec<&str> {
        t.columns.iter().map(|c| c.name.as_str()).collect()
    }

    fn numbers(t: &Table, c: usize) -> Vec<Option<f64>> {
        match &t.columns[c].data {
            Data::Number(v) | Data::Text { codes: v, .. } => v.iter().map(|v| (!v.is_nan()).then_some(*v)).collect(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn cells_with_and_without_a_header() {
        let (_, t) = fed("time,temp [°C]\n1,21.5\n2,22\n3,22.25");
        assert_eq!((names(&t), t.rows), (vec!["time", "temp", "Received"], 3));
        assert_eq!((t.columns[1].unit.as_deref(), t.columns[1].decimals), (Some("°C"), 2));
        assert_eq!(numbers(&t, 1), [Some(21.5), Some(22.0), Some(22.25)]);
        let Data::Time { ns, .. } = &t.columns[2].data else { panic!() };
        assert_eq!(**ns, [2 * SEC, 3 * SEC, 4 * SEC]);
        let (_, t) = fed("1;2,5\n2;3,5");
        assert_eq!((names(&t), numbers(&t, 1)), (vec!["Column 1", "Column 2", "Received"], vec![Some(2.5), Some(3.5)]));
        let (l, t) = fed("21.5\n22\nready\n23\n");
        assert_eq!((numbers(&t, 0).len(), l.odd), (3, (1, "ready".to_owned())));
    }

    #[test]
    fn a_device_that_restarts() {
        let start = "Booting v1.2\nWiFi connected\nms,temp\n";
        let (l, t) = fed(&format!("{start}10,1\n20,2\nlow memory\n30,3\n{start}10,4\n# note\n20,5"));
        assert_eq!((names(&t), numbers(&t, 1).len()), (vec!["ms", "temp", "Received"], 5));
        assert_eq!(l.odd, (1, "low memory".to_owned()));
    }

    #[test]
    fn a_header_that_comes_late() {
        let (l, t) = fed("10,1,on\n20,2,off\n30,3,on\nBooting\nms,temp,fan\n10,4,on\n20,5,off");
        assert_eq!((names(&t), t.rows), (vec!["ms", "temp", "fan", "Received"], 5));
        assert_eq!((numbers(&t, 1)[3], l.odd.0), (Some(4.0), 1));
        let Data::Time { ns, .. } = &t.columns[3].data else { panic!() };
        assert_eq!(**ns, [SEC, 2 * SEC, 3 * SEC, 6 * SEC, 7 * SEC]);
        // An empty cell is no name.
        assert_eq!(fed("1,on\n2,off\n,off\n3,off").1.rows, 4);
    }

    #[test]
    fn rows_per_second() {
        let mut l = Lines::default();
        (0..500).for_each(|i| l.push(i * SEC / 100, b"1"));
        assert!((l.rate(5 * SEC) - 100.0).abs() < 1.0);
        assert_eq!(l.rate(60 * SEC), 0.0);
        let mut l = Lines::default();
        (0..150).for_each(|i| l.push(i * SEC / 100, b"1"));
        assert!((l.rate(SEC * 3 / 2) - 100.0).abs() < 1.0);
    }

    #[test]
    fn values_with_names() {
        let (_, t) = fed("hello\ntemp:21.5,hum:40\ntemp: 22 , hum: 41\nhum=42 temp=23\nlight: 7\ntemp: 24 hum: 43");
        assert_eq!(names(&t), ["temp", "hum", "light", "Received"]);
        assert_eq!(numbers(&t, 0), [Some(21.5), Some(22.0), Some(23.0), None, Some(24.0)]);
        assert_eq!(numbers(&t, 1), [Some(40.0), Some(41.0), Some(42.0), None, Some(43.0)]);
        assert_eq!(numbers(&t, 2), [None, None, None, Some(7.0), None]);
        let (_, t) = fed(
            "{\"motor\":{\"rpm\":10},\"on\":true,\"note\":\"a, \\\"b\\\"\\n#\"}\n{\"on\":false,\"motor\":{\"rpm\":null}}",
        );
        assert_eq!((names(&t), t.rows), (vec!["motor.rpm", "on", "note", "Received"], 2));
        assert_eq!((numbers(&t, 0), numbers(&t, 1)), (vec![Some(10.0), None], vec![Some(1.0), Some(0.0)]));
        assert!(matches!(&t.columns[2].data, Data::Text { labels, .. } if **labels == ["a, \"b\" #"]));
        // These have no names.
        for line in ["12:30:05,7", "2025-12-24T15:04:05", "IP: 192.168.1.5", "a:1,2", "{\"a\":1", "x"] {
            assert!(!named(line.as_bytes(), &mut |_, _| {}), "{line}");
        }
    }

    #[test]
    fn rows_are_added_like_reading_all() {
        let line = |i: u32| {
            let state = ["idle", "run", "\"stop, now\"", ""][(i / 40 % 4) as usize];
            let late = if i > 5000 { format!("{}", i % 9) } else { String::new() };
            let large = (1u64 << 60) + i as u64;
            let odd =
                if i == 3000 { "x\"".to_owned() } else { format!("{}.{}", i % 50, if i > 4500 { "125" } else { "5" }) };
            format!("{odd},{state},{late},{large},2025-01-01 00:{:02}:{:02}\n", i / 60 % 60, i % 60)
        };
        let text: String = (0..9000).map(line).collect();
        let (mut l, mut table) = (Lines::default(), None);
        let whole = feed(&mut l, &mut table, &format!("v,state,late,large,t\n{text}"));
        // At 1, 2, 4 … 4096 rows, for the third state at the latest, and for the first value of `late`.
        assert!((13..18).contains(&whole), "{whole}");
        let (t, new) = (table.unwrap(), l.table().unwrap());
        assert_eq!((t.rows, new.rows), (9000, 9000));
        for (c, n) in t.columns.iter().zip(&new.columns) {
            assert_eq!((&c.name, c.decimals, c.bad, &c.exact), (&n.name, n.decimals.max(c.decimals), n.bad, &n.exact));
            match (&c.data, &n.data) {
                (Data::Number(a), Data::Number(b)) => assert!(a.iter().zip(&**b).all(|(a, b)| a == b || a.is_nan())),
                (Data::Time { ns: a, .. }, Data::Time { ns: b, .. }) => assert_eq!(a, b),
                (Data::Text { codes: a, labels: x }, Data::Text { codes: b, labels: y }) => {
                    assert_eq!((x, a.len()), (y, b.len()));
                }
                _ => panic!("{} changed", c.name),
            }
        }
        assert!(t.columns[3].exact.is_some() && t.columns[0].decimals == 3);
    }

    #[test]
    fn times_of_arrival() {
        let mut l = Lines::default();
        l.push(100 * SEC, b"1\n2\n");
        l.push(100 * SEC + 40_000_000, b"3\n\n4\n5\n6\n");
        l.push(99 * SEC, b"7\n");
        l.push(200 * SEC, b"8\n9\n");
        let ms: Vec<i64> = l.received.iter().map(|t| t / 1_000_000 - 100_000).collect();
        assert_eq!(ms, [0, 0, 10, 20, 30, 40, 40, 100_000, 100_000]);
        assert_eq!((l.rate(200 * SEC), l.unsaved()), (2.0 / 3.0, 100 * SEC));
    }

    #[test]
    fn saved_rows_open_again() {
        for text in ["hi\na [V];b\n1,5;x\n2,5;\"y;z\"", "{\"a [V]\":1.5,\"b\":\"x\"}\n{\"b\":\"y;z\",\"a [V]\":2.5}"] {
            let (mut l, t) = fed(text);
            let mut out = Vec::new();
            l.save(&t, &mut out, |_| -90).unwrap();
            assert_eq!(l.unsaved(), 0);
            let back = csv::load(&out, &Overrides::default()).unwrap();
            assert_eq!((names(&back), back.rows), (vec!["Received", "a", "b"], 2), "{}", csv::text(&out));
            assert_eq!((back.columns[1].unit.as_deref(), numbers(&back, 1)), (Some("V"), vec![Some(1.5), Some(2.5)]));
            assert!(matches!(&back.columns[2].data, Data::Text { labels, .. } if **labels == ["x", "y;z"]));
            let (Data::Time { ns: a, offset, .. }, Data::Time { ns: b, .. }) =
                (&back.columns[0].data, &t.columns[2].data)
            else {
                panic!()
            };
            assert_eq!((a, offset), (b, &Some(-90)));
        }
    }

    #[test]
    fn noise_is_left_out() {
        let mut l = Lines::default();
        l.push(SEC, b"\xf8\x86\xe0\x80\n\x01\x02ab\n");
        assert!(l.table().is_none() && l.odd.0 == 2);
        l.push(2 * SEC, "1;2\n3;°\n".as_bytes());
        assert_eq!(l.table().unwrap().rows, 2);
    }
}
