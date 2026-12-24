//! The cells of a sheet. They become text for the CSV parser, so that headers, units, dates and codes are recognized
//! in the same way.

use crate::csv::{self, Block, Blocks, Overrides, Table};
use std::cell::RefCell;

/// Separates the cells; no one types it.
const BREAK: u8 = 0x1f;
/// A small file can stand for more cells than fit into the memory, by repeating them.
pub const MOST_CELLS: isize = 1 << 25;
/// A table should start this early.
const HEAD: usize = 100;

#[derive(Clone, Default)]
pub struct Grid {
    text: Vec<u8>,
    /// The column of each filled cell, and where its text ends.
    columns: Vec<u32>,
    ends: Vec<usize>,
    /// Which of them the file has as numbers, not as text.
    numbers: Vec<bool>,
    /// The number of filled cells up to the end of each row.
    rows: Vec<usize>,
    /// Rows that come several times, and how often again.
    repeats: Vec<(usize, usize)>,
    /// Some numbers are not text in the file, so they have a decimal point.
    points: bool,
    /// The names of the columns up to here if they are known. The first row has them otherwise, or a later one.
    pub names: Option<Vec<String>>,
    pub notes: Vec<String>,
}

/// Many texts in one piece of the memory.
#[derive(Default)]
pub struct Strings {
    text: Vec<u8>,
    ends: Vec<usize>,
}

impl Strings {
    pub fn push(&mut self, s: &[u8]) {
        csv::append(&mut self.text, s);
        csv::append(&mut self.ends, &[self.text.len()]);
    }

    pub fn get(&self, i: usize) -> Option<&[u8]> {
        let end = *self.ends.get(i)?;
        Some(&self.text[i.checked_sub(1).map_or(0, |i| self.ends[i])..end])
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn append(&mut self, other: Self) {
        let before = self.text.len();
        csv::append(&mut self.text, &other.text);
        csv::append(&mut self.ends, &other.ends.iter().map(|e| e + before).collect::<Vec<_>>());
    }
}

/// Gives the cells of a sheet, some rows at a time.
pub trait Sheet {
    fn next(&mut self) -> Result<Option<Grid>, String>;
}

impl Grid {
    pub fn cell(&mut self, column: usize, text: &[u8]) {
        if !text.is_empty() {
            self.text.extend_from_slice(text);
            self.columns.push(column as u32);
            self.ends.push(self.text.len());
            self.numbers.push(false);
        }
    }

    /// A cell that the file has as a number.
    pub fn number(&mut self, column: usize, text: &[u8]) {
        self.cell(column, text);
        if !text.is_empty() {
            self.points |= text.contains(&b'.');
            self.numbers.pop();
            self.numbers.push(true);
        }
    }

    pub fn end_row(&mut self) {
        self.rows.push(self.columns.len());
    }

    /// Whether it is time to go on with another one.
    pub fn is_full(&self) -> bool {
        self.text.len() + self.columns.len() * 2 >= crate::source::block()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.notes.is_empty()
    }

    /// No rows yet, but the names of the columns.
    pub fn named(names: Vec<String>) -> Self {
        Self { names: Some(names), ..Default::default() }
    }

    /// Only a message.
    pub fn note(text: &str) -> Self {
        Self { notes: vec![text.to_owned()], ..Default::default() }
    }

    /// Adds the rows of another part of the same sheet.
    pub fn append(&mut self, other: Self) {
        let (cells, text) = (self.columns.len(), self.text.len());
        self.rows.extend(other.rows.iter().map(|n| n + cells));
        self.ends.extend(other.ends.iter().map(|n| n + text));
        self.columns.extend(other.columns);
        self.numbers.extend(other.numbers);
        self.text.extend(other.text);
        self.points |= other.points;
        note(&mut self.notes, other.notes);
    }

    /// Marks a gap in the sheet.
    pub fn blank_row(&mut self) {
        if self.rows.last().is_some_and(|n| *n == self.columns.len()) && self.filled(self.rows.len() - 1) > 0 {
            self.end_row();
        }
    }

    /// Repeats the last row, which has no effect before `unfold`.
    pub fn repeat_row(&mut self, times: usize) {
        if let Some(last) = self.rows.len().checked_sub(1)
            && times > 0
        {
            self.repeats.push((last, times));
        }
    }

    /// The grid with the rows that are repeated, for which `left` cells may be added.
    pub fn unfold(mut self, left: &mut isize) -> Self {
        if self.repeats.is_empty() {
            return self;
        }
        let mut repeats = std::mem::take(&mut self.repeats).into_iter().peekable();
        let (names, notes) = (self.names.take(), std::mem::take(&mut self.notes));
        let mut out = Self { names, notes, points: self.points, ..Default::default() };
        for row in 0..self.rows.len() {
            out.copy_row(&self, row);
            let times = repeats.next_if(|r| r.0 == row).map_or(0, |r| r.1);
            for _ in 0..times {
                *left -= self.filled(row) as isize;
                if *left < 0 {
                    note(&mut out.notes, ["The sheet has too many cells, so the end is missing".to_owned()]);
                    break;
                }
                out.copy_row(&self, row);
            }
        }
        out
    }

    fn copy_row(&mut self, from: &Self, row: usize) {
        for i in from.cells(row) {
            self.text.extend_from_slice(&from.text[from.span(i)]);
            self.columns.push(from.columns[i]);
            self.ends.push(self.text.len());
            self.numbers.push(from.numbers[i]);
        }
        self.end_row();
    }

    fn cells(&self, row: usize) -> std::ops::Range<usize> {
        row.checked_sub(1).map_or(0, |r| self.rows[r])..self.rows[row]
    }

    fn filled(&self, row: usize) -> usize {
        self.cells(row).len()
    }

    fn span(&self, cell: usize) -> std::ops::Range<usize> {
        cell.checked_sub(1).map_or(0, |c| self.ends[c])..self.ends[cell]
    }

    /// The row where the table starts, below titles and notes.
    fn start(&self) -> usize {
        let count = self.rows.len().min(HEAD * 2);
        let filled: Vec<usize> = (0..count).map(|r| self.filled(r)).collect();
        // Rows up to the next blank one.
        let block = |r: usize| filled[r..].iter().take_while(|n| **n > 0).count();
        let tallest = (0..count).map(block).max().unwrap_or(0);
        let starts = |r: &usize| {
            let mut next: Vec<usize> = filled[*r + 1..].iter().copied().filter(|n| *n > 0).take(50).collect();
            next.sort_unstable();
            let (Some(usual), Some(most)) = (next.get(next.len() / 2), next.last()) else { return false };
            let wide = filled[*r] * 5 >= usual * 4 && filled[*r] * 3 >= most * 2;
            wide && block(*r) >= (tallest / 2).clamp(2, 5)
        };
        (0..count.min(HEAD)).find(starts).or((0..count).find(|r| filled[*r] > 0)).unwrap_or(0)
    }
}

/// Every part of a sheet may say the same.
fn note(all: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for n in more {
        if !all.contains(&n) {
            all.push(n);
        }
    }
}

/// What a pass through all cells tells about the columns, in the order in which they come up.
#[derive(Default)]
struct Totals {
    /// The column in the sheet, and the place of each of these.
    columns: Vec<u32>,
    places: Vec<usize>,
    /// How many more cells are numbers than text.
    balance: Vec<i64>,
    /// What that was at first.
    numeric: Vec<bool>,
    /// Texts between the numbers of a column, which are not worth making it text.
    remarks: Vec<usize>,
    /// Whether another part of the sheet says something else about a column than the first one.
    mixed: bool,
    points: bool,
    notes: Vec<String>,
}

/// Turns the cells into text without columns that are empty.
struct Writer<'t, 's> {
    sheet: Box<dyn Sheet + 's>,
    totals: &'t RefCell<Totals>,
    /// Those of the pass before, if that one has to be repeated.
    known: Option<&'t Totals>,
    begun: bool,
}

impl Blocks for Writer<'_, '_> {
    fn next(&mut self) -> Result<Option<Block>, String> {
        let Some(mut grid) = self.sheet.next()? else { return Ok(None) };
        let first = !std::mem::replace(&mut self.begun, true);
        // It takes some rows to tell a title from the table.
        while first
            && grid.names.is_none()
            && grid.rows.len() < HEAD * 3
            && let Some(more) = self.sheet.next()?
        {
            grid.append(more);
        }
        let t = &mut *self.totals.borrow_mut();
        if first {
            *t = Totals::default();
        }
        let start = if grid.names.is_some() || !first { 0 } else { grid.start() };
        let body = if start < grid.rows.len() { grid.cells(start).start } else { grid.columns.len() };
        let mut width = t.places.len();
        width = grid.columns.iter().max().map_or(width, |c| width.max(*c as usize + 1));
        t.places.resize(width, usize::MAX);

        let mut new = vec![false; width];
        grid.columns[body..].iter().for_each(|c| new[*c as usize] = true);
        let new: Vec<usize> = (0..width).filter(|c| new[*c] && t.places[*c] == usize::MAX).collect();
        for c in &new {
            t.places[*c] = t.columns.len();
            t.columns.push(*c as u32);
        }
        let count = t.columns.len();
        t.balance.resize(count, 0);
        t.remarks.resize(count, 0);
        for i in body..grid.columns.len() {
            t.balance[t.places[grid.columns[i] as usize]] += if grid.numbers[i] { 1 } else { -1 };
        }
        for i in t.numeric.len()..count {
            let known = self.known.and_then(|k| k.places.get(t.columns[i] as usize).and_then(|p| k.balance.get(*p)));
            t.numeric.push(*known.unwrap_or(&t.balance[i]) > 0);
        }
        t.mixed |= t.numeric.iter().zip(&t.balance).any(|(n, b)| *n != (*b > 0));
        t.points |= grid.points;
        note(&mut t.notes, grid.notes.iter().cloned());

        let mut out = Vec::with_capacity(grid.text.len() + grid.columns.len() * 2);
        let name = |c: &usize| grid.names.as_ref().and_then(|n| n.get(*c)).cloned().unwrap_or_default();
        let names: Vec<String> = new.iter().map(name).collect();
        if first && grid.names.is_some() {
            line(&mut out, &names.iter().map(String::as_bytes).collect::<Vec<_>>());
        }
        let mut cells: Vec<&[u8]> = vec![b""; count];
        for row in start..grid.rows.len() {
            let filled = grid.cells(row);
            if filled.is_empty() {
                continue;
            }
            for i in filled.clone() {
                let (place, text) = (t.places[grid.columns[i] as usize], &grid.text[grid.span(i)]);
                // The first rows may have names and units.
                let remark = t.numeric[place] && !grid.numbers[i] && (row > start + 2 || !first);
                if remark && csv::number(text, b'.').is_none() {
                    t.remarks[place] += !csv::is_null(text) as usize;
                } else {
                    cells[place] = text;
                }
            }
            line(&mut out, &cells);
            filled.for_each(|i| cells[t.places[grid.columns[i] as usize]] = b"");
        }
        // Also for numbers that someone typed as text with a decimal comma: they would be misread otherwise.
        let points = t.points || self.known.is_some_and(|k| k.points);
        Ok(Some(Block { text: out, added: if first { Vec::new() } else { names }, decimal: points.then_some(b'.') }))
    }
}

/// Starts to read a sheet from the beginning.
pub type Open<'s> = dyn Fn() -> Result<Box<dyn Sheet + 's>, String> + 's;

/// The table of a sheet. `named` tells whether it comes with the names of its columns.
pub fn table(open: &Open, named: bool, source: &'static str, overrides: &Overrides) -> Result<Table, String> {
    table_from(open()?, open, named, source, overrides)
}

/// The same with a sheet that is open already.
pub fn table_from<'s>(
    sheet: Box<dyn Sheet + 's>,
    open: &Open<'s>,
    named: bool,
    source: &'static str,
    overrides: &Overrides,
) -> Result<Table, String> {
    let format = Overrides {
        delimiter: Some(BREAK as char),
        decimal: None,
        header: if named { Some(true) } else { overrides.header },
        scale: overrides.scale.clone(),
        lines: false,
    };
    let (mut known, opened) = (None, RefCell::new(Some(sheet)));
    loop {
        let totals = RefCell::new(Totals::default());
        let found = {
            let (known, totals) = (known.as_ref(), &totals);
            let start = || {
                let sheet = opened.borrow_mut().take().map_or_else(open, Ok)?;
                Ok(Box::new(Writer { sheet, totals, known, begun: false }) as Box<dyn Blocks>)
            };
            csv::load_blocks(&start, &format)
        };
        let totals = totals.into_inner();
        // Going by the first part of a long sheet was wrong.
        let decimal = found.as_ref().ok().and_then(|t| t.format.as_ref()).map(|f| f.decimal);
        if known.is_none() && (totals.mixed || totals.points && decimal == Some(b',')) {
            known = Some(totals);
            continue;
        }
        let mut table = found?;
        table.columns.iter_mut().zip(&totals.remarks).for_each(|(c, n)| c.bad += n);
        if !totals.columns.is_sorted() && totals.columns.len() == table.columns.len() {
            let mut columns: Vec<_> = totals.columns.iter().zip(table.columns).collect();
            columns.sort_by_key(|c| c.0);
            table.columns = columns.into_iter().map(|c| c.1).collect();
        }
        (table.source, table.format) = (source, None);
        table.notes.extend(totals.notes);
        return Ok(table);
    }
}

fn line(out: &mut Vec<u8>, cells: &[&[u8]]) {
    for (i, cell) in cells.iter().enumerate() {
        if i > 0 {
            out.push(BREAK);
        }
        // A row must not look like a blank line or a comment.
        let plain = !cell.iter().any(|c| *c < b' ' || *c == b'"') && !(i == 0 && matches!(cell, [] | [b'#', ..]));
        if plain {
            out.extend_from_slice(cell);
            continue;
        }
        out.push(b'"');
        for c in *cell {
            match c {
                b'"' => out.extend(b"\"\""),
                b'\n' | b'\t' => out.push(*c),
                0..b' ' => {}
                _ => out.push(*c),
            }
        }
        out.push(b'"');
    }
    out.push(b'\n');
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A sheet that is in the memory.
    struct Whole(Option<Grid>);

    impl Sheet for Whole {
        fn next(&mut self) -> Result<Option<Grid>, String> {
            Ok(self.0.take())
        }
    }

    fn load(make: impl Fn() -> Grid, how: &Overrides) -> Table {
        table(&|| Ok(Box::new(Whole(Some(make())))), false, "Test", how).unwrap()
    }

    fn text(rows: &[&str]) -> String {
        let mut g = Grid::default();
        for row in rows {
            row.split('|').enumerate().for_each(|(i, c)| g.cell(i, c.as_bytes()));
            g.end_row();
        }
        let (sheet, totals) = (Box::new(Whole(Some(g))), RefCell::default());
        let block = Writer { sheet, totals: &totals, known: None, begun: false }.next().unwrap().unwrap();
        String::from_utf8(block.text).unwrap().replace(BREAK as char, "|")
    }

    #[test]
    fn finds_the_table() {
        let table = "Time|U|I\n0|1|2\n1|2|3\n2|3|4\n";
        let rows: Vec<&str> = table.lines().collect();
        for above in [&["Report"][..], &["Report", ""], &["Serial|42", ""], &["", "Serial|42"], &["|Motor"], &[]] {
            assert_eq!(text(&[above, &rows].concat()), table, "{above:?}");
        }
        // Moved to the right, with a note at the side.
        assert_eq!(text(&["", "||t|U", "||0|1", "||1|2||hot", "||2|3"]), "t|U|\n0|1|\n1|2|hot\n2|3|\n");
        // Most cells of a table may be empty.
        let sparse = ["Bench|7", "t|a|b|c|d", "0|1", "1||2", "2|||3", "3||||4"];
        assert!(text(&sparse).starts_with("t|a|b|c|d\n0|1|"));
        assert_eq!(text(&["t|a", "0|1", "", "1|2"]), "t|a\n0|1\n1|2\n");
    }

    #[test]
    fn remarks_between_numbers() {
        let make = || {
            let mut g = Grid::default();
            (0..2).for_each(|c| g.cell(c, [&b"t"[..], b"level"][c]));
            g.end_row();
            for i in 0..20 {
                g.number(0, i.to_string().as_bytes());
                match i {
                    4 => g.cell(1, b"broken"),
                    5 => g.cell(1, b":"),
                    6 => g.cell(1, b"2.5"),
                    _ => g.number(1, b"1.5"),
                }
                g.end_row();
            }
            g
        };
        let t = load(make, &Default::default());
        let csv::Data::Number(v) = &t.columns[1].data else { panic!() };
        assert!((v.at(4).is_nan(), v.at(5).is_nan(), v.at(6), v.at(7)) == (true, true, 2.5, 1.5));
        assert_eq!((t.rows, t.columns[1].bad), (20, 1));
    }

    #[test]
    fn cells_survive() {
        let make = || {
            let mut g = Grid::default();
            for row in [["#t", "note"], ["", "a \"b\"\nc"], ["1", "x"]] {
                row.iter().enumerate().for_each(|(i, c)| g.cell(i, c.as_bytes()));
                g.end_row();
            }
            g
        };
        let t = load(make, &Overrides { header: Some(true), ..Default::default() });
        assert_eq!((t.rows, t.columns[0].name.as_str()), (2, "t"));
        let csv::Data::Text { labels, .. } = &t.columns[1].data else { panic!() };
        assert_eq!(**labels, ["a \"b\"\nc", "x"]);
    }

    #[test]
    fn parts_keep_their_notes() {
        let mut all = Grid::note("a");
        all.append(Grid::note("a"));
        all.append(Grid::note("b"));
        assert_eq!(all.notes, ["a", "b"]);
    }

    #[test]
    fn rows_are_repeated() {
        let mut g = Grid::default();
        for (i, times) in [2, 0, 1].into_iter().enumerate() {
            g.number(0, i.to_string().as_bytes());
            g.cell(i, b"x");
            g.end_row();
            g.repeat_row(times);
        }
        let (mut left, mut few) = (100, 4);
        let (all, some) = (g.clone().unfold(&mut left), g.unfold(&mut few));
        assert_eq!((all.rows, all.text, left), (vec![2, 4, 6, 8, 10, 12], b"0x0x0x1x2x2x".to_vec(), 94));
        assert_eq!((some.rows.len(), some.notes.len()), (5, 1));
    }

    /// Columns that begin late or turn out to be something else than at the start.
    #[test]
    fn long_sheets_come_in_parts() {
        struct Parts(usize);
        impl Sheet for Parts {
            fn next(&mut self) -> Result<Option<Grid>, String> {
                let names = Some(["t", "late", "v", "c"].map(str::to_owned).to_vec());
                let mut g = Grid { names, ..Default::default() };
                for i in self.0 * 10..self.0 * 10 + 10 {
                    g.number(0, i.to_string().as_bytes());
                    if i >= 20 {
                        g.number(1, b"1.5");
                    }
                    if i < 10 {
                        g.cell(2, b"off")
                    } else {
                        g.number(2, b"7")
                    }
                    g.cell(3, b"3,5");
                    g.end_row();
                }
                self.0 += 1;
                Ok((self.0 <= 20).then_some(g))
            }
        }
        let t = table(&|| Ok(Box::new(Parts(0))), true, "Test", &Default::default()).unwrap();
        let names: Vec<&str> = t.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!((t.rows, names), (200, vec!["t", "late", "v", "c"]));
        let values = |c: usize| if let csv::Data::Number(v) = &t.columns[c].data { v.to_vec() } else { panic!("{c}") };
        assert!(values(1).iter().enumerate().all(|(i, v)| if i < 20 { v.is_nan() } else { *v == 1.5 }));
        assert!(values(2).iter().enumerate().all(|(i, v)| if i < 10 { v.is_nan() } else { *v == 7.0 }));
        // Texts in the first three rows may have been names or units.
        assert!(t.columns[2].bad >= 7);
    }
}
