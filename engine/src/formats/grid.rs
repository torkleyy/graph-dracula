//! The cells of a sheet. They become text for the CSV parser, so that headers, units, dates and codes are recognized
//! in the same way.

use crate::csv::{self, Overrides, Table};

/// Separates the cells; no one types it.
const BREAK: u8 = 0x1f;
/// A small file can stand for more cells than fit into the memory, by repeating them.
const MOST_CELLS: usize = 1 << 25;
/// A table should start this early.
const HEAD: usize = 100;

#[derive(Default)]
pub struct Grid {
    text: Vec<u8>,
    /// The column of each filled cell, and where its text ends.
    columns: Vec<u32>,
    ends: Vec<usize>,
    /// Which of them the file has as numbers, not as text.
    numbers: Vec<bool>,
    /// The number of filled cells up to the end of each row.
    rows: Vec<usize>,
    /// Some numbers are not text in the file, so they have a decimal point.
    points: bool,
    /// The names of the columns if they are known. The first row has them otherwise, or a later one.
    pub names: Option<Vec<String>>,
    pub notes: Vec<String>,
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

    /// Adds the rows of another part of the same sheet.
    pub fn append(&mut self, other: Self) {
        let (cells, text) = (self.columns.len(), self.text.len());
        self.rows.extend(other.rows.iter().map(|n| n + cells));
        self.ends.extend(other.ends.iter().map(|n| n + text));
        self.columns.extend(other.columns);
        self.numbers.extend(other.numbers);
        self.text.extend(other.text);
        self.points |= other.points;
    }

    /// Marks a gap in the sheet.
    pub fn blank_row(&mut self) {
        if self.rows.last().is_some_and(|n| *n == self.columns.len()) && self.filled(self.rows.len() - 1) > 0 {
            self.end_row();
        }
    }

    /// Repeats the last row.
    pub fn repeat_row(&mut self, times: usize) {
        let Some(last) = self.rows.len().checked_sub(1) else { return };
        for _ in 0..times {
            if self.columns.len() + self.filled(last) > MOST_CELLS {
                self.notes.push("The sheet has too many cells, so the end is missing".into());
                break;
            }
            for i in self.cells(last) {
                let text = self.span(i);
                self.columns.push(self.columns[i]);
                self.text.extend_from_within(text);
                self.ends.push(self.text.len());
                self.numbers.push(self.numbers[i]);
            }
            self.end_row();
        }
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

    /// The table as text, without columns that are empty, and how many remarks each column had between its numbers.
    fn write(&self) -> (Vec<u8>, Vec<usize>) {
        let start = if self.names.is_some() { 0 } else { self.start() };
        let body = if start < self.rows.len() { self.cells(start).start } else { self.columns.len() };
        let width = self.columns.iter().max().map_or(0, |c| *c as usize + 1);
        let mut places = vec![usize::MAX; width];
        self.columns[body..].iter().for_each(|c| places[*c as usize] = 0);
        let used: Vec<usize> = (0..width).filter(|c| places[*c] == 0).collect();
        used.iter().enumerate().for_each(|(i, c)| places[*c] = i);

        let mut out = Vec::with_capacity(self.text.len() + self.columns.len() * 2);
        if let Some(names) = &self.names {
            let names: Vec<&[u8]> = used.iter().map(|c| names.get(*c).map_or(&b""[..], |n| n.as_bytes())).collect();
            line(&mut out, &names);
        }
        // Most cells of a column are numbers, so the others are not worth making it text.
        let mut balance = vec![0i64; used.len()];
        (body..self.columns.len())
            .for_each(|i| balance[places[self.columns[i] as usize]] += if self.numbers[i] { 1 } else { -1 });
        let mut remarks = vec![0; used.len()];
        let mut cells: Vec<&[u8]> = vec![b""; used.len()];
        for row in start..self.rows.len() {
            let filled = self.cells(row);
            if filled.is_empty() {
                continue;
            }
            for i in filled.clone() {
                let (place, text) = (places[self.columns[i] as usize], &self.text[self.span(i)]);
                // The first rows may have names and units.
                let remark = balance[place] > 0 && !self.numbers[i] && row > start + 2;
                if remark && csv::number(text, b'.').is_none() {
                    remarks[place] += !csv::is_null(text) as usize;
                } else {
                    cells[place] = text;
                }
            }
            line(&mut out, &cells);
            filled.for_each(|i| cells[places[self.columns[i] as usize]] = b"");
        }
        (out, remarks)
    }

    pub fn table(&self, source: &'static str, overrides: &Overrides) -> Result<Table, String> {
        let format = Overrides {
            delimiter: Some(BREAK as char),
            // Also for numbers that someone typed as text with a decimal comma: they would be misread otherwise.
            decimal: self.points.then_some('.'),
            header: if self.names.is_some() { Some(true) } else { overrides.header },
            scale: overrides.scale.clone(),
            lines: false,
        };
        let (text, remarks) = self.write();
        let mut table = csv::load(&text, &format)?;
        table.columns.iter_mut().zip(remarks).for_each(|(c, n)| c.bad += n);
        (table.source, table.format) = (source, None);
        table.notes.extend(self.notes.iter().cloned());
        Ok(table)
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

    fn text(rows: &[&str]) -> String {
        let mut g = Grid::default();
        for row in rows {
            row.split('|').enumerate().for_each(|(i, c)| g.cell(i, c.as_bytes()));
            g.end_row();
        }
        String::from_utf8(g.write().0).unwrap().replace(BREAK as char, "|")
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
        let t = g.table("Test", &Default::default()).unwrap();
        let csv::Data::Number(v) = &t.columns[1].data else { panic!() };
        assert!((v.at(4).is_nan(), v.at(5).is_nan(), v.at(6), v.at(7)) == (true, true, 2.5, 1.5));
        assert_eq!((t.rows, t.columns[1].bad), (20, 1));
    }

    #[test]
    fn cells_survive() {
        let mut g = Grid::default();
        for row in [["#t", "note"], ["", "a \"b\"\nc"], ["1", "x"]] {
            row.iter().enumerate().for_each(|(i, c)| g.cell(i, c.as_bytes()));
            g.end_row();
        }
        let t = g.table("Test", &Overrides { header: Some(true), ..Default::default() }).unwrap();
        assert_eq!((t.rows, t.columns[0].name.as_str()), (2, "t"));
        let csv::Data::Text { labels, .. } = &t.columns[1].data else { panic!() };
        assert_eq!(**labels, ["a \"b\"\nc", "x"]);
    }
}
