//! Lines that arrive one after another, such as those from a serial port.
//!
//! They are kept as the text of a CSV file, so all that works for files works for them, too: new lines only add rows to
//! the table, and whenever they show that it looks different, the text is read as a whole again.

use crate::{
    csv::{self, Column, Data, Overrides, Table, cells, is_null, is_stamp, is_typed, number},
    formats,
    marks::find,
    time::{Order, SEC, Stamp, fields},
};
use std::{collections::HashMap, io, sync::Arc};

/// The column with the times at which the rows arrived, which is the last one of the table.
const RECEIVED: &str = "Received";
/// After this many lines with values it is settled whether they come with names.
const DECIDED: usize = 64;
/// A line with more values than this is none, and neither is something longer than the other the name of a column.
const MOST_COLUMNS: usize = 1000;
const LONGEST_NAME: usize = 200;
/// The lines that are kept to look at them again, as long as it is not settled whether they come with names.
const RECENT: usize = 1000;
/// How the lines begin that each ESP32 and ESP8266 sends when it starts. Some look like values with names.
const BOOT: [&[u8]; 14] = [
    b"ets ",
    b"ESP-ROM:",
    b"rst:0x",
    b"configsip:",
    b"SPIWP:",
    b"clk_drv:",
    b"mode:DIO",
    b"mode:QIO",
    b"mode:DOUT",
    b"mode:QOUT",
    b"load:0x",
    b"load 0x",
    b"entry 0x",
    b"Saved PC:",
];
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

#[derive(Clone, Copy, PartialEq)]
enum Values {
    Numbers,
    Times,
    Others,
}

/// What the rows have in common, to tell them from messages.
struct Shape {
    delimiter: u8,
    decimal: u8,
    header: bool,
    /// What each column has.
    columns: Vec<Values>,
}

impl Shape {
    fn has_values(&self) -> bool {
        self.columns.iter().any(|c| *c != Values::Others)
    }

    /// Whether a line has a name for each column.
    fn names(&self, line: &[u8]) -> bool {
        let is_name = |c: &&[u8]| !is_null(c) && !is_typed(c, b'.') && !is_typed(c, b',');
        let cells = if self.columns.len() == 1 { vec![line.trim_ascii()] } else { cells(line, self.delimiter) };
        cells.len() == self.columns.len() && cells.iter().all(is_name)
    }

    /// Whether a line is a row: not every number in it may be something else.
    fn fits(&self, line: &[u8]) -> bool {
        let columns = self.columns.len();
        let values = |cells: &mut dyn Iterator<Item = &[u8]>| {
            let mut empty = true;
            for (cell, column) in cells.zip(&self.columns) {
                let fits = match column {
                    Values::Numbers => number(cell, self.decimal).is_some(),
                    Values::Times => is_stamp(cell),
                    Values::Others => continue,
                };
                if fits {
                    return true;
                }
                empty &= is_null(cell);
            }
            empty
        };
        if self.delimiter == b' ' && columns > 1 {
            // Messages are separated by spaces, too, but hardly into as many pieces.
            let cells = cells(line, b' ');
            return cells.len() == columns && values(&mut cells.into_iter());
        }
        if columns > 1 && !line.contains(&self.delimiter) {
            return false;
        }
        if columns == 1 || line.contains(&b'"') {
            let cells = if columns == 1 { vec![line.trim_ascii()] } else { cells(line, self.delimiter) };
            return values(&mut cells.into_iter());
        }
        values(&mut line.split(|b| *b == self.delimiter).map(<[u8]>::trim_ascii))
    }
}

pub struct Lines {
    how: Overrides,
    form: Form,
    /// Lines that had values with names and without, as long as that is not decided.
    votes: (usize, usize),
    /// The last lines for just as long.
    recent: Vec<(i64, Vec<u8>)>,
    text: Vec<u8>,
    /// When each line arrived, in nanoseconds of UTC.
    received: Vec<i64>,
    /// When something arrived last, whether it was a row or not.
    last: i64,
    /// The memory for the values of a line.
    values: Named,
    /// The columns of lines with names.
    names: Vec<String>,
    /// The same as they are in the lines.
    keys: Vec<Vec<u8>>,
    columns: HashMap<Vec<u8>, usize>,
    /// The lines above the first row. A device that restarts sends them again.
    head: Vec<Vec<u8>>,
    shape: Option<Shape>,
    /// There are rows from before the shape was known.
    unchecked: bool,
    /// Lines that do not have the shape, how many of them have values, and how many of those it takes to doubt the shape
    /// instead of them.
    misfits: Vec<(i64, Vec<u8>)>,
    strange: usize,
    doubt: usize,
    /// What looked like a header is a value, as it came again and again.
    headless: bool,
    /// There are numbers, but no line has said yet what they are.
    unnamed: bool,
    /// The bytes and lines that the table has.
    read: (usize, usize),
    anew: bool,
    /// The number of rows at which to look at everything again.
    look: usize,
    /// How many lines were left out as they are no rows, and the last one of them.
    pub odd: (usize, String),
    /// How many of them were no text.
    garbled: usize,
    /// How many lines there were when they were saved.
    saved: usize,
}

impl Default for Lines {
    fn default() -> Self {
        Self {
            how: Overrides { lines: true, ..Default::default() },
            form: Form::Unknown,
            votes: (0, 0),
            recent: Vec::new(),
            text: Vec::new(),
            received: Vec::new(),
            last: i64::MIN,
            values: Named::default(),
            names: Vec::new(),
            keys: Vec::new(),
            columns: HashMap::new(),
            head: Vec::new(),
            shape: None,
            unchecked: false,
            misfits: Vec::new(),
            strange: 0,
            doubt: 0,
            headless: false,
            unnamed: false,
            read: (0, 0),
            anew: true,
            look: 0,
            odd: Default::default(),
            garbled: 0,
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
        let mut all = Vec::new();
        let mut from = 0;
        while from < lines.len() {
            let end = find(lines, from, |b| b == b'\n').unwrap_or(lines.len());
            if !lines[from..end].trim_ascii().is_empty() {
                all.push(&lines[from..end]);
            }
            from = end + 1;
        }
        // The clock of the computer may have been set back.
        let at = at.max(self.last);
        let since = at.saturating_sub(self.last);
        let since = if since <= TOGETHER { since } else { 0 };
        let count = all.len() as i64;
        for (i, line) in all.into_iter().enumerate() {
            self.line(at - since + (since as i128 * (i as i128 + 1) / count as i128) as i64, line);
        }
        self.last = at;
    }

    fn line(&mut self, at: i64, line: &[u8]) {
        let wide = || b",;\t |".iter().any(|d| line.iter().filter(|b| *b == d).count() >= MOST_COLUMNS);
        let boot = |b: &&[u8]| b[0] == line[0] && line.starts_with(b);
        if is_garbled(line) || BOOT.iter().any(boot) || line.len() > MOST_COLUMNS && wide() {
            self.garbled += 1;
            return self.leave_out(line);
        }
        let open = self.votes.0 + self.votes.1 < DECIDED;
        let mut values = std::mem::take(&mut self.values);
        let named = (open || self.form == Form::Named) && values.find(line);
        if open {
            self.votes.0 += named as usize;
            self.votes.1 += (!named && is_row(line)) as usize;
            let form = match self.votes {
                (named, others) if named > others => Form::Named,
                (named, others) if named < others || self.form == Form::Unknown => Form::Cells,
                _ => self.form,
            };
            if form != self.form {
                self.form = form;
                self.clear();
                self.odd.0 = self.garbled;
                for (at, line) in std::mem::take(&mut self.recent) {
                    let mut values = Named::default();
                    let named = values.find(&line);
                    self.add(at, &line, named.then_some(&values));
                    self.recent.push((at, line));
                }
            }
            if self.recent.len() == RECENT {
                self.recent.drain(..RECENT / 2);
            }
            self.recent.push((at, line.to_vec()));
        } else {
            self.recent = Vec::new();
        }
        self.add(at, line, named.then_some(&values));
        self.values = values;
    }

    /// Adds a line, of which `values` are those with names.
    fn add(&mut self, at: i64, line: &[u8], values: Option<&Named>) {
        match (self.form, values) {
            (Form::Named, Some(values)) => self.add_named(at, values),
            (Form::Named, None) if line.starts_with(b"#") => {}
            (Form::Named, None) | (_, Some(_)) => self.leave_out(line),
            _ => self.add_cells(at, line),
        }
    }

    fn clear(&mut self) {
        self.text.clear();
        self.received.clear();
        self.names.clear();
        self.keys.clear();
        self.columns.clear();
        self.head.clear();
        self.misfits.clear();
        self.strange = 0;
        (self.shape, self.unchecked, self.unnamed, self.headless) = (None, false, false, false);
        (self.read, self.anew, self.saved) = ((0, 0), true, 0);
    }

    fn leave_out(&mut self, line: &[u8]) {
        self.odd.0 += 1;
        self.odd.1 = csv::text(&line[..line.len().min(400)]).chars().filter(|c| !c.is_control()).take(80).collect();
    }

    fn add_named(&mut self, at: i64, values: &Named) {
        let start = self.text.len();
        // Mostly the values have the same order in each line, so that they are the cells of a row already.
        let mut keys = self.keys.iter();
        let mut in_order = true;
        for (i, (name, value)) in values.iter().enumerate() {
            in_order = keys.next().is_some_and(|k| k == name);
            if !in_order {
                break;
            }
            if i > 0 {
                self.text.push(b',');
            }
            write_cell(&mut self.text, value, b',', i == 0);
        }
        if !in_order {
            self.text.truncate(start);
            let mut row: Vec<&[u8]> = Vec::new();
            for (name, value) in values.iter() {
                let new = self.names.len();
                let column = match self.columns.get(name) {
                    Some(c) => *c,
                    None if new >= MOST_COLUMNS => continue,
                    None => {
                        self.names.push(csv::text(name));
                        self.keys.push(name.to_vec());
                        self.columns.insert(name.to_vec(), new);
                        self.anew = true;
                        new
                    }
                };
                row.resize(row.len().max(column + 1), &[]);
                row[column] = value;
            }
            for (i, value) in row.iter().enumerate() {
                if i > 0 {
                    self.text.push(b',');
                }
                write_cell(&mut self.text, value, b',', i == 0);
            }
        }
        if self.text.len() > start {
            self.text.push(b'\n');
            self.received.push(at);
        }
    }

    fn add_cells(&mut self, at: i64, line: &[u8]) {
        // A header may look like a comment, but only above everything else.
        let comment = line.starts_with(b"#") && !self.text.split(|b| *b == b'\n').all(|l| matches!(l, [] | [b'#', ..]));
        if comment {
            return;
        }
        if self.head.iter().any(|h| h == line) {
            // A device that restarts sends its header again. But if there are no numbers, it may be `on` once more.
            if self.how.header.is_some() || self.shape.as_ref().is_none_or(|s| s.has_values() || !s.header) {
                return;
            }
            (self.headless, self.anew) = (true, true);
        } else if let Some(shape) = &self.shape
            && !shape.fits(line)
        {
            if self.unnamed
                && !matches!((shape.delimiter, shape.columns.len()), (b' ', _) | (_, 1))
                && shape.names(line)
            {
                // The device was running already. Now it has started again, and says what it sends.
                self.text.splice(0..0, [line, b"\n"].concat());
                self.received.insert(0, self.received[0]);
                self.saved += (self.saved > 0) as usize;
                (self.unnamed, self.anew) = (false, true);
                return;
            }
            self.set_aside(at, line.to_vec());
            self.look_again();
            return;
        }
        self.unchecked |= self.shape.as_ref().is_none_or(|s| !s.has_values());
        self.text.extend_from_slice(line);
        self.text.push(b'\n');
        self.received.push(at);
    }

    /// Leaves out a line, but keeps it in case that the others are wrong.
    fn set_aside(&mut self, at: i64, line: Vec<u8>) {
        self.leave_out(&line);
        let row = is_row(&line);
        self.strange += row as usize;
        // Of messages, a few are enough: one of the first may be the header.
        if row || self.misfits.len() < RECENT {
            self.misfits.push((at, line));
        }
    }

    /// If most lines do not fit, the first ones were misleading. Then this puts all back in order, to find out from all
    /// of them what the rows are. Returns whether it did.
    fn look_again(&mut self) -> bool {
        let rows = self.received.len().saturating_sub(self.head.len());
        if self.strange <= self.doubt.max(2 * rows + 2) {
            return false;
        }
        // If that does not help, there is no use in trying it with every line.
        self.doubt = 2 * self.strange;
        let lines = self.text.split(|b| *b == b'\n').map(<[u8]>::to_vec);
        let mut all: Vec<(i64, Vec<u8>)> = self.received.iter().copied().zip(lines).collect();
        self.odd.0 -= self.misfits.len();
        all.append(&mut self.misfits);
        all.sort_by_key(|l| l.0);
        self.clear();
        all.iter().for_each(|(at, line)| self.add_cells(*at, line));
        true
    }

    /// Leaves out the lines that are no rows, now that it is known what these look like. Returns whether there were any.
    fn check(&mut self) -> bool {
        let Some(shape) = self.shape.as_ref().filter(|_| self.unchecked) else { return false };
        let lines: Vec<&[u8]> = self.text.split(|b| *b == b'\n').take(self.received.len()).collect();
        let head = self.head.len();
        let is_head = |line: &[u8]| self.head.iter().any(|h| h == line);
        if !shape.has_values() {
            // See `add_cells`.
            let again = shape.header && self.how.header.is_none() && lines[head..].iter().any(|l| is_head(l));
            self.headless |= again;
            return again;
        }
        self.unchecked = false;
        let mut keep: Vec<bool> = lines.iter().enumerate().map(|(i, l)| i < head || shape.fits(l)).collect();
        // Of several lines that may be the header, it is the one right above the rows.
        let first = (head..lines.len()).find(|i| keep[*i]).unwrap_or(head);
        if self.how.header.is_none()
            && let Some(header) = (head..first).rev().find(|i| shape.names(lines[*i]))
        {
            keep[..head].fill(false);
            keep[header] = true;
        }
        if keep.iter().all(|k| *k) {
            return false;
        }
        // A header that came again is no message.
        let out = (0..lines.len()).filter(|i| !keep[*i] && (*i < head || !is_head(lines[*i])));
        let out: Vec<(i64, Vec<u8>)> = out.map(|i| (self.received[i], lines[i].to_vec())).collect();
        let text: Vec<u8> = (0..lines.len()).filter(|i| keep[*i]).flat_map(|i| [lines[i], b"\n"].concat()).collect();
        let mut kept = keep.iter();
        self.received.retain(|_| *kept.next().unwrap());
        (self.text, self.saved) = (text, 0);
        out.into_iter().for_each(|(at, line)| self.set_aside(at, line));
        true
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
        let mut t = self.read()?;
        if self.check() {
            let again = self.look_again();
            t = self.read()?;
            if again && self.check() {
                t = self.read()?;
            }
        }
        let (lines, head) = (self.received.len(), self.head.len());
        let numbers = t.columns.iter().any(|c| matches!(c.data, Data::Number(_)));
        self.unnamed = numbers && self.how.header.is_none() && t.format.as_ref().is_some_and(|f| !f.header);
        (self.read, self.anew) = ((self.text.len(), lines), false);
        self.look = t.rows * 2;
        let taken = |n: &str| t.columns.iter().any(|c| c.name == n);
        let names = (2..).map(|i| format!("{RECEIVED} ({i})"));
        let name = std::iter::once(RECEIVED.to_owned()).chain(names).find(|n| !taken(n)).unwrap();
        t.columns.push(received(name, self.received[head..].to_vec()));
        Some(t)
    }

    fn read(&mut self) -> Option<Table> {
        let mut how = self.how.clone();
        how.header = how.header.or(self.headless.then_some(false));
        let t = match self.form {
            Form::Named => csv::load_named(&self.text, self.names.clone(), &how),
            _ => csv::load(&self.text, &how).ok()?,
        };
        let head = self.received.len().checked_sub(t.rows).filter(|_| t.rows > 0)?;
        self.head = self.text.split(|b| *b == b'\n').take(head).map(<[u8]>::to_vec).collect();
        let values = |c: &Column| match c.data {
            Data::Number(_) => Values::Numbers,
            Data::Time { .. } => Values::Times,
            _ => Values::Others,
        };
        self.shape = t.format.as_ref().map(|f| Shape {
            delimiter: f.delimiter,
            decimal: f.decimal,
            header: f.header,
            columns: t.columns.iter().map(values).collect(),
        });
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
        let Some(Shape { delimiter, .. }) = self.shape else { return Ok(()) };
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

/// Whether a line has values, and not only names or a message.
pub fn is_data(line: &[u8]) -> bool {
    is_row(line) || Named::default().find(line)
}

/// The values of a line that comes with their names. All of them are in the same memory.
#[derive(Default)]
pub struct Named {
    text: Vec<u8>,
    /// Where each name and its value end.
    ends: Vec<[usize; 2]>,
}

impl Named {
    pub fn clear(&mut self) {
        self.text.clear();
        self.ends.clear();
    }

    pub fn add(&mut self, name: &[u8], value: &[u8]) {
        if self.ends.len() < MOST_COLUMNS && name.len() <= LONGEST_NAME {
            self.text.extend_from_slice(name);
            let end = self.text.len();
            self.text.extend_from_slice(value);
            self.ends.push([end, self.text.len()]);
        }
    }

    fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
        let mut from = 0;
        self.ends.iter().map(move |[name, value]| {
            let start = std::mem::replace(&mut from, *value);
            (&self.text[start..*name], &self.text[*name..*value])
        })
    }

    /// Takes a line apart. False if it is no such line.
    fn find(&mut self, line: &[u8]) -> bool {
        self.clear();
        let line = line.trim_ascii();
        if line.starts_with(b"{") {
            return formats::fields(line, self);
        }
        if !line.iter().any(is_sign) {
            return false;
        }
        if b",;\t".iter().any(|d| line.contains(d) && self.pairs(line.split(|b| b == d))) {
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
                c => open = is_sign(&c),
            }
        }
        pieces.push(&line[from..]);
        self.pairs(pieces.into_iter())
    }

    /// Adds values with names in front of them. False if there are others, or none is a number.
    fn pairs<'a>(&mut self, pieces: impl Iterator<Item = &'a [u8]>) -> bool {
        self.clear();
        let mut found = false;
        for piece in pieces.filter(|p| !p.trim_ascii().is_empty()) {
            let Some(sign) = piece.iter().position(is_sign) else { return false };
            let (name, value) = (piece[..sign].trim_ascii(), piece[sign + 1..].trim_ascii());
            // The digits of a clock have no name.
            let named = name.iter().any(|b| b.is_ascii_alphabetic() || *b >= 0x80);
            if !named || value.is_empty() {
                return false;
            }
            found = found || number(value, b'.').is_some();
            self.add(name, value);
        }
        found
    }
}

/// Whether this is what stands between a name and its value.
fn is_sign(b: &u8) -> bool {
    matches!(b, b':' | b'=')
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
            Data::Number(v) | Data::Text { codes: v, .. } => v.iter().map(|v| (!v.is_nan()).then_some(v)).collect(),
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

    /// The rows and names, whether the lines arrive one by one or all at once.
    fn both(text: &str) -> (usize, Vec<String>, usize) {
        let one = |(l, t): (Lines, Table)| {
            let names = t.columns[..t.columns.len() - 1].iter().map(|c| c.name.clone()).collect();
            (t.rows, names, l.odd.0)
        };
        let mut l = Lines::default();
        l.push(SEC, text.as_bytes());
        let t = l.table().unwrap();
        let (single, whole) = (one(fed(text)), one((l, t)));
        assert_eq!(single, whole, "{text}");
        single
    }

    #[test]
    fn a_misleading_start() {
        let rows = |row: &dyn Fn(usize) -> String| (0..200).map(|i| row(i) + "\n").collect::<String>();
        let forms: [&dyn Fn(usize) -> String; 5] = [
            &|i| format!("{},{}.5", i * 10, 20 + i % 5),
            &|i| format!("{};{},5", i * 10, 20 + i % 5),
            &|i| format!("{}\t{}.5", i * 10, 20 + i % 5),
            &|i| format!("{} {}.5", i * 10, 20 + i % 5),
            &|i| format!("{}.5", 20 + i % 5),
        ];
        let greetings = [
            "Ready\n",
            "Booting\nReady\n",
            "Booting\nWiFi connected\nReady\n",
            "Booting\nWiFi connected\nIP address 192.168.1.7\nReady\n",
            "Compiled Dec 24 2025, 12:30:05\n",
        ];
        for (form, row) in forms.iter().enumerate() {
            for greeting in greetings {
                let (found, names, _) = both(&format!("{greeting}{}", rows(row)));
                assert_eq!((found, names.len()), (200, if form == 4 { 1 } else { 2 }), "{greeting:?} {}", row(0));
            }
            for header in ["ms,temp", "ms;temp", "ms\ttemp", "ms temp"].iter().skip(form).take(1) {
                for greeting in greetings {
                    let (found, names, _) = both(&format!("{greeting}{header}\n{}", rows(row)));
                    assert_eq!((found, names.last().unwrap().as_str()), (200, "temp"), "{greeting:?} {header}");
                }
            }
        }
        // The rest of a line that was cut in two has values, too.
        assert_eq!(both(&format!("40\n{}", rows(forms[0]))).0, 200);
        assert_eq!(both(&format!("40\n{}", rows(forms[3]))).0, 200);
    }

    #[test]
    fn the_start_of_an_esp32() {
        let boot = "ets Jul 29 2019 12:21:46\n\nrst:0x1 (POWERON_RESET),boot:0x13 (SPI_FAST_FLASH_BOOT)\n\
            configsip: 0, SPIWP:0xee\nclk_drv:0x00,q_drv:0x00,d_drv:0x00,cs0_drv:0x00,hd_drv:0x00,wp_drv:0x00\n\
            mode:DIO, clock div:2\nload:0x3fff0030,len:1184\nload:0x40078000,len:13232\nentry 0x400805e4\n";
        let rows: String = (0..30).map(|i| format!("{},{:.1}\n", 1000 + i, 21.0 + i as f64 / 10.0)).collect();
        let named: String = (0..30).map(|i| format!("temp:{i},hum:4{}\n", i % 10)).collect();
        for again in ["", boot] {
            let text = format!("{boot}ms,temp\n{rows}{again}ms,temp\n{rows}");
            assert_eq!(both(&text).0, 60);
            assert_eq!(both(&text).1, ["ms", "temp"]);
            assert_eq!(both(&format!("{boot}{named}{again}{named}")).1, ["temp", "hum"]);
        }
        // Other lines that look like values with names do not cost the header.
        let text = format!("wifi: 3, rssi: -60\nheap: 2000\nms,temp\n{rows}");
        assert_eq!(both(&text), (30, vec!["ms".into(), "temp".into()], 2));
    }

    #[test]
    fn missing_values_are_no_header() {
        let rows = "21,40\n22,41\n23,42\n";
        for text in [format!("{rows}nan,nan\n{rows}nan,nan\n"), format!("nan,nan\n{rows}nan,nan\n{rows}")] {
            assert_eq!(both(&text), (8, vec!["Column 1".into(), "Column 2".into()], 0));
        }
        assert_eq!(both("20\n21\nnan\n22\nnan\n").0, 5);
    }

    #[test]
    fn texts_without_numbers() {
        assert_eq!(both("open\nclosed\nopen\nclosed\nopen\nclosed\nopen\n").0, 7);
        assert_eq!(both("door\nopen\nclosed\nopen\n"), (3, vec!["door".into()], 0));
        // The codes are those of a file, even if a third word comes later.
        let (_, t) = fed("fan\non\noff\non\nauto\noff");
        assert_eq!(numbers(&t, 0), [0.0, 1.0, 0.0, 2.0, 1.0].map(Some));
    }

    #[test]
    fn a_wide_line() {
        let wide = vec!["1"; 5000].join(",");
        let named = format!("{{\"{}\":{{{}}}}}", "x".repeat(50_000), vec!["\"a\":1"; 5000].join(","));
        assert_eq!(both(&format!("{wide}\n1,2\n{named}\n3,4\n")).0, 2);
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
            assert!(!Named::default().find(line.as_bytes()), "{line}");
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
                (Data::Number(a), Data::Number(b)) => {
                    assert!(a.iter().zip(b.iter()).all(|(a, b)| a == b || a.is_nan()))
                }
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
