//! Workbooks from before Excel 2007 (.xls): records inside of a small file system.

use super::{
    excel::{self, Look},
    grid::{Grid, Sheet, Strings},
    is_wanted,
};
use crate::{
    csv,
    cut::Cut,
    source::{Bytes, Source, Stream},
};
use std::{borrow::Cow, collections::HashMap, io};

const DAMAGED: &str = "The workbook is damaged or incomplete.";

// ---------------------------------------------------------------- the file system

/// The end of a chain of sectors, and other marks.
const LAST: u32 = 0xffff_fffa;

struct Storage<'a> {
    data: Bytes<'a>,
    /// Bytes in a sector.
    size: usize,
    /// The next sector for each one.
    next: Vec<u32>,
}

/// The sectors of a stream, one after the other.
struct Chain<'a> {
    data: Bytes<'a>,
    /// Where each part begins in the stream, and where it is in the file.
    parts: Vec<(u64, u64)>,
    size: u64,
}

impl Source for Chain<'_> {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        let mut out = Vec::with_capacity(n);
        let first = self.parts.partition_point(|p| p.0 <= at).saturating_sub(1);
        for (i, (start, place)) in self.parts.iter().enumerate().skip(first) {
            let end = self.parts.get(i + 1).map_or(self.size, |p| p.0).min(self.size);
            let from = at + out.len() as u64;
            if out.len() == n || from < *start || from >= end {
                break;
            }
            let size = (end - from).min((n - out.len()) as u64) as usize;
            let read = self.data.read(place + from - start, size).map_err(io::Error::other)?;
            out.extend_from_slice(&read);
            if read.len() < size {
                break;
            }
        }
        Ok(Cow::Owned(out))
    }
}

impl<'a> Storage<'a> {
    /// Where a sector is, and how much there is of it: the last one may be cut off.
    fn place(&self, i: u32) -> Option<(u64, u64)> {
        let at = (i as u64 + 1) * self.size as u64;
        Some((at, self.data.size().checked_sub(at)?.min(self.size as u64)))
    }

    fn sector(&self, i: u32) -> Option<Vec<u8>> {
        let (at, n) = self.place(i)?;
        self.data.read(at, n as usize).ok().map(Cow::into_owned)
    }

    fn chain(&self, first: u32) -> Chain<'a> {
        let (mut parts, mut size, mut i): (Vec<(u64, u64)>, _, _) = (Vec::new(), 0, first);
        for _ in 0..=self.next.len() {
            let Some((at, n)) = Some(i).filter(|i| *i < LAST).and_then(|i| self.place(i)) else { break };
            // Mostly the next one follows in the file, too.
            if parts.last().is_none_or(|(start, place)| place + (size - start) != at) {
                parts.push((size, at));
            }
            size += n;
            i = self.next.get(i as usize).copied().unwrap_or(LAST);
        }
        Chain { data: self.data.clone(), parts, size }
    }

    fn whole(&self, first: u32) -> Option<Vec<u8>> {
        Bytes::own(self.chain(first)).whole(None, &mut Vec::new()).ok()
    }
}

fn numbers(b: &[u8]) -> impl Iterator<Item = u32> + '_ {
    b.as_chunks().0.iter().map(|c| u32::from_le_bytes(*c))
}

/// The content of the first stream with one of these names.
fn stream<'a>(data: &Bytes<'a>, names: &[&str]) -> Option<Bytes<'a>> {
    let head = data.exact(0, 512).ok()??;
    let field = |at: usize| Cut::at(&head, at)?.u32();
    let size = 1usize << Cut::at(&head, 30)?.u16().filter(|s| (7..=16).contains(s))?;
    let mut fs = Storage { data: data.clone(), size, next: Vec::new() };
    let most = (data.size() / size as u64) as usize;
    // The first sectors of the table are listed in the header, and others in a chain.
    let mut table: Vec<u32> = numbers(&head[76..512]).collect();
    let mut more = field(68)?;
    for _ in 0..most {
        let Some(s) = Some(more).filter(|i| *i < LAST).and_then(|i| fs.sector(i)) else { break };
        table.extend(numbers(&s));
        more = table.pop()?;
    }
    let sectors = table.into_iter().filter(|i| *i < LAST).filter_map(|i| fs.sector(i));
    fs.next = sectors.take(most + 1).flat_map(|s| numbers(&s).collect::<Vec<_>>()).collect();

    let folder = fs.whole(field(48)?)?;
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
    let chain = if len < field(56)? as usize {
        // Small streams share the sectors of another one.
        let size = 1usize << Cut::at(&head, 32)?.u16().filter(|s| (4..=16).contains(s))?;
        // Its first sector has no header before it.
        let mut content = vec![0; size];
        content.extend(fs.whole(small?)?);
        let next = numbers(&fs.whole(field(60)?)?).collect();
        Storage { data: Bytes::own(content), size, next }.chain(first)
    } else {
        fs.chain(first)
    };
    Some(Bytes::own(chain).part(0, len as u64))
}

// ---------------------------------------------------------------- records

struct Record<'a> {
    id: u16,
    data: &'a [u8],
}

struct Records<'a> {
    stream: Stream<'a>,
    data: Vec<u8>,
    at: usize,
}

impl<'a> Records<'a> {
    fn new(data: &Bytes<'a>, at: u64) -> Result<Self, String> {
        Ok(Self { stream: data.stream_at(at)?, data: Vec::new(), at: 0 })
    }

    /// The next `n` bytes, or fewer at the end.
    fn take(&mut self, n: usize) -> Result<&[u8], String> {
        if self.data.len() - self.at < n {
            self.data.drain(..self.at);
            self.at = 0;
            self.stream.fill(&mut self.data, 1 << 20)?;
        }
        let from = self.at;
        self.at = (from + n).min(self.data.len());
        Ok(&self.data[from..self.at])
    }

    fn next(&mut self) -> Result<Option<Record<'_>>, String> {
        let mut head = Cut(self.take(4)?);
        let (Some(id), Some(n)) = (head.u16(), head.u16()) else { return Ok(None) };
        // The last record may be cut off.
        Ok(Some(Record { id, data: self.take(n as usize)? }))
    }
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

/// What all sheets of a workbook have in common.
pub struct Book<'a> {
    data: Bytes<'a>,
    letters: Letters,
    strings: Strings,
    formats: Vec<u32>,
    codes: HashMap<u32, String>,
    from_1904: bool,
}

#[derive(Clone, Copy)]
enum Value {
    Number(f64, Look),
    /// The number of a text that all sheets share.
    Shared(u32),
    /// The same for texts of its own.
    Text(u32),
}

/// The cells of a sheet, with their rows and columns.
pub struct Cells<'b> {
    book: &'b Book<'b>,
    cells: Vec<Cell>,
    texts: Strings,
    at: usize,
    /// How many decimals the last number has.
    places: usize,
}

impl<'b> Cells<'b> {
    /// Those of the sheet that starts at `at`.
    pub fn new(book: &'b Book<'b>, at: u64) -> Result<Self, String> {
        let (cells, texts) = sheet(book, at)?;
        Ok(Self { book, cells, texts, at: 0, places: 0 })
    }
}

/// A row and a column, and what is there.
type Cell = ((u16, u16), Value);

fn sheet(book: &Book, at: u64) -> Result<(Vec<Cell>, Strings), String> {
    let letters = book.letters;
    let mut cells: Vec<Cell> = Vec::new();
    let mut texts = Strings::default();
    let mut text = |t: &[u8]| {
        texts.push(t);
        Value::Text(texts.len() as u32 - 1)
    };
    // The cell with a formula whose text comes next.
    let mut waiting = None;
    let mut depth = 0;
    let looks: Vec<Look> =
        book.formats.iter().map(|id| Look::new(*id, book.codes.get(id).map(String::as_str))).collect();
    let general = Look::new(0, book.codes.get(&0).map(String::as_str));
    let look = |xf: u16| looks.get(xf as usize).copied().unwrap_or(general);
    let mut records = Records::new(&book.data, at)?;
    while let Some(r) = records.next()? {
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
                cells.push((waiting.take()?, text(&letters.read(&mut c, false)?)));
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
            let mut flag = |v: u8| text(if v == 0 { b"false" } else { b"true" });
            let value = match r.id {
                0x203 => Value::Number(c.f64()?, look(xf)),
                0x27e => Value::Number(packed(c.u32()?), look(xf)),
                0xfd => Value::Shared(c.u32()?),
                0x204 | 0xd6 => text(&letters.read(&mut c, false)?),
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
    if !cells.is_sorted_by_key(|c| c.0) {
        cells.sort_by_key(|c| c.0);
    }
    Ok((cells, texts))
}

impl Sheet for Cells<'_> {
    fn next(&mut self) -> Result<Option<Grid>, String> {
        let (mut grid, book) = (Grid::default(), self.book);
        while let Some(((row, column), value)) = self.cells.get(self.at) {
            let column = *column as usize;
            match value {
                Value::Number(v, look) => {
                    excel::number(&mut grid, column, *v, None, (*look, book.from_1904), &mut self.places)
                }
                Value::Shared(i) => grid.shared(column, &book.strings, *i as usize),
                Value::Text(i) => grid.shared(column, &self.texts, *i as usize),
            }
            self.at += 1;
            let next = self.cells.get(self.at).map(|c| c.0.0);
            if next != Some(*row) {
                grid.end_row();
                if next.is_some_and(|n| n > *row + 1) {
                    grid.blank_row();
                }
                if grid.is_full() {
                    break;
                }
            }
        }
        Ok((!grid.is_empty()).then_some(grid))
    }
}

/// The workbook with the names of its visible sheets and where they start. `wanted` limits it to some of them.
pub fn sheets<'a>(data: &Bytes<'a>, wanted: &[String]) -> Result<(Book<'a>, Vec<(String, u64)>), String> {
    const PROTECTED: &str = "The workbook is protected with a password.";
    if stream(data, &["EncryptedPackage"]).is_some() {
        return Err(PROTECTED.into());
    }
    let data = stream(data, &["Workbook", "Book"]).ok_or("This is not a workbook, or it is damaged.")?;
    let version = Records::new(&data, 0)?.next()?.filter(|r| r.id == 0x809).and_then(|r| Cut(r.data).u16());
    let letters = Letters { wide: version.ok_or(DAMAGED)? == 0x600 };
    let (mut formats, mut codes, mut from_1904) = (Vec::new(), HashMap::new(), false);
    // The texts, which go on in the records after them.
    let (mut shared, mut goes_on): (Vec<Vec<u8>>, bool) = (Vec::new(), false);
    let (mut list, mut all) = (Vec::new(), Records::new(&data, 0)?);
    while let Some(r) = all.next()? {
        let mut c = Cut(r.data);
        goes_on &= r.id == 0x3c;
        match r.id {
            0x0a => break,
            0x2f => return Err(PROTECTED.into()),
            0x22 => from_1904 = c.u16() == Some(1),
            0x41e => {
                if let (Some(id), Some(code)) = (c.u16(), letters.read(&mut c, !letters.wide)) {
                    codes.insert(id as u32, String::from_utf8_lossy(&code).into_owned());
                }
            }
            0xe0 => formats.extend(c.u16().and_then(|_| c.u16()).map(u32::from)),
            0x85 => {
                let (at, hidden, kind) = (c.u32(), c.u8(), c.u8());
                let name = letters.read(&mut c, true).unwrap_or_default();
                if let (Some(at), Some(0), Some(0)) = (at, hidden.map(|h| h & 3), kind) {
                    list.push((String::from_utf8_lossy(&name).into_owned(), at as u64));
                }
            }
            0xfc => {
                c.take(8);
                (shared, goes_on) = (vec![c.0.to_vec()], true);
            }
            0x3c if goes_on => shared.push(r.data.to_vec()),
            _ => {}
        }
    }
    let next: Vec<&[u8]> = shared.iter().map(Vec::as_slice).collect();
    let mut parts = Parts { now: Cut(&[]), next: next.into_iter() };
    let mut one = || {
        parts.fill()?;
        let n = parts.now.u16()?;
        parts.string(n as usize)
    };
    let mut strings = Strings::default();
    std::iter::from_fn(&mut one).for_each(|s| strings.push(&s));
    list.retain(|(name, _)| is_wanted(wanted, name));
    Ok((Book { data, letters, strings, formats, codes, from_1904 }, list))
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
