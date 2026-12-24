//! OpenDocument spreadsheets, from LibreOffice and others.

use super::{
    grid::{self, Grid, MOST_CELLS, Sheet},
    is_wanted,
    unpack::Zip,
    xml::{self, Pieces, Tag, Token, Xml},
};
use crate::{
    csv::{Overrides, Table},
    par,
    source::{Bytes, CUT_OFF},
};
use std::{cell::RefCell, collections::VecDeque};

/// Sheets are not longer than this.
const ROWS: usize = 1 << 20;
const COLUMNS: usize = 1 << 14;

/// `PT10H30M05.5S` as `10:30:05.5`.
fn clock(duration: &str) -> Option<String> {
    let (mut h, mut m, mut s) = (0, 0, "0");
    let mut rest = duration.strip_prefix('P')?;
    while let Some(end) = rest.find(|c: char| c.is_ascii_alphabetic()) {
        let (value, unit) = (&rest[..end], rest.as_bytes()[end]);
        rest = &rest[end + 1..];
        match unit {
            b'T' => {}
            b'D' => h += value.parse::<u64>().ok()?.checked_mul(24)?,
            b'H' => h = value.parse::<u64>().ok()?.checked_add(h)?,
            b'M' => m = value.parse::<u32>().ok()?,
            b'S' => s = value,
            _ => return None,
        }
    }
    // Some programs write the decimals of a second with a comma, or too many.
    let (whole, part) = s.split_once(['.', ',']).unwrap_or((s, ""));
    let part = part.get(..part.len().min(9))?.trim_end_matches('0');
    let point = if part.is_empty() { "" } else { "." };
    Some(format!("{h:02}:{m:02}:{whole:0>2}{point}{part}"))
}

/// The text of a cell, one line for each paragraph, without its comments.
fn text(x: &mut Xml, out: &mut Vec<u8>) {
    let mut depth = 1;
    while let Some(token) = x.next() {
        match token {
            Token::Open(t) => {
                match t.name {
                    b"annotation" | b"shapes" | b"frame" if !t.empty => {
                        x.close();
                        continue;
                    }
                    b"s" => out.resize(out.len() + t.number(b"c").unwrap_or(1).min(1000), b' '),
                    b"tab" => out.push(b'\t'),
                    b"line-break" => out.push(b'\n'),
                    b"p" if !out.is_empty() => out.push(b'\n'),
                    _ => {}
                }
                depth += !t.empty as usize;
            }
            Token::Text(t) => out.extend_from_slice(&t),
            Token::Close(_) => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
    }
}

/// Adds the cell of a tag, and goes behind its end. False if there is nothing in it.
fn cell(grid: &mut Grid, column: usize, tag: &Tag, x: &mut Xml, inner: &mut Vec<u8>) -> bool {
    let kind = tag.get(b"value-type");
    let value = match kind.as_deref() {
        Some(b"float" | b"percentage" | b"currency") => tag.get(b"value"),
        Some(b"date") => Some(tag.get(b"date-value").unwrap_or_default()),
        Some(b"time") => tag.text(b"time-value").and_then(|t| clock(&t)).map(|t| t.into_bytes().into()),
        Some(b"boolean") => Some(tag.get(b"boolean-value").unwrap_or_default()),
        _ => None,
    };
    if let Some(v) = value {
        // The text says the same.
        if !tag.empty {
            x.close();
        }
        if !matches!(kind.as_deref(), Some(b"float" | b"percentage" | b"currency")) {
            grid.cell(column, &v);
        } else if let Some(v) = std::str::from_utf8(&v).ok().filter(|v| v.len() > 16).and_then(|v| v.parse().ok()) {
            grid.number(column, &super::excel::digits(v, &mut 0, &mut [0; 32]));
        } else {
            grid.number(column, &v);
        }
        return true;
    }
    inner.clear();
    if !tag.empty {
        text(x, inner);
    }
    match kind.as_deref() {
        None if inner.is_empty() => return false,
        Some(b"float" | b"percentage" | b"currency" | b"time") => grid.cell(column, inner),
        // An error such as #N/A is written as text or as a number.
        _ if inner.starts_with(b"#") && tag.get(b"formula").is_some() => {}
        _ => grid.cell(column, tag.get(b"string-value").as_deref().unwrap_or(inner)),
    }
    true
}

/// What comes one after the other in the file.
enum Part {
    /// A sheet with this name begins.
    Open(String),
    Rows(Grid),
    Close,
}

fn parts(xml: &[u8]) -> Vec<Part> {
    let (mut out, mut grid) = (Vec::new(), Grid::default());
    let (mut at, mut filled, mut times) = (0usize, false, 1);
    let (mut x, mut inner) = (Xml::new(xml), Vec::new());
    while let Some(token) = x.next() {
        match token {
            Token::Open(t) => match t.name {
                b"table" if !t.empty => out.push(Part::Open(t.text(b"name").unwrap_or_default())),
                b"table-row" => (at, filled, times) = (0, false, t.number(b"number-rows-repeated").unwrap_or(1)),
                b"table-cell" | b"covered-table-cell" => {
                    let count = t.number(b"number-columns-repeated").unwrap_or(1);
                    let before = grid.mark();
                    filled |= cell(&mut grid, at, &t, &mut x, &mut inner);
                    let most = COLUMNS.saturating_sub(at).min(count);
                    if most == 0 {
                        grid.forget(before);
                    } else if grid.mark() != before {
                        grid.repeat_cell(most - 1);
                    }
                    at = at.saturating_add(count);
                }
                b"shapes" | b"forms" if !t.empty => x.close(),
                _ => {}
            },
            Token::Close(b"table-row") if filled => {
                grid.end_row();
                grid.repeat_row(times.clamp(1, ROWS) - 1);
            }
            Token::Close(b"table-row") => grid.blank_row(),
            Token::Close(b"table") => {
                out.push(Part::Rows(std::mem::take(&mut grid)));
                out.push(Part::Close);
            }
            _ => {}
        }
    }
    out.push(Part::Rows(grid));
    out
}

/// Goes through all sheets of a file.
struct Reader<'a> {
    xml: Pieces<'a>,
    next: VecDeque<Part>,
    /// How many cells of the sheet may still be there only because they are repeated.
    left: isize,
    ended: bool,
}

impl<'a> Reader<'a> {
    fn new(content: &Bytes<'a>) -> Result<Self, String> {
        Ok(Self { xml: Pieces::new(content, b"table-row")?, next: VecDeque::new(), left: MOST_CELLS, ended: false })
    }

    fn part(&mut self) -> Result<Option<Part>, String> {
        while self.next.is_empty() {
            let Some(xml) = self.xml.next()? else {
                let cut_off = self.xml.is_cut_off() && !std::mem::replace(&mut self.ended, true);
                return Ok(cut_off.then(|| Part::Rows(Grid::note(CUT_OFF))));
            };
            let pieces = xml::split(&xml, b"table-row");
            for mut part in par::map(pieces.len(), |i| parts(pieces[i])).into_iter().flatten() {
                match &mut part {
                    Part::Open(_) => self.left = MOST_CELLS,
                    Part::Rows(g) => *g = std::mem::take(g).unfold(&mut self.left),
                    Part::Close => {}
                }
                match (self.next.back_mut(), part) {
                    (_, Part::Rows(g)) if g.is_empty() => {}
                    (Some(Part::Rows(all)), Part::Rows(g)) => all.append(g),
                    (_, part) => self.next.push_back(part),
                }
            }
        }
        Ok(self.next.pop_front())
    }

    /// Goes to the next sheet, and returns its name.
    fn open(&mut self) -> Result<Option<String>, String> {
        loop {
            match self.part()? {
                Some(Part::Open(name)) => return Ok(Some(name)),
                Some(_) => {}
                None => return Ok(None),
            }
        }
    }
}

/// The sheet that a reader has reached.
struct Current<'r, 'a> {
    reader: &'r RefCell<Reader<'a>>,
    ended: &'r RefCell<bool>,
}

impl Sheet for Current<'_, '_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        let ended = &mut *self.ended.borrow_mut();
        if !*ended && let Some(Part::Rows(g)) = self.reader.borrow_mut().part()? {
            return Ok(Some(g));
        }
        *ended = true;
        Ok(None)
    }
}

/// One of the sheets, going by its number.
struct Single<'a>(Reader<'a>, bool);

impl<'a> Single<'a> {
    fn new(content: &Bytes<'a>, number: usize) -> Result<Self, String> {
        let mut reader = Reader::new(content)?;
        for _ in 0..=number {
            reader.open()?;
        }
        Ok(Self(reader, false))
    }
}

impl Sheet for Single<'_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        if !self.1
            && let Some(Part::Rows(g)) = self.0.part()?
        {
            return Ok(Some(g));
        }
        self.1 = true;
        Ok(None)
    }
}

const SOURCE: &str = "OpenDocument sheet";

/// One of the sheets, going by its number.
pub fn table(content: &Bytes, number: usize, overrides: &Overrides) -> Result<Table, String> {
    grid::table(&|| Ok(Box::new(Single::new(content, number)?)), false, SOURCE, overrides)
}

/// A sheet with its name, its number, and its table unless it was passed over.
pub struct Found {
    pub name: String,
    pub number: usize,
    pub table: Option<Result<Table, String>>,
}

/// The sheets in a file. All are in the same part of it, so the first `most` are loaded on the way.
pub fn sheets<'a>(zip: &Zip<'a>, wanted: &[String], most: usize) -> Result<(Bytes<'a>, Vec<Found>), String> {
    if zip.read("META-INF/manifest.xml").is_ok_and(|m| m.windows(15).any(|w| w == b"encryption-data")) {
        return Err("The file is protected with a password.".into());
    }
    let content = zip.bytes("content.xml")?;
    let (reader, mut out) = (RefCell::new(Reader::new(&content)?), Vec::new());
    for number in 0.. {
        let Some(name) = reader.borrow_mut().open()? else { break };
        if !is_wanted(wanted, &name) {
            continue;
        }
        let ended = RefCell::new(false);
        let table = (out.len() < most).then(|| {
            let again = || Ok(Box::new(Single::new(&content, number)?) as Box<dyn Sheet>);
            let current = Box::new(Current { reader: &reader, ended: &ended });
            grid::table_from(current, &again, false, SOURCE, &Overrides::default())
        });
        out.push(Found { name, number, table });
    }
    Ok((content, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (from, to) in [
            ("PT10H30M05S", "10:30:05"),
            ("PT00H00M01.250000000S", "00:00:01.25"),
            ("P1DT2H3M4,5S", "26:03:04.5"),
            ("PT5M", "00:05:00"),
        ] {
            assert_eq!(clock(from).as_deref(), Some(to));
        }
        assert_eq!(clock("10:30"), None);
    }
}
