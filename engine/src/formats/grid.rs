//! The cells of a sheet. The CSV parser gets them, so that headers, units, dates and codes are recognized in the same
//! way.

use crate::csv::{self, Block, Blocks, Cells, Overrides, Place, Table};
use std::{cell::RefCell, ops::Range};

/// Separates the cells; no one types it.
const BREAK: u8 = 0x1f;
/// A small file can stand for more cells than fit into the memory, by repeating them.
pub const MOST_CELLS: isize = 1 << 25;
/// A table should start this early.
const HEAD: usize = 100;

#[derive(Clone, Default)]
pub struct Grid {
    text: Vec<u8>,
    /// Where each filled cell is in the text.
    places: Vec<Place>,
    /// Twice its column, and one more if the file has it as a number, not as text.
    kinds: Vec<u32>,
    /// The number of filled cells up to the end of each row.
    rows: Vec<usize>,
    /// Rows that come several times, and how often again.
    repeats: Vec<(usize, usize)>,
    /// All cells if they come by column.
    sides: Vec<Side>,
    /// Some numbers are not text in the file, so they have a decimal point.
    points: bool,
    /// The names of the columns up to here if they are known. The first row has them otherwise, or a later one.
    pub names: Option<Vec<String>>,
    pub notes: Vec<String>,
}

/// Some cells of a column, one for each row.
#[derive(Clone, Default)]
pub struct Side {
    pub text: Vec<u8>,
    pub places: Vec<Place>,
    /// Which of the filled cells are no numbers in the file, as ranges of rows.
    pub words: Vec<Range<usize>>,
    /// How many cells are filled.
    pub filled: usize,
}

fn is_simple(cell: &[u8]) -> bool {
    cell.iter().fold(true, |plain, c| plain & (*c >= b' ') & (*c != b'"'))
}

/// Adds the text of a cell in the way that CSV has it, and returns where it is.
pub fn store(out: &mut Vec<u8>, cell: &[u8]) -> Place {
    let start = out.len();
    if is_simple(cell) {
        out.extend_from_slice(cell);
    } else {
        out.push(b'"');
        for c in cell {
            match c {
                b'"' => out.extend(b"\"\""),
                b'\n' | b'\t' => out.push(*c),
                0..b' ' => {}
                _ => out.push(*c),
            }
        }
        out.push(b'"');
    }
    [start as u32, out.len() as u32]
}

/// Many texts in one piece of the memory, in the way that `store` writes them.
#[derive(Default)]
pub struct Strings {
    text: Vec<u8>,
    ends: Vec<usize>,
}

impl Strings {
    pub fn push(&mut self, s: &[u8]) {
        if is_simple(s) {
            csv::append(&mut self.text, s);
        } else {
            let mut text = Vec::new();
            store(&mut text, s);
            csv::append(&mut self.text, &text);
        }
        csv::append(&mut self.ends, &[self.text.len()]);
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

impl Side {
    /// Adds a cell, and tells whether the file has it as a number.
    pub fn push(&mut self, cell: &[u8], is_number: bool) {
        let place = store(&mut self.text, cell);
        self.put(place, is_number);
    }

    /// The same for one whose text is there already.
    #[inline]
    pub fn put(&mut self, place: Place, is_number: bool) {
        let row = self.places.len();
        self.places.push(place);
        let filled = place[0] < place[1];
        self.filled += filled as usize;
        if filled && !is_number {
            match self.words.last_mut() {
                Some(last) if last.end == row => last.end += 1,
                _ => self.words.push(row..row + 1),
            }
        }
    }
}

impl Grid {
    pub fn cell(&mut self, column: usize, text: &[u8]) {
        // More would not fit into the memory anyway.
        if !text.is_empty() && self.text.len() + 2 * text.len() < u32::MAX as usize {
            let place = store(&mut self.text, text);
            self.places.push(place);
            self.kinds.push(column as u32 * 2);
        }
    }

    /// A cell that the file has as a number.
    pub fn number(&mut self, column: usize, text: &[u8]) {
        let before = self.kinds.len();
        self.cell(column, text);
        if let Some(kind) = self.kinds.get_mut(before) {
            *kind += 1;
            self.points = self.points || text.contains(&b'.');
        }
    }

    /// Adds one of many texts.
    #[inline]
    pub fn shared(&mut self, column: usize, all: &Strings, i: usize) {
        let Some(end) = all.ends.get(i).copied() else { return };
        let start = i.checked_sub(1).map_or(0, |i| all.ends[i]);
        if start < end && self.text.len() + (end - start) < u32::MAX as usize {
            self.piece(column as u32 * 2, &all.text, start, end);
        }
    }

    /// Adds the bytes of `d` from `start` to `end` as a cell, which must have a character and no quotes or line breaks.
    #[inline(always)]
    pub fn piece(&mut self, kind: u32, d: &[u8], start: usize, end: usize) {
        let from = self.text.len();
        match d.get(start..start + 16).and_then(|b| b.first_chunk::<16>()) {
            Some(all) if end - start <= 16 => {
                self.text.extend_from_slice(all);
                self.text.truncate(from + end - start);
            }
            _ => self.text.extend_from_slice(&d[start..end]),
        }
        self.places.push([from as u32, self.text.len() as u32]);
        self.kinds.push(kind);
        if kind % 2 == 1 && !self.points {
            self.points = d[start..end].contains(&b'.');
        }
    }

    /// Adds the last cell to the next columns, too.
    pub fn repeat_cell(&mut self, times: usize) {
        if let (Some(place), Some(kind)) = (self.places.last().copied(), self.kinds.last().copied()) {
            self.places.extend(std::iter::repeat_n(place, times));
            self.kinds.extend((1..=times as u32).map(|i| kind + 2 * i));
        }
    }

    /// How much there is of the row that has not ended yet, to forget what comes now.
    pub fn mark(&self) -> (usize, usize) {
        (self.kinds.len(), self.text.len())
    }

    pub fn forget(&mut self, (cells, text): (usize, usize)) {
        self.places.truncate(cells);
        self.kinds.truncate(cells);
        self.text.truncate(text);
    }

    pub fn end_row(&mut self) {
        self.rows.push(self.kinds.len());
    }

    /// Whether it is time to go on with another one.
    pub fn is_full(&self) -> bool {
        self.text.len() + self.kinds.len() * 2 >= crate::source::block()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty() && self.notes.is_empty()
    }

    /// All cells of some rows.
    pub fn by_column(sides: Vec<Side>, names: Vec<String>, notes: Vec<String>) -> Self {
        // Texts do not count, which may have a point for another reason.
        let words = |s: &Side| s.words.iter().map(Range::len).sum::<usize>();
        let points = sides.iter().any(|s| words(s) < s.filled && s.text.contains(&b'.'));
        Self { sides, points, names: Some(names), notes, ..Default::default() }
    }

    /// Only a message.
    pub fn note(text: &str) -> Self {
        Self { notes: vec![text.to_owned()], ..Default::default() }
    }

    /// Adds the rows of another part of the same sheet.
    pub fn append(&mut self, other: Self) {
        note(&mut self.notes, other.notes);
        self.points |= other.points;
        if self.rows.is_empty() && self.text.is_empty() {
            (self.text, self.places) = (other.text, other.places);
            (self.kinds, self.rows) = (other.kinds, other.rows);
            return;
        }
        let (cells, text) = (self.kinds.len(), self.text.len() as u32);
        self.rows.extend(other.rows.iter().map(|n| n + cells));
        self.places.extend(other.places.iter().map(|[start, end]| [start + text, end + text]));
        self.kinds.extend_from_slice(&other.kinds);
        self.text.extend_from_slice(&other.text);
    }

    /// Marks a gap in the sheet.
    pub fn blank_row(&mut self) {
        if self.rows.last().is_some_and(|n| *n == self.kinds.len()) && self.filled(self.rows.len() - 1) > 0 {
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
        // All of them refer to the same text.
        out.text = self.text;
        out
    }

    fn copy_row(&mut self, from: &Self, row: usize) {
        self.places.extend_from_slice(&from.places[from.cells(row)]);
        self.kinds.extend_from_slice(&from.kinds[from.cells(row)]);
        self.end_row();
    }

    fn cells(&self, row: usize) -> Range<usize> {
        row.checked_sub(1).map_or(0, |r| self.rows[r])..self.rows[row]
    }

    fn filled(&self, row: usize) -> usize {
        self.cells(row).len()
    }

    fn get(&self, cell: usize) -> &[u8] {
        let [start, end] = self.places[cell];
        &self.text[start as usize..end as usize]
    }

    /// The rows from one on, without blank ones, as ranges that have the same cells in the same order.
    fn runs(&self, start: usize) -> Vec<Range<usize>> {
        let mut runs: Vec<Range<usize>> = Vec::new();
        let mut before: &[u32] = &[];
        for row in start..self.rows.len() {
            let kinds = &self.kinds[self.cells(row)];
            match runs.last_mut() {
                Some(last) if last.end == row && kinds == before => last.end += 1,
                _ if kinds.is_empty() => {}
                _ => runs.push(row..row + 1),
            }
            before = kinds;
        }
        runs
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

/// Gives the cells without columns that are empty.
struct Writer<'t, 's> {
    sheet: Box<dyn Sheet + 's>,
    totals: &'t RefCell<Totals>,
    /// Those of the pass before, if that one has to be repeated.
    known: Option<&'t Totals>,
    begun: bool,
    /// Rows for further blocks.
    left: Option<(Grid, Vec<Range<usize>>)>,
}

impl Totals {
    /// Adds the columns that have cells now, and returns them.
    fn see(&mut self, columns: impl Iterator<Item = usize> + Clone) -> Vec<usize> {
        let width = columns.clone().map(|c| c + 1).max().unwrap_or(0).max(self.places.len());
        self.places.resize(width, usize::MAX);
        let mut new = vec![false; width];
        columns.for_each(|c| new[c] = true);
        let new: Vec<usize> = (0..width).filter(|c| new[*c] && self.places[*c] == usize::MAX).collect();
        for c in &new {
            self.places[*c] = self.columns.len();
            self.columns.push(*c as u32);
        }
        self.balance.resize(self.columns.len(), 0);
        self.remarks.resize(self.columns.len(), 0);
        new
    }

    /// Takes in what the numbers and texts so far say about the columns.
    fn weigh(&mut self, known: Option<&Self>) {
        for i in self.numeric.len()..self.columns.len() {
            let known = known.and_then(|k| k.places.get(self.columns[i] as usize).and_then(|p| k.balance.get(*p)));
            self.numeric.push(*known.unwrap_or(&self.balance[i]) > 0);
        }
        self.mixed |= self.numeric.iter().zip(&self.balance).any(|(n, b)| *n != (*b > 0));
    }

    /// Whether a text has no place in its column, which is one of numbers.
    fn is_remark(&mut self, place: usize, text: &[u8]) -> bool {
        let remark = csv::number(text, b'.').is_none();
        self.remarks[place] += (remark && !csv::is_null(text)) as usize;
        remark
    }
}

impl Blocks for Writer<'_, '_> {
    fn next(&mut self) -> Result<Option<Block>, String> {
        let t = &mut *self.totals.borrow_mut();
        if let Some((grid, runs)) = self.left.take() {
            let (cells, left) = block(grid, runs, 0, t);
            self.left = left;
            return Ok(Some(Block { cells: Some((cells, false)), ..Default::default() }));
        }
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
        if first {
            *t = Totals::default();
        }
        let (names, sides) = (grid.names.take(), std::mem::take(&mut grid.sides));
        t.points |= grid.points;
        note(&mut t.notes, std::mem::take(&mut grid.notes));
        // The first rows may have names and units.
        let start = if names.is_some() || !first { 0 } else { grid.start() };
        let free = if first { start + 3 } else { 0 };
        let (new, cells);
        if sides.is_empty() {
            let runs = grid.runs(start);
            let kinds = |r: &Range<usize>| grid.kinds[grid.cells(r.start)].iter().map(|k| *k as usize);
            new = t.see(runs.iter().flat_map(kinds).map(|k| k / 2));
            for run in &runs {
                let n = run.len() as i64;
                kinds(run).for_each(|k| t.balance[t.places[k / 2]] += if k % 2 == 1 { n } else { -n });
            }
            t.weigh(self.known);
            (cells, self.left) = block(grid, runs, free, t);
        } else {
            new = t.see((0..sides.len()).filter(|c| sides[*c].filled > 0));
            let words = |s: &Side| s.words.iter().map(Range::len).sum::<usize>() as i64;
            let known = || (0..sides.len()).filter(|c| sides[*c].filled > 0);
            known().for_each(|c| t.balance[t.places[c]] += sides[c].filled as i64 - 2 * words(&sides[c]));
            t.weigh(self.known);
            cells = by_column(sides, free, t);
        }

        let name = |c: &usize| names.as_ref().and_then(|n| n.get(*c)).cloned().unwrap_or_default();
        let added: Vec<String> = new.iter().map(name).collect();
        let named = first && names.is_some();
        let text = if first { head(&cells, named.then_some(&added)) } else { Vec::new() };
        // Also for numbers that someone typed as text with a decimal comma: they would be misread otherwise.
        let points = t.points || self.known.is_some_and(|k| k.points);
        Ok(Some(Block {
            text,
            cells: Some((cells, named)),
            added: if first { Vec::new() } else { added },
            decimal: points.then_some(b'.'),
            found: None,
        }))
    }
}

/// The first rows as lines of text, which is enough to find out how the table is written.
fn head(cells: &Cells, names: Option<&Vec<String>>) -> Vec<u8> {
    const ROWS: usize = 400;
    let mut out = Vec::new();
    if let Some(names) = names {
        let mut text = Vec::new();
        let places: Vec<Place> = names.iter().map(|n| store(&mut text, n.as_bytes())).collect();
        line(&mut out, places.iter().map(|[start, end]| &text[*start as usize..*end as usize]));
    }
    for row in 0..cells.rows.min(ROWS) {
        line(&mut out, (0..cells.columns).map(|c| cells.get(row, c)));
    }
    out
}

/// The cells of rows that all have the same columns. Only from row `free` on, columns of numbers must not have texts. Also
/// returns what is left if there are too many columns for all rows at once.
#[allow(clippy::type_complexity)]
fn block(
    mut grid: Grid,
    mut runs: Vec<Range<usize>>,
    free: usize,
    t: &mut Totals,
) -> (Cells, Option<(Grid, Vec<Range<usize>>)>) {
    /// So many places are in one block.
    const MOST: usize = 1 << 24;
    let columns = t.columns.len();
    let kinds = |run: &Range<usize>| &grid.kinds[grid.cells(run.start)];
    let fits = |(i, k): (usize, &u32)| t.places[*k as usize / 2] == i && (*k % 2 == 1 || !t.numeric[i]);
    let whole = |run: &Range<usize>| kinds(run).len() == columns && kinds(run).iter().enumerate().all(fits);
    if runs.iter().all(whole) {
        // Rows that are left out have no cells.
        let from = runs.first().map_or(grid.places.len(), |r| grid.cells(r.start).start);
        let places = if from > 0 { grid.places.split_off(from) } else { grid.places };
        let rows = runs.iter().map(Range::len).sum();
        return (Cells { rows, columns, parts: vec![(grid.text, places)] }, None);
    }
    let most = MOST.div_ceil(columns.max(1));
    let (mut places, mut left, mut rows) = (Vec::new(), Vec::new(), 0);
    for i in 0..runs.len() {
        if runs[i].len() > most - rows {
            left = runs.split_off(i);
            let start = left[0].start;
            left[0].start += most - rows;
            runs.push(start..left[0].start);
            rows = most;
            break;
        }
        rows += runs[i].len();
    }
    places.resize(rows * columns, [0; 2]);
    let mut out = places.chunks_exact_mut(columns.max(1));
    let mut slots = Vec::new();
    for run in runs {
        slots.clear();
        slots.extend(grid.kinds[grid.cells(run.start)].iter().map(|k| {
            let place = t.places[*k as usize / 2];
            (place, k % 2 == 0 && t.numeric[place])
        }));
        for (row, out) in run.zip(&mut out) {
            for (i, (place, is_odd)) in grid.cells(row).zip(&slots) {
                if !is_odd || row < free || !t.is_remark(*place, grid.get(i)) {
                    out[*place] = grid.places[i];
                }
            }
        }
    }
    if left.is_empty() {
        return (Cells { rows, columns, parts: vec![(grid.text, places)] }, None);
    }
    (Cells { rows, columns, parts: vec![(grid.text.clone(), places)] }, Some((grid, left)))
}

/// The same for cells that come by column.
fn by_column(mut sides: Vec<Side>, free: usize, t: &mut Totals) -> Cells {
    let mut rows = sides.iter().map(|s| s.places.len()).max().unwrap_or(0);
    // Blank rows are left out, which only exist if no column is full.
    let mut kept: Option<Vec<usize>> = None;
    if sides.iter().all(|s| s.filled < rows) {
        let is_filled = |row: &usize| sides.iter().any(|s| s.places.get(*row).is_some_and(|p| p[0] < p[1]));
        kept = Some((0..rows).filter(is_filled).collect());
    }
    let mut parts = Vec::new();
    for place in 0..t.columns.len() {
        let mut side = sides.get_mut(t.columns[place] as usize).map(std::mem::take).unwrap_or_default();
        side.places.resize(rows, [0; 2]);
        if t.numeric[place] {
            for row in side.words.into_iter().flatten().filter(|row| *row >= free) {
                let [start, end] = side.places[row];
                if t.is_remark(place, &side.text[start as usize..end as usize]) {
                    side.places[row] = [0; 2];
                }
            }
        }
        if let Some(kept) = &kept {
            side.places = kept.iter().map(|row| side.places[*row]).collect();
        }
        parts.push((side.text, side.places));
    }
    rows = kept.map_or(rows, |k| k.len());
    Cells { rows, columns: parts.len(), parts }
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
                Ok(Box::new(Writer { sheet, totals, known, begun: false, left: None }) as Box<dyn Blocks>)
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

/// Adds cells that `store` has written as a line.
fn line<'c>(out: &mut Vec<u8>, cells: impl Iterator<Item = &'c [u8]>) {
    for (i, cell) in cells.enumerate() {
        if i > 0 {
            out.push(BREAK);
        }
        // A row must not look like a blank line or a comment.
        let quote: &[u8] = if i == 0 && matches!(cell, [] | [b'#', ..]) { b"\"" } else { b"" };
        [quote, cell, quote].iter().for_each(|part| out.extend_from_slice(part));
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
        let block = Writer { sheet, totals: &totals, known: None, begun: false, left: None }.next().unwrap().unwrap();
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
        let text = |g: &Grid| (0..g.kinds.len()).flat_map(|i| g.get(i).to_vec()).collect::<Vec<u8>>();
        assert_eq!((&all.rows, text(&all), left), (&vec![2, 4, 6, 8, 10, 12], b"0x0x0x1x2x2x".to_vec(), 94));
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
