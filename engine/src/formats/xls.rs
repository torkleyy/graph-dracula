//! Workbooks from before Excel 2007 (.xls): records inside of a small file system.

use super::{
    cut::Cut,
    excel::{self, Look},
    grid::Grid,
    is_wanted,
};
use crate::csv;
use std::collections::HashMap;

const DAMAGED: &str = "The workbook is damaged or incomplete.";

// ---------------------------------------------------------------- the file system

/// The end of a chain of sectors, and other marks.
const LAST: u32 = 0xffff_fffa;

struct Storage<'a> {
    data: &'a [u8],
    /// Bytes in a sector.
    size: usize,
    /// The next sector for each one.
    next: Vec<u32>,
}

impl<'a> Storage<'a> {
    fn sector(&self, i: u32) -> Option<&'a [u8]> {
        let at = (i as usize).checked_add(1)?.checked_mul(self.size)?;
        // The last one may be cut off.
        self.data.get(at..at.checked_add(self.size)?.min(self.data.len()))
    }

    fn chain(&self, first: u32) -> Vec<u8> {
        let (mut out, mut i) = (Vec::new(), first);
        for _ in 0..=self.next.len() {
            let Some(s) = Some(i).filter(|i| *i < LAST).and_then(|i| self.sector(i)) else { break };
            out.extend_from_slice(s);
            i = self.next.get(i as usize).copied().unwrap_or(LAST);
        }
        out
    }
}

fn numbers(b: &[u8]) -> impl Iterator<Item = u32> + '_ {
    b.as_chunks().0.iter().map(|c| u32::from_le_bytes(*c))
}

/// The content of the first stream with one of these names.
fn stream(data: &[u8], names: &[&str]) -> Option<Vec<u8>> {
    let field = |at: usize| Cut::at(data, at)?.u32();
    let size = 1usize << Cut::at(data, 30)?.u16().filter(|s| (7..=16).contains(s))?;
    let mut fs = Storage { data, size, next: Vec::new() };
    // The first sectors of the table are listed in the header, and others in a chain.
    let mut table: Vec<u32> = numbers(data.get(76..512)?).collect();
    let mut more = field(68)?;
    for _ in 0..data.len() / size {
        let Some(s) = Some(more).filter(|i| *i < LAST).and_then(|i| fs.sector(i)) else { break };
        table.extend(numbers(s));
        more = table.pop()?;
    }
    let sectors = table.into_iter().filter(|i| *i < LAST).filter_map(|i| fs.sector(i));
    fs.next = sectors.take(data.len() / size + 1).flat_map(numbers).collect();

    let folder = fs.chain(field(48)?);
    let mut small = None;
    let mut found = None;
    for e in folder.as_chunks::<128>().0 {
        let mut c = Cut(e);
        let name = c.take(64)?.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|c| *c != 0);
        let name: String = char::decode_utf16(name).filter_map(Result::ok).collect();
        c.take(2)?;
        let kind = c.u8()?;
        c.take(116 - 67)?;
        let (first, size) = (c.u32()?, c.size()?);
        if kind == 5 {
            small = Some(first);
        }
        if kind == 2 && found.is_none() && names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            found = Some((first, size));
        }
    }
    let (first, len) = found?;
    let mut out = if len < field(56)? as usize {
        // Small streams share the sectors of another one.
        let size = 1usize << Cut::at(data, 32)?.u16().filter(|s| (4..=16).contains(s))?;
        // Its first sector has no header before it.
        let mut content = vec![0; size];
        content.extend(fs.chain(small?));
        let next = numbers(&fs.chain(field(60)?)).collect();
        Storage { data: &content, size, next }.chain(first)
    } else {
        fs.chain(first)
    };
    out.truncate(len);
    Some(out)
}

// ---------------------------------------------------------------- records

struct Record<'a> {
    id: u16,
    data: &'a [u8],
}

fn records(data: &[u8]) -> impl Iterator<Item = Record<'_>> {
    let mut c = Cut(data);
    std::iter::from_fn(move || {
        let (id, n) = (c.u16()?, c.u16()?);
        // The last record may be cut off.
        let n = (n as usize).min(c.0.len());
        Some(Record { id, data: c.take(n)? })
    })
}

/// Text that may go on in the following records.
struct Parts<'a> {
    now: Cut<'a>,
    next: std::vec::IntoIter<&'a [u8]>,
}

impl Parts<'_> {
    fn skip(&mut self, mut n: usize) -> Option<()> {
        while n > self.now.0.len() {
            n -= self.now.0.len();
            self.now = Cut(self.next.next()?);
        }
        self.now.take(n).map(|_| ())
    }

    fn fill(&mut self) -> Option<()> {
        while self.now.0.is_empty() {
            self.now = Cut(self.next.next()?);
        }
        Some(())
    }

    /// `count` letters, with a byte before them that says how they are stored.
    fn string(&mut self, count: usize) -> Option<Vec<u8>> {
        self.fill()?;
        let flags = self.now.u8()?;
        let runs = if flags & 8 > 0 { self.now.u16()? as usize * 4 } else { 0 };
        let extra = if flags & 4 > 0 { self.now.size()? } else { 0 };
        let (mut wide, mut out, mut half) = (flags & 1 > 0, String::new(), None);
        for _ in 0..count {
            if self.now.0.is_empty() {
                self.fill()?;
                wide = self.now.u8()? & 1 > 0;
            }
            let unit = if wide { self.now.u16()? } else { self.now.u8()? as u16 };
            match (half.take(), unit) {
                (None, 0xd800..0xdc00) => half = Some(unit),
                (high, _) => out.extend(char::decode_utf16(high.into_iter().chain([unit])).filter_map(Result::ok)),
            }
        }
        self.skip(runs + extra)?;
        Some(out.into_bytes())
    }
}

/// How the version of the file writes text.
#[derive(Clone, Copy)]
struct Letters {
    wide: bool,
}

impl Letters {
    /// Text after its length, of which only short ones have 8 bits.
    fn read(self, c: &mut Cut, short: bool) -> Option<Vec<u8>> {
        let n = if short { c.u8()? as usize } else { c.u16()? as usize };
        if self.wide {
            return Parts { now: *c, next: Vec::new().into_iter() }.string(n);
        }
        let text: String = c.take(n)?.iter().map(|b| csv::latin1(*b)).collect();
        Some(text.into_bytes())
    }
}

/// A number in 30 bits.
fn packed(v: u32) -> f64 {
    let n = if v & 2 > 0 { (v as i32 >> 2) as f64 } else { f64::from_bits(((v & !3) as u64) << 32) };
    if v & 1 > 0 { n / 100.0 } else { n }
}

#[derive(Default)]
struct Book {
    strings: Vec<Vec<u8>>,
    formats: Vec<u32>,
    codes: HashMap<u32, String>,
    from_1904: bool,
}

enum Value {
    Number(f64, Look),
    Text(Vec<u8>),
}

/// The cells of the sheet at the start of `data`.
fn sheet(data: &[u8], book: &Book, letters: Letters) -> Grid {
    let mut cells: Vec<((u16, u16), Value)> = Vec::new();
    // The cell with a formula whose text comes next.
    let mut waiting = None;
    let mut depth = 0;
    let look = |xf: u16| {
        let id = book.formats.get(xf as usize).copied().unwrap_or(0);
        Look::new(id, book.codes.get(&id).map(String::as_str))
    };
    for r in records(data) {
        // A chart in the sheet has its own beginning and end.
        match r.id {
            0x809 => depth += 1,
            0x0a => depth -= 1,
            _ => {}
        }
        if depth <= 0 {
            break;
        } else if depth > 1 {
            continue;
        }
        let mut c = Cut(r.data);
        let mut read = || {
            if r.id == 0x207 {
                cells.push((waiting.take()?, Value::Text(letters.read(&mut c, false)?)));
                return Some(());
            }
            if !matches!(r.id, 0x06 | 0x203 | 0x27e | 0xbd | 0xfd | 0x204 | 0xd6 | 0x205) {
                return None;
            }
            let (row, column) = (c.u16()?, c.u16()?);
            if r.id == 0xbd {
                for i in 0.. {
                    if c.0.len() < 6 {
                        break;
                    }
                    let (xf, v) = (c.u16()?, c.u32()?);
                    cells.push(((row, column.checked_add(i)?), Value::Number(packed(v), look(xf))));
                }
                return Some(());
            }
            let xf = c.u16()?;
            let flag = |v: u8| Value::Text(if v == 0 { b"false".to_vec() } else { b"true".to_vec() });
            let value = match r.id {
                0x203 => Value::Number(c.f64()?, look(xf)),
                0x27e => Value::Number(packed(c.u32()?), look(xf)),
                0xfd => Value::Text(book.strings.get(c.size()?)?.clone()),
                0x204 | 0xd6 => Value::Text(letters.read(&mut c, false)?),
                0x205 => {
                    let (v, is_error) = (c.u8()?, c.u8()?);
                    if is_error > 0 {
                        return None;
                    }
                    flag(v)
                }
                _ => match c.array::<8>()? {
                    [0, .., 0xff, 0xff] => {
                        waiting = Some((row, column));
                        return None;
                    }
                    [1, _, v, .., 0xff, 0xff] => flag(v),
                    [.., 0xff, 0xff] => return None,
                    v => Value::Number(f64::from_le_bytes(v), look(xf)),
                },
            };
            cells.push(((row, column), value));
            Some(())
        };
        read();
    }
    cells.sort_by_key(|c| c.0);
    let (mut grid, mut last) = (Grid::default(), None);
    for ((row, column), value) in &cells {
        if let Some(last) = last.filter(|l| l != row) {
            grid.end_row();
            if *row > last + 1 {
                grid.blank_row();
            }
        }
        last = Some(*row);
        match value {
            Value::Number(v, look) => excel::number(&mut grid, *column as usize, *v, None, *look, book.from_1904),
            Value::Text(t) => grid.cell(*column as usize, t),
        }
    }
    grid.end_row();
    grid
}

pub fn sheets(data: &[u8], wanted: &[String]) -> Result<Vec<(String, Grid)>, String> {
    if stream(data, &["EncryptedPackage"]).is_some() {
        return Err("The workbook is protected with a password.".into());
    }
    let book = stream(data, &["Workbook", "Book"]).ok_or("This is not a workbook, or it is damaged.")?;
    read(&book, wanted)
}

fn read(data: &[u8], wanted: &[String]) -> Result<Vec<(String, Grid)>, String> {
    let version = records(data).next().filter(|r| r.id == 0x809).and_then(|r| Cut(r.data).u16()).ok_or(DAMAGED)?;
    let letters = Letters { wide: version == 0x600 };
    let (mut book, mut list) = (Book::default(), Vec::new());
    let mut all = records(data).peekable();
    while let Some(r) = all.next() {
        let mut c = Cut(r.data);
        match r.id {
            0x0a => break,
            0x2f => return Err("The workbook is protected with a password.".into()),
            0x22 => book.from_1904 = c.u16() == Some(1),
            0x41e => {
                if let (Some(id), Some(code)) = (c.u16(), letters.read(&mut c, !letters.wide)) {
                    book.codes.insert(id as u32, String::from_utf8_lossy(&code).into_owned());
                }
            }
            0xe0 => book.formats.extend(c.u16().and_then(|_| c.u16()).map(u32::from)),
            0x85 => {
                let (at, hidden, kind) = (c.size(), c.u8(), c.u8());
                let name = letters.read(&mut c, true).unwrap_or_default();
                if let (Some(at), Some(0), Some(0)) = (at, hidden.map(|h| h & 3), kind) {
                    list.push((String::from_utf8_lossy(&name).into_owned(), at));
                }
            }
            0xfc => {
                let mut next = Vec::new();
                while let Some(r) = all.next_if(|r| r.id == 0x3c) {
                    next.push(r.data);
                }
                c.take(8);
                let mut parts = Parts { now: c, next: next.into_iter() };
                let mut one = || {
                    parts.fill()?;
                    let n = parts.now.u16()?;
                    parts.string(n as usize)
                };
                book.strings.extend(std::iter::from_fn(&mut one));
            }
            _ => {}
        }
    }
    list.retain(|(name, _)| is_wanted(wanted, name));
    let grid = |(name, at): (String, usize)| (name, sheet(data.get(at..).unwrap_or_default(), &book, letters));
    Ok(list.into_iter().map(grid).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_numbers() {
        assert_eq!(packed(((-7i32 << 2) | 2) as u32), -7.0);
        assert_eq!(packed((1234 << 2) | 3), 12.34);
        assert_eq!(packed((1.5f64.to_bits() >> 32) as u32), 1.5);
    }

    #[test]
    fn strings_go_over_records() {
        // The rest of the text may be stored in another way.
        let next = vec![&[1, b'c', 0, 0xac, 0x20][..], &[3, 0, 0, b'x', b'y', b'z']];
        let mut p = Parts { now: Cut(&[0, b'a', b'b']), next: next.into_iter() };
        assert_eq!(p.string(4).unwrap(), "abc€".as_bytes());
        let n = p.fill().and_then(|()| p.now.u16()).unwrap();
        assert_eq!((p.string(n as usize).unwrap(), p.string(1)), (b"xyz".to_vec(), None));
    }
}
